//! ADR-0026: every backend call goes to the instance recorded for the
//! generation it names, and a generation on an instance the process does not
//! have answers `backend_unavailable`. A hook acts only on generations on the
//! instance whose key signed it.

#[path = "common/metadata.rs"]
mod metadata;

use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex},
};

use async_trait::async_trait;
use cambium_backend::git_policy::{GitCommand, GitDenial, GitOperation, GitPolicy, GitRequest};
use cambium_backend::*;
use cambium_backend_enroute::CopyCredentials as _;
use cambium_protocol::ObjectId;
use cambium_server::{
    backends::Backends,
    git_policy::Policy,
    internal_copy::CopyTokens,
    secrets::{new_token, token_hash},
    service::{App, Clock, Reply},
};
use cambium_store::Bootstrap;
use metadata::TestMetadata;
use serde_json::{Value, json};
use sqlx::Connection as _;

const NOW: i64 = 1_800_000_000_000;

struct FixedClock;
impl Clock for FixedClock {
    fn now_ms(&self) -> i64 {
        NOW
    }
}

/// Records repository creation and deletion; every other call is unexpected.
#[derive(Default)]
struct Recorder(Mutex<Vec<String>>);

impl Recorder {
    fn calls(&self) -> Vec<String> {
        self.0.lock().unwrap().clone()
    }
    fn record(&self, call: &str, id: &BackendRepositoryId) {
        self.0
            .lock()
            .unwrap()
            .push(format!("{call} {}", id.as_str()));
    }
}

#[async_trait]
impl Backend for Recorder {
    fn capabilities(&self) -> Capabilities {
        Capabilities {
            object_format: ObjectFormat::Sha1,
            max_commit_request_bytes: 1 << 20,
            non_utf8_paths: true,
            merge_commits: true,
            atomic_ref_updates: true,
            reclaims_unreachable_objects: false,
            durable_seal: true,
            durable_ref_creation: true,
            direct_refs_only: true,
        }
    }
    async fn create_repository(
        &self,
        id: &BackendRepositoryId,
        _: &str,
    ) -> Result<(), BackendError> {
        self.record("create", id);
        Ok(())
    }
    async fn delete_repository(&self, id: &BackendRepositoryId) -> Result<(), BackendError> {
        self.record("delete", id);
        Ok(())
    }
    async fn seal_repository(&self, _: &BackendRepositoryId) -> Result<(), BackendError> {
        Err(BackendError::Internal)
    }
    async fn create_ref_once(
        &self,
        _: &BackendRepositoryId,
        _: &str,
        _: &str,
        _: &ObjectId,
    ) -> Result<bool, BackendError> {
        Err(BackendError::Internal)
    }
    async fn list_repositories(
        &self,
        _: &str,
        _: Option<&str>,
    ) -> Result<RepositoryPage, BackendError> {
        Err(BackendError::Internal)
    }
    async fn list_refs(
        &self,
        _: &BackendRepositoryId,
        _: &[String],
    ) -> Result<RefSnapshot, BackendError> {
        Err(BackendError::Internal)
    }
    async fn update_refs(
        &self,
        _: &BackendRepositoryId,
        _: &[RefUpdate],
    ) -> Result<Vec<RefOutcome>, BackendError> {
        Err(BackendError::Internal)
    }
    async fn read_object(
        &self,
        _: &BackendRepositoryId,
        _: &ObjectId,
    ) -> Result<RawObject, BackendError> {
        Err(BackendError::Internal)
    }
    async fn is_ancestor(
        &self,
        _: &BackendRepositoryId,
        _: &ObjectId,
        _: &ObjectId,
    ) -> Result<bool, BackendError> {
        Err(BackendError::Internal)
    }
    async fn create_commit(
        &self,
        _: &BackendRepositoryId,
        _: &CommitRequest,
    ) -> Result<CommitResult, BackendError> {
        Err(BackendError::Internal)
    }
    async fn copy_refs(
        &self,
        _: &BackendRepositoryId,
        _: &BackendRepositoryId,
        _: &[RefCopy],
        _: bool,
    ) -> Result<(), BackendError> {
        Err(BackendError::Internal)
    }
}

async fn call(app: &Arc<App>, token: &str, operation: &str, input: Value) -> Reply {
    app.call(token.to_owned(), operation.to_owned(), input, None)
        .await
}

fn success(reply: Reply) -> Value {
    assert_eq!(reply.status, 200, "{:?}", reply.body);
    reply.body
}

/// Records a generation on another instance, bypassing the trigger that
/// forbids it in normal operation.
async fn place(metadata: &TestMetadata, repository: &str, instance: &str) {
    let update = format!(
        "UPDATE generations SET instance = '{instance}' WHERE repository_id = '{repository}'"
    );
    match (metadata.sqlite_path(), metadata.postgres()) {
        (Some(path), _) => {
            let mut db = sqlx::SqliteConnection::connect_with(
                &sqlx::sqlite::SqliteConnectOptions::new().filename(path),
            )
            .await
            .unwrap();
            sqlx::raw_sql(&format!(
                "DROP TRIGGER IF EXISTS generation_instance_is_fixed; {update}"
            ))
            .execute(&mut db)
            .await
            .unwrap();
        }
        (None, Some(database)) => {
            let mut db = sqlx::PgConnection::connect(&database.url).await.unwrap();
            sqlx::raw_sql(&format!(
                "ALTER TABLE generations DISABLE TRIGGER generation_instance_is_fixed; {update}"
            ))
            .execute(&mut db)
            .await
            .unwrap();
        }
        _ => unreachable!(),
    }
}

#[tokio::test]
async fn backend_calls_follow_the_generation_instance() {
    let metadata = TestMetadata::new().await;
    let store = metadata.open().await;
    let secret = new_token().unwrap();
    let principal = store
        .deployment_bootstrap(
            &Bootstrap {
                tenant_slug: "acme".into(),
                human_name: "Operator".into(),
                token_hash: token_hash(&secret).unwrap(),
                expires_at_ms: NOW + 86_400_000,
            },
            NOW,
        )
        .await
        .unwrap();
    let default = Arc::new(Recorder::default());
    let east = Arc::new(Recorder::default());
    let app_on = |new_repositories: &str| {
        let mut app = App::with_backends(
            store.clone(),
            Backends::new(BTreeMap::from([
                ("default".to_owned(), default.clone() as Arc<dyn Backend>),
                ("east".to_owned(), east.clone() as Arc<dyn Backend>),
            ]))
            .unwrap(),
            Arc::new(FixedClock),
            &[7; 32],
            BTreeMap::from([
                ("default".to_owned(), "http://default.test/".to_owned()),
                ("east".to_owned(), "http://east.test/".to_owned()),
            ]),
        );
        app.new_repositories = new_repositories.to_owned();
        Arc::new(app)
    };
    let app = || app_on("default");
    let first = app();
    let mut ids = BTreeMap::new();
    for name in ["home", "moved", "lost", "copied"] {
        let created = success(
            call(
                &first,
                &secret,
                "create_repository",
                json!({"name": name, "idempotency_key": name}),
            )
            .await,
        );
        assert_eq!(
            created["git_url"],
            format!("http://default.test/acme/{name}.git")
        );
        ids.insert(name, created["repository_id"].as_str().unwrap().to_owned());
    }
    let generation = |name: &str| {
        let tenant = default.calls()[0]
            .split_once(' ')
            .unwrap()
            .1
            .split('/')
            .next()
            .unwrap()
            .to_owned();
        format!("{tenant}/{}/g1", ids[name])
    };
    assert_eq!(
        default.calls(),
        ["home", "moved", "lost", "copied"].map(|name| format!("create {}", generation(name)))
    );
    assert!(east.calls().is_empty());

    place(&metadata, &ids["moved"], "east").await;
    place(&metadata, &ids["lost"], "gone").await;
    place(&metadata, &ids["copied"], "east").await;
    // The first process cached its routes when it created the repositories.
    let id = |name: &str| -> BackendRepositoryId { generation(name).try_into().unwrap() };
    let cached = first.backend_for(&id("moved")).await.unwrap();
    assert!(Arc::ptr_eq(&cached, &(default.clone() as Arc<dyn Backend>)));
    // A generation's instance never changes in operation, so a process caches
    // routes; a fresh one reads the edited records.
    let second = app();
    // Startup refuses a configuration that lacks an instance holding a live
    // generation, and names it.
    let missing = second.check_instances_configured().await.unwrap_err();
    assert_eq!(missing.details["field"], "backends");
    assert!(
        missing.details["reason"].as_str().unwrap().contains("gone"),
        "{missing:?}"
    );
    // A repository's Git URL follows its active generation's instance.
    let moved = success(
        call(
            &second,
            &secret,
            "get_repository",
            json!({"repository_id": ids["moved"]}),
        )
        .await,
    );
    assert_eq!(moved["git_url"], "http://east.test/acme/moved.git");
    let routed = second.backend_for(&id("moved")).await.unwrap();
    assert!(Arc::ptr_eq(&routed, &(east.clone() as Arc<dyn Backend>)));

    // A hook answers only for generations on the instance whose key signed it.
    let hooks = |instance: &str| Policy::for_instance(second.clone(), instance);
    let request = |name: &str| GitRequest {
        path: format!("/acme/{name}.git"),
        headers: vec![(
            "authorization".into(),
            format!("Bearer {secret}").into_bytes(),
        )],
        operation: GitOperation::Read,
    };
    for (instance, name, allowed) in [
        ("default", "home", true),
        ("east", "home", false),
        ("east", "moved", true),
        ("default", "moved", false),
    ] {
        match hooks(instance).authorize(&request(name)).await {
            Ok(grant) => {
                assert!(allowed, "{instance} authorized {name}");
                assert_eq!(grant.repository, id(name));
                // The grant's context does not carry over to another instance.
                let other = if instance == "east" {
                    "default"
                } else {
                    "east"
                };
                assert!(matches!(
                    hooks(other)
                        .visible_refs(&grant.context, &grant.repository, &[])
                        .await,
                    Err(GitDenial::NotFound)
                ));
                assert!(
                    hooks(instance)
                        .visible_refs(&grant.context, &grant.repository, &[])
                        .await
                        .is_ok()
                );
            }
            Err(denial) => {
                assert!(!allowed, "{instance} refused {name}: {denial:?}");
                assert!(matches!(denial, GitDenial::NotFound));
            }
        }
    }
    assert!(matches!(
        Policy::new(second.clone())
            .authorize(&request("moved"))
            .await,
        Err(GitDenial::NotFound)
    ));

    // Every hook call refuses a client context from another instance, before
    // any effect.
    let home = hooks("default").authorize(&request("home")).await.unwrap();
    let push = [GitCommand {
        name: "refs/heads/main".into(),
        old: None,
        new: Some("1".repeat(40).parse().unwrap()),
        force: false,
    }];
    assert!(matches!(
        hooks("east")
            .pre_receive(&home.context, &home.repository, &push)
            .await,
        Err(GitDenial::NotFound)
    ));
    assert!(matches!(
        hooks("east")
            .post_receive(&home.context, &home.repository, &push)
            .await,
        Err(GitDenial::NotFound)
    ));
    // The context is unsigned bytes that the backend echoes, so it cannot
    // point one repository's grant at another repository's generation.
    let mut forged: Value = serde_json::from_slice(&home.context).unwrap();
    forged["backend_id"] = json!(id("moved").as_str());
    let forged = serde_json::to_vec(&forged).unwrap();
    for policy in [hooks("east"), hooks("default")] {
        assert!(matches!(
            policy.post_receive(&forged, &id("moved"), &push).await,
            Err(GitDenial::NotFound)
        ));
        assert!(matches!(
            policy.visible_refs(&forged, &id("moved"), &[]).await,
            Err(GitDenial::NotFound)
        ));
    }

    // Internal copy grants follow the destination generation's instance.
    store
        .start_compaction(
            &principal.tenant_id,
            &ids["copied"].parse().unwrap(),
            Some(&principal),
            None,
            NOW,
        )
        .await
        .unwrap();
    let destination: BackendRepositoryId = generation("copied")
        .replace("/g1", "/g2")
        .try_into()
        .unwrap();
    let copy = CopyTokens {
        store: store.clone(),
        clock: Arc::new(FixedClock),
    }
    .for_copy(&destination, &[])
    .await
    .unwrap();
    let copying = GitRequest {
        path: format!("/{}.git", destination.as_str()),
        headers: vec![(
            "authorization".into(),
            format!("Bearer {copy}").into_bytes(),
        )],
        operation: GitOperation::Write,
    };
    assert!(matches!(
        hooks("default").authorize(&copying).await,
        Err(GitDenial::NotFound)
    ));
    let grant = hooks("east").authorize(&copying).await.unwrap();
    assert_eq!(grant.repository, destination);
    assert!(matches!(
        hooks("default")
            .pre_receive(&grant.context, &destination, &push)
            .await,
        Err(GitDenial::NotFound)
    ));
    assert_eq!(
        hooks("east")
            .pre_receive(&grant.context, &destination, &push)
            .await
            .unwrap(),
        [None]
    );
    // A call that names generations on two instances is refused.
    let refused = second
        .same_instance(&id("home"), &id("moved"))
        .await
        .err()
        .expect("generations on two instances");
    assert_eq!(refused.code, cambium_protocol::ErrorCode::Internal);
    assert!(
        second
            .same_instance(&id("moved"), &id("moved"))
            .await
            .is_ok()
    );
    for name in ["home", "moved"] {
        success(
            call(
                &second,
                &secret,
                "delete_repository",
                json!({"repository_id": ids[name], "idempotency_key": format!("delete-{name}")}),
            )
            .await,
        );
    }
    assert_eq!(
        default.calls().last().unwrap(),
        &format!("delete {}", generation("home"))
    );
    assert_eq!(east.calls(), [format!("delete {}", generation("moved"))]);

    let lost = call(
        &second,
        &secret,
        "delete_repository",
        json!({"repository_id": ids["lost"], "idempotency_key": "delete-lost"}),
    )
    .await;
    assert_eq!(
        lost.body["error"]["code"], "backend_unavailable",
        "{lost:?}"
    );
    assert_eq!(default.calls().len(), 5);
    assert_eq!(east.calls().len(), 1);
    assert!(Backends::new(BTreeMap::new()).is_err());
    // Backend IDs come from the store, so an ID with no generation record is
    // corruption, not a missing repository.
    let unknown: BackendRepositoryId = generation("home").replace("/g1", "/g9").try_into().unwrap();
    let corrupt = second
        .backend_for(&unknown)
        .await
        .err()
        .expect("a generation without a record");
    assert_eq!(corrupt.code, cambium_protocol::ErrorCode::Internal);
}

/// New repositories are created on the configured instance, and recorded there.
#[tokio::test]
async fn new_repositories_go_to_the_configured_instance() {
    let metadata = TestMetadata::new().await;
    let store = metadata.open().await;
    let secret = new_token().unwrap();
    let principal = store
        .deployment_bootstrap(
            &Bootstrap {
                tenant_slug: "acme".into(),
                human_name: "Operator".into(),
                token_hash: token_hash(&secret).unwrap(),
                expires_at_ms: NOW + 86_400_000,
            },
            NOW,
        )
        .await
        .unwrap();
    let default = Arc::new(Recorder::default());
    let east = Arc::new(Recorder::default());
    let mut app = App::with_backends(
        store.clone(),
        Backends::new(BTreeMap::from([
            ("default".to_owned(), default.clone() as Arc<dyn Backend>),
            ("east".to_owned(), east.clone() as Arc<dyn Backend>),
        ]))
        .unwrap(),
        Arc::new(FixedClock),
        &[7; 32],
        BTreeMap::from([
            ("default".to_owned(), "http://default.test".to_owned()),
            ("east".to_owned(), "http://east.test/".to_owned()),
        ]),
    );
    app.new_repositories = "east".into();
    let app = Arc::new(app);
    app.check_instances_configured().await.unwrap();
    let created = success(
        call(
            &app,
            &secret,
            "create_repository",
            json!({"name": "fresh", "idempotency_key": "fresh"}),
        )
        .await,
    );
    assert_eq!(created["git_url"], "http://east.test/acme/fresh.git");
    let id = created["repository_id"].as_str().unwrap();
    assert_eq!(
        store
            .generation_instance(&principal.tenant_id, &id.parse().unwrap(), 1)
            .await
            .unwrap(),
        "east"
    );
    assert_eq!(
        east.calls(),
        [format!("create {}/{id}/g1", principal.tenant_id)]
    );
    assert!(default.calls().is_empty());
    assert_eq!(
        store.deployment_generation_instances().await.unwrap(),
        ["east"]
    );

    // An instance for new repositories that is not configured is refused.
    let mut misconfigured = App::with_backends(
        store.clone(),
        Backends::single(default.clone()),
        Arc::new(FixedClock),
        &[7; 32],
        BTreeMap::from([("default".to_owned(), "http://default.test/".to_owned())]),
    );
    misconfigured.new_repositories = "west".into();
    let refused = misconfigured
        .check_instances_configured()
        .await
        .unwrap_err();
    assert_eq!(refused.details["field"], "new_repositories");
    assert!(
        refused.details["reason"].as_str().unwrap().contains("west"),
        "{refused:?}"
    );
    // So is a configuration that omits an instance holding repositories.
    misconfigured.new_repositories = "default".into();
    let refused = misconfigured
        .check_instances_configured()
        .await
        .unwrap_err();
    assert_eq!(refused.details["field"], "backends");
    assert!(
        refused.details["reason"].as_str().unwrap().contains("east"),
        "{refused:?}"
    );
    // Omitting default names the top-level fields that configure it.
    store
        .reserve_repository_on(&principal, "older", "main", "default", NOW)
        .await
        .unwrap();
    let mut east_only = App::with_backends(
        store.clone(),
        Backends::new(BTreeMap::from([(
            "east".to_owned(),
            east.clone() as Arc<dyn Backend>,
        )]))
        .unwrap(),
        Arc::new(FixedClock),
        &[7; 32],
        BTreeMap::from([("east".to_owned(), "http://east.test/".to_owned())]),
    );
    east_only.new_repositories = "east".into();
    let refused = east_only.check_instances_configured().await.unwrap_err();
    let reason = refused.details["reason"].as_str().unwrap();
    assert!(
        reason.contains("default") && reason.contains("top-level"),
        "{reason}"
    );
    // Every instance needs a public Git URL.
    let without_url = App::with_backends(
        store.clone(),
        Backends::new(BTreeMap::from([
            ("default".to_owned(), default.clone() as Arc<dyn Backend>),
            ("east".to_owned(), east.clone() as Arc<dyn Backend>),
        ]))
        .unwrap(),
        Arc::new(FixedClock),
        &[7; 32],
        BTreeMap::from([("default".to_owned(), "http://default.test/".to_owned())]),
    );
    assert_eq!(
        without_url
            .check_instances_configured()
            .await
            .unwrap_err()
            .details["field"],
        "backends.east.public_git_url"
    );
}
