//! Private deployment files and process ownership, separate from tenant requests.

use std::{
    collections::BTreeMap,
    fs::{self, File, OpenOptions},
    io::{Read, Write},
    net::SocketAddr,
    path::Path,
    sync::Arc,
};

use ellinden_backend_enroute::signature::{SigningKey, VerifyingKey};
use ellinden_protocol::{ApiError, IdentityId, TenantId, TokenId};
use ellinden_store::{
    DEFAULT_INSTANCE, PostgresStore, SqliteStore, TokenSettings, compaction::CompactionStore,
};
use serde::{Deserialize, Serialize};

pub type Result<T> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;

#[derive(Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    pub api_listen: SocketAddr,
    pub hooks_listen: SocketAddr,
    pub hook_endpoint: String,
    /// The four top-level backend fields describe the instance named
    /// `default` (ADR-0026). A field left out takes its built-in value, unless
    /// all four are left out and `[backends.<name>]` defines the instances.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub backend_endpoint: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub backend_git_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub public_git_url: Option<String>,
    pub allowed_origins: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hook_public_keys: Option<Vec<String>>,
    /// The instance that new repositories are created on. Defaults to
    /// `default`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub new_repositories: Option<String>,
    pub human_max_lifetime_seconds: u64,
    pub agent_max_lifetime_seconds: u64,
    pub maintenance_interval_ms: u64,
    /// Named backend instances besides `default` (ADR-0026).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub backends: BTreeMap<String, InstanceConfig>,
    pub branches: crate::lifecycle::LifecycleSettings,
    pub compaction: crate::compaction::CompactionSettings,
    pub metadata: MetadataSettings,
}

/// One backend instance: its gRPC endpoint, the Git URL Ellinden uses, the Git
/// URL clients use, and the keys that verify its hook calls.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InstanceConfig {
    pub endpoint: String,
    pub git_url: String,
    pub public_git_url: String,
    pub hook_public_keys: Vec<String>,
}

/// Which metadata store implementation the deployment uses (ADR-0010, ADR-0020).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, clap::ValueEnum)]
#[serde(rename_all = "lowercase")]
pub enum MetadataStore {
    /// `metadata.sqlite` in the deployment directory.
    #[default]
    Sqlite,
    /// A Postgres database whose URL is kept in a private file.
    Postgres,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct MetadataSettings {
    pub store: MetadataStore,
    /// A file inside the private deployment directory that holds the
    /// `postgres://` URL. The URL usually contains a password, so it is not
    /// part of `ellinden.toml`.
    pub postgres_url_file: String,
}

impl Default for MetadataSettings {
    fn default() -> Self {
        Self {
            store: MetadataStore::Sqlite,
            postgres_url_file: "postgres-url".into(),
        }
    }
}

impl Default for Config {
    fn default() -> Self {
        Self {
            api_listen: "127.0.0.1:8080".parse().unwrap(),
            hooks_listen: "127.0.0.1:8081".parse().unwrap(),
            hook_endpoint: "http://127.0.0.1:8081/api/enroute/hooks".into(),
            backend_endpoint: Some("http://127.0.0.1:8082".into()),
            backend_git_url: Some("http://127.0.0.1:8083/".into()),
            public_git_url: Some("http://127.0.0.1:8083/".into()),
            allowed_origins: Vec::new(),
            hook_public_keys: Some(vec!["hook-public.pem".into()]),
            new_repositories: None,
            backends: BTreeMap::new(),
            human_max_lifetime_seconds: 30 * 24 * 3600,
            agent_max_lifetime_seconds: 24 * 3600,
            maintenance_interval_ms: 1000,
            branches: crate::lifecycle::LifecycleSettings::default(),
            compaction: crate::compaction::CompactionSettings::default(),
            metadata: MetadataSettings::default(),
        }
    }
}

impl Config {
    pub fn load(directory: &Path) -> Result<Self> {
        check_private_directory(directory)?;
        let contents = read_private(&directory.join("ellinden.toml"), 64 * 1024)?;
        let config: Self = toml::from_str(std::str::from_utf8(&contents)?)?;
        if config.api_listen == config.hooks_listen {
            return Err(ApiError::invalid("hooks_listen", "Use a separate hook listener").into());
        }
        let endpoint = url::Url::parse(&config.hook_endpoint)?;
        if endpoint.path() != "/api/enroute/hooks" {
            return Err(ApiError::invalid("hook_endpoint", "Expected /api/enroute/hooks").into());
        }
        let instances = config.instances()?;
        if !instances.contains_key(config.new_repositories()) {
            return Err(ApiError::invalid(
                "new_repositories",
                "Name a configured backend instance",
            )
            .into());
        }
        if !(1..=60_000).contains(&config.maintenance_interval_ms)
            || config.branches.max_ttl_seconds == 0
            || config.branches.max_ttl_seconds > (i64::MAX / 1000) as u64
        {
            return Err(ApiError::invalid(
                "lifecycle",
                "Expected positive TTL and a maintenance interval from 1 to 60000 milliseconds",
            )
            .into());
        }
        if config.compaction.max_delay_ms < 0
            || config.compaction.max_expired <= 0
            || config.compaction.settle_ms <= 0
            || config.compaction.drain_ms < 0
        {
            return Err(ApiError::invalid(
                "compaction",
                "Expected nonnegative delays and positive expiry and settle thresholds",
            )
            .into());
        }
        private_name(&config.metadata.postgres_url_file, "postgres_url_file")?;
        Ok(config)
    }

    pub fn token_settings(&self) -> Result<TokenSettings> {
        let milliseconds = |seconds: u64| -> Result<i64> {
            let value = seconds
                .checked_mul(1000)
                .and_then(|value| i64::try_from(value).ok())
                .filter(|value| *value > 0)
                .ok_or_else(|| {
                    ApiError::invalid(
                        "token_lifetime",
                        "Expected positive seconds within i64 milliseconds",
                    )
                })?;
            Ok(value)
        };
        Ok(TokenSettings {
            human_max_lifetime_ms: milliseconds(self.human_max_lifetime_seconds)?,
            agent_max_lifetime_ms: milliseconds(self.agent_max_lifetime_seconds)?,
            ..TokenSettings::default()
        })
    }

    /// The backend instances, by name (ADR-0026). The top-level backend fields
    /// describe `default`, which may not also appear under `[backends]`.
    pub fn instances(&self) -> Result<BTreeMap<String, InstanceConfig>> {
        let legacy = self.backend_endpoint.is_some()
            || self.backend_git_url.is_some()
            || self.public_git_url.is_some()
            || self.hook_public_keys.is_some();
        let mut instances = self.backends.clone();
        if legacy && !instances.is_empty() {
            // Beside named instances, a stray top-level field must not create
            // an instance at the built-in addresses.
            let complete = self.backend_endpoint.is_some()
                && self.backend_git_url.is_some()
                && self.public_git_url.is_some()
                && self.hook_public_keys.is_some();
            if !complete {
                return Err(ApiError::invalid(
                    "backend_endpoint",
                    "With [backends], set all four top-level backend fields for the instance named default, or none",
                )
                .into());
            }
        }
        let from_top_level = legacy || instances.is_empty();
        if from_top_level {
            if instances.contains_key(DEFAULT_INSTANCE) {
                return Err(ApiError::invalid(
                    "backends",
                    "The top-level backend fields describe the instance named default; define it once",
                )
                .into());
            }
            let built_in = Self::default();
            let pick = |value: &Option<String>, fallback: Option<String>| {
                value.clone().or(fallback).unwrap_or_default()
            };
            instances.insert(
                DEFAULT_INSTANCE.to_owned(),
                InstanceConfig {
                    endpoint: pick(&self.backend_endpoint, built_in.backend_endpoint),
                    git_url: pick(&self.backend_git_url, built_in.backend_git_url),
                    public_git_url: pick(&self.public_git_url, built_in.public_git_url),
                    hook_public_keys: self
                        .hook_public_keys
                        .clone()
                        .or(built_in.hook_public_keys)
                        .unwrap_or_default(),
                },
            );
        }
        for (name, instance) in &instances {
            // Errors name the field as the operator wrote it.
            let field = |key: &str, top_level: &str| {
                if from_top_level && name == DEFAULT_INSTANCE {
                    top_level.to_owned()
                } else {
                    format!("backends.{name}.{key}")
                }
            };
            if !crate::backends::valid_instance_name(name) {
                return Err(ApiError::invalid(
                    &format!("backends.{name}"),
                    "Instance names have 1 to 63 lowercase ASCII letters, digits and -, starting with a letter or digit",
                )
                .into());
            }
            for (value, key, top_level) in [
                (&instance.git_url, "git_url", "backend_git_url"),
                (&instance.public_git_url, "public_git_url", "public_git_url"),
            ] {
                let valid = url::Url::parse(value).is_ok_and(|url| {
                    matches!(url.scheme(), "http" | "https")
                        && url.host_str().is_some()
                        && url.username().is_empty()
                        && url.password().is_none()
                        && url.query().is_none()
                        && url.fragment().is_none()
                        && url.path().ends_with('/')
                });
                if !valid {
                    return Err(ApiError::invalid(
                        &field(key, top_level),
                        "Expected an HTTP base URL ending in / without credentials",
                    )
                    .into());
                }
            }
            let keys = field("hook_public_keys", "hook_public_keys");
            if !(1..=2).contains(&instance.hook_public_keys.len()) {
                return Err(
                    ApiError::invalid(&keys, "Configure one or two verification keys").into(),
                );
            }
            for key in &instance.hook_public_keys {
                private_name(key, &keys)?;
            }
        }
        Ok(instances)
    }

    pub fn new_repositories(&self) -> &str {
        self.new_repositories.as_deref().unwrap_or(DEFAULT_INSTANCE)
    }

    /// The hook verification keys of each instance. A key belongs to one
    /// instance, so two instances that list the same key are refused.
    pub fn verifying_keys(&self, directory: &Path) -> Result<BTreeMap<String, Vec<VerifyingKey>>> {
        let keys: BTreeMap<String, Vec<VerifyingKey>> = self
            .instances()?
            .into_iter()
            .map(|(name, instance)| {
                let keys = instance
                    .hook_public_keys
                    .iter()
                    .map(|file| {
                        let path = private_name(file, "hook_public_keys")?;
                        let read = || -> Result<VerifyingKey> {
                            let bytes = read_private(&directory.join(path), 8192)?;
                            Ok(VerifyingKey::from_pem(std::str::from_utf8(&bytes)?)?)
                        };
                        // Name the instance whose key cannot be used.
                        read().map_err(|error| {
                            // A refusal from the private-file checks says why
                            // in its reason.
                            let why = match error.downcast_ref::<ApiError>() {
                                Some(refusal) => refusal
                                    .details
                                    .get("reason")
                                    .and_then(|reason| reason.as_str())
                                    .map_or_else(|| error.to_string(), str::to_owned),
                                None => error.to_string(),
                            };
                            ApiError::invalid(
                                &format!("backends.{name}.hook_public_keys"),
                                &format!("Cannot use the hook key {file}: {why}"),
                            )
                            .into()
                        })
                    })
                    .collect::<Result<Vec<_>>>()?;
                Ok((name, keys))
            })
            .collect::<Result<_>>()?;
        let mut owners = std::collections::HashMap::new();
        for (name, list) in &keys {
            for key in list {
                if let Some(other) = owners.insert(key.keyid().to_owned(), name.as_str())
                    && other != name
                {
                    return Err(ApiError::invalid(
                        "hook_public_keys",
                        &format!(
                            "Instances {other} and {name} list the same hook key {}; each instance signs with its own key",
                            key.keyid()
                        ),
                    )
                    .into());
                }
            }
        }
        Ok(keys)
    }
}

/// A plain file name, so configuration cannot point outside the private directory.
fn private_name<'a>(name: &'a str, field: &str) -> Result<&'a Path> {
    let path = Path::new(name);
    if path.components().count() != 1
        || !matches!(
            path.components().next(),
            Some(std::path::Component::Normal(_))
        )
    {
        return Err(ApiError::invalid(
            field,
            "Use filenames inside the private deployment directory",
        )
        .into());
    }
    Ok(path)
}

fn postgres_url(directory: &Path, config: &Config) -> Result<String> {
    let name = private_name(&config.metadata.postgres_url_file, "postgres_url_file")?;
    let bytes = read_private(&directory.join(name), 4096)?;
    let url = std::str::from_utf8(&bytes)
        .ok()
        .map(|text| text.strip_suffix('\n').unwrap_or(text))
        .filter(|url| !url.is_empty() && !url.contains(['\r', '\n']))
        .ok_or_else(|| {
            ApiError::invalid(
                "postgres_url_file",
                "Expected one postgres:// URL on a single line",
            )
        })?;
    Ok(url.to_owned())
}

/// The configured metadata store, with the host-only methods that are
/// deliberately not part of the store traits that tenant requests reach.
pub enum DeploymentStore {
    Sqlite(Arc<SqliteStore>),
    Postgres(Arc<PostgresStore>),
}

impl DeploymentStore {
    pub fn shared(&self) -> Arc<dyn CompactionStore> {
        match self {
            Self::Sqlite(store) => store.clone(),
            Self::Postgres(store) => store.clone(),
        }
    }

    pub async fn revoke_token(
        &self,
        tenant: &TenantId,
        token: &TokenId,
        now_ms: i64,
    ) -> Result<()> {
        match self {
            Self::Sqlite(store) => store.deployment_revoke_token(tenant, token, now_ms).await?,
            Self::Postgres(store) => store.deployment_revoke_token(tenant, token, now_ms).await?,
        }
        Ok(())
    }

    pub async fn disable_identity(
        &self,
        tenant: &TenantId,
        identity: &IdentityId,
        now_ms: i64,
    ) -> Result<()> {
        match self {
            Self::Sqlite(store) => {
                store
                    .deployment_disable_identity(tenant, identity, now_ms)
                    .await?
            }
            Self::Postgres(store) => {
                store
                    .deployment_disable_identity(tenant, identity, now_ms)
                    .await?
            }
        }
        Ok(())
    }

    pub async fn close(&self) {
        match self {
            Self::Sqlite(store) => store.close().await,
            Self::Postgres(store) => store.close().await,
        }
    }
}

/// Opens the configured metadata store. Callers that serve requests take the
/// process lock first; Postgres also refuses a second writer (ADR-0020).
pub async fn open_store(directory: &Path, config: &Config) -> Result<DeploymentStore> {
    let settings = config.token_settings()?;
    Ok(match config.metadata.store {
        MetadataStore::Sqlite => {
            let path = directory.join("metadata.sqlite");
            check_private_file(&path)?;
            DeploymentStore::Sqlite(Arc::new(SqliteStore::open(path, settings).await?))
        }
        MetadataStore::Postgres => DeploymentStore::Postgres(Arc::new(
            PostgresStore::open_existing(&postgres_url(directory, config)?, settings).await?,
        )),
    })
}

/// Creates a deployment directory and an empty metadata store.
///
/// `postgres_url` is required exactly when `config` selects Postgres. It is
/// written to the private URL file, and the database must not already hold
/// Ellinden metadata.
pub async fn initialize(
    directory: &Path,
    config: &Config,
    postgres_url: Option<&str>,
) -> Result<()> {
    let postgres_url = match (config.metadata.store, postgres_url) {
        (MetadataStore::Sqlite, None) => None,
        (MetadataStore::Postgres, Some(url)) if !url.is_empty() && !url.contains(['\r', '\n']) => {
            Some(url)
        }
        _ => {
            return Err(ApiError::invalid(
                "postgres_url",
                "Give a single-line postgres:// URL exactly when the metadata store is Postgres",
            )
            .into());
        }
    };
    let url_file = private_name(&config.metadata.postgres_url_file, "postgres_url_file")?;
    let mut builder = fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt as _;
        builder.mode(0o700);
    }
    builder.create(directory)?;
    // The directory is new and this call owns it, so a failed initialization
    // removes it instead of leaving keys that no metadata store matches.
    let result = populate(directory, config, url_file, postgres_url).await;
    if result.is_err() {
        let _ = fs::remove_dir_all(directory);
    }
    result
}

async fn populate(
    directory: &Path,
    config: &Config,
    url_file: &Path,
    postgres_url: Option<&str>,
) -> Result<()> {
    check_private_directory(directory)?;
    let mut response_key = [0; 32];
    let mut signing_seed = [0; 32];
    getrandom::fill(&mut response_key)?;
    getrandom::fill(&mut signing_seed)?;
    let signing = SigningKey::from_seed(&signing_seed);
    write_new_private(&directory.join("responses.key"), &response_key)?;
    write_new_private(
        &directory.join("hook-signing.pem"),
        signing.to_pem()?.as_bytes(),
    )?;
    write_new_private(
        &directory.join("hook-public.pem"),
        signing.verifying_key().to_pem()?.as_bytes(),
    )?;
    write_new_private(
        &directory.join("ellinden.toml"),
        toml::to_string_pretty(config)?.as_bytes(),
    )?;
    if let Some(url) = postgres_url {
        write_new_private(&directory.join(url_file), format!("{url}\n").as_bytes())?;
        let store = PostgresStore::create(url, config.token_settings()?).await?;
        store.close().await;
    } else {
        // Create the database with private permissions before SQLite opens sidecars.
        write_new_private(&directory.join("metadata.sqlite"), b"")?;
        let store =
            SqliteStore::open(directory.join("metadata.sqlite"), config.token_settings()?).await?;
        store.close().await;
    }
    File::open(directory)?.sync_all()?;
    Ok(())
}

pub fn response_key(directory: &Path) -> Result<[u8; 32]> {
    read_private(&directory.join("responses.key"), 32)?
        .try_into()
        .map_err(|_| {
            ApiError::invalid(
                "response_key",
                "Expected exactly 32 bytes; restore the existing deployment key",
            )
            .into()
        })
}

pub fn acquire_process_lock(directory: &Path) -> Result<File> {
    check_private_directory(directory)?;
    let path = directory.join("server.lock");
    if path.try_exists()? {
        check_private_file(&path)?;
    }
    let mut options = OpenOptions::new();
    options.create(true).truncate(false).read(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600);
    }
    let file = options.open(path)?;
    file.try_lock().map_err(|_| {
        ApiError::invalid(
            "data_dir",
            "Another server owns this deployment or the filesystem cannot lock it",
        )
    })?;
    Ok(file)
}

pub fn check_private_directory(path: &Path) -> Result<()> {
    let metadata = fs::symlink_metadata(path)?;
    if !metadata.is_dir() {
        return Err(
            ApiError::invalid("data_dir", "Expected a private directory, not a symlink").into(),
        );
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        if metadata.permissions().mode() & 0o777 != 0o700 {
            return Err(ApiError::invalid("data_dir", "Directory must have mode 0700").into());
        }
    }
    Ok(())
}

pub fn check_private_file(path: &Path) -> Result<()> {
    let metadata = fs::symlink_metadata(path)?;
    if !metadata.is_file() {
        return Err(ApiError::invalid(
            "private_file",
            "Expected a regular private file, not a symlink",
        )
        .into());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        if metadata.permissions().mode() & 0o777 != 0o600 {
            return Err(ApiError::invalid("private_file", "File must have mode 0600").into());
        }
    }
    Ok(())
}

fn read_private(path: &Path, maximum: usize) -> Result<Vec<u8>> {
    check_private_file(path)?;
    let mut bytes = Vec::new();
    File::open(path)?
        .take(maximum as u64 + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() > maximum {
        return Err(ApiError::invalid("private_file", "File exceeds its size limit").into());
    }
    Ok(bytes)
}

fn write_new_private(path: &Path, bytes: &[u8]) -> Result<()> {
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600);
    }
    let mut file = options.open(path)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(text: &str) -> Config {
        toml::from_str(text).unwrap()
    }

    fn names(config: &Config) -> Vec<String> {
        config.instances().unwrap().into_keys().collect()
    }

    /// All four top-level fields, describing `default`.
    const TOP: &str = r#"
backend_endpoint = "http://enroute:8082"
backend_git_url = "http://enroute:8083/"
public_git_url = "https://git.example/"
hook_public_keys = ["hook-public.pem"]
"#;

    const EAST: &str = r#"
[backends.east]
endpoint = "http://east:8082"
git_url = "http://east:8083/"
public_git_url = "https://east.example/"
hook_public_keys = ["east-hook.pem"]
"#;

    #[test]
    fn the_top_level_fields_describe_the_default_instance() {
        // What `ellinden init` writes loads back as the same single instance.
        let written = toml::to_string(&Config::default()).unwrap();
        let config = parse(&written);
        assert_eq!(names(&config), ["default"]);
        assert_eq!(config.new_repositories(), "default");
        // Leaving every backend field out keeps the built-in values.
        let minimal = parse("");
        assert_eq!(
            minimal.instances().unwrap()["default"],
            config.instances().unwrap()["default"]
        );
        // One field set takes the rest from the built-in values.
        let partial = parse(r#"public_git_url = "https://git.example/""#);
        let default = &partial.instances().unwrap()["default"];
        assert_eq!(default.public_git_url, "https://git.example/");
        assert_eq!(default.endpoint, "http://127.0.0.1:8082");
    }

    #[test]
    fn named_instances_join_or_replace_the_default_instance() {
        let both = parse(&format!("{TOP}{EAST}"));
        assert_eq!(names(&both), ["default", "east"]);
        assert_eq!(
            both.instances().unwrap()["east"].public_git_url,
            "https://east.example/"
        );
        let only = parse(&format!("new_repositories = \"east\"\n{EAST}"));
        assert_eq!(names(&only), ["east"]);
        assert_eq!(only.new_repositories(), "east");
    }

    #[test]
    fn instance_configuration_errors_are_refused() {
        for text in [
            EAST.replace("backends.east", "backends.East"),
            EAST.replace("backends.east", "backends.-east"),
            EAST.replace("https://east.example/", "https://user:pw@east.example/"),
            EAST.replace("http://east:8083/", "http://east:8083/git"),
            EAST.replace(r#"["east-hook.pem"]"#, "[]"),
            EAST.replace(r#"["east-hook.pem"]"#, r#"["a.pem", "b.pem", "c.pem"]"#),
            EAST.replace("east-hook.pem", "../east-hook.pem"),
        ] {
            assert!(parse(&text).instances().is_err(), "{text}");
        }
        assert!(toml::from_str::<Config>(&EAST.replace("endpoint =", "endpiont =")).is_err());
    }

    #[test]
    fn errors_name_the_instance_and_the_field() {
        let field = |text: &str| -> String {
            let error = parse(text).instances().unwrap_err();
            let error = error.downcast_ref::<ApiError>().expect("an ApiError");
            error.details["field"].as_str().unwrap().to_owned()
        };
        assert_eq!(
            field(&EAST.replace("http://east:8083/", "http://east:8083/git")),
            "backends.east.git_url"
        );
        assert_eq!(
            field(&EAST.replace("https://east.example/", "not a url")),
            "backends.east.public_git_url"
        );
        assert_eq!(
            field(&EAST.replace(r#"["east-hook.pem"]"#, "[]")),
            "backends.east.hook_public_keys"
        );
        assert_eq!(field(r#"backend_git_url = "ftp://x/""#), "backend_git_url");
        assert_eq!(field(r#"public_git_url = "ftp://x/""#), "public_git_url");
        assert_eq!(field("hook_public_keys = []"), "hook_public_keys");
        // Without the top-level fields, default is a named instance too.
        assert_eq!(
            field(
                &EAST
                    .replace("backends.east", "backends.default")
                    .replace("http://east:8083/", "http://east:8083/git")
            ),
            "backends.default.git_url"
        );
        assert_eq!(
            field(&EAST.replace("backends.east", "backends.East")),
            "backends.East"
        );
        // The top-level fields already describe default.
        assert_eq!(
            field(&format!(
                "{TOP}{}",
                EAST.replace("backends.east", "backends.default")
            )),
            "backends"
        );
        // Beside named instances, one stray top-level field would otherwise
        // create an instance at the built-in addresses.
        assert_eq!(
            field(&format!("hook_public_keys = [\"old.pem\"]\n{EAST}")),
            "backend_endpoint"
        );
    }
}
