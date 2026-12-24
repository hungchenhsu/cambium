//! Run policy against the real store without starting a Git listener.

#[path = "common/metadata.rs"]
mod metadata;

use async_trait::async_trait;
use ellinden_backend::git_policy::{GitCommand, GitOperation, GitPolicy, GitRequest};
use ellinden_backend::*;
use ellinden_protocol::ObjectId;
use ellinden_server::{
    git_policy::Policy,
    secrets::{new_token, token_hash},
    service::{App, Clock},
};
use ellinden_store::Bootstrap;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicI64, Ordering},
};

struct TestClock(AtomicI64);
impl Clock for TestClock {
    fn now_ms(&self) -> i64 {
        self.0.load(Ordering::SeqCst)
    }
}

#[derive(Default)]
struct Refs(Mutex<BTreeMap<String, ObjectId>>);

#[async_trait]
impl Backend for Refs {
    fn capabilities(&self) -> Capabilities {
        Capabilities {
            object_format: ObjectFormat::Sha1,
            max_commit_request_bytes: 1 << 20,
            non_utf8_paths: false,
            merge_commits: false,
            atomic_ref_updates: false,
            reclaims_unreachable_objects: false,
            durable_seal: true,
            durable_ref_creation: true,
            direct_refs_only: true,
        }
    }
    async fn create_repository(
        &self,
        _: &BackendRepositoryId,
        _: &str,
    ) -> Result<(), BackendError> {
        Ok(())
    }
    async fn create_ref_once(
        &self,
        _: &BackendRepositoryId,
        _: &str,
        name: &str,
        oid: &ObjectId,
    ) -> Result<bool, BackendError> {
        assert!(
            self.0
                .lock()
                .unwrap()
                .insert(name.into(), oid.clone())
                .is_none()
        );
        Ok(true)
    }
    async fn list_refs(
        &self,
        _: &BackendRepositoryId,
        prefixes: &[String],
    ) -> Result<RefSnapshot, BackendError> {
        let refs = self
            .0
            .lock()
            .unwrap()
            .iter()
            .filter(|(name, _)| prefixes.is_empty() || prefixes.iter().any(|p| name.starts_with(p)))
            .map(|(name, oid)| GitRef {
                name: name.clone(),
                object_id: oid.clone(),
            })
            .collect();
        Ok(RefSnapshot {
            head: "refs/heads/main".into(),
            refs,
        })
    }
    async fn is_ancestor(
        &self,
        _: &BackendRepositoryId,
        old: &ObjectId,
        new: &ObjectId,
    ) -> Result<bool, BackendError> {
        Ok(old == new)
    }
    async fn merge_bases(
        &self,
        _: &BackendRepositoryId,
        _: &ObjectId,
        _: &ObjectId,
    ) -> Result<MergeBases, BackendError> {
        unreachable!()
    }
    async fn update_refs(
        &self,
        _: &BackendRepositoryId,
        updates: &[RefUpdate],
    ) -> Result<Vec<RefOutcome>, BackendError> {
        assert_eq!(updates.len(), 1);
        let change = &updates[0];
        let mut refs = self.0.lock().unwrap();
        let old = refs.get(&change.name).cloned();
        assert_eq!(
            change.expected,
            old.map(RefExpectation::At)
                .unwrap_or(RefExpectation::Absent)
        );
        refs.insert(change.name.clone(), change.new.clone().unwrap());
        Ok(vec![RefOutcome {
            name: change.name.clone(),
            rejection: None,
        }])
    }
    async fn delete_repository(&self, _: &BackendRepositoryId) -> Result<(), BackendError> {
        unreachable!()
    }
    async fn seal_repository(&self, _: &BackendRepositoryId) -> Result<(), BackendError> {
        unreachable!()
    }
    async fn list_repositories(
        &self,
        _: &str,
        _: Option<&str>,
    ) -> Result<RepositoryPage, BackendError> {
        unreachable!()
    }
    async fn read_object(
        &self,
        _: &BackendRepositoryId,
        _: &ObjectId,
    ) -> Result<RawObject, BackendError> {
        Ok(RawObject {
            kind: ObjectKind::Commit,
            bytes: vec![],
        })
    }
    async fn create_commit(
        &self,
        _: &BackendRepositoryId,
        _: &CommitRequest,
    ) -> Result<CommitResult, BackendError> {
        unreachable!()
    }
    async fn copy_refs(
        &self,
        _: &BackendRepositoryId,
        _: &BackendRepositoryId,
        _: &[RefCopy],
        _: bool,
    ) -> Result<(), BackendError> {
        unreachable!()
    }
}

#[tokio::test]
async fn only_commands_needing_a_new_backup_consume_capacity() {
    let database = metadata::TestMetadata::new().await;
    let store = database.open().await;
    let backend = Arc::new(Refs::default());
    let token = new_token().unwrap();
    let now = 1_800_000_000_000;
    let clock = Arc::new(TestClock(AtomicI64::new(now)));
    let human = store
        .deployment_bootstrap(
            &Bootstrap {
                tenant_slug: "safety".into(),
                human_name: "Operator".into(),
                token_hash: token_hash(&token).unwrap(),
                expires_at_ms: now + 86_400_000,
            },
            now,
        )
        .await
        .unwrap();
    let mut app = App::new(
        store,
        backend.clone(),
        clock.clone(),
        &[41; 32],
        "http://git.invalid".into(),
    );
    app.max_backups = 100;
    let app = Arc::new(app);
    let call = async |op: &str, input: Value| {
        let result = app.call(token.clone(), op.into(), input, None).await;
        assert_eq!(result.status, 200, "{}", result.body);
        result.body
    };
    let repo = call("create_repository", json!({"name":"project"})).await["repository_id"].clone();
    let agent = call(
        "create_identity",
        json!({"kind":"agent","name":"Writer","owner_id":human.actor.identity_id}),
    )
    .await;
    let mint = call(
        "mint_token",
        json!({"identity_id":agent["identity_id"],"scope":"repo:admin"}),
    )
    .await;
    let policy = Policy::new(app.clone());
    let grant = policy
        .authorize(&GitRequest {
            path: "safety/project.git".into(),
            operation: GitOperation::Write,
            headers: vec![(
                "authorization".into(),
                format!("Bearer {}", mint["token"].as_str().unwrap()).into_bytes(),
            )],
        })
        .await
        .unwrap();
    let judge = async |commands: &[GitCommand]| {
        policy
            .pre_receive(&grant.context, &grant.repository, commands)
            .await
            .unwrap()
    };
    let a: ObjectId = "a".repeat(40).parse().unwrap();
    let b: ObjectId = "b".repeat(40).parse().unwrap();
    let delete = |name: String| GitCommand {
        name,
        old: Some(a.clone()),
        new: None,
        force: false,
    };
    let commands: Vec<_> = (0..101)
        .map(|i| delete(format!("refs/heads/work-{i}")))
        .collect();
    {
        let mut refs = backend.0.lock().unwrap();
        for command in &commands {
            refs.insert(command.name.clone(), a.clone());
        }
        refs.insert("refs/heads/main".into(), b.clone());
    }
    let create = GitCommand {
        name: "refs/tags/new".into(),
        old: None,
        new: Some(a.clone()),
        force: false,
    };
    let mut mixed = commands[..21].to_vec();
    mixed.push(create.clone());
    let judged = judge(&mixed).await;
    assert!(
        judged[..21]
            .iter()
            .all(|d| d.as_ref().unwrap().contains("20"))
    );
    assert_eq!(judged[21], None);
    assert_eq!(backend.0.lock().unwrap().len(), 102);
    assert!(
        judge(&commands)
            .await
            .iter()
            .all(|d| d.as_ref().unwrap().contains("100 rewritten"))
    );
    let denied = judge(&[
        GitCommand {
            name: "refs/heads/main".into(),
            old: Some(b.clone()),
            new: Some(a.clone()),
            force: true,
        },
        delete("refs/tags/release".into()),
        delete("refs/notes/commits".into()),
        GitCommand {
            name: "refs/ellinden-backup/forged".into(),
            ..create.clone()
        },
    ])
    .await;
    assert!(denied.iter().all(Option::is_some));
    assert_eq!(backend.0.lock().unwrap().len(), 102);

    // One identity can use half of the room, and then still leaves the rest to others.
    for chunk in commands[..50].chunks(10) {
        assert!(judge(chunk).await.iter().all(Option::is_none));
    }
    let last = judge(&[commands[0].clone(), commands[100].clone(), create]).await;
    assert_eq!(last[0], None);
    assert!(last[1].as_ref().unwrap().contains("Too many live backups"));
    assert_eq!(last[2], None);
    let list = async || {
        call(
            "list_branches",
            json!({"repository_id":repo,"backup_of":"work-0"}),
        )
        .await["branches"]
            .as_array()
            .unwrap()
            .clone()
    };
    let backups = list().await;
    assert_eq!(backups.len(), 1);
    let source = &backups[0];
    let other = new_token().unwrap();
    app.store
        .deployment_bootstrap(
            &Bootstrap {
                tenant_slug: "other".into(),
                human_name: "Operator".into(),
                token_hash: token_hash(&other).unwrap(),
                expires_at_ms: now + 86_400_000,
            },
            now,
        )
        .await
        .unwrap();
    for (op, input) in [
        (
            "list_branches",
            json!({"repository_id":repo,"backup_of":"work-0"}),
        ),
        (
            "restore_branch",
            json!({"repository_id":repo,"branch_id":source["branch_id"]}),
        ),
    ] {
        let denied = app.call(other.clone(), op.into(), input, None).await;
        assert_eq!(denied.body["error"]["code"], "not_found");
    }
    let name = source["name"].as_str().unwrap();
    assert!(judge(&[delete(name.into())]).await[0].is_some());
    // A backup that this push deletes does not count as one.
    let admin = policy
        .authorize(&GitRequest {
            path: "safety/project.git".into(),
            operation: GitOperation::Write,
            headers: vec![(
                "authorization".into(),
                format!("Bearer {token}").into_bytes(),
            )],
        })
        .await
        .unwrap();
    let judge = async |commands: &[GitCommand]| {
        policy
            .pre_receive(&admin.context, &admin.repository, commands)
            .await
            .unwrap()
    };
    assert_eq!(
        judge(&[commands[0].clone(), delete(name.into())]).await,
        [None, None]
    );
    assert_eq!(list().await.len(), 2);
    backend.0.lock().unwrap().remove(name);
    assert_eq!(list().await.len(), 1);
    let input = json!({"repository_id":repo,"branch_id":source["branch_id"]});
    assert_eq!(
        app.call(token.clone(), "restore_branch".into(), input, None)
            .await
            .status,
        404
    );
    // The same commit gets another backup only when the live one ends much earlier.
    for (hours, count) in [(1, 1), (2, 2)] {
        clock.0.store(now + hours * 3_600_000, Ordering::SeqCst);
        assert_eq!(judge(&commands[..1]).await, [None]);
        assert_eq!(list().await.len(), count);
    }
    backend.0.lock().unwrap().remove(&commands[0].name);
    let restored = call(
        "restore_branch",
        json!({"repository_id":repo,"branch_id":list().await[0]["branch_id"]}),
    )
    .await;
    assert_eq!(restored["commit_id"], json!(a));
    assert_eq!(backend.0.lock().unwrap().get(&commands[0].name), Some(&a));

    // A newer ephemeral branch of the same name does not take over older backups, and
    // gets its own when it is deleted. The clock does not decide which one is newer.
    let older = list().await;
    backend.0.lock().unwrap().remove(&commands[0].name);
    clock.0.fetch_sub(60_000, Ordering::SeqCst);
    call(
        "create_ephemeral_branch",
        json!({"repository_id":repo,"name":"work-0","start_commit":a}),
    )
    .await;
    let restore = async |backup: &Value| {
        let input = json!({"repository_id":repo,"branch_id":backup["branch_id"]});
        app.call(token.clone(), "restore_branch".into(), input, None)
            .await
            .status
    };
    for backup in &older {
        assert_eq!(restore(backup).await, 400);
    }
    assert_eq!(judge(&commands[..1]).await, [None]);
    backend.0.lock().unwrap().remove(&commands[0].name);
    let all = list().await;
    assert_eq!(all.len(), older.len() + 1);
    let own = all.iter().find(|b| !older.contains(b)).unwrap();
    assert_eq!(restore(own).await, 200);

    // A backup that a push may be deleting right now does not protect another push.
    let count = list().await.len();
    assert_eq!(judge(&commands[..1]).await, [None]);
    assert_eq!(list().await.len(), count);
    let removal = delete(own["name"].as_str().unwrap().into());
    assert_eq!(judge(&[removal]).await, [None]);
    assert_eq!(judge(&commands[..1]).await, [None]);
    assert_eq!(list().await.len(), count + 1);

    // Neither does the default branch while a push may be moving it away.
    let main = "refs/heads/main";
    backend.0.lock().unwrap().insert(main.into(), a.clone());
    let rewrite = GitCommand {
        name: main.into(),
        old: Some(a.clone()),
        new: Some(b.clone()),
        force: true,
    };
    let backups = async |name: &str| {
        let input = json!({"repository_id":repo,"backup_of":name});
        let found = call("list_branches", input).await["branches"].clone();
        found.as_array().unwrap().clone()
    };
    assert_eq!(judge(&commands[90..91]).await, [None]);
    assert_eq!(backups("work-90").await.len(), 0);
    assert_eq!(judge(&[rewrite]).await, [None]);
    assert_eq!(judge(&commands[90..91]).await, [None]);
    assert_eq!(backups("work-90").await.len(), 1);
    // Deleting that backup does not end the wait at once, but it does end.
    let saved = backups("main").await[0]["name"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_eq!(judge(&[delete(saved.clone())]).await, [None]);
    backend.0.lock().unwrap().remove(&saved);
    for (minutes, index, count) in [(9, 91, 1), (1, 92, 0)] {
        clock.0.fetch_add(minutes * 60_000, Ordering::SeqCst);
        assert_eq!(judge(&commands[index..=index]).await, [None]);
        assert_eq!(backups(&format!("work-{index}")).await.len(), count);
    }
}
