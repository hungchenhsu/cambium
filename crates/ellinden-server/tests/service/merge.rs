use super::{Fixture, metadata::TestMetadata};
use ellinden_backend::{CommitRequest, FileChange, FileMode, MergeBases, ObjectKind, RawObject};
use ellinden_protocol::ObjectId;
use ellinden_server::{
    secrets::{new_token, token_hash},
    service::{App, Clock, Reply, SystemClock},
};
use ellinden_store::Bootstrap;
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, HashMap},
    sync::{Arc, atomic::Ordering},
};

pub(super) struct History {
    pub source: ObjectId,
    pub target: ObjectId,
    pub moved: std::sync::Mutex<Option<ObjectId>>,
    pub bases: MergeBases,
    pub limit: u64,
    pub non_utf8: bool,
}

type File<'a> = (&'a [u8], u32, &'a [u8]);
const FILE: u32 = 0o100644;
const EXEC: u32 = 0o100755;

fn insert(
    objects: &mut HashMap<ObjectId, RawObject>,
    kind: ObjectKind,
    bytes: Vec<u8>,
) -> gix_hash::ObjectId {
    let git = match kind {
        ObjectKind::Blob => gix_object::Kind::Blob,
        ObjectKind::Tree => gix_object::Kind::Tree,
        ObjectKind::Commit => gix_object::Kind::Commit,
        _ => unreachable!(),
    };
    let oid = gix_object::compute_hash(gix_hash::Kind::Sha1, git, &bytes).unwrap();
    objects.insert(oid.to_string().parse().unwrap(), RawObject { kind, bytes });
    oid
}

fn tree(objects: &mut HashMap<ObjectId, RawObject>, files: &[File<'_>]) -> gix_hash::ObjectId {
    let mut entries = BTreeMap::new();
    let mut dirs = BTreeMap::<_, Vec<_>>::new();
    for &(path, mode, data) in files {
        if let Some(i) = path.iter().position(|&b| b == b'/') {
            dirs.entry(&path[..i])
                .or_default()
                .push((&path[i + 1..], mode, data));
        } else {
            entries.insert(
                path,
                (mode, insert(objects, ObjectKind::Blob, data.to_vec())),
            );
        }
    }
    for (name, children) in dirs {
        entries.insert(name, (0o40000, tree(objects, &children)));
    }
    let mut bytes = vec![];
    for (name, (mode, id)) in entries {
        bytes.extend(format!("{mode:o} ").as_bytes());
        bytes.extend(name);
        bytes.push(0);
        bytes.extend(id.as_slice());
    }
    insert(objects, ObjectKind::Tree, bytes)
}

fn fixture(base: &[File<'_>], target: &[File<'_>], source: &[File<'_>]) -> Fixture {
    let mut objects = HashMap::new();
    let mut commit = |files: &[File<'_>], msg: &str| -> ObjectId {
        let root = tree(&mut objects, files);
        let bytes = format!(
            "tree {root}\nauthor Test <testFILEexample.invalid> 1 +0000\ncommitter Test <test@example.invalid> 1 +0000\n\n{msg}\n"
        );
        insert(&mut objects, ObjectKind::Commit, bytes.into_bytes())
            .to_string()
            .parse()
            .unwrap()
    };
    let base = commit(base, "base");
    let tip = commit(target, "target");
    let source = commit(source, "source");
    Fixture {
        objects,
        history: Some(History {
            source,
            target: tip,
            moved: Default::default(),
            bases: MergeBases {
                bases: vec![base],
                incomplete: false,
            },
            limit: 1024 * 1024,
            non_utf8: true,
        }),
        ..Default::default()
    }
}

struct Case {
    metadata: TestMetadata,
    backend: Arc<Fixture>,
    app: Arc<App>,
    token: String,
    repo: Value,
}

impl Case {
    async fn new(f: Fixture) -> Self {
        let metadata = TestMetadata::new().await;
        let store = metadata.open().await;
        let token = new_token().unwrap();
        let now = SystemClock.now_ms();
        store
            .deployment_bootstrap(
                &Bootstrap {
                    tenant_slug: "merge".into(),
                    human_name: "Operator".into(),
                    token_hash: token_hash(&token).unwrap(),
                    expires_at_ms: now + 86_400_000,
                },
                now,
            )
            .await
            .unwrap();
        let backend = Arc::new(f);
        let app = Arc::new(App::new(
            store,
            backend.clone(),
            Arc::new(SystemClock),
            &[42; 32],
            "https://git.example.invalid".into(),
        ));
        let reply = app
            .call(
                token.clone(),
                "create_repository".into(),
                json!({"name":"project"}),
                None,
            )
            .await;
        assert_eq!(reply.status, 200, "{}", reply.body);
        Self {
            metadata,
            backend,
            app,
            token,
            repo: reply.body["repository_id"].clone(),
        }
    }
    async fn call(&self, extra: Value) -> Reply {
        let mut input = json!({"repository_id":self.repo,"source":"topic"});
        input
            .as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        self.app
            .call(self.token.clone(), "merge_branch".into(), input, None)
            .await
    }
    fn resolve(&self, resolutions: Value) -> Value {
        json!({"expected_source":self.backend.history.as_ref().unwrap().source,"expected_target":self.backend.history.as_ref().unwrap().target,"resolutions":resolutions})
    }
    async fn refuses(&self, input: Value, code: &str) {
        let reply = self.call(input).await;
        assert_eq!(reply.body["error"]["code"], code, "{}", reply.body);
        assert!(self.backend.attempts.lock().unwrap().is_empty());
    }
    async fn squash(&self, mut input: Value) -> CommitRequest {
        input["idempotency_key"] = json!("apply");
        let reads = self.backend.ref_reads.load(Ordering::SeqCst);
        let lost = self.call(input.clone()).await;
        assert_eq!(
            lost.body["error"]["code"], "backend_unavailable",
            "{}",
            lost.body
        );
        let saved = self
            .metadata
            .text(
                "SELECT reservation_json FROM idempotency WHERE key = ?",
                "SELECT reservation_json FROM idempotency WHERE key = $1",
                "apply",
            )
            .await
            .unwrap();
        let snapshot: Value = serde_json::from_str(&saved).unwrap();
        assert_eq!(snapshot.as_object().unwrap().len(), 3);
        assert_eq!(
            snapshot["source"],
            json!(self.backend.history.as_ref().unwrap().source)
        );
        assert_eq!(
            snapshot["target"],
            json!(self.backend.history.as_ref().unwrap().target)
        );
        assert!(snapshot["writer"]["timestamp_seconds"].is_number());
        let reply = self.call(input.clone()).await;
        assert_eq!(reply.body["status"], "squashed", "{}", reply.body);
        assert_eq!(reply.body["provenance_recorded"], true);
        assert!(self.call(input).await.replayed);
        assert_eq!(self.backend.ref_reads.load(Ordering::SeqCst), reads + 1);
        let attempts = self.backend.attempts.lock().unwrap();
        assert_eq!(attempts.len(), 2);
        assert_eq!(attempts[0], attempts[1]);
        assert_eq!(
            attempts[0].expected_parent.as_ref(),
            Some(&self.backend.history.as_ref().unwrap().target)
        );
        attempts[0].clone()
    }
}

#[tokio::test]
async fn squashes_only_the_target_delta_and_replays_it_exactly() {
    let base: &[File] = &[
        (b"a", FILE, b"a\r\nb\r\nc"),
        (b"mode", FILE, b"old"),
        (b"gone", FILE, b"remove"),
        (b"dir/old", FILE, b"x"),
        (b"other/old", FILE, b"x"),
    ];
    let target: &[File] = &[
        (b"a", FILE, b"\xff\r\nb\r\nc"),
        (b"mode", EXEC, b"old"),
        (b"gone", FILE, b"remove"),
        (b"same", FILE, b"x"),
        (b"other/old", FILE, b"x"),
        (b"other/new", FILE, b"y"),
    ];
    let source: &[File] = &[
        (b"a", FILE, b"a\r\nb\r\nC"),
        (b"mode", FILE, b"new"),
        (b"same", FILE, b"x"),
        (b"dir/old", FILE, b"x"),
        (b"dir/new", FILE, b""),
        (b"new/\xff", FILE, b"\xff"),
    ];
    let case = Case::new(fixture(base, target, source)).await;
    let dry = json!({"dry_run":true,"idempotency_key":"apply"});
    let preview = case.call(dry.clone()).await;
    assert_eq!(preview.body["status"], "squashed", "{}", preview.body);
    assert_eq!(preview.body["line_merged"], json!([{"path":"a"}]));
    assert!(preview.body.get("commit_id").is_none());
    assert!(!case.call(dry).await.replayed);
    assert!(case.backend.attempts.lock().unwrap().is_empty());
    let request = case.squash(json!({})).await;
    let mut actual: BTreeMap<_, _> = target
        .iter()
        .map(|&(path, m, c)| (path.to_vec(), (m, c.to_vec())))
        .collect();
    assert_eq!(request.changes.len(), 6);
    for change in request.changes {
        match change {
            FileChange::Put {
                path,
                mode,
                contents,
            } => {
                actual.insert(path, (mode.git_mode(), contents));
            }
            FileChange::Delete { path } => {
                actual.remove(&path).unwrap();
            }
        }
    }
    let expected: &[File] = &[
        (b"a", FILE, b"\xff\r\nb\r\nC"),
        (b"mode", EXEC, b"new"),
        (b"same", FILE, b"x"),
        (b"dir/new", FILE, b""),
        (b"new/\xff", FILE, b"\xff"),
        (b"other/new", FILE, b"y"),
    ];
    assert_eq!(
        actual,
        expected
            .iter()
            .map(|&(p, m, c)| (p.to_vec(), (m, c.to_vec())))
            .collect()
    );
}

#[tokio::test]
async fn conflicts_and_cumulative_resolutions_are_bound_to_both_tips() {
    let case = Case::new(fixture(
        &[
            (b"text", FILE, b"x"),
            (b"bin", EXEC, b"\0"),
            (b"gone", FILE, b"x"),
            (b"kept", EXEC, b"x"),
            (b"mode", 0o100664, b"x"),
            (b"link", 0o120000, b"old"),
            (b"sub", 0o160000, b"old"),
        ],
        &[
            (b"text", FILE, b"left"),
            (b"bin", EXEC, b"\0l"),
            (b"gone", FILE, b"left"),
            (b"kept", EXEC, b"left"),
            (b"mode", 0o100664, b"x"),
            (b"link", 0o120000, b"l"),
            (b"sub", 0o160000, b"l"),
            (b"add", FILE, b"l"),
            (b"dir/a", FILE, b"l"),
            (b"file", FILE, b"l"),
        ],
        &[
            (b"text", FILE, b"right"),
            (b"bin", 0o100775, b"\0r"),
            // Another spelling of the same mode is not a change.
            (b"mode", FILE, b"x"),
            (b"link", 0o120000, b"r"),
            (b"sub", 0o160000, b"r"),
            (b"add", FILE, b"r"),
            (b"dir", FILE, b"r"),
            (b"file/a", FILE, b"r"),
        ],
    ))
    .await;
    let reply = case.call(json!({})).await.body;
    assert_eq!(reply["status"], "conflicts", "{reply}");
    assert_eq!(reply["commit_id"], reply["target_commit_id"]);
    let conflicts = reply["conflicts"].as_array().unwrap();
    assert_eq!(
        conflicts
            .iter()
            .map(|v| v["kind"].as_str().unwrap())
            .collect::<Vec<_>>(),
        [
            "added_by_both",
            "binary",
            "directory_and_file",
            "directory_and_file",
            "modified_and_deleted",
            "modified_and_deleted",
            "type",
            "submodule",
            "content"
        ]
    );
    let marked = "<<<<<<< target\nleft\n=======\nright\n>>>>>>> source\n";
    assert_eq!(conflicts[8]["hunks"], json!([{"contents":marked}]));
    let take = |path: &str, side: &str| json!({"action":"take","path":path,"side":side});
    let edit = json!({"action":"edit","path":"text","edits":[{"old":marked,"new":"combined"}]});
    case.refuses(json!({"resolutions":[edit]}), "invalid_request")
        .await;
    case.refuses(
        case.resolve(json!([take("other", "target")])),
        "invalid_request",
    )
    .await;
    case.refuses(case.resolve(json!([edit, edit])), "invalid_request")
        .await;
    for path in ["dir", "file"] {
        case.refuses(
            case.resolve(json!([take(path, "source")])),
            "unsupported_path",
        )
        .await;
    }
    let partial = case
        .call(case.resolve(json!([edit, take("gone", "source")])))
        .await;
    assert_eq!(partial.body["conflict_count"], 7);
    assert!(case.backend.attempts.lock().unwrap().is_empty());
    let request=case.squash(case.resolve(json!([edit,take("gone","source"),take("sub","target"),take("file","target"),{"action":"put","path":"bin","contents":"tool"},{"action":"delete","path":"dir"},{"action":"put","path":"add","contents":"ok","mode":"executable"},{"action":"delete","path":"link"},{"action":"put","path":"kept","contents":"tool"}]))).await;
    assert_eq!(request.changes.len(), 7);
    for (path, contents, mode) in [
        ("add", "ok", FileMode::Executable),
        ("text", "combined", FileMode::Regular),
        // A put without a mode keeps the file executable.
        ("bin", "tool", FileMode::Executable),
        ("kept", "tool", FileMode::Executable),
    ] {
        assert!(request.changes.contains(&FileChange::Put {
            path: path.as_bytes().to_vec(),
            contents: contents.as_bytes().to_vec(),
            mode
        }));
    }
    for path in ["dir/a", "gone", "link"] {
        assert!(request.changes.contains(&FileChange::Delete {
            path: path.as_bytes().to_vec()
        }));
    }
}

#[tokio::test]
async fn refuses_stale_missing_or_hidden_refs_and_ambiguous_history() {
    let case = Case::new(fixture(&[], &[], &[])).await;
    for (field, branch) in [("expected_source", "topic"), ("expected_target", "main")] {
        let reply = case.call(json!({(field):"0".repeat(40)})).await;
        assert_eq!(reply.body["error"]["code"], "ref_conflict");
        assert_eq!(
            reply.body["error"]["details"]["ref"],
            format!("refs/heads/{branch}")
        );
    }
    case.refuses(json!({"source":"refs/heads/main"}), "invalid_request")
        .await;
    case.refuses(json!({"target":"refs/ellinden/rescue"}), "invalid_request")
        .await;
    case.refuses(json!({"source":"missing"}), "not_found").await;
    assert_eq!(case.call(json!({})).await.body["status"], "up_to_date");
    for (count, incomplete) in [(0, false), (2, false), (1, true)] {
        let mut f = fixture(&[], &[], &[]);
        let h = f.history.as_mut().unwrap();
        h.bases.incomplete = incomplete;
        h.bases.bases.resize(count, h.source.clone());
        Case::new(f)
            .await
            .refuses(json!({}), "invalid_request")
            .await;
    }
}

#[tokio::test]
async fn refuses_unwritable_paths_conversions_and_excessive_changes_before_commit() {
    for name in [
        b"a/\xff".as_slice(),
        b"a\\b",
        b"a/.GiT/config",
        b"git~1/HEAD",
    ] {
        let mut f = fixture(&[], &[], &[(name, FILE, b"data")]);
        f.history.as_mut().unwrap().non_utf8 = false;
        Case::new(f)
            .await
            .refuses(json!({}), "unsupported_path")
            .await;
    }
    for (a, b) in [("x", "x/y"), ("x/y", "x")] {
        let parent = &[(a.as_bytes(), FILE, b"a".as_slice())];
        Case::new(fixture(parent, parent, &[(b.as_bytes(), FILE, b"b")]))
            .await
            .refuses(json!({}), "unsupported_path")
            .await;
    }
    let mut f = fixture(&[], &[], &[(b"new", FILE, b"1234")]);
    f.history.as_mut().unwrap().limit = 3;
    Case::new(f)
        .await
        .refuses(json!({"dry_run":true}), "payload_too_large")
        .await;
    let paths: Vec<_> = (0..1001).map(|n| n.to_string()).collect();
    let files: Vec<File> = paths
        .iter()
        .map(|p| (p.as_bytes(), FILE, b"x".as_slice()))
        .collect();
    Case::new(fixture(&[], &[], &files))
        .await
        .refuses(json!({}), "invalid_request")
        .await;
}

#[tokio::test]
async fn limits_conflicts_and_whole_hunks_without_losing_the_total() {
    let paths: Vec<_> = (0..101).map(|n| format!("{n:03}")).collect();
    let huge = vec![b'a'; 17000];
    let large = vec![b'a'; 15000];
    let base: Vec<File> = paths
        .iter()
        .map(|p| (p.as_bytes(), FILE, b"x".as_slice()))
        .collect();
    let target: Vec<File> = paths
        .iter()
        .map(|p| (p.as_bytes(), FILE, b"y".as_slice()))
        .collect();
    let source: Vec<File> = paths
        .iter()
        .map(|p| {
            (
                p.as_bytes(),
                FILE,
                if p == "000" {
                    huge.as_slice()
                } else {
                    large.as_slice()
                },
            )
        })
        .collect();
    let case = Case::new(fixture(&base, &target, &source)).await;
    let reply = case.call(json!({})).await.body;
    assert_eq!(reply["conflict_count"], 101);
    let conflicts = reply["conflicts"].as_array().unwrap();
    assert_eq!(conflicts.len(), 100);
    assert_eq!(conflicts[0]["hunks_truncated"], true);
    assert_eq!(conflicts[1]["hunks_truncated"], false);
    assert_eq!(conflicts[5]["hunks_truncated"], true);
    assert!(conflicts[5]["hunks"].as_array().unwrap().is_empty());
    let left = case
        .call(case.resolve(json!([{"action":"take","path":"000","side":"target"}])))
        .await
        .body;
    assert_eq!(left["conflict_count"], 100);
    assert_eq!(left["conflicts"][99]["path"], "100");
}

#[tokio::test]
async fn fast_forward_retries_the_saved_cas_and_accepts_only_the_source_tip() {
    // More paths than a squash may change.
    let paths: Vec<_> = (0..1001).map(|n| n.to_string()).collect();
    let files: Vec<File> = paths
        .iter()
        .map(|p| (p.as_bytes(), FILE, b"x".as_slice()))
        .collect();
    let mut f = fixture(&[], &[], &files);
    let h = f.history.as_mut().unwrap();
    h.bases.bases = vec![h.target.clone()];
    let source = h.source.clone();
    let case = Case::new(f).await;
    let preview = case
        .call(json!({"dry_run":true,"idempotency_key":"ff"}))
        .await;
    assert_eq!(preview.body["status"], "fast_forward");
    assert!(
        case.metadata
            .text(
                "SELECT state FROM idempotency WHERE key = ?",
                "SELECT state FROM idempotency WHERE key = $1",
                "ff"
            )
            .await
            .is_none()
    );
    let input = json!({"idempotency_key":"ff"});
    case.refuses(input.clone(), "backend_unavailable").await;
    let result = case.call(input.clone()).await;
    assert_eq!(result.body["status"], "fast_forward", "{}", result.body);
    assert_eq!(result.body["commit_id"], json!(source));
    assert!(case.call(input).await.replayed);
    assert!(case.backend.attempts.lock().unwrap().is_empty());

    // Commits that leave the files unchanged still belong to the target afterwards.
    let mut f = fixture(&[], &[], &[]);
    let h = f.history.as_mut().unwrap();
    h.bases.bases = vec![h.target.clone()];
    let case = Case::new(f).await;
    let reply = case.call(json!({"dry_run":true})).await;
    assert_eq!(reply.body["status"], "fast_forward");
    let unused = json!([{"action":"take","path":"a","side":"source"}]);
    case.refuses(case.resolve(unused), "invalid_request").await;
}

#[tokio::test]
async fn taking_a_replacement_directory_uses_exactly_the_chosen_subtree() {
    let case = Case::new(fixture(
        &[(b"p", FILE, b"base")],
        &[(b"p/a", FILE, b"left")],
        &[(b"p/b", FILE, b"right")],
    ))
    .await;
    let reply = case.call(json!({})).await.body;
    assert_eq!(reply["conflicts"][0]["kind"], "type");
    let request = case
        .squash(case.resolve(json!([{"path":"p","action":"take","side":"source"}])))
        .await;
    assert_eq!(
        request.changes,
        vec![
            FileChange::Delete {
                path: b"p/a".to_vec()
            },
            FileChange::Put {
                path: b"p/b".to_vec(),
                mode: FileMode::Regular,
                contents: b"right".to_vec()
            },
        ]
    );
}

#[tokio::test]
async fn a_put_without_a_mode_keeps_links_and_never_guesses() {
    const LINK: u32 = 0o120000;
    let case = Case::new(fixture(
        &[
            (b"gone", LINK, b"x"),
            (b"link", LINK, b"x"),
            (b"mixed", FILE, b"x"),
        ],
        &[(b"link", LINK, b"l"), (b"mixed", LINK, b"l")],
        &[
            (b"gone", LINK, b"r"),
            (b"link", LINK, b"r"),
            (b"mixed", FILE, b"r"),
        ],
    ))
    .await;
    let put = |path: &str| json!({"action":"put","path":path,"contents":"new"});
    let mut all = [put("gone"), put("link"), put("mixed")];
    let refused = case.call(case.resolve(json!(all))).await;
    let field = &refused.body["error"]["details"]["field"];
    assert_eq!(field, "resolutions[2].mode", "{}", refused.body);
    all[2]["mode"] = json!("regular");
    let request = case.squash(case.resolve(json!(all))).await;
    let modes: BTreeMap<_, _> = request
        .changes
        .iter()
        .map(|change| match change {
            FileChange::Put { path, mode, .. } => (path.as_slice(), *mode),
            other => panic!("{other:?}"),
        })
        .collect();
    let expected = [
        (b"gone".as_slice(), FileMode::Symlink),
        (b"link", FileMode::Symlink),
        (b"mixed", FileMode::Regular),
    ];
    assert_eq!(modes, expected.into());
}

#[tokio::test]
async fn files_too_large_to_compare_are_conflicts() {
    let lines = |count: usize| {
        ["b", "t", "s"].map(|first| format!("{first}\n{}", "x\n".repeat(count - 1)).into_bytes())
    };
    let wide = ["b", "t", "s"].map(|first| first.repeat(1024 * 1024 + 1).into_bytes());
    let (full, long, small) = (lines(20_000), lines(20_001), lines(1));
    // Five files of the largest size use up the work that one merge may do.
    let names = ["0long", "0wide", "a0", "a1", "a2", "a3", "a4", "small"];
    let contents = [&long, &wide, &full, &full, &full, &full, &full, &small];
    let [base, target, source] = [0, 1, 2].map(|side| {
        let files = names.iter().zip(contents);
        files
            .map(|(name, sides)| (name.as_bytes(), FILE, sides[side].as_slice()))
            .collect::<Vec<File<'_>>>()
    });
    let case = Case::new(fixture(&base, &target, &source)).await;
    let reply = case.call(json!({})).await.body;
    let kinds: Vec<_> = reply["conflicts"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| (c["path"].as_str().unwrap(), c["kind"].as_str().unwrap()))
        .collect();
    let expected: Vec<_> = (0..8)
        .map(|i| {
            let fits = (2..7).contains(&i);
            (names[i], if fits { "content" } else { "too_large" })
        })
        .collect();
    assert_eq!(kinds, expected);
    let edit = json!({"action":"edit","path":"0long","edits":[{"old":"t","new":"b"}]});
    case.refuses(case.resolve(json!([edit])), "invalid_request")
        .await;
    let take = |name: &&str| {
        let side = if *name == "0long" { "source" } else { "target" };
        json!({"action":"take","path":name,"side":side})
    };
    let all: Vec<_> = names.iter().map(take).collect();
    let request = case.squash(case.resolve(json!(all))).await;
    assert_eq!(request.changes.len(), 1);
}
