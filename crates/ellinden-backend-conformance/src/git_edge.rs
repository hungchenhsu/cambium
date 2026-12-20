//! Stock-Git checks for ADR-0007 sections 5 and 7.
use std::{
    io::Write,
    path::Path,
    process::{Command, Output, Stdio},
};

use crate::paths::PATH_CORPUS;
use ellinden_backend::{Backend, BackendRepositoryId, RefExpectation, RefSnapshot, RefUpdate};
use ellinden_protocol::ObjectId;

fn invoke(directory: &Path, args: &[&str], input: &[u8]) -> Output {
    let mut command = Command::new("git");
    for (key, _) in std::env::vars_os() {
        if key.to_string_lossy().starts_with("GIT_") {
            command.env_remove(key);
        }
    }
    let mut child = command
        .current_dir(directory)
        .args([
            "-c",
            "core.ignorecase=false",
            "-c",
            "core.precomposeUnicode=false",
            "-c",
            "user.name=Conformance",
            "-c",
            "user.email=test@example.invalid",
        ])
        .args(args)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", directory.join("no-config"))
        .env("LC_ALL", "C")
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(input).unwrap();
    child.wait_with_output().unwrap()
}

fn git(directory: &Path, args: &[&str], input: &[u8]) -> Vec<u8> {
    let result = invoke(directory, args, input);
    assert!(
        result.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&result.stderr)
    );
    result.stdout
}
fn text(bytes: Vec<u8>) -> String {
    String::from_utf8(bytes).unwrap().trim().to_owned()
}

/// Populate an empty directory with a bare repository containing the complete
/// byte-path corpus. Return the commit at refs/heads/main.
pub fn init_corpus(directory: &Path) -> String {
    git(
        directory,
        &["init", "--bare", "--object-format=sha1", "--template="],
        b"",
    );
    let mut index = Vec::new();
    for fixture in PATH_CORPUS {
        let object = text(git(
            directory,
            &["hash-object", "-w", "--stdin"],
            fixture.contents,
        ));
        index.extend_from_slice(format!("{:o} {object}\t", fixture.mode).as_bytes());
        index.extend_from_slice(fixture.path);
        index.push(0);
    }
    git(directory, &["update-index", "-z", "--index-info"], &index);
    let tree = text(git(directory, &["write-tree"], b""));
    let commit = text(git(directory, &["commit-tree", &tree], b"Path corpus\n"));
    git(directory, &["update-ref", "refs/heads/main", &commit], b"");
    commit
}

/// Fixture rejection text for updates to refs/heads/refused.
pub const REFUSAL_REASON: &str = "ref_forbidden";

/// Access decisions for the disposable repository.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Access {
    ReadWrite,
    ReadOnly,
    Denied,
}

/// An adapter configures policy on a disposable endpoint and implements these
/// two transitions. Initially the policy grants access, hides refs/heads/hidden
/// and refuses updates to refs/heads/refused. The endpoint must keep serving Git
/// after its policy listener has stopped.
pub trait PolicyControl {
    fn set_access(&self, access: Access) -> impl Future<Output = ()> + Send;
    /// Stop the policy listener and verify the Git service still answers requests.
    fn disconnect(&self) -> impl Future<Output = ()> + Send;
}

/// Exercise a fresh, empty repository. Run with an independent listener thread
/// or a multi-thread runtime because the stock Git subprocess is synchronous.
pub async fn run(
    backend: &dyn Backend,
    repository: &BackendRepositoryId,
    endpoint: &str,
    policy: &impl PolicyControl,
    directory: &Path,
    read_files: impl AsyncFn(&ObjectId) -> Vec<(Vec<u8>, u32, Vec<u8>)>,
) {
    let commit = init_corpus(directory);
    git(directory, &["push", endpoint, "refs/heads/main"], b"");
    let tip: ObjectId = commit.parse().unwrap();
    let refs = backend.list_refs(repository, &[]).await.unwrap().refs;
    assert!(
        refs.iter()
            .any(|r| r.name == "refs/heads/main" && r.object_id == tip),
        "allowed push must update the expected repository"
    );

    let mut expected: Vec<_> = PATH_CORPUS
        .iter()
        .map(|f| (f.path.to_vec(), f.mode, f.contents.to_vec()))
        .collect();
    expected.sort();
    let mut returned = read_files(&tip).await;
    returned.sort();
    assert_eq!(
        returned, expected,
        "stock Git corpus paths, modes and contents"
    );

    let hidden = "refs/heads/hidden";
    let update = RefUpdate {
        name: hidden.into(),
        expected: RefExpectation::Absent,
        new: Some(tip),
    };
    let setup = backend.update_refs(repository, &[update]).await.unwrap();
    assert!(
        matches!(&setup[..], [outcome] if outcome.rejection.is_none()),
        "seed the hidden ref"
    );
    let snapshot = async || {
        let mut snapshot = backend.list_refs(repository, &[]).await.unwrap();
        snapshot.refs.sort_by(|a, b| a.name.cmp(&b.name));
        snapshot
    };
    let refs_before = snapshot().await;
    if backend.capabilities().direct_refs_only {
        let advertised = text(git(directory, &["ls-remote", "--symref", endpoint], b""));
        check_direct_refs(&advertised, &refs_before, &[hidden])
            .expect("direct_refs_only attestation");
    }
    // A dry-run mirror reports every advertised destination-only ref as a deletion.
    let mirror = git(
        directory,
        &["push", "--dry-run", "--porcelain", "--mirror", endpoint],
        b"",
    );
    let mirror = text(mirror);
    let rows: Vec<_> = mirror.lines().filter(|line| line.contains('\t')).collect();
    assert_eq!(
        rows,
        ["=\trefs/heads/main:refs/heads/main\t[up to date]"],
        "receive-pack advertised refs"
    );

    let advertise = || {
        let out = invoke(directory, &["ls-remote", "--refs", endpoint], b"");
        out.status.success().then(|| text(out.stdout))
    };
    let push = |destination: &str| {
        let result = invoke(
            directory,
            &["push", endpoint, &format!("refs/heads/main:{destination}")],
            b"",
        );
        if destination == "refs/heads/refused" && !result.status.success() {
            assert!(
                String::from_utf8_lossy(&result.stderr).contains(REFUSAL_REASON),
                "expected fixture refusal: {}",
                String::from_utf8_lossy(&result.stderr)
            );
        }
        result.status.success()
    };
    let fetch = || {
        let destination = directory.join("read-only-fetch");
        std::fs::create_dir(&destination).unwrap();
        git(
            &destination,
            &["init", "--bare", "--object-format=sha1", "--template="],
            b"",
        );
        git(&destination, &["fetch", endpoint, "refs/heads/main"], b"");
        text(git(&destination, &["rev-parse", "FETCH_HEAD"], b""))
    };
    check_policy(policy, &commit, advertise, push, fetch)
        .await
        .expect("git edge contract");
    assert_eq!(
        snapshot().await,
        refs_before,
        "rejected pushes changed refs"
    );
}

/// ADR-0026: a backend that reports `direct_refs_only` advertises no symbolic
/// ref other than `HEAD`, points `HEAD` at the adapter's default branch, and
/// advertises exactly the adapter's refs except those policy hides.
/// `advertised` is the output of `git ls-remote --symref`.
fn check_direct_refs(
    advertised: &str,
    snapshot: &RefSnapshot,
    hidden: &[&str],
) -> Result<(), &'static str> {
    let mut head_target = None;
    let mut head_value = None;
    let mut refs = Vec::new();
    for line in advertised.lines().filter(|line| !line.is_empty()) {
        let (value, name) = line.split_once('\t').ok_or("malformed advertisement")?;
        if let Some(target) = value.strip_prefix("ref: ") {
            if name != "HEAD" {
                return Err("symbolic ref other than HEAD");
            }
            if head_target.replace(target).is_some() {
                return Err("HEAD advertised twice");
            }
        } else if name == "HEAD" {
            if head_value.replace(value).is_some() {
                return Err("HEAD advertised twice");
            }
        } else if !name.ends_with("^{}") {
            refs.push(format!("{value} {name}"));
        }
    }
    // Enroute hides HEAD together with a hidden default branch.
    let head = snapshot
        .refs
        .iter()
        .find(|r| r.name == snapshot.head && !hidden.contains(&r.name.as_str()));
    match head_target {
        Some(target) if target != snapshot.head => {
            return Err("HEAD target differs from the default branch");
        }
        Some(_) if hidden.contains(&snapshot.head.as_str()) => {
            return Err("HEAD names a hidden default branch");
        }
        None if head.is_some() => return Err("HEAD is not advertised as a symbolic ref"),
        _ => {}
    }
    match (head, head_value) {
        (Some(head), Some(value)) if head.object_id.to_string() == value => {}
        (None, None) => {}
        (Some(_), None) => return Err("HEAD object is not advertised"),
        _ => return Err("HEAD object differs from the default branch"),
    }
    let mut expected: Vec<_> = snapshot
        .refs
        .iter()
        .filter(|r| !hidden.contains(&r.name.as_str()))
        .map(|r| format!("{} {}", r.object_id, r.name))
        .collect();
    refs.sort();
    expected.sort();
    if refs != expected {
        return Err("advertised refs differ from the adapter inventory");
    }
    Ok(())
}

async fn check_policy(
    policy: &impl PolicyControl,
    commit: &str,
    advertise: impl Fn() -> Option<String>,
    push: impl Fn(&str) -> bool,
    fetch: impl Fn() -> String,
) -> Result<(), &'static str> {
    let expected = format!("{commit}\trefs/heads/main");
    if advertise().as_ref() != Some(&expected) {
        return Err("advertise exactly the visible ref");
    }
    if push("refs/heads/refused") {
        return Err("refused update succeeded");
    }
    policy.set_access(Access::ReadOnly).await;
    if advertise().as_ref() != Some(&expected) {
        return Err("read-only policy denied read");
    }
    if fetch() != commit {
        return Err("read-only fetch did not return the commit");
    }
    if push("refs/heads/read-only") {
        return Err("read-only policy allowed write");
    }
    policy.set_access(Access::Denied).await;
    if advertise().is_some() {
        return Err("denied read succeeded");
    }
    if push("refs/heads/denied") {
        return Err("denied write succeeded");
    }
    policy.set_access(Access::ReadWrite).await;
    if advertise().as_ref() != Some(&expected) {
        return Err("restoring policy did not restore access");
    }
    policy.disconnect().await;
    if advertise().is_some() {
        return Err("offline read succeeded");
    }
    if push("refs/heads/offline") {
        return Err("offline write succeeded");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU8, Ordering};

    /// Model the adapter's reported Git outcomes in memory. Each mutation
    /// changes one observation, including failures that only affect writes.
    #[derive(Clone, Copy, Eq, PartialEq)]
    enum Fault {
        None,
        HideMain,
        ShowHidden,
        AcceptRefused,
        ReadOnlyRead,
        WrongFetch,
        ReadOnlyWrite,
        DeniedRead,
        DeniedWrite,
        StayDenied,
        OfflineRead,
        OfflineWrite,
    }

    struct Model {
        state: AtomicU8,
        fault: Fault,
    }

    impl PolicyControl for Model {
        async fn set_access(&self, access: Access) {
            let state = match access {
                Access::Denied => 1,
                Access::ReadWrite => 2,
                Access::ReadOnly => 4,
            };
            self.state.store(state, Ordering::SeqCst);
        }
        async fn disconnect(&self) {
            self.state.store(3, Ordering::SeqCst);
        }
    }

    impl Model {
        fn advertise(&self) -> Option<String> {
            match (self.state.load(Ordering::SeqCst), self.fault) {
                (0, Fault::HideMain) => Some(String::new()),
                (0, Fault::ShowHidden) => {
                    Some("tip\trefs/heads/main\ntip\trefs/heads/hidden".into())
                }
                (2, Fault::StayDenied) | (4, Fault::ReadOnlyRead) => None,
                (0 | 2 | 4, _) | (1, Fault::DeniedRead) | (3, Fault::OfflineRead) => {
                    Some("tip\trefs/heads/main".into())
                }
                _ => None,
            }
        }
        fn push(&self, name: &str) -> bool {
            matches!(
                (self.state.load(Ordering::SeqCst), self.fault, name),
                (4, Fault::ReadOnlyWrite, "refs/heads/read-only")
                    | (0, Fault::AcceptRefused, "refs/heads/refused")
                    | (1, Fault::DeniedWrite, "refs/heads/denied")
                    | (3, Fault::OfflineWrite, "refs/heads/offline")
            )
        }
    }

    fn inventory(head: &str, refs: &[(&str, char)]) -> RefSnapshot {
        RefSnapshot {
            head: head.into(),
            refs: refs
                .iter()
                .map(|(name, digit)| ellinden_backend::GitRef {
                    name: (*name).into(),
                    object_id: digit.to_string().repeat(40).parse().unwrap(),
                })
                .collect(),
        }
    }

    #[test]
    fn direct_refs_check_rejects_each_broken_observation() {
        let a = "a".repeat(40);
        let b = "b".repeat(40);
        let snapshot = inventory(
            "refs/heads/main",
            &[
                ("refs/heads/main", 'a'),
                ("refs/heads/hidden", 'a'),
                ("refs/tags/v1", 'b'),
            ],
        );
        let good = format!(
            "ref: refs/heads/main\tHEAD\n{a}\tHEAD\n{a}\trefs/heads/main\n{b}\trefs/tags/v1\n{a}\trefs/tags/v1^{{}}"
        );
        assert_eq!(
            check_direct_refs(&good, &snapshot, &["refs/heads/hidden"]),
            Ok(())
        );
        for (advertised, expected) in [
            (
                format!("{good}\nref: refs/heads/main\trefs/heads/alias"),
                "symbolic ref other than HEAD",
            ),
            (
                good.replace("ref: refs/heads/main\tHEAD", "ref: refs/tags/v1\tHEAD"),
                "HEAD target differs from the default branch",
            ),
            (
                good.replace("ref: refs/heads/main\tHEAD\n", ""),
                "HEAD is not advertised as a symbolic ref",
            ),
            (
                good.replace(&format!("\n{b}\trefs/tags/v1\n"), "\n"),
                "advertised refs differ from the adapter inventory",
            ),
            (
                format!("{good}\n{a}\trefs/heads/hidden"),
                "advertised refs differ from the adapter inventory",
            ),
            (
                good.replace(
                    &format!("{b}\trefs/tags/v1\n"),
                    &format!("{a}\trefs/tags/v1\n"),
                ),
                "advertised refs differ from the adapter inventory",
            ),
            ("no tab".to_owned(), "malformed advertisement"),
        ] {
            assert_eq!(
                check_direct_refs(&advertised, &snapshot, &["refs/heads/hidden"]),
                Err(expected),
                "{advertised}"
            );
        }
        assert_eq!(
            check_direct_refs(
                &good.replace(&format!("{a}\tHEAD"), &format!("{b}\tHEAD")),
                &snapshot,
                &["refs/heads/hidden"]
            ),
            Err("HEAD object differs from the default branch")
        );
        // An unborn HEAD may be omitted from an empty advertisement.
        assert_eq!(
            check_direct_refs("", &inventory("refs/heads/main", &[]), &[]),
            Ok(())
        );
        // A hidden default branch hides HEAD too.
        let hidden_head = format!("{b}\trefs/tags/v1");
        let both = ["refs/heads/hidden", "refs/heads/main"];
        assert_eq!(check_direct_refs(&hidden_head, &snapshot, &both), Ok(()));
        for (advertised, expected) in [
            (
                format!("ref: refs/heads/main\tHEAD\n{hidden_head}"),
                "HEAD names a hidden default branch",
            ),
            (
                format!("{a}\tHEAD\n{hidden_head}"),
                "HEAD object differs from the default branch",
            ),
        ] {
            assert_eq!(
                check_direct_refs(&advertised, &snapshot, &both),
                Err(expected)
            );
        }
        for (advertised, expected) in [
            (
                good.replace(&format!("{a}\tHEAD\n"), ""),
                "HEAD object is not advertised",
            ),
            (
                format!("ref: refs/tags/v1\tHEAD\n{good}"),
                "HEAD advertised twice",
            ),
            (format!("{b}\tHEAD\n{good}"), "HEAD advertised twice"),
        ] {
            assert_eq!(
                check_direct_refs(&advertised, &snapshot, &["refs/heads/hidden"]),
                Err(expected),
                "{advertised}"
            );
        }
    }

    #[tokio::test]
    async fn rejects_each_broken_git_adapter_observation() {
        for (fault, expected) in [
            (Fault::None, Ok(())),
            (Fault::HideMain, Err("advertise exactly the visible ref")),
            (Fault::ShowHidden, Err("advertise exactly the visible ref")),
            (Fault::AcceptRefused, Err("refused update succeeded")),
            (
                Fault::WrongFetch,
                Err("read-only fetch did not return the commit"),
            ),
            (Fault::ReadOnlyRead, Err("read-only policy denied read")),
            (Fault::ReadOnlyWrite, Err("read-only policy allowed write")),
            (Fault::DeniedRead, Err("denied read succeeded")),
            (Fault::DeniedWrite, Err("denied write succeeded")),
            (
                Fault::StayDenied,
                Err("restoring policy did not restore access"),
            ),
            (Fault::OfflineRead, Err("offline read succeeded")),
            (Fault::OfflineWrite, Err("offline write succeeded")),
        ] {
            let model = Model {
                state: AtomicU8::new(0),
                fault,
            };
            assert_eq!(
                check_policy(
                    &model,
                    "tip",
                    || model.advertise(),
                    |r| model.push(r),
                    || if fault == Fault::WrongFetch {
                        "other".into()
                    } else {
                        "tip".into()
                    }
                )
                .await,
                expected
            );
        }
    }
}
