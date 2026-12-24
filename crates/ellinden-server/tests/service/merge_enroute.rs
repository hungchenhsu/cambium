use super::*;
use ellinden_server::objects::GitObjects;
use std::{collections::BTreeMap, path::Path, process::Command};

struct Project {
    server: common::Server,
    _metadata: TestMetadata,
    backend: Arc<FaultBackend>,
    app: Arc<App>,
    token: String,
    clock: Arc<TestClock>,
    repo: Value,
    id: BackendRepositoryId,
}

impl Project {
    async fn new() -> Self {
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
        let mut app = App::new(
            store.clone(),
            backend.clone(),
            clock.clone(),
            &[7; 32],
            server.git.clone(),
        );
        app.compaction.max_expired = 1;
        app.compaction.drain_ms = 0;
        let app = Arc::new(app);
        let token = new_token().unwrap();
        let principal = store
            .deployment_bootstrap(
                &Bootstrap {
                    tenant_slug: "merge".into(),
                    human_name: "Operator".into(),
                    token_hash: token_hash(&token).unwrap(),
                    expires_at_ms: NOW + 86_400_000,
                },
                NOW,
            )
            .await
            .unwrap();
        let repo = success(
            call(&app, &token, "create_repository", json!({"name":"project"})).await,
        )["repository_id"]
            .clone();
        let id = format!("{}/{}/g1", principal.tenant_id, repo.as_str().unwrap())
            .try_into()
            .unwrap();
        Self {
            server,
            _metadata: metadata,
            app,
            backend,
            token,
            clock,
            repo,
            id,
        }
    }

    async fn write(&self, branch: &str, changes: Value) -> Value {
        success(call(&self.app,&self.token,"write_changeset",json!({"repository_id":self.repo,"branch":branch,"message":branch,"changes":changes})).await)["commit_id"].clone()
    }

    async fn fork(&self, branch: &str, from: &Value) {
        success(call(&self.app,&self.token,"create_ephemeral_branch",json!({"repository_id":self.repo,"name":branch,"start_commit":from,"ttl_seconds":1})).await);
    }

    async fn merge(&self, source: &str, target: &str, key: &str) -> Reply {
        call(&self.app,&self.token,"merge_branch",json!({"repository_id":self.repo,"source":source,"target":target,"idempotency_key":key})).await
    }

    async fn assert_tree(&self, commit: &Value, expected: &[(&str, u32, &[u8])]) {
        let objects = GitObjects {
            backend: &self.server.backend,
            repository: &self.id,
        };
        let commit = serde_json::from_value(commit.clone()).unwrap();
        let mut actual = BTreeMap::new();
        for entry in objects
            .tree(&commit, true)
            .await
            .unwrap()
            .into_iter()
            .filter(|e| !e.is_tree())
        {
            let blob = objects.read(&entry.object_id).await.unwrap();
            assert_eq!(blob.kind, ObjectKind::Blob);
            assert!(
                actual
                    .insert(entry.path, (entry.mode, blob.bytes))
                    .is_none()
            );
        }
        assert_eq!(
            actual,
            expected
                .iter()
                .map(|&(p, m, b)| (p.as_bytes().to_vec(), (m, b.to_vec())))
                .collect()
        );
    }
}

fn git(dir: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .current_dir(dir)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .args([
            "-c",
            "user.name=Fixture",
            "-c",
            "user.email=test@example.invalid",
        ])
        .args(args)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap().trim().into()
}

fn put(path: &str, contents: &str) -> Value {
    json!({"action":"put","path":path,"contents":contents})
}

#[tokio::test]
#[ignore = "requires ENROUTE_BIN pointing to the pinned patched backend"]
async fn squash_matches_git_merge_tree_and_the_expected_files() {
    let p = Project::new().await;
    let base = p
        .write("main", json!([put("a", "a\r\nb\r\nc"), put("gone", "x")]))
        .await;
    for n in 0..3 {
        let target = format!("target-{n}");
        let source = format!("source-{n}");
        p.fork(&source, &base).await;
        p.fork(&target, &base).await;
        let (left, right) = match n {
            0 => (
                json!([put("a", "A\r\nb\r\nc")]),
                json!([put("a", "a\r\nb\r\nC")]),
            ),
            1 => (
                json!([{"action":"put","path":"a","contents":"a\r\nb\r\nc","mode":"executable"}]),
                json!([put("a", "new")]),
            ),
            _ => (
                json!([put("b", "b")]),
                json!([put("nested/empty",""),{"action":"delete","path":"gone"}]),
            ),
        };
        let a = p.write(&target, left).await;
        let b = p.write(&source, right).await;
        let reply = success(p.merge(&source, &target, &format!("merge-{n}")).await);
        assert_eq!(reply["status"], "squashed", "{reply}");
        assert_eq!(reply["provenance_recorded"], true);
        assert_eq!(reply["path_collision_check_complete"], true);
        let commit = &reply["commit_id"];
        let expected: &[(&str, u32, &[u8])] = match n {
            0 => &[("a", 0o100644, b"A\r\nb\r\nC"), ("gone", 0o100644, b"x")],
            1 => &[("a", 0o100755, b"new"), ("gone", 0o100644, b"x")],
            _ => &[
                ("a", 0o100644, b"a\r\nb\r\nc"),
                ("b", 0o100644, b"b"),
                ("nested/empty", 0o100644, b""),
            ],
        };
        p.assert_tree(commit, expected).await;
        let dir = tempfile::tempdir().unwrap();
        let url = format!("{}{}.git", p.server.git, p.id.as_str());
        git(dir.path(), &["clone", "--bare", &url, "."]);
        let expected = git(
            dir.path(),
            &[
                "merge-tree",
                "--write-tree",
                a.as_str().unwrap(),
                b.as_str().unwrap(),
            ],
        );
        assert_eq!(
            expected,
            git(
                dir.path(),
                &[
                    "rev-parse",
                    &format!("{}^{{tree}}", commit.as_str().unwrap())
                ]
            )
        );
        let repeat = success(p.merge(&source, &target, &format!("repeat-{n}")).await);
        assert_eq!(repeat["status"], "up_to_date", "{repeat}");
        if n == 0 {
            let (a, b) = (a.as_str().unwrap(), b.as_str().unwrap());
            let cross = |x: &str, y: &str| {
                git(
                    dir.path(),
                    &["commit-tree", &expected, "-p", x, "-p", y, "-m", "cross"],
                )
            };
            let (x, y) = (cross(a, b), cross(b, a));
            git(
                dir.path(),
                &[
                    "push",
                    "origin",
                    &format!("{x}:refs/heads/x"),
                    &format!("{y}:refs/heads/y"),
                ],
            );
            let bases = p
                .backend
                .merge_bases(&p.id, &x.parse().unwrap(), &y.parse().unwrap())
                .await
                .unwrap();
            assert!(!bases.incomplete);
            assert_eq!(bases.bases.len(), 2);
            error(p.merge("x", "y", "cross").await, "invalid_request");
        }
    }
}

#[tokio::test]
#[ignore = "requires ENROUTE_BIN pointing to the pinned patched backend"]
async fn lost_fast_forward_survives_expiry_and_compaction() {
    let p = Project::new().await;
    let base = p.write("main", json!([put("a", "old")])).await;
    p.fork("topic", &base).await;
    let tip = p.write("topic", json!([put("a", "new")])).await;
    p.backend.lose_next_response.store(true, Ordering::SeqCst);
    error(p.merge("topic", "main", "ff").await, "backend_unavailable");
    let reply = success(p.merge("topic", "main", "ff").await);
    assert_eq!(reply["status"], "fast_forward");
    assert_eq!(reply["commit_id"], tip);
    assert_eq!(reply["target_commit_id"], base);
    assert!(reply.get("provenance_recorded").is_none());
    p.clock.0.store(NOW + 1000, Ordering::SeqCst);
    error(p.merge("topic", "main", "expired").await, "branch_expired");
    for _ in 0..8 {
        p.app.run_lifecycle_once().await.unwrap();
    }
    let state = success(
        call(
            &p.app,
            &p.token,
            "get_reclamation",
            json!({"repository_id":p.repo}),
        )
        .await,
    );
    assert_eq!(state["active_generation"], 2);
    for (id, contents) in [(&base, "old"), (&tip, "new")] {
        let file = success(
            call(
                &p.app,
                &p.token,
                "read_file",
                json!({"repository_id":p.repo,"revision":id,"path":"a"}),
            )
            .await,
        );
        assert_eq!(file["contents"], contents);
    }
    let main = success(
        call(
            &p.app,
            &p.token,
            "list_tree",
            json!({"repository_id":p.repo}),
        )
        .await,
    );
    assert_eq!(main["revision"], tip);
}

#[tokio::test]
#[ignore = "requires ENROUTE_BIN pointing to the pinned patched backend"]
async fn concurrent_target_and_lost_squash_never_append_twice() {
    let p = Arc::new(Project::new().await);
    let base = p.write("main", json!([put("a", "old")])).await;
    p.write("unrelated", json!([put("b", "other")])).await;
    error(
        p.merge("unrelated", "main", "unrelated").await,
        "invalid_request",
    );
    p.fork("topic", &base).await;
    p.write("topic", json!([put("s", "source")])).await;
    let target = p.write("main", json!([put("t", "target")])).await;
    p.fork("advance", &target).await;
    let advance = p.write("advance", json!([put("x", "late")])).await;
    p.backend.block_next.store(true, Ordering::SeqCst);
    let task = p.clone();
    let pending = tokio::spawn(async move { task.merge("topic", "main", "race").await });
    tokio::time::timeout(
        std::time::Duration::from_secs(10),
        p.backend.admitted.notified(),
    )
    .await
    .unwrap();
    let outcome = p
        .server
        .backend
        .update_refs(
            &p.id,
            &[RefUpdate {
                name: "refs/heads/main".into(),
                expected: RefExpectation::At(serde_json::from_value(target.clone()).unwrap()),
                new: Some(serde_json::from_value(advance.clone()).unwrap()),
            }],
        )
        .await
        .unwrap();
    p.backend.release.notify_one();
    assert_eq!(outcome[0].rejection, None);
    let race = pending.await.unwrap();
    assert_eq!(race.body["error"]["details"]["actual"], advance);
    error(race, "ref_conflict");
    p.backend.lose_next_response.store(true, Ordering::SeqCst);
    error(
        p.merge("topic", "main", "lost").await,
        "backend_unavailable",
    );
    error(p.merge("topic", "main", "lost").await, "ref_conflict");
    let repeated = success(p.merge("topic", "main", "again").await);
    assert_eq!(repeated["status"], "up_to_date");
    p.assert_tree(
        &repeated["commit_id"],
        &[
            ("a", 0o100644, b"old"),
            ("s", 0o100644, b"source"),
            ("t", 0o100644, b"target"),
            ("x", 0o100644, b"late"),
        ],
    )
    .await;
}
