use std::{
    collections::HashMap,
    sync::{Arc, atomic::Ordering},
};

use ellinden_backend::{FileChange, FileMode, ObjectKind, RawObject};
use ellinden_server::{
    secrets::{new_token, token_hash},
    service::{App, Clock, SystemClock},
};
use ellinden_store::Bootstrap;
use serde_json::{Value, json};

use super::{Fixture, metadata::TestMetadata};

fn fixture() -> Fixture {
    let mut objects = HashMap::new();
    let mut insert = |kind: gix_object::Kind, object: RawObject| {
        let hash = gix_object::compute_hash(gix_hash::Kind::Sha1, kind, &object.bytes).unwrap();
        objects.insert(hash.to_string().parse().unwrap(), object);
        hash
    };
    let blob = insert(
        gix_object::Kind::Blob,
        RawObject {
            kind: ObjectKind::Blob,
            bytes: b"\xffaaa\r\n".to_vec(),
        },
    );
    let dir = insert(
        gix_object::Kind::Tree,
        RawObject {
            kind: ObjectKind::Tree,
            bytes: vec![],
        },
    );
    let mut tree = Vec::new();
    for name in [
        b"40000 dir".as_slice(),
        b"100644 gone",
        b"100644 inaccessible",
        b"120000 link",
        b"160000 sub",
        b"100775 \xff",
    ] {
        tree.extend_from_slice(name);
        tree.push(0);
        tree.extend_from_slice(if name == b"40000 dir" {
            dir.as_slice()
        } else if name == b"100644 inaccessible" {
            &[42; 20]
        } else {
            blob.as_slice()
        });
    }
    let root = insert(
        gix_object::Kind::Tree,
        RawObject {
            kind: ObjectKind::Tree,
            bytes: tree,
        },
    );
    let commit = format!(
        "tree {root}\nauthor Test <test@example.invalid> 1 +0000\ncommitter Test <test@example.invalid> 1 +0000\n\nbase\n"
    );
    let tip = insert(
        gix_object::Kind::Commit,
        RawObject {
            kind: ObjectKind::Commit,
            bytes: commit.into_bytes(),
        },
    );
    // Contents that do not match their object ID cannot be read.
    objects.insert(
        "2a".repeat(20).parse().unwrap(),
        RawObject {
            kind: ObjectKind::Blob,
            bytes: vec![],
        },
    );
    Fixture {
        objects,
        tip: tip.to_string().parse().unwrap(),
        attempts: Default::default(),
        ref_reads: Default::default(),
    }
}

#[tokio::test]
async fn edits_resolve_once_and_replay_the_same_bytes_and_errors() {
    let metadata = TestMetadata::new().await;
    let store = metadata.open().await;
    let token = new_token().unwrap();
    let now = SystemClock.now_ms();
    store
        .deployment_bootstrap(
            &Bootstrap {
                tenant_slug: "edits".into(),
                human_name: "Operator".into(),
                token_hash: token_hash(&token).unwrap(),
                expires_at_ms: now + 86_400_000,
            },
            now,
        )
        .await
        .unwrap();
    let backend = Arc::new(fixture());
    let app = Arc::new(App::new(
        store,
        backend.clone(),
        Arc::new(SystemClock),
        &[42; 32],
        "https://git.example.invalid".into(),
    ));
    let created = app
        .call(
            token.clone(),
            "create_repository".into(),
            json!({"name":"edits"}),
            None,
        )
        .await;
    assert_eq!(created.status, 200, "{}", created.body);
    let repo = &created.body["repository_id"];
    let write = |changes: Value, key: &str| {
        app.call(
            token.clone(),
            "write_changeset".into(),
            json!({"repository_id":repo,"message":"test","changes":changes}),
            Some(key.into()),
        )
    };
    let edit = json!({"action":"edit","path_b64":"/w==","edits":[{"old":"aa","new":"xy","replace_all":true},{"old":"xya","new":"ok"}]});
    let put = json!({"action":"put","path":"new","contents":"hi"});
    let delete = json!({"action":"delete","path":"gone"});
    let invalid = [
        (
            json!([{"action":"edit","path":"gone","edits":[]}]),
            "changes[0].edits",
        ),
        (
            json!([put,delete,{"action":"edit","path_b64":"/w==","edits":[{"old":"aa","new":"x"}]}]),
            "changes[2].edits[0].old",
        ),
        (
            json!([{"action":"edit","path":"gone","edits":[{"old":"secret","new":"x"}]}]),
            "changes[0].edits[0].old",
        ),
        (
            json!([delete,{"action":"edit","path_b64":"Z29uZQ==","edits":[{"old":"a","new":"x"}]}]),
            "changes[1].path_b64",
        ),
        (json!([edit, edit]), "changes[1].path_b64"),
    ];
    for (i, (changes, field)) in invalid.into_iter().enumerate() {
        let key = format!("invalid-{i}");
        let reply = write(changes.clone(), &key).await;
        assert_eq!(
            reply.body["error"]["code"], "invalid_request",
            "{}",
            reply.body
        );
        assert_eq!(reply.body["error"]["details"]["field"], field);
        assert!(!reply.body.to_string().contains("secret"));
        let replay = write(changes, &key).await;
        assert!(replay.replayed);
        assert_eq!(replay.body, reply.body);
    }
    // 16 passes over the 16-byte limit of this backend search 256 bytes, so 42 edits of 6.
    let flips = |n: usize| {
        let edits: Vec<_> = (0..n)
            .map(|i| if i % 2 == 0 { ("a", "b") } else { ("b", "a") })
            .map(|(old, new)| json!({"old":old,"new":new,"replace_all":true}))
            .collect();
        json!([{"action":"edit","path":"gone","edits":edits},{"action":"delete","path":"gone"}])
    };
    for (n, field) in [(42, "changes[1].path"), (43, "changes[0].edits")] {
        let reply = write(flips(n), &format!("flips-{n}")).await;
        assert_eq!(reply.body["error"]["details"]["field"], field);
    }
    let files: Vec<_> = (0..1001)
        .map(|i| json!({"action":"edit","path":i.to_string(),"edits":[{"old":"a","new":"b"}]}))
        .collect();
    let reply = write(json!(files), "files").await;
    assert_eq!(reply.body["error"]["details"]["field"], "changes");
    let both =
        json!([{"action":"edit","path":"gone","edits":[{"old":"a","old_b64":"YQ==","new":"b"}]}]);
    assert_eq!(
        write(both, "both").await.body["error"]["details"]["field"],
        "changes[0].edits[0].old"
    );
    let unknown =
        json!([{"action":"edit","path":"gone","edits":[{"old":"a","new":"b","typo":true}]}]);
    let reply = write(unknown, "unknown").await;
    assert_eq!(reply.body["error"]["details"]["field"], "body");
    for path in ["dir", "link", "sub", "missing"] {
        let reply = write(
            json!([{"action":"edit","path":path,"edits":[{"old":"aaa","new":"x"}]}]),
            path,
        )
        .await;
        assert_eq!(reply.body["error"]["code"], "invalid_request");
        assert_eq!(reply.body["error"]["details"]["field"], "changes[0].path");
    }
    for (key, new, extra) in [("file", "12345", ""), ("total", "1234", "12")] {
        let reply = write(json!([{"action":"put","path":"other","contents":extra},{"action":"edit","path":"gone","edits":[{"old":"a","new":new,"replace_all":true}]}]),key).await;
        assert_eq!(reply.body["error"]["code"], "payload_too_large");
        assert_eq!(reply.body["error"]["details"]["limit_bytes"], 16);
    }
    for (extra, code, field) in [
        (
            json!({"branch":"absent"}),
            "invalid_request",
            Some("branch"),
        ),
        (
            json!({"expected":{"kind":"absent"}}),
            "invalid_request",
            Some("expected"),
        ),
        (
            json!({"expected":{"kind":"at","object_id":"3".repeat(40)}}),
            "ref_conflict",
            None,
        ),
    ] {
        let mut input = json!({"repository_id":repo,"message":"test","changes":[edit]});
        input
            .as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        let reply = app
            .call(token.clone(), "write_changeset".into(), input, None)
            .await;
        assert_eq!(reply.body["error"]["code"], code, "{}", reply.body);
        assert_eq!(reply.body["error"]["details"]["field"].as_str(), field);
    }
    let changes = json!([edit, put, delete]);
    let reads = backend.ref_reads.load(Ordering::SeqCst);
    let failed = write(changes.clone(), "retry").await;
    assert_eq!(
        failed.body["error"]["code"], "backend_unavailable",
        "{}",
        failed.body
    );
    let saved = async || {
        metadata
            .text(
                "SELECT reservation_json FROM idempotency WHERE key = ? AND reservation_json IS NOT NULL",
                "SELECT reservation_json FROM idempotency WHERE key = $1 AND reservation_json IS NOT NULL",
                "retry",
            )
            .await
    };
    assert!(saved().await.unwrap().contains("/29rDQo="));
    let reply = write(changes.clone(), "retry").await;
    assert_eq!(reply.status, 200, "{}", reply.body);
    assert!(
        saved().await.is_none(),
        "file contents outlive the operation"
    );
    assert_eq!(
        reply.body["files"],
        json!([{"path_b64":"/w==","size":5,"previous_size":6},{"path":"new","size":2},{"path":"gone"}])
    );
    assert!(reply.body.get("files_truncated").is_none());
    let replay = write(changes, "retry").await;
    assert!(replay.replayed);
    assert_eq!(replay.body, reply.body);
    assert_eq!(backend.ref_reads.load(Ordering::SeqCst), reads + 1);
    {
        let attempts = backend.attempts.lock().unwrap();
        assert_eq!(attempts.len(), 2);
        assert_eq!(attempts[0], attempts[1]);
        assert_eq!(attempts[0].expected_parent.as_ref(), Some(&backend.tip));
        assert_eq!(
            attempts[0].changes[0],
            FileChange::Put {
                path: vec![255],
                mode: FileMode::Executable,
                contents: b"\xffok\r\n".to_vec()
            }
        );
    }
    // Legacy duplicate paths still reach the backend for validation.
    let duplicates = json!([{"action":"put","path":"gone","contents":"x"},delete]);
    write(duplicates, "duplicates").await;
    assert_eq!(backend.attempts.lock().unwrap()[2].changes.len(), 2);

    let changes = json!([{"action":"put","path":"inaccessible","contents":""}]);
    let applied = write(changes.clone(), "unreadable").await;
    assert_eq!(applied.status, 200);
    assert!(applied.body.get("files").is_none());
    let cached = write(changes, "unreadable").await;
    assert!(cached.replayed);
    assert_eq!(cached.body, applied.body);

    let many: Vec<_> = (0..101)
        .map(|i| json!({"action":"delete","path":format!("gone-{i}")}))
        .collect();
    let report = write(json!(many), "many").await;
    assert_eq!(report.body["files_truncated"], true);
    assert_eq!(report.body["files"].as_array().unwrap().len(), 100);
    assert_eq!(report.body["files"][99], json!({"path":"gone-99"}));
}
