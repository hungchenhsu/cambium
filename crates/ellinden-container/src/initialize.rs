//! Initializes the volumes without replacing existing deployment keys.

use std::{
    fs::{self, File, OpenOptions},
    io::Write,
    os::unix::fs::OpenOptionsExt,
    path::{Path, PathBuf},
    process::Command,
};

use crate::{Result, volume};

/// The hook signing key is all that the backend's container shares.
pub const SHARED_KEY: &str = "/run/ellinden-hook/signing.pem";
const REQUIRED: [&str; 5] = [
    "responses.key",
    "hook-signing.pem",
    "hook-public.pem",
    "ellinden.toml",
    "metadata.sqlite",
];

pub struct Deployment {
    data: PathBuf,
    shared_key: PathBuf,
    config: PathBuf,
    /// Exists from before a restore writes anything until it has finished.
    restore_incomplete: PathBuf,
}

impl Default for Deployment {
    fn default() -> Self {
        Self {
            data: "/var/lib/ellinden/state".into(),
            shared_key: SHARED_KEY.into(),
            config: "/etc/ellinden.toml".into(),
            restore_incomplete: "/var/lib/ellinden/.restore-incomplete".into(),
        }
    }
}

impl Deployment {
    pub fn initialize(&self) -> Result<()> {
        rustix::process::umask(rustix::fs::Mode::from_raw_mode(0o077));
        self.initialize_with(ellinden_init)?;
        println!("Local deployment initialized");
        Ok(())
    }

    pub fn begin_restore(&self) -> Result<()> {
        File::create_new(&self.restore_incomplete)?.sync_all()?;
        sync_directory(parent(&self.restore_incomplete))
    }

    pub fn finish_restore(&self) -> Result<()> {
        fs::remove_file(&self.restore_incomplete)?;
        sync_directory(parent(&self.restore_incomplete))
    }

    fn initialize_with(&self, init: impl FnOnce(&Path) -> Result<()>) -> Result<()> {
        if self.restore_incomplete.try_exists()? {
            return Err("A restore did not finish; \
                run `docker compose down --volumes` and restore again"
                .into());
        }
        self.initialize_state(init)?;
        self.share_key(&fs::read(self.data.join("hook-signing.pem"))?)
    }

    /// Publish complete state; retry an unpublished interrupted build.
    fn initialize_state(&self, init: impl FnOnce(&Path) -> Result<()>) -> Result<()> {
        if !self.data.try_exists()? || (self.data.is_dir() && volume::is_empty(&self.data)?) {
            if self.shared_key.try_exists()? {
                return Err("State is missing; restore the matching deployment".into());
            }
            let staging = self.data.with_file_name(".state-initializing");
            if staging.try_exists()? {
                fs::remove_dir_all(&staging)?;
            }
            init(&staging)?;
            let mut config = OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(true)
                .mode(0o600)
                .open(staging.join("ellinden.toml"))?;
            config.write_all(&fs::read(&self.config)?)?;
            config.sync_all()?;
            sync_directory(&staging)?;
            fs::rename(&staging, &self.data)?;
            sync_directory(parent(&self.data))?;
        }
        if !REQUIRED.iter().all(|name| self.data.join(name).is_file()) {
            return Err("State is incomplete; restore its original files".into());
        }
        Ok(())
    }

    /// Install a complete hook key atomically; retain every published key.
    fn share_key(&self, key: &[u8]) -> Result<()> {
        if self.shared_key.try_exists()? {
            if fs::read(&self.shared_key)? != key {
                return Err("Hook keys differ; restore the matching key".into());
            }
            return Ok(());
        }
        // Its own name and mode 0600; removed unless it becomes the key.
        let directory = parent(&self.shared_key);
        let mut pending = tempfile::Builder::new()
            .prefix(".signing-")
            .tempfile_in(directory)?;
        pending.write_all(key)?;
        pending.as_file().sync_all()?;
        pending.persist_noclobber(&self.shared_key)?;
        sync_directory(directory)
    }
}

fn ellinden_init(staging: &Path) -> Result<()> {
    let status = Command::new("ellinden")
        .arg("--data-dir")
        .arg(staging)
        .arg("init")
        .status()?;
    if status.success() {
        Ok(())
    } else {
        Err(format!("ellinden init failed: {status}").into())
    }
}

fn parent(path: &Path) -> &Path {
    path.parent().expect("every path here is absolute")
}

/// Persist an atomic publication within its containing volume.
fn sync_directory(path: &Path) -> Result<()> {
    Ok(File::open(path)?.sync_all()?)
}

#[cfg(test)]
mod tests {
    use std::{collections::BTreeMap, os::unix::fs::PermissionsExt};

    use super::*;

    struct Fixture {
        root: tempfile::TempDir,
        deployment: Deployment,
    }

    fn fixture() -> Fixture {
        let root = tempfile::tempdir().unwrap();
        let path = |name: &str| root.path().join(name);
        let deployment = Deployment {
            data: path("state"),
            shared_key: path("signing.pem"),
            config: path("compose.toml"),
            restore_incomplete: path(".restore-incomplete"),
        };
        fs::write(&deployment.config, "compose configuration").unwrap();
        Fixture { root, deployment }
    }

    fn create_state(state: &Path) -> Result<()> {
        fs::create_dir(state)?;
        for name in REQUIRED {
            fs::write(state.join(name), format!("original {name}"))?;
        }
        Ok(())
    }

    fn never(_: &Path) -> Result<()> {
        panic!("existing state must not be initialized again")
    }

    fn files(directory: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
        fs::read_dir(directory)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .map(|path| (path.clone(), fs::read(path).unwrap()))
            .collect()
    }

    #[test]
    fn an_unfinished_restore_is_never_started_or_initialized() {
        let Fixture { deployment, .. } = &fixture();
        deployment.begin_restore().unwrap();
        assert!(deployment.begin_restore().is_err());
        assert!(deployment.initialize_with(never).is_err());
        assert!(!deployment.data.exists());
        deployment.finish_restore().unwrap();
        deployment.initialize_with(create_state).unwrap();
        assert!(deployment.finish_restore().is_err());
    }

    #[test]
    fn an_empty_directory_and_an_interrupted_stage_can_retry() {
        let Fixture { root, deployment } = &fixture();
        fs::create_dir(&deployment.data).unwrap();
        let interrupted = |state: &Path| -> Result<()> {
            fs::create_dir(state)?;
            fs::write(state.join("responses.key"), "unpublished key")?;
            Err("interrupted".into())
        };
        assert!(deployment.initialize_with(interrupted).is_err());
        assert!(volume::is_empty(&deployment.data).unwrap());
        assert!(!deployment.shared_key.exists());

        deployment.initialize_with(create_state).unwrap();
        assert_eq!(
            fs::read(deployment.data.join("ellinden.toml")).unwrap(),
            fs::read(&deployment.config).unwrap()
        );
        assert_eq!(
            fs::read(&deployment.shared_key).unwrap(),
            b"original hook-signing.pem"
        );
        let mode = fs::metadata(&deployment.shared_key).unwrap().permissions();
        assert_eq!(mode.mode() & 0o777, 0o600);
        assert!(!root.path().join(".state-initializing").exists());
        // The configuration, the state and the key, without leftovers.
        assert_eq!(fs::read_dir(root.path()).unwrap().count(), 3);
    }

    #[test]
    fn a_repeat_preserves_published_keys_and_configuration() {
        let Fixture { deployment, .. } = &fixture();
        deployment.initialize_with(create_state).unwrap();
        let before = files(&deployment.data);
        fs::write(&deployment.config, "changed image configuration").unwrap();
        deployment.initialize_with(never).unwrap();
        assert_eq!(files(&deployment.data), before);
    }

    #[test]
    fn an_interrupted_key_publication_reuses_existing_state() {
        let Fixture { root, deployment } = &fixture();
        create_state(&deployment.data).unwrap();
        // A killed run leaves its pending file, possibly incomplete.
        fs::write(root.path().join(".signing-killed"), "orig").unwrap();
        deployment.initialize_with(never).unwrap();
        assert_eq!(
            fs::read(&deployment.shared_key).unwrap(),
            b"original hook-signing.pem"
        );
    }

    #[test]
    fn a_failed_key_publication_leaves_nothing_and_says_why() {
        let Fixture { root, deployment } = &mut fixture();
        create_state(&deployment.data).unwrap();
        let volume = root.path().join("volume");
        fs::create_dir(&volume).unwrap();
        fs::set_permissions(&volume, fs::Permissions::from_mode(0o500)).unwrap();
        deployment.shared_key = volume.join("signing.pem");
        let error = deployment.initialize_with(never).unwrap_err().to_string();
        assert!(error.contains("ermission denied"), "{error}");
        assert!(volume::is_empty(&volume).unwrap());
    }

    #[test]
    fn publishing_never_replaces_a_key_that_appeared_meanwhile() {
        let Fixture { root, deployment } = &fixture();
        // A dangling link is not found by the check, but takes the name.
        std::os::unix::fs::symlink("missing", &deployment.shared_key).unwrap();
        assert!(deployment.share_key(b"key").is_err());
        assert!(!root.path().join("missing").exists());
        assert!(deployment.shared_key.is_symlink());
    }

    #[test]
    fn a_different_published_key_is_refused_and_kept() {
        let Fixture { deployment, .. } = &fixture();
        create_state(&deployment.data).unwrap();
        fs::write(&deployment.shared_key, "another deployment's key").unwrap();
        assert!(deployment.initialize_with(never).is_err());
        assert_eq!(
            fs::read(&deployment.shared_key).unwrap(),
            b"another deployment's key"
        );
    }

    #[test]
    fn missing_state_beside_a_published_key_is_not_replaced() {
        let Fixture { deployment, .. } = &fixture();
        fs::write(&deployment.shared_key, "key").unwrap();
        assert!(deployment.initialize_with(never).is_err());
        assert!(!deployment.data.exists());
    }

    #[test]
    fn incomplete_published_state_is_never_reset() {
        let Fixture { deployment, .. } = &fixture();
        fs::create_dir(&deployment.data).unwrap();
        let key = deployment.data.join("responses.key");
        fs::write(&key, "existing response encryption key").unwrap();
        assert!(deployment.initialize_with(never).is_err());
        assert_eq!(fs::read(&key).unwrap(), b"existing response encryption key");
        assert!(!deployment.shared_key.exists());
    }
}
