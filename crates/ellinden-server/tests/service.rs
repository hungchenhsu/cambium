mod common;

use async_trait::async_trait;
use common::metadata::TestMetadata;
use ellinden_backend::*;
use ellinden_protocol::ObjectId;
use ellinden_server::{
    secrets::{new_token, token_hash},
    service::{App, Clock, Reply},
};
use ellinden_store::Bootstrap;
use serde_json::{Value, json};
use std::sync::{
    Arc,
    atomic::{AtomicBool, AtomicI64, Ordering},
};
use tokio::sync::Notify;

const NOW: i64 = 1_800_000_000_000;

struct TestClock(AtomicI64);
impl Clock for TestClock {
    fn now_ms(&self) -> i64 {
        self.0.load(Ordering::SeqCst)
    }
}

struct FaultBackend {
    backend: ellinden_backend_enroute::EnrouteBackend,
    lose_next_response: AtomicBool,
    block_next: AtomicBool,
    admitted: Notify,
    release: Notify,
}

#[async_trait]
impl Backend for FaultBackend {
    fn capabilities(&self) -> Capabilities {
        self.backend.capabilities()
    }
    async fn create_repository(
        &self,
        id: &BackendRepositoryId,
        branch: &str,
    ) -> Result<(), BackendError> {
        self.backend.create_repository(id, branch).await
    }
    async fn delete_repository(&self, id: &BackendRepositoryId) -> Result<(), BackendError> {
        self.backend.delete_repository(id).await
    }
    async fn seal_repository(&self, id: &BackendRepositoryId) -> Result<(), BackendError> {
        self.backend.seal_repository(id).await
    }
    async fn create_ref_once(
        &self,
        id: &BackendRepositoryId,
        operation_id: &str,
        name: &str,
        object_id: &ObjectId,
    ) -> Result<bool, BackendError> {
        self.backend
            .create_ref_once(id, operation_id, name, object_id)
            .await
    }
    async fn list_repositories(
        &self,
        prefix: &str,
        page: Option<&str>,
    ) -> Result<RepositoryPage, BackendError> {
        self.backend.list_repositories(prefix, page).await
    }
    async fn list_refs(
        &self,
        id: &BackendRepositoryId,
        prefixes: &[String],
    ) -> Result<RefSnapshot, BackendError> {
        self.backend.list_refs(id, prefixes).await
    }
    async fn update_refs(
        &self,
        id: &BackendRepositoryId,
        updates: &[RefUpdate],
    ) -> Result<Vec<RefOutcome>, BackendError> {
        let result = self.backend.update_refs(id, updates).await?;
        if self.lose_next_response.swap(false, Ordering::SeqCst) {
            return Err(BackendError::Unavailable);
        }
        Ok(result)
    }
    async fn read_object(
        &self,
        id: &BackendRepositoryId,
        oid: &ObjectId,
    ) -> Result<RawObject, BackendError> {
        self.backend.read_object(id, oid).await
    }
    async fn is_ancestor(
        &self,
        id: &BackendRepositoryId,
        a: &ObjectId,
        b: &ObjectId,
    ) -> Result<bool, BackendError> {
        self.backend.is_ancestor(id, a, b).await
    }
    async fn merge_bases(
        &self,
        id: &BackendRepositoryId,
        a: &ObjectId,
        b: &ObjectId,
    ) -> Result<MergeBases, BackendError> {
        self.backend.merge_bases(id, a, b).await
    }

    async fn create_commit(
        &self,
        id: &BackendRepositoryId,
        request: &CommitRequest,
    ) -> Result<CommitResult, BackendError> {
        if self.block_next.swap(false, Ordering::SeqCst) {
            self.admitted.notify_one();
            self.release.notified().await;
        }
        let result = self.backend.create_commit(id, request).await?;
        if self.lose_next_response.swap(false, Ordering::SeqCst) {
            return Err(BackendError::Unavailable);
        }
        Ok(result)
    }
    async fn copy_refs(
        &self,
        source: &BackendRepositoryId,
        destination: &BackendRepositoryId,
        copies: &[RefCopy],
        atomic: bool,
    ) -> Result<(), BackendError> {
        self.backend
            .copy_refs(source, destination, copies, atomic)
            .await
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
fn error(reply: Reply, code: &str) {
    assert_eq!(reply.body["error"]["code"], code, "{:?}", reply);
}

#[tokio::test]
#[ignore = "requires ENROUTE_BIN pointing to the pinned patched backend"]
async fn shared_operations_preserve_authorization_bytes_and_idempotent_effects() {
    let server = common::Server::start().await;
    let metadata = TestMetadata::new().await;
    let store = metadata.open().await;
    let clock = Arc::new(TestClock(AtomicI64::new(NOW)));
    let backend = Arc::new(FaultBackend {
        backend: server.backend.clone(),
        lose_next_response: AtomicBool::new(false),
        block_next: AtomicBool::new(false),
        admitted: Notify::new(),
        release: Notify::new(),
    });
    let app = Arc::new(App::new(
        store.clone(),
        backend.clone(),
        clock.clone(),
        &[42; 32],
        server.git.clone(),
    ));
    let mut users = Vec::new();
    for slug in ["a", "b"] {
        let secret = new_token().unwrap();
        let principal = store
            .deployment_bootstrap(
                &Bootstrap {
                    tenant_slug: slug.into(),
                    human_name: "Operator".into(),
                    token_hash: token_hash(&secret).unwrap(),
                    expires_at_ms: NOW + 86_400_000,
                },
                NOW,
            )
            .await
            .unwrap();
        users.push((secret, principal));
    }
    let (token, principal) = &users[0];
    let other = &users[1].0;
    error(
        call(&app, "", "create_repository", json!({"bad": true})).await,
        "unauthenticated",
    );
    error(
        call(
            &app,
            token,
            "create_repository",
            json!({"name": "project", "typo": 1}),
        )
        .await,
        "invalid_request",
    );
    let created = success(
        call(
            &app,
            token,
            "create_repository",
            json!({"name": "project", "idempotency_key": "create"}),
        )
        .await,
    );
    let repo = &created["repository_id"];
    assert_eq!(created["default_branch"], "refs/heads/main");
    let replay = call(
        &app,
        token,
        "create_repository",
        json!({"idempotency_key": "create", "name": "project"}),
    )
    .await;
    assert!(replay.replayed);
    assert_eq!(success(replay), created);
    error(
        call(
            &app,
            token,
            "create_repository",
            json!({"name": "different", "idempotency_key": "create"}),
        )
        .await,
        "idempotency_key_reused",
    );
    for (operation, input) in [
        ("get_repository", json!({"repository_id": repo})),
        ("delete_repository", json!({"repository_id": repo})),
        ("read_file", json!({"repository_id": repo, "path": "a"})),
        ("list_commits", json!({"repository_id": repo})),
        ("list_tree", json!({"repository_id": repo})),
        (
            "diff",
            json!({"repository_id": repo, "from": "HEAD", "to": "HEAD"}),
        ),
        (
            "write_changeset",
            json!({"repository_id": repo, "message": "x", "changes": []}),
        ),
        (
            "get_identity",
            json!({"identity_id": principal.actor.identity_id}),
        ),
        (
            "disable_identity",
            json!({"identity_id": principal.actor.identity_id}),
        ),
        ("revoke_token", json!({"token_id": principal.token_id})),
        (
            "mint_token",
            json!({"identity_id": principal.actor.identity_id, "scope": "repo:read"}),
        ),
    ] {
        error(call(&app, other, operation, input).await, "not_found");
    }
    assert_eq!(
        success(call(&app, other, "list_repositories", json!({})).await)["repositories"],
        json!([])
    );
    for operation in ["list_tree", "list_commits"] {
        error(
            call(&app, token, operation, json!({"repository_id":repo})).await,
            "not_found",
        );
    }
    let write = json!({"repository_id": repo, "message": "Unicode and bytes\n", "idempotency_key": "first", "changes": [
        {"action": "put", "path": "文/é", "contents_b64": "AP8="},
        {"action": "put", "path": "文/e\u{301}", "contents": "separate"},
        {"action": "put", "path": "Case", "contents": "upper"},
        {"action": "put", "path": "case", "contents": "lower", "mode": "executable"}
    ]});
    let first = success(call(&app, token, "write_changeset", write.clone()).await);
    assert_eq!(first["warnings"][0]["code"], "path_collision");
    let groups = first["warnings"][0]["details"]["groups"]
        .as_array()
        .unwrap();
    assert_eq!(groups.len(), 2);
    for group in groups {
        let members = group.as_array().unwrap();
        assert_eq!(members.len(), 2);
        for member in members {
            let member = member.as_object().unwrap();
            assert_eq!(member.len(), 1);
            assert!(member.contains_key("path") || member.contains_key("path_b64"));
        }
    }
    assert_eq!(
        success(call(&app, token, "write_changeset", write.clone()).await),
        first
    );
    // Provenance: the writer is attested, claims are optional and validated (ADR-0018).
    assert_eq!(first["provenance_recorded"], true);
    let attested = success(
        call(
            &app,
            token,
            "get_commit_provenance",
            json!({"repository_id": repo, "commit_id": first["commit_id"]}),
        )
        .await,
    );
    assert_eq!(attested["commit_id"], first["commit_id"]);
    assert_eq!(
        attested["recorded_by"],
        json!({"identity_id": principal.actor.identity_id, "kind": "human"})
    );
    assert_eq!(attested["claims"], json!({}));
    assert!(attested["recorded_at"].as_str().unwrap().ends_with('Z'));
    error(
        call(
            &app,
            other,
            "get_commit_provenance",
            json!({"repository_id": repo, "commit_id": first["commit_id"]}),
        )
        .await,
        "not_found",
    );
    for provenance in [
        json!({"model": ""}),
        json!({"session_id": "x".repeat(256)}),
        json!({"model": "tab\there"}),
        json!({"agent": "forged"}),
    ] {
        error(
            call(
                &app,
                token,
                "write_changeset",
                json!({"repository_id": repo, "message": "x", "changes": [{"action": "put", "path": "p", "contents": "p"}], "provenance": provenance}),
            )
            .await,
            "invalid_request",
        );
    }
    let claimed = success(
        call(
            &app,
            token,
            "write_changeset",
            json!({"repository_id": repo, "branch": "claims", "expected": {"kind": "absent"}, "message": "Claimed\n", "changes": [{"action": "put", "path": "claimed.txt", "contents": "x"}], "provenance": {"model": "example-model-1", "session_id": "run-42"}}),
        )
        .await,
    );
    assert_eq!(claimed["provenance_recorded"], true);
    let claims = success(
        call(
            &app,
            token,
            "get_commit_provenance",
            json!({"repository_id": repo, "commit_id": claimed["commit_id"]}),
        )
        .await,
    );
    assert_eq!(
        claims["claims"],
        json!({"model": "example-model-1", "session_id": "run-42"})
    );
    error(
        call(
            &app,
            token,
            "get_commit_provenance",
            json!({"repository_id": repo, "commit_id": "0".repeat(40)}),
        )
        .await,
        "not_found",
    );
    // A failed provenance write never turns the applied commit into an error.
    {
        metadata.fail_provenance("injected").await;
        let unrecorded = success(
            call(
                &app,
                token,
                "write_changeset",
                json!({"repository_id": repo, "branch": "claims", "message": "Unrecorded\n", "changes": [{"action": "put", "path": "unrecorded.txt", "contents": "y"}], "provenance": {"model": "example-model-1"}, "idempotency_key": "unrecorded"}),
            )
            .await,
        );
        assert_eq!(unrecorded["provenance_recorded"], false);
        assert_eq!(unrecorded["parent_commit_id"], claimed["commit_id"]);
        metadata.restore_provenance().await;
        error(
            call(
                &app,
                token,
                "get_commit_provenance",
                json!({"repository_id": repo, "commit_id": unrecorded["commit_id"]}),
            )
            .await,
            "not_found",
        );
        // The replay reports the original outcome; it does not retry the record.
        assert_eq!(
            success(
                call(
                    &app,
                    token,
                    "write_changeset",
                    json!({"repository_id": repo, "branch": "claims", "message": "Unrecorded\n", "changes": [{"action": "put", "path": "unrecorded.txt", "contents": "y"}], "provenance": {"model": "example-model-1"}, "idempotency_key": "unrecorded"}),
                )
                .await
            ),
            unrecorded
        );
    }
    let file = success(
        call(
            &app,
            token,
            "read_file",
            json!({"repository_id": repo, "path": "文/é"}),
        )
        .await,
    );
    assert_eq!(file["contents_b64"], "AP8=");
    assert!(file.get("contents").is_none());
    let page = success(
        call(
            &app,
            token,
            "list_tree",
            json!({"repository_id": repo, "limit": 2}),
        )
        .await,
    );
    assert_eq!(page["truncated"], true);
    let page2 = success(
        call(
            &app,
            token,
            "list_tree",
            json!({"repository_id": repo, "limit": 2, "page_token": page["next_page_token"]}),
        )
        .await,
    );
    assert_eq!(page2["revision"], first["commit_id"]);
    error(call(&app, token, "write_changeset", json!({"repository_id": repo, "message": "bad path", "changes": [{"action": "put", "path_b64": "/w==", "contents": "x"}]})).await, "unsupported_path");

    let narrow = success(call(&app, token, "mint_token", json!({"identity_id": principal.actor.identity_id, "scope": "repo:read", "repositories": [repo], "idempotency_key": "mint-reader"})).await);
    let reader = narrow["token"].as_str().unwrap();
    error(
        call(
            &app,
            reader,
            "get_identity",
            json!({"identity_id": principal.actor.identity_id}),
        )
        .await,
        "permission_denied",
    );
    error(
        call(&app, reader, "write_changeset", write).await,
        "permission_denied",
    );
    error(
        call(
            &app,
            reader,
            "create_repository",
            json!({"name": "project", "idempotency_key": "create"}),
        )
        .await,
        "permission_denied",
    );
    let minted_admin = json!({"identity_id": principal.actor.identity_id, "scope": "tenant:admin", "idempotency_key": "mint-admin"});
    success(call(&app, token, "mint_token", minted_admin.clone()).await);
    error(
        call(&app, reader, "mint_token", minted_admin).await,
        "permission_denied",
    );

    backend.lose_next_response.store(true, Ordering::SeqCst);
    let lost = json!({"repository_id": repo, "message": "lost response", "idempotency_key": "lost", "changes": [{"action": "put", "path": "lost", "contents": "once"}, {"action":"edit","path":"case","edits":[{"old":"lower","new":"lower!"}]}]});
    error(
        call(&app, token, "write_changeset", lost.clone()).await,
        "backend_unavailable",
    );
    let conflict = call(&app, token, "write_changeset", lost).await;
    assert_eq!(conflict.body["error"]["code"], "ref_conflict");
    assert_eq!(
        conflict.body["error"]["details"]["expected"],
        first["commit_id"]
    );
    let after = success(call(&app, token, "list_tree", json!({"repository_id": repo})).await);
    assert_eq!(
        conflict.body["error"]["details"]["actual"],
        after["revision"]
    );

    let edited = success(
        call(
            &app,
            token,
            "read_file",
            json!({"repository_id":repo,"path":"case"}),
        )
        .await,
    );
    assert_eq!(edited["contents"], "lower!");
    assert_eq!(edited["mode"], "100755");

    backend.block_next.store(true, Ordering::SeqCst);
    let blocked = json!({"repository_id": repo, "message": "disconnect", "idempotency_key": "disconnect", "changes": [{"action": "put", "path": "finished", "contents": "yes"}]});
    let task_app = app.clone();
    let task_token = token.clone();
    let task_input = blocked.clone();
    let caller =
        tokio::spawn(
            async move { call(&task_app, &task_token, "write_changeset", task_input).await },
        );
    backend.admitted.notified().await;
    error(
        call(&app, token, "write_changeset", blocked.clone()).await,
        "idempotency_key_in_use",
    );
    caller.abort();
    backend.release.notify_one();
    let mut replayed = false;
    for _ in 0..100 {
        let reply = call(&app, token, "write_changeset", blocked.clone()).await;
        if reply.status == 200 {
            assert!(reply.replayed);
            replayed = true;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    assert!(replayed, "the detached mutation never finished");
    let deletion = json!({"repository_id": repo, "idempotency_key": "delete"});
    success(call(&app, token, "delete_repository", deletion.clone()).await);
    let replay = call(&app, token, "delete_repository", deletion).await;
    assert!(replay.replayed);
    success(replay);
    error(
        call(
            &app,
            other,
            "delete_repository",
            json!({"repository_id": repo, "idempotency_key": "delete"}),
        )
        .await,
        "not_found",
    );
    let pending = store
        .reserve_repository(principal, "interrupted", "refs/heads/main", NOW)
        .await
        .unwrap();
    app.recover_at_startup().await.unwrap();
    assert_eq!(
        store
            .get_repository(&principal.tenant_id, &pending.id)
            .await
            .unwrap()
            .state,
        "ready"
    );
    store
        .begin_repository_deletion(principal, &pending.id, NOW)
        .await
        .unwrap();
    let backend_id: BackendRepositoryId = pending.backend_id().try_into().unwrap();
    backend.delete_repository(&backend_id).await.unwrap();
    app.resume_repositories().await.unwrap();
    assert!(
        store
            .get_repository(&principal.tenant_id, &pending.id)
            .await
            .is_err()
    );
    check_completion_retry(&app, token, &principal.tenant_id, &metadata).await;
    metadata.close().await;
    let bytes = metadata.stored_bytes().await;
    for secret in [token.as_str(), reader] {
        // Postgres renders byte columns as hex, so look for that form too.
        let hex = data_encoding::HEXLOWER.encode(secret.as_bytes());
        for needle in [secret.as_bytes(), hex.as_bytes()] {
            assert!(!bytes.windows(needle.len()).any(|v| v == needle));
        }
    }
}

async fn check_completion_retry(
    app: &Arc<App>,
    token: &str,
    tenant: &ellinden_protocol::TenantId,
    metadata: &TestMetadata,
) {
    use std::time::Duration;

    // The witness must survive the rejected update: SQLite's RAISE(FAIL) keeps
    // an earlier insert, and a Postgres sequence advance is not rolled back.
    metadata
        .execute(
            "CREATE TABLE completion_attempts (attempt INTEGER NOT NULL);
             CREATE TRIGGER delay_completion BEFORE UPDATE ON idempotency
                 WHEN NEW.key = 'completion-retry' AND NEW.state = 'complete'
                 BEGIN INSERT INTO completion_attempts VALUES (1);
                 SELECT RAISE(FAIL, 'fixture storage outage'); END;",
            "CREATE SEQUENCE completion_attempts;
             CREATE FUNCTION delay_completion() RETURNS trigger LANGUAGE plpgsql AS $$
             BEGIN
                 IF NEW.key = 'completion-retry' AND NEW.state = 'complete' THEN
                     PERFORM nextval('completion_attempts');
                     RAISE EXCEPTION 'fixture storage outage';
                 END IF;
                 RETURN NEW;
             END $$;
             CREATE TRIGGER delay_completion BEFORE UPDATE ON idempotency
                 FOR EACH ROW EXECUTE FUNCTION delay_completion();",
        )
        .await;
    let input = json!({"name":"completion-retry", "idempotency_key":"completion-retry"});
    let task = tokio::spawn({
        let app = app.clone();
        let token = token.to_owned();
        let input = input.clone();
        async move { call(&app, &token, "create_repository", input).await }
    });
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let rejected = metadata
                .text(
                    "SELECT 'yes' FROM completion_attempts WHERE ? = '' LIMIT 1",
                    "SELECT 'yes' FROM completion_attempts WHERE is_called AND $1 = ''",
                    "",
                )
                .await;
            if rejected.is_some() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the completion write must have failed before retrying");
    let applied_id = metadata
        .text(
            "SELECT id FROM repositories WHERE tenant_id = ? AND name = 'completion-retry' AND state = 'ready'",
            "SELECT id FROM repositories WHERE tenant_id = $1 AND name = 'completion-retry' AND state = 'ready'",
            tenant.as_str(),
        )
        .await
        .expect("the repository was applied before the completion write");
    assert!(!task.is_finished());
    error(
        call(app, token, "create_repository", input.clone()).await,
        "idempotency_key_in_use",
    );
    metadata
        .execute(
            "DROP TRIGGER delay_completion",
            "DROP TRIGGER delay_completion ON idempotency; DROP FUNCTION delay_completion();",
        )
        .await;
    let reply = tokio::time::timeout(Duration::from_secs(10), task)
        .await
        .unwrap()
        .unwrap();
    assert!(!reply.replayed);
    let created = success(reply);
    assert_eq!(created["repository_id"], applied_id);
    let replay = call(app, token, "create_repository", input).await;
    assert!(replay.replayed);
    assert_eq!(success(replay), created);
}

#[tokio::test]
#[ignore = "requires ENROUTE_BIN pointing to the pinned patched backend"]
async fn a_large_tree_warning_limit_preserves_the_applied_commit_and_replay() {
    let server = common::Server::start().await;
    let metadata = TestMetadata::new().await;
    let store = metadata.open().await;
    let secret = new_token().unwrap();
    store
        .deployment_bootstrap(
            &Bootstrap {
                tenant_slug: "large".into(),
                human_name: "Operator".into(),
                token_hash: token_hash(&secret).unwrap(),
                expires_at_ms: NOW + 86_400_000,
            },
            NOW,
        )
        .await
        .unwrap();
    let app = Arc::new(App::new(
        store,
        Arc::new(server.backend.clone()),
        Arc::new(TestClock(AtomicI64::new(NOW))),
        &[42; 32],
        server.git.clone(),
    ));
    let repo = success(
        call(
            &app,
            &secret,
            "create_repository",
            json!({"name": "project"}),
        )
        .await,
    );
    let changes: Vec<Value> = (0..100_001)
        .map(|index| json!({"action": "put", "path": format!("file-{index:06}"), "contents": "x"}))
        .collect();
    let input = json!({"repository_id": repo["repository_id"], "message": "Large tree", "idempotency_key": "large", "changes": changes});
    let response = success(call(&app, &secret, "write_changeset", input.clone()).await);
    assert_eq!(response["path_collision_check_complete"], false);
    assert_eq!(response["files_truncated"], true);
    assert_eq!(response["files"].as_array().unwrap().len(), 100);
    assert_eq!(
        response["files"][99],
        json!({"path":"file-000099","size":1})
    );
    assert!(response["commit_id"].is_string());
    let replay = call(&app, &secret, "write_changeset", input).await;
    assert!(replay.replayed);
    assert_eq!(success(replay), response);
    let file = success(
        call(
            &app,
            &secret,
            "read_file",
            json!({"repository_id": repo["repository_id"], "path": "file-100000"}),
        )
        .await,
    );
    assert_eq!(file["revision"], response["commit_id"]);
    assert_eq!(file["contents"], "x");
}

#[path = "service/wire_fixtures.rs"]
mod wire_fixtures;

#[path = "service/merge_enroute.rs"]
mod merge_enroute;
