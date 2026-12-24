use super::{Fixture, git, git_objects, metadata::TestMetadata, text};
use ellinden_backend::{ObjectKind, RawObject};
use ellinden_server::{
    secrets::{new_token, token_hash},
    service::{App, Clock, SystemClock},
};
use ellinden_store::Bootstrap;
use serde_json::{Value, json};
use std::sync::{Arc, atomic::Ordering};

#[tokio::test]
async fn first_parent_history_matches_git_and_pages_from_the_original_tip() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path();
    let run = |args: &[&str], input: &[u8]| text(git(path, args, input));
    run(
        &["init", "--bare", "--object-format=sha1", "--template="],
        b"",
    );
    let blob = run(&["hash-object", "-w", "--stdin"], b"content");
    let tree = |mode: &str| {
        let sub = run(
            &["mktree"],
            format!("{mode} blob {blob}\tfile\n").as_bytes(),
        );
        run(&["mktree"], format!("040000 tree {sub}\tdir\n").as_bytes())
    };
    let plain = tree("100644");
    let executable = tree("100755");
    let empty = run(&["mktree"], b"");
    let root = run(&["commit-tree", &plain], b"root");
    let mode = run(&["commit-tree", &executable, "-p", &root], b"mode");
    let deletion = run(&["commit-tree", &empty, "-p", &mode], b"delete");
    let side = run(&["commit-tree", &plain, "-p", &root], b"side");
    let merge = run(
        &["commit-tree", &plain, "-p", &deletion, "-p", &side],
        b"restore",
    );
    let tip = run(&["commit-tree", &plain, "-p", &merge], b"unchanged");
    run(&["tag", "-a", "release", "-m", "release", &tip], b"");
    let tag = run(&["rev-parse", "refs/tags/release"], b"");
    let mut objects = git_objects(path);
    let mut head = tip.clone();
    for _ in 0..128 {
        let bytes = format!(
            "tree {plain}\nparent {head}\nauthor A <a> 0 +0530\ncommitter C <c> 0 -0330\n\nquiet"
        )
        .into_bytes();
        head = gix_object::compute_hash(gix_hash::Kind::Sha1, gix_object::Kind::Commit, &bytes)
            .unwrap()
            .to_string();
        objects.insert(
            head.parse().unwrap(),
            RawObject {
                kind: ObjectKind::Commit,
                bytes,
            },
        );
    }
    let backend = Arc::new(Fixture {
        objects,
        tip: Default::default(),
        reads: Default::default(),
    });
    let metadata = TestMetadata::new().await;
    let store = metadata.open().await;
    let now = SystemClock.now_ms();
    let token = new_token().unwrap();
    let user = store
        .deployment_bootstrap(
            &Bootstrap {
                tenant_slug: "history".into(),
                human_name: "Fixture".into(),
                token_hash: token_hash(&token).unwrap(),
                expires_at_ms: now + 3600000,
            },
            now,
        )
        .await
        .unwrap();
    let repo = store
        .reserve_repository(&user, "history", "main", now)
        .await
        .unwrap();
    store
        .finish_repository_creation(&user.tenant_id, &repo.id, now)
        .await
        .unwrap();
    store
        .record_commit_provenance(
            &user,
            &repo.id,
            &root.parse().unwrap(),
            &Default::default(),
            now,
        )
        .await
        .unwrap();
    let app = Arc::new(App::new(
        store,
        backend.clone(),
        Arc::new(SystemClock),
        &[42; 32],
        "https://git.example.invalid".into(),
    ));
    let list = async |mut input: Value| {
        input["repository_id"] = json!(repo.id);
        app.call(token.clone(), "list_commits".into(), input, None)
            .await
            .body
    };
    for operation in ["list_tree", "list_commits"] {
        let reply = app
            .call(
                token.clone(),
                operation.into(),
                json!({"repository_id":repo.id}),
                None,
            )
            .await;
        assert_eq!(reply.body["error"]["code"], "not_found");
    }
    *backend.tip.lock().unwrap() = Some(tip.parse().unwrap());
    let other = new_token().unwrap();
    app.store
        .deployment_bootstrap(
            &Bootstrap {
                tenant_slug: "other".into(),
                human_name: "Fixture".into(),
                token_hash: token_hash(&other).unwrap(),
                expires_at_ms: now + 3_600_000,
            },
            now,
        )
        .await
        .unwrap();
    let denied = app
        .call(
            other,
            "list_commits".into(),
            json!({"repository_id":repo.id}),
            None,
        )
        .await;
    assert_eq!(denied.body["error"]["code"], "not_found");
    assert_eq!(backend.reads.load(Ordering::Relaxed), 0);
    let history = list(json!({"revision":tag})).await;
    assert_eq!(history["revision"], tip, "{history}");
    let commits = &history["commits"];
    assert_eq!(commits[1]["parent_commit_ids"], json!([deletion, side]));
    assert_eq!(commits[4]["parent_commit_ids"], json!([]));
    assert_eq!(commits[4]["recorded_by"], json!(user.actor));
    assert!(commits[0].get("recorded_by").is_none());
    for filter in ["", "dir", "dir/file", "missing"] {
        let mut args = vec!["log", "--first-parent", "--format=%H", &tip, "--"];
        let mut query = json!({});
        if !filter.is_empty() {
            args.push(filter);
            query["path"] = json!(filter);
        }
        let expected = run(&args, b"");
        let page = list(query).await;
        let ids: Vec<_> = page["commits"]
            .as_array()
            .unwrap()
            .iter()
            .map(|c| c["commit_id"].as_str().unwrap())
            .collect();
        assert_eq!(ids, expected.lines().collect::<Vec<_>>(), "{filter}");
        assert_eq!(page["truncated"], false);
        assert!(page.get("next_page_token").is_none());
    }
    let first = list(json!({"limit":2})).await;
    assert_eq!(first["commits"], json!([commits[0], commits[1]]));
    let token = &first["next_page_token"];
    *backend.tip.lock().unwrap() = Some(head.parse().unwrap());
    let rest = list(json!({"page_token":token})).await;
    assert_eq!(rest["revision"], tip);
    assert_eq!(rest["commits"], json!([commits[2], commits[3], commits[4]]));
    for (query, field) in [
        (json!({"page_token":token,"path":"dir"}), "page_token"),
        (json!({"page_token":token,"revision":"main"}), "page_token"),
        (json!({"revision":plain}), "revision"),
        (json!({"revision":blob}), "revision"),
        (json!({"limit":0}), "limit"),
        (json!({"limit":101}), "limit"),
        (json!({"path":"dir","path_b64":"ZGly"}), "path"),
    ] {
        let error = list(query).await;
        assert_eq!(error["error"]["code"], "invalid_request", "{error}");
        assert_eq!(error["error"]["details"]["field"], field);
    }
    assert_eq!(
        list(json!({"typo":true})).await["error"]["code"],
        "invalid_request"
    );
    let recent = list(json!({})).await;
    assert_eq!(recent["commits"].as_array().unwrap().len(), 30);
    assert_eq!(
        recent["commits"][0]["author"]["time"],
        "1970-01-01T05:30:00+05:30"
    );
    assert_eq!(
        recent["commits"][0]["committer"]["time"],
        "1969-12-31T20:30:00-03:30"
    );
    backend.reads.store(0, Ordering::Relaxed);
    let blank = list(json!({"path_b64":"ZGlyL2ZpbGU="})).await;
    // One read per commit including the comparison parent, plus two shared trees.
    assert_eq!(backend.reads.load(Ordering::Relaxed), 129 + 2);
    assert_eq!(blank["commits"], json!([]));
    assert_eq!(blank["truncated"], true);
    let next = list(json!({"path":"dir/file","page_token":blank["next_page_token"]})).await;
    assert_eq!(next["revision"], head);
    assert_eq!(next["commits"][0]["commit_id"], merge);
    assert_eq!(next["truncated"], false);

    let rename = "ALTER TABLE commit_provenance RENAME TO unavailable";
    metadata.execute(rename, rename).await;
    assert_eq!(list(json!({})).await["error"]["code"], "internal");
}
