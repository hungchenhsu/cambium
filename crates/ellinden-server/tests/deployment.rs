use std::{
    path::{Path, PathBuf},
    process::Command,
};

use ellinden_protocol::{ErrorCode, Principal};
use ellinden_server::{
    deployment::{self, Config, MetadataStore},
    secrets::token_hash,
    service::{Clock, SystemClock},
};
use ellinden_store::{StoreError, TokenHash};
use serde_json::Value;
use sqlx::Connection as _;

#[path = "common/metadata.rs"]
mod metadata;

use metadata::TestPostgres;

fn command(path: &Path, arguments: &[&str]) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_ellinden"));
    command
        .arg("--data-dir")
        .arg(path)
        .arg("--json")
        .args(arguments)
        .env("LANG", "zh_TW.UTF-8")
        .env_remove("ELLINDEN_POSTGRES_URL");
    command
}

fn cli(path: &Path, arguments: &[&str], succeeds: bool) -> Value {
    run(command(path, arguments), succeeds)
}

fn run(mut command: Command, succeeds: bool) -> Value {
    let output = command.output().unwrap();
    assert_eq!(
        output.status.success(),
        succeeds,
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(if succeeds {
        &output.stdout
    } else {
        &output.stderr
    })
    .unwrap()
}

/// `ellinden init` for the metadata store the test environment selects.
fn init(path: &Path, postgres: Option<&TestPostgres>, succeeds: bool) -> Value {
    let mut command = command(path, &["init"]);
    if let Some(database) = postgres {
        command
            .args(["--metadata-store", "postgres"])
            .env("ELLINDEN_POSTGRES_URL", &database.url);
    }
    run(command, succeeds)
}

/// A deployment directory whose metadata store follows the test environment.
struct TestDeployment {
    _directory: tempfile::TempDir,
    path: PathBuf,
    postgres: Option<TestPostgres>,
}

impl TestDeployment {
    async fn new() -> Self {
        let directory = tempfile::tempdir().unwrap();
        Self {
            path: directory.path().join("private"),
            _directory: directory,
            postgres: TestPostgres::from_env().await,
        }
    }

    fn init(&self, succeeds: bool) -> Value {
        init(&self.path, self.postgres.as_ref(), succeeds)
    }

    /// Opens the store only for this check: with Postgres, a host command
    /// cannot take the writer lock while another process holds it.
    async fn authenticate(&self, hash: TokenHash) -> Result<Principal, StoreError> {
        let config = Config::load(&self.path).unwrap();
        let store = deployment::open_store(&self.path, &config).await.unwrap();
        let result = store
            .shared()
            .deployment_authenticate(hash, SystemClock.now_ms())
            .await;
        store.close().await;
        result
    }
}

#[tokio::test]
async fn host_commands_preserve_keys_and_revoke_without_network_credentials() {
    let deployment = TestDeployment::new().await;
    let path = deployment.path.clone();
    assert_eq!(deployment.init(true)["initialized"], true);
    let key = deployment::response_key(&path).unwrap();
    assert_eq!(
        Config::load(&path)
            .unwrap()
            .verifying_keys(&path)
            .unwrap()
            .len(),
        1
    );
    deployment.init(false);
    assert_eq!(deployment::response_key(&path).unwrap(), key);
    let first = cli(
        &path,
        &[
            "admin",
            "bootstrap",
            "--tenant-slug",
            "demo",
            "--human-name",
            "Operator",
        ],
        true,
    );
    assert_eq!(first["scope"], "tenant:admin");
    assert!(first["expires_at"].as_str().unwrap().ends_with('Z'));
    let tenant = first["tenant_id"].as_str().unwrap();
    let identity = first["identity_id"].as_str().unwrap();
    let token_id = first["token_id"].as_str().unwrap();
    let second = cli(
        &path,
        &[
            "admin",
            "issue-human-token",
            "--tenant-id",
            tenant,
            "--identity-id",
            identity,
        ],
        true,
    );
    let hash = token_hash(first["token"].as_str().unwrap()).unwrap();
    deployment.authenticate(hash).await.unwrap();
    cli(
        &path,
        &[
            "admin",
            "revoke-token",
            "--tenant-id",
            tenant,
            "--token-id",
            token_id,
        ],
        true,
    );
    assert_eq!(
        deployment.authenticate(hash).await.unwrap_err().code(),
        ErrorCode::Unauthenticated
    );
    let hash = token_hash(second["token"].as_str().unwrap()).unwrap();
    deployment.authenticate(hash).await.unwrap();
    cli(
        &path,
        &[
            "admin",
            "disable-identity",
            "--tenant-id",
            tenant,
            "--identity-id",
            identity,
        ],
        true,
    );
    assert_eq!(
        deployment.authenticate(hash).await.unwrap_err().code(),
        ErrorCode::Unauthenticated
    );
    let first_lock = deployment::acquire_process_lock(&path).unwrap();
    assert!(deployment::acquire_process_lock(&path).is_err());
    drop(first_lock);
    drop(deployment::acquire_process_lock(&path).unwrap());
    std::fs::remove_file(path.join("responses.key")).unwrap();
    assert!(deployment::response_key(&path).is_err());
    // Startup must not silently replace a lost key or reset active operations.
    cli(&path, &["serve"], false);
    assert!(!path.join("responses.key").exists());
}

#[tokio::test]
async fn one_command_connects_an_agent_and_renews_it() {
    let deployment = TestDeployment::new().await;
    let path = deployment.path.clone();
    deployment.init(true);
    let first = cli(&path, &["admin", "connect"], true);
    assert_eq!(first["kind"], "agent");
    assert_eq!(first["scope"], "repo:admin");
    assert_eq!(first["mcp_url"], "http://127.0.0.1:8080/mcp");
    assert_eq!(first["git_base_url"], "http://127.0.0.1:8083");
    assert!(first["owner_id"].as_str().unwrap().starts_with("idn_"));
    // The directory can come from the environment, as in the container image.
    let output = Command::new(env!("CARGO_BIN_EXE_ellinden"))
        .env("ELLINDEN_DATA_DIR", &path)
        .args(["admin", "connect", "--scope", "repo:read"])
        .output()
        .unwrap();
    assert!(output.status.success());
    let guide = String::from_utf8(output.stdout).unwrap();
    let token = guide
        .lines()
        .find_map(|line| line.trim().strip_prefix("export ELLINDEN_TOKEN="))
        .unwrap();
    let renewed = deployment
        .authenticate(token_hash(token).unwrap())
        .await
        .unwrap();
    assert_eq!(renewed.actor.identity_id.as_str(), first["identity_id"]);
    assert_eq!(renewed.scope, ellinden_protocol::Scope::RepoRead);
    let refused = command(&path, &["admin", "connect", "--scope", "tenant:admin"])
        .output()
        .unwrap();
    assert_eq!(refused.status.code(), Some(2));
}

#[tokio::test]
async fn configurations_without_a_metadata_section_keep_sqlite() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("private");
    deployment::initialize(&path, &Config::default(), None)
        .await
        .unwrap();
    // A configuration written before the metadata section existed.
    std::fs::write(
        path.join("ellinden.toml"),
        "maintenance_interval_ms = 1000\n",
    )
    .unwrap();
    let config = Config::load(&path).unwrap();
    assert_eq!(config.metadata.store, MetadataStore::Sqlite);
    deployment::open_store(&path, &config)
        .await
        .unwrap()
        .close()
        .await;
    for invalid in [
        "[metadata]\nstore = \"mysql\"\n",
        "[metadata]\nstore = \"postgres\"\npostgres_url_file = \"../postgres-url\"\n",
        "[metadata]\nstore = \"postgres\"\npostgres_url_file = \"/etc/postgres-url\"\n",
        "[metadata]\nurl = \"postgres://example.invalid/ellinden\"\n",
    ] {
        std::fs::write(path.join("ellinden.toml"), invalid).unwrap();
        assert!(Config::load(&path).is_err(), "{invalid}");
    }
    // Postgres needs a URL file; SQLite must not be given a URL.
    std::fs::write(
        path.join("ellinden.toml"),
        "[metadata]\nstore = \"postgres\"\n",
    )
    .unwrap();
    let postgres = Config::load(&path).unwrap();
    assert!(deployment::open_store(&path, &postgres).await.is_err());
    for (config, url) in [
        (&postgres, None),
        (
            &postgres,
            Some("postgres://a@127.0.0.1/a\npostgres://b@127.0.0.1/b"),
        ),
        (&Config::default(), Some("postgres://a@127.0.0.1/a")),
    ] {
        let target = directory.path().join("refused");
        assert!(deployment::initialize(&target, config, url).await.is_err());
        assert!(!target.exists());
    }
}

#[tokio::test]
async fn named_backend_instances_load_only_when_complete() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("private");
    deployment::initialize(&path, &Config::default(), None)
        .await
        .unwrap();
    let east = "[backends.east]\nendpoint = \"http://east:8082\"\ngit_url = \"http://east:8083/\"\npublic_git_url = \"https://east.example/\"\nhook_public_keys = [\"hook-public.pem\"]\n";
    let field = |text: &str| -> String {
        std::fs::write(path.join("ellinden.toml"), text).unwrap();
        let Err(error) = Config::load(&path) else {
            panic!("{text} loaded");
        };
        let error = error
            .downcast_ref::<ellinden_protocol::ApiError>()
            .expect("an ApiError");
        error.details["field"].as_str().unwrap().to_owned()
    };
    // Without the top-level fields there is no default instance, so new
    // repositories must be sent to a named one.
    assert_eq!(field(east), "new_repositories");
    assert_eq!(
        field(&format!("new_repositories = \"west\"\n{east}")),
        "new_repositories"
    );
    std::fs::write(
        path.join("ellinden.toml"),
        format!("new_repositories = \"east\"\n{east}"),
    )
    .unwrap();
    let config = Config::load(&path).unwrap();
    assert_eq!(config.new_repositories(), "east");
    assert_eq!(
        config
            .verifying_keys(&path)
            .unwrap()
            .into_keys()
            .collect::<Vec<_>>(),
        ["east"]
    );
    // One instance may list the same key twice, as during a rotation.
    std::fs::write(
        path.join("ellinden.toml"),
        format!("new_repositories = \"east\"\n{east}").replace(
            r#"["hook-public.pem"]"#,
            r#"["hook-public.pem", "hook-public.pem"]"#,
        ),
    )
    .unwrap();
    assert_eq!(
        Config::load(&path).unwrap().verifying_keys(&path).unwrap()["east"].len(),
        2
    );
    // A key file that cannot be read names its instance.
    std::fs::write(
        path.join("ellinden.toml"),
        format!("new_repositories = \"east\"\n{east}").replace("hook-public.pem", "missing.pem"),
    )
    .unwrap();
    let missing = Config::load(&path)
        .unwrap()
        .verifying_keys(&path)
        .unwrap_err();
    assert_eq!(
        missing
            .downcast_ref::<ellinden_protocol::ApiError>()
            .expect("an ApiError")
            .details["field"],
        "backends.east.hook_public_keys"
    );
    // A key belongs to one instance: here default and east share one.
    let top = "backend_endpoint = \"http://127.0.0.1:8082\"\nbackend_git_url = \"http://127.0.0.1:8083/\"\npublic_git_url = \"http://127.0.0.1:8083/\"\nhook_public_keys = [\"hook-public.pem\"]\n";
    std::fs::write(path.join("ellinden.toml"), format!("{top}{east}")).unwrap();
    let shared = Config::load(&path)
        .unwrap()
        .verifying_keys(&path)
        .unwrap_err();
    let shared = shared
        .downcast_ref::<ellinden_protocol::ApiError>()
        .expect("an ApiError");
    let reason = shared.details["reason"].as_str().unwrap();
    assert!(
        reason.contains("default") && reason.contains("east"),
        "{reason}"
    );
}

#[test]
fn a_failed_postgres_init_reveals_no_credentials_and_leaves_no_directory() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("private");
    let password = "never-printed-4f1d";
    // Port 1 refuses connections, so this runs without a Postgres server.
    let url = format!("postgres://ellinden:{password}@127.0.0.1:1/ellinden");
    for json in [true, false] {
        let mut command = Command::new(env!("CARGO_BIN_EXE_ellinden"));
        command.arg("--data-dir").arg(&path);
        if json {
            command.arg("--json");
        }
        let output = command
            .args(["init", "--metadata-store", "postgres"])
            .env("ELLINDEN_POSTGRES_URL", &url)
            .output()
            .unwrap();
        assert!(!output.status.success());
        let printed = [output.stdout, output.stderr].concat();
        let printed = String::from_utf8_lossy(&printed);
        assert!(!printed.contains(password), "{printed}");
        assert!(!path.exists());
        if !json {
            assert!(printed.contains("connection failed"), "{printed}");
        }
    }
}

#[test]
fn a_postgres_host_address_from_the_environment_is_refused() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("private");
    let mut command = command(&path, &["init", "--metadata-store", "postgres"]);
    command
        .env("ELLINDEN_POSTGRES_URL", "postgres://ellinden@127.0.0.1:1/x")
        .env("PGHOSTADDR", "127.0.0.2");
    let refused = run(command, false);
    assert_eq!(refused["error"]["details"]["field"], "database_url");
    assert!(refused.to_string().contains("PGHOSTADDR"), "{refused}");
    assert!(!path.exists());
}

#[tokio::test]
async fn postgres_deployments_keep_the_url_private_and_refuse_shared_metadata() {
    let Some(database) = TestPostgres::from_env().await else {
        eprintln!("skipped: ELLINDEN_TEST_POSTGRES_URL is not set");
        return;
    };
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("private");
    // Without the environment variable, nothing is created.
    let missing = cli(&path, &["init", "--metadata-store", "postgres"], false);
    assert_eq!(missing["error"]["details"]["field"], "postgres_url");
    assert!(!path.exists());
    assert_eq!(init(&path, Some(&database), true)["initialized"], true);
    assert!(!path.join("metadata.sqlite").exists());
    deployment::check_private_file(&path.join("postgres-url")).unwrap();
    assert_eq!(
        std::fs::read_to_string(path.join("postgres-url")).unwrap(),
        format!("{}\n", database.url)
    );
    let config = Config::load(&path).unwrap();
    assert_eq!(config.metadata.store, MetadataStore::Postgres);
    let text = std::fs::read_to_string(path.join("ellinden.toml")).unwrap();
    assert!(!text.contains(&database.url));
    // A new deployment never adopts metadata that another deployment's keys protect.
    let other = directory.path().join("other");
    let refused = init(&other, Some(&database), false);
    assert_eq!(
        refused["error"]["details"]["reason"],
        "The database already holds Ellinden metadata; use an empty database"
    );
    assert!(!other.exists());
    let fresh = database.sibling().await;
    assert_eq!(init(&other, Some(&fresh), true)["initialized"], true);
    let bootstrap = [
        "admin",
        "bootstrap",
        "--tenant-slug",
        "demo",
        "--human-name",
        "Operator",
    ];
    // A URL that names an empty database never starts a second, empty set of metadata.
    let empty = database.sibling().await;
    std::fs::write(other.join("postgres-url"), format!("{}\n", empty.url)).unwrap();
    let wrong = cli(&other, &bootstrap, false);
    assert_eq!(
        wrong["error"]["details"]["reason"],
        "The database holds no Ellinden metadata; check the URL or run ellinden init"
    );
    let mut connection = sqlx::PgConnection::connect(&empty.url).await.unwrap();
    let created: bool = sqlx::query_scalar("SELECT to_regclass('_sqlx_migrations') IS NOT NULL")
        .fetch_one(&mut connection)
        .await
        .unwrap();
    assert!(!created);
    connection.close().await.unwrap();
    // One writer per database (ADR-0020): host commands wait for the holder to stop.
    let held = deployment::open_store(&path, &config).await.unwrap();
    let busy = cli(&path, &bootstrap, false);
    assert_eq!(
        busy["error"]["details"]["reason"],
        "Another Ellinden server owns this database"
    );
    held.close().await;
    let created = cli(&path, &bootstrap, true);
    let hash = token_hash(created["token"].as_str().unwrap()).unwrap();
    let store = deployment::open_store(&path, &config).await.unwrap();
    let principal = store
        .shared()
        .deployment_authenticate(hash, SystemClock.now_ms())
        .await
        .unwrap();
    assert_eq!(principal.tenant_id.as_str(), created["tenant_id"]);
    store.close().await;
}

#[cfg(unix)]
#[tokio::test]
async fn deployment_rejects_public_permissions_and_symlinked_secrets() {
    use std::os::unix::fs::{PermissionsExt, symlink};
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("private");
    deployment::initialize(&path, &Config::default(), None)
        .await
        .unwrap();
    let key_path = path.join("responses.key");
    std::fs::set_permissions(&key_path, std::fs::Permissions::from_mode(0o644)).unwrap();
    assert!(deployment::response_key(&path).is_err());
    std::fs::set_permissions(&key_path, std::fs::Permissions::from_mode(0o600)).unwrap();
    let original = path.join("original.key");
    std::fs::rename(&key_path, &original).unwrap();
    symlink(&original, &key_path).unwrap();
    assert!(deployment::response_key(&path).is_err());
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    assert!(Config::load(&path).is_err());
}

#[tokio::test]
async fn host_admin_json_bytes_are_independent_of_process_locale() {
    let deployment = TestDeployment::new().await;
    let path = deployment.path.clone();
    deployment.init(true);
    let bootstrap = cli(
        &path,
        &[
            "admin",
            "bootstrap",
            "--tenant-slug",
            "locale",
            "--human-name",
            "Operator",
        ],
        true,
    );
    let tenant = bootstrap["tenant_id"].as_str().unwrap();
    let token = bootstrap["token_id"].as_str().unwrap();
    let mut baseline = None;
    for (lang, messages, all) in [
        ("C", "", ""),
        ("zh_TW.UTF-8", "", ""),
        ("C", "zh-TW", ""),
        ("zh_TW.UTF-8", "en_US.UTF-8", "ja_JP.UTF-8"),
    ] {
        let revoke = |id: &str| {
            Command::new(env!("CARGO_BIN_EXE_ellinden"))
                .arg("--data-dir")
                .arg(&path)
                .args([
                    "--json",
                    "admin",
                    "revoke-token",
                    "--tenant-id",
                    tenant,
                    "--token-id",
                    id,
                ])
                .env("LANG", lang)
                .env("LC_MESSAGES", messages)
                .env("LC_ALL", all)
                .output()
                .unwrap()
        };
        let ok = revoke(token);
        assert_eq!(ok.status.code(), Some(0));
        assert!(ok.stderr.is_empty());
        assert_eq!(
            serde_json::from_slice::<Value>(&ok.stdout).unwrap(),
            serde_json::json!({"token_id": token, "revoked": true})
        );
        let missing = revoke("tok_00000000000000000000000000");
        assert_eq!(missing.status.code(), Some(1));
        assert!(missing.stdout.is_empty());
        let error = String::from_utf8(missing.stderr).unwrap();
        let body: Value = serde_json::from_str(&error).unwrap();
        assert_eq!(body["error"]["code"], "not_found");
        let id: ellinden_protocol::RequestId =
            serde_json::from_value(body["error"]["request_id"].clone()).unwrap();
        assert_eq!(error.matches(id.as_str()).count(), 1);
        let bytes = (ok.stdout, error.replacen(id.as_str(), "<request-id>", 1));
        if let Some(expected) = &baseline {
            assert_eq!(
                &bytes, expected,
                "LANG={lang} LC_MESSAGES={messages} LC_ALL={all}"
            );
        } else {
            baseline = Some(bytes);
        }
    }
}
