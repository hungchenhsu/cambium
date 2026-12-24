//! ADR-0026: every backend call goes to the instance recorded for the
//! generation it names, and a generation on an instance the process does not
//! have answers `backend_unavailable`. A hook acts only on generations on the
//! instance whose key signed it.

#[path = "common/metadata.rs"]
mod metadata;

use std::{
    collections::BTreeMap,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
};

use async_trait::async_trait;
use ellinden_backend::git_policy::{GitCommand, GitDenial, GitOperation, GitPolicy, GitRequest};
use ellinden_backend::*;
use ellinden_backend_enroute::CopyCredentials as _;
use ellinden_protocol::ObjectId;
use ellinden_server::{
    backends::{Backends, Connector, Startup},
    git_policy::Policy,
    internal_copy::CopyTokens,
    secrets::{new_token, token_hash},
    service::{App, Clock, Reply},
};
use ellinden_store::Bootstrap;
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
    async fn merge_bases(
        &self,
        _: &BackendRepositoryId,
        _: &ObjectId,
        _: &ObjectId,
    ) -> Result<MergeBases, BackendError> {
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
            sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
                "DROP TRIGGER IF EXISTS generation_instance_is_fixed; {update}"
            )))
            .execute(&mut db)
            .await
            .unwrap();
        }
        (None, Some(database)) => {
            let mut db = sqlx::PgConnection::connect(&database.url).await.unwrap();
            sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
                "ALTER TABLE generations DISABLE TRIGGER generation_instance_is_fixed; {update}"
            )))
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
    assert_eq!(refused.code, ellinden_protocol::ErrorCode::Internal);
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
    assert_eq!(corrupt.code, ellinden_protocol::ErrorCode::Internal);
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

/// A connector that runs `check` on every attempt and counts the attempts.
fn connector(
    attempts: Arc<AtomicUsize>,
    check: impl Fn() -> Result<Arc<dyn Backend>, BackendError> + Send + Sync + 'static,
) -> Connector {
    let check = Arc::new(check);
    Arc::new(move || {
        attempts.fetch_add(1, Ordering::SeqCst);
        let check = check.clone();
        Box::pin(async move { check() })
    })
}

fn hook_request() -> GitRequest {
    GitRequest {
        path: "/x.git".into(),
        headers: Vec::new(),
        operation: GitOperation::Read,
    }
}

/// An instance that cannot be reached does not stop startup. Until its checks
/// pass it gets no call, its hooks are refused, and recovery that needs it
/// waits while the others go on (ADR-0026).
#[tokio::test]
async fn unreachable_instances_wait_and_their_work_is_deferred() {
    let metadata = TestMetadata::new().await;
    let store = metadata.open().await;
    let principal = store
        .deployment_bootstrap(
            &Bootstrap {
                tenant_slug: "acme".into(),
                human_name: "Operator".into(),
                token_hash: token_hash(&new_token().unwrap()).unwrap(),
                expires_at_ms: NOW + 86_400_000,
            },
            NOW,
        )
        .await
        .unwrap();

    // An instance that answers and fails a check stops startup.
    let failing = connector(Arc::new(AtomicUsize::new(0)), || {
        Err(BackendError::InvalidRequest {
            field: "durable_seal".into(),
            reason: "unsupported".into(),
        })
    });
    assert!(
        Backends::connect(BTreeMap::from([("default".to_owned(), failing)]))
            .await
            .is_err()
    );
    // So does one that answers with any other failure.
    let answering = connector(Arc::new(AtomicUsize::new(0)), || {
        Err(BackendError::Internal)
    });
    assert!(
        Backends::connect(BTreeMap::from([("default".to_owned(), answering)]))
            .await
            .is_err()
    );

    let default = Arc::new(Recorder::default());
    let east = Arc::new(Recorder::default());
    let east_up = Arc::new(AtomicBool::new(false));
    let (east_attempts, west_attempts) =
        (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
    // West: 0 unreachable, 1 answers with a transient failure, 2 lacks a
    // capability.
    let west_phase = Arc::new(AtomicUsize::new(0));
    let connectors = BTreeMap::from([
        ("default".to_owned(), {
            let default = default.clone();
            connector(Arc::new(AtomicUsize::new(0)), move || {
                Ok(default.clone() as Arc<dyn Backend>)
            })
        }),
        ("east".to_owned(), {
            let (east, up) = (east.clone(), east_up.clone());
            connector(east_attempts.clone(), move || {
                if up.load(Ordering::SeqCst) {
                    Ok(east.clone() as Arc<dyn Backend>)
                } else {
                    Err(BackendError::Unavailable)
                }
            })
        }),
        // West is reached only later, and then lacks a capability.
        ("west".to_owned(), {
            let phase = west_phase.clone();
            connector(west_attempts.clone(), move || {
                match phase.load(Ordering::SeqCst) {
                    0 => Err(BackendError::Unavailable),
                    1 => Err(BackendError::Internal),
                    _ => Err(BackendError::InvalidRequest {
                        field: "durable_ref_creation".into(),
                        reason: "unsupported".into(),
                    }),
                }
            })
        }),
    ]);
    let (backends, report) = Backends::connect(connectors).await.unwrap();
    assert!(matches!(report["default"], Startup::Ready));
    assert!(matches!(report["east"], Startup::Unreachable));
    assert!(matches!(report["west"], Startup::Unreachable));
    assert!(backends.get("east").is_none() && backends.contains("east"));
    let mut app = App::with_backends(
        store.clone(),
        backends,
        Arc::new(FixedClock),
        &[7; 32],
        ["default", "east", "west"]
            .map(|name| (name.to_owned(), format!("http://{name}.test/")))
            .into(),
    );
    app.new_repositories = "east".into();
    let app = Arc::new(app);
    app.check_instances_configured().await.unwrap();
    assert_eq!(app.backends.unavailable(), ["east", "west"]);

    // A repository is not reserved while its instance is unavailable.
    let secret = new_token().unwrap();
    let admin = store
        .deployment_bootstrap(
            &Bootstrap {
                tenant_slug: "other".into(),
                human_name: "Operator".into(),
                token_hash: token_hash(&secret).unwrap(),
                expires_at_ms: NOW + 86_400_000,
            },
            NOW,
        )
        .await
        .unwrap();
    let refused = call(
        &app,
        &secret,
        "create_repository",
        json!({"name": "early", "idempotency_key": "early"}),
    )
    .await;
    assert_eq!(
        refused.body["error"]["code"], "backend_unavailable",
        "{:?}",
        refused.body
    );
    assert!(
        store
            .deployment_pending_repositories()
            .await
            .unwrap()
            .iter()
            .all(|record| record.tenant_id != admin.tenant_id)
    );

    // Two interrupted creations: recovery finishes the one on default and
    // leaves the one on east for a later pass, without failing.
    let on_default = store
        .reserve_repository_on(&principal, "on-default", "main", "default", NOW)
        .await
        .unwrap();
    let on_east = store
        .reserve_repository_on(&principal, "on-east", "main", "east", NOW)
        .await
        .unwrap();
    app.recover_at_startup().await.unwrap();
    let tenant = &principal.tenant_id;
    assert_eq!(
        default.calls(),
        [format!("create {tenant}/{}/g1", on_default.id)]
    );
    assert!(east.calls().is_empty());
    let state = |id| {
        let store = store.clone();
        let tenant = tenant.clone();
        async move {
            store
                .get_repository_including_deleted(&tenant, &id)
                .await
                .unwrap()
                .state
        }
    };
    assert_eq!(state(on_default.id.clone()).await, "ready");
    assert_eq!(state(on_east.id.clone()).await, "creating");
    app.resume_repositories().await.unwrap();
    // A running compaction on east waits too, while the pass goes on.
    let busy = store
        .reserve_repository_on(&principal, "busy", "main", "east", NOW)
        .await
        .unwrap();
    store
        .finish_repository_creation(tenant, &busy.id, NOW)
        .await
        .unwrap();
    store
        .start_compaction(tenant, &busy.id, None, None, NOW)
        .await
        .unwrap();
    app.run_lifecycle_once().await.unwrap();
    assert!(east.calls().is_empty());

    // Every hook call signed by an unavailable instance's keys is refused.
    let east_id: BackendRepositoryId = format!("{tenant}/{}/g1", on_east.id).try_into().unwrap();
    let east_policy = Policy::for_instance(app.clone(), "east");
    assert!(matches!(
        east_policy.authorize(&hook_request()).await,
        Err(GitDenial::Unavailable)
    ));
    assert!(matches!(
        east_policy.visible_refs(b"{}", &east_id, &[]).await,
        Err(GitDenial::Unavailable)
    ));
    assert!(matches!(
        east_policy.pre_receive(b"{}", &east_id, &[]).await,
        Err(GitDenial::Unavailable)
    ));
    assert!(matches!(
        east_policy.post_receive(b"{}", &east_id, &[]).await,
        Err(GitDenial::Unavailable)
    ));
    assert!(matches!(
        Policy::for_instance(app.clone(), "default")
            .authorize(&hook_request())
            .await,
        Err(GitDenial::Unauthorized)
    ));

    // The retry passes east's checks. West answers with a transient failure,
    // so it is tried again; once it lacks a capability it stays unavailable
    // and is not tried again.
    east_up.store(true, Ordering::SeqCst);
    west_phase.store(1, Ordering::SeqCst);
    assert_eq!(app.backends.retry_unavailable().await, ["east"]);
    let east_tries = east_attempts.load(Ordering::SeqCst);
    let west_tries = west_attempts.load(Ordering::SeqCst);
    assert!(app.backends.retry_unavailable().await.is_empty());
    assert_eq!(west_attempts.load(Ordering::SeqCst), west_tries + 1);
    west_phase.store(2, Ordering::SeqCst);
    assert!(app.backends.retry_unavailable().await.is_empty());
    let west_tries = west_attempts.load(Ordering::SeqCst);
    assert!(app.backends.retry_unavailable().await.is_empty());
    assert_eq!(west_attempts.load(Ordering::SeqCst), west_tries);
    assert_eq!(east_attempts.load(Ordering::SeqCst), east_tries);
    assert!(app.backends.get("west").is_none());
    assert_eq!(app.backends.unavailable(), ["west"]);
    assert!(matches!(
        Policy::for_instance(app.clone(), "west")
            .authorize(&hook_request())
            .await,
        Err(GitDenial::Unavailable)
    ));
    assert!(matches!(
        east_policy.authorize(&hook_request()).await,
        Err(GitDenial::Unauthorized)
    ));

    // The deferred creation now finishes on east.
    app.resume_repositories().await.unwrap();
    assert_eq!(east.calls(), [format!("create {tenant}/{}/g1", on_east.id)]);
    assert_eq!(state(on_east.id.clone()).await, "ready");
}
