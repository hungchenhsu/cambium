use std::{collections::BTreeMap, path::PathBuf, sync::Arc};

use clap::{Parser, Subcommand};
use ellinden_backend::Backend;
use ellinden_backend_enroute::{
    EnrouteBackend,
    hooks::{HookAdapter, HookSigner},
};
use ellinden_protocol::{ApiError, ErrorCode, IdentityId, RequestId, Scope, TenantId, TokenId};
use ellinden_server::{
    backends::{Backends, Connector, Startup},
    connect,
    deployment::{self, Config, MetadataStore},
    git_policy::Policy,
    secrets::{new_token, token_hash},
    service::{App, Clock, SystemClock},
    transport::{PublicState, hook_router, public_router},
};
use ellinden_store::{Bootstrap, ConnectAgent, MintToken, StoreError, compaction::CompactionStore};
use serde_json::{Value, json};
use time::{OffsetDateTime, format_description::well_known::Rfc3339};

// musl's allocator takes one lock for all threads, which made concurrent requests
// up to 14 times slower in the container images (docs/benchmarks.md).
#[cfg(target_env = "musl")]
#[global_allocator]
static ALLOCATOR: mimalloc::MiMalloc = mimalloc::MiMalloc;

/// How often the server retries the checks of an instance it has not reached.
const RETRY_INSTANCES: std::time::Duration = std::time::Duration::from_secs(5);
/// How often the log repeats which instances are still unavailable.
const REMIND_UNAVAILABLE: std::time::Duration = std::time::Duration::from_secs(300);

#[derive(Parser)]
#[command(
    name = "ellinden",
    version,
    about = "Agent-first repository operations over private git storage"
)]
struct Cli {
    #[arg(
        long,
        global = true,
        env = "ELLINDEN_DATA_DIR",
        default_value = ".ellinden"
    )]
    data_dir: PathBuf,
    #[arg(long, global = true)]
    json: bool,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Create private deployment keys, configuration, and an empty metadata store.
    ///
    /// For Postgres, set ELLINDEN_POSTGRES_URL to an empty database's
    /// postgres:// URL. Init saves it in a private file in the data directory.
    Init {
        #[arg(long, value_enum, default_value_t = MetadataStore::Sqlite)]
        metadata_store: MetadataStore,
    },
    /// Start the public API/MCP and private signed-hook listeners.
    Serve,
    /// Host-only tenant, human credential, and revocation administration.
    Admin {
        #[command(subcommand)]
        command: Admin,
    },
}

#[derive(Subcommand)]
enum Admin {
    Bootstrap {
        #[arg(long)]
        tenant_slug: String,
        #[arg(long)]
        human_name: String,
        #[arg(long, default_value_t = 3600)]
        ttl_seconds: u64,
    },
    /// Issue an agent token and print how to connect a client with it.
    ///
    /// Creates the tenant, its first person and the agent if they are missing,
    /// so it is the only command a new deployment needs. Run it again for a new
    /// token; the earlier ones stay valid until they expire or are revoked.
    Connect {
        #[arg(long, default_value = "local")]
        tenant_slug: String,
        /// The person responsible for the agent. Defaults to the tenant's first person.
        #[arg(long)]
        human_name: Option<String>,
        /// Give each agent its own name, so that its commits can be told apart.
        #[arg(long, default_value = "agent")]
        agent_name: String,
        /// repo:read, repo:write, or repo:admin, which can also create and delete repositories.
        #[arg(long, default_value = "repo:admin", value_parser = connect::parse_scope)]
        scope: Scope,
        /// Defaults to the deployment's longest agent lifetime.
        #[arg(long)]
        ttl_seconds: Option<u64>,
        /// The API address that clients use. Defaults to the API port on 127.0.0.1.
        #[arg(long)]
        api_url: Option<String>,
    },
    IssueHumanToken {
        #[arg(long)]
        tenant_id: TenantId,
        #[arg(long)]
        identity_id: IdentityId,
        #[arg(long, default_value_t = 3600)]
        ttl_seconds: u64,
    },
    RevokeToken {
        #[arg(long)]
        tenant_id: TenantId,
        #[arg(long)]
        token_id: TokenId,
    },
    DisableIdentity {
        #[arg(long)]
        tenant_id: TenantId,
        #[arg(long)]
        identity_id: IdentityId,
    },
}

#[tokio::main]
async fn main() {
    let cli = Cli::parse();
    if let Err(error) = run(&cli).await {
        if cli.json {
            let api_error = if let Some(error) = error.downcast_ref::<ApiError>() {
                error.clone()
            } else if let Some(error) = error.downcast_ref::<StoreError>() {
                match error {
                    // Refusals the store wrote itself carry no stored values.
                    StoreError::Request(error) => error.clone(),
                    _ => ApiError::new(error.code()),
                }
            } else {
                ApiError::new(ErrorCode::Internal)
            };
            eprintln!("{}", json!(api_error.response(RequestId::new())));
        } else {
            if let Some(api_error) = error.downcast_ref::<ApiError>()
                && !api_error.details.is_empty()
            {
                eprintln!("ellinden: {error} {}", json!(api_error.details));
            } else {
                match error
                    .downcast_ref::<StoreError>()
                    .and_then(StoreError::diagnostic)
                {
                    Some(diagnostic) => eprintln!("ellinden: {error} ({diagnostic})"),
                    None => eprintln!("ellinden: {error}"),
                }
            }
        }
        std::process::exit(1);
    }
}

async fn run(cli: &Cli) -> deployment::Result<()> {
    if let Command::Init { metadata_store } = cli.command {
        let mut config = Config::default();
        config.metadata.store = metadata_store;
        // Only an environment variable: a command-line argument would expose
        // the password to other local users through the process list.
        let url = match metadata_store {
            MetadataStore::Sqlite => None,
            MetadataStore::Postgres => {
                Some(std::env::var("ELLINDEN_POSTGRES_URL").map_err(|_| {
                    ApiError::invalid(
                        "postgres_url",
                        "Set ELLINDEN_POSTGRES_URL to a postgres:// URL",
                    )
                })?)
            }
        };
        deployment::initialize(&cli.data_dir, &config, url.as_deref()).await?;
        println!(
            "{}",
            json!({"initialized": true, "config": cli.data_dir.join("ellinden.toml")})
        );
        return Ok(());
    }
    let config = Config::load(&cli.data_dir)?;
    // Only the service claims ownership and recovers abandoned running operations.
    let _lock = if matches!(cli.command, Command::Serve) {
        Some(deployment::acquire_process_lock(&cli.data_dir)?)
    } else {
        None
    };
    let deployment_store = deployment::open_store(&cli.data_dir, &config).await?;
    let store = deployment_store.shared();
    let result = run_command(cli, &config, &deployment_store, store).await;
    // Connections that a finished HTTP task still holds must not block exit.
    let _ = tokio::time::timeout(std::time::Duration::from_secs(5), deployment_store.close()).await;
    result
}

async fn run_command(
    cli: &Cli,
    config: &Config,
    deployment_store: &deployment::DeploymentStore,
    store: Arc<dyn CompactionStore>,
) -> deployment::Result<()> {
    match &cli.command {
        Command::Init { .. } => unreachable!(),
        Command::Admin { command } => {
            let now = SystemClock.now_ms();
            let value = match command {
                Admin::Bootstrap {
                    tenant_slug,
                    human_name,
                    ttl_seconds,
                } => {
                    let token = new_token()?;
                    let principal = store
                        .deployment_bootstrap(
                            &Bootstrap {
                                tenant_slug: tenant_slug.clone(),
                                human_name: human_name.clone(),
                                token_hash: token_hash(&token)?,
                                expires_at_ms: expiry(now, *ttl_seconds)?,
                            },
                            now,
                        )
                        .await?;
                    credential(&principal, token)?
                }
                Admin::Connect {
                    tenant_slug,
                    human_name,
                    agent_name,
                    scope,
                    ttl_seconds,
                    api_url,
                } => {
                    let clients = connect::Clients::new(config, api_url.as_deref())?;
                    let token = new_token()?;
                    let lifetime = ttl_seconds.unwrap_or(config.agent_max_lifetime_seconds);
                    let principal = store
                        .deployment_connect_agent(
                            &ConnectAgent {
                                tenant_slug: tenant_slug.clone(),
                                human_name: human_name.clone(),
                                agent_name: agent_name.clone(),
                                token_hash: token_hash(&token)?,
                                scope: *scope,
                                expires_at_ms: expiry(now, lifetime)?,
                            },
                            now,
                        )
                        .await?;
                    let mut value = credential(&principal, token.clone())?;
                    if !cli.json {
                        let guide = clients.guide(tenant_slug, agent_name, &principal, &token)?;
                        print!("{guide}");
                        return Ok(());
                    }
                    // The token exists by now, so a failed lookup must not hide it.
                    if let Ok(agent) = store
                        .get_identity(&principal.tenant_id, &principal.actor.identity_id)
                        .await
                    {
                        value["owner_id"] = json!(agent.owner_id);
                    }
                    value["mcp_url"] = json!(clients.mcp_url);
                    value["git_base_url"] = json!(clients.git_url);
                    value
                }
                Admin::IssueHumanToken {
                    tenant_id,
                    identity_id,
                    ttl_seconds,
                } => {
                    let token = new_token()?;
                    let principal = store
                        .deployment_issue_human_token(
                            tenant_id,
                            &MintToken {
                                identity_id: identity_id.clone(),
                                token_hash: token_hash(&token)?,
                                scope: Scope::TenantAdmin,
                                repositories: None,
                                expires_at_ms: expiry(now, *ttl_seconds)?,
                            },
                            now,
                        )
                        .await?;
                    credential(&principal, token)?
                }
                Admin::RevokeToken {
                    tenant_id,
                    token_id,
                } => {
                    deployment_store
                        .revoke_token(tenant_id, token_id, now)
                        .await?;
                    json!({"token_id": token_id, "revoked": true})
                }
                Admin::DisableIdentity {
                    tenant_id,
                    identity_id,
                } => {
                    deployment_store
                        .disable_identity(tenant_id, identity_id, now)
                        .await?;
                    json!({"identity_id": identity_id, "disabled": true})
                }
            };
            println!("{value}");
        }
        Command::Serve => {
            let key = deployment::response_key(&cli.data_dir)?;
            let instances = config.instances()?;
            let mut keys = config.verifying_keys(&cli.data_dir)?;
            let clock = Arc::new(SystemClock);
            let copies = Arc::new(ellinden_server::internal_copy::CopyTokens {
                store: store.clone(),
                clock: clock.clone(),
            });
            let mut connectors = BTreeMap::new();
            let mut public_git_urls = BTreeMap::new();
            for (name, instance) in &instances {
                let (endpoint, git_url, copies) = (
                    instance.endpoint.clone(),
                    instance.git_url.clone(),
                    copies.clone(),
                );
                let connector: Connector = Arc::new(move || {
                    let (endpoint, git_url, copies) =
                        (endpoint.clone(), git_url.clone(), copies.clone());
                    Box::pin(async move {
                        let backend =
                            EnrouteBackend::connect(&endpoint, &git_url, Some(copies)).await?;
                        Ok(Arc::new(backend) as Arc<dyn Backend>)
                    })
                });
                connectors.insert(name.clone(), connector);
                public_git_urls.insert(name.clone(), instance.public_git_url.clone());
            }
            // An instance that cannot be reached does not stop the server; one
            // that answers and fails a check does (ADR-0026).
            let (backends, report) = Backends::connect(connectors).await?;
            for (name, state) in &report {
                if matches!(state, Startup::Unreachable) {
                    eprintln!(
                        "ellinden: WARNING: backend instance {name} cannot be reached; its repositories answer backend_unavailable and its hooks are refused until it passes its checks, which are retried every {} seconds",
                        RETRY_INSTANCES.as_secs()
                    );
                }
            }
            let mut app = App::with_backends(store, backends, clock, &key, public_git_urls);
            app.new_repositories = config.new_repositories().to_owned();
            app.lifecycle = config.branches.clone();
            app.compaction = config.compaction.clone();
            let app = Arc::new(app);
            app.check_instances_configured().await?;
            let signers = instances
                .keys()
                .map(|name| HookSigner {
                    keys: keys.remove(name).unwrap_or_default(),
                    policy: Arc::new(Policy::for_instance(app.clone(), name)),
                })
                .collect();
            let hooks = Arc::new(HookAdapter::with_signers(signers, &config.hook_endpoint)?);
            let hook_listener = tokio::net::TcpListener::bind(config.hooks_listen).await?;
            let public_listener = tokio::net::TcpListener::bind(config.api_listen).await?;
            app.recover_at_startup().await?;
            let retry_app = app.clone();
            let retries = tokio::spawn(async move {
                let mut interval = tokio::time::interval(RETRY_INSTANCES);
                let mut reminded = std::time::Instant::now();
                loop {
                    interval.tick().await;
                    retry_app.backends.retry_unavailable().await;
                    // An attempt may outlast the interval; wait a full
                    // interval after it rather than retrying at once.
                    interval.reset();
                    let unavailable = retry_app.backends.unavailable();
                    if !unavailable.is_empty() && reminded.elapsed() >= REMIND_UNAVAILABLE {
                        eprintln!(
                            "ellinden: WARNING: backend instances still unavailable: {}",
                            unavailable.join(", ")
                        );
                        reminded = std::time::Instant::now();
                    }
                }
            });
            let worker_app = app.clone();
            let maintenance_interval_ms = config.maintenance_interval_ms;
            let maintenance = tokio::spawn(async move {
                let mut interval = tokio::time::interval(std::time::Duration::from_millis(
                    maintenance_interval_ms,
                ));
                loop {
                    interval.tick().await;
                    if worker_app
                        .store
                        .deployment_purge_expired_responses(worker_app.clock.now_ms())
                        .await
                        .is_err()
                    {
                        eprintln!("ellinden: expired response cleanup failed; will retry");
                    }
                    if worker_app.run_lifecycle_once().await.is_err() {
                        eprintln!("ellinden: branch lifecycle recovery failed; will retry");
                    }
                    if worker_app.resume_repositories().await.is_err() {
                        eprintln!("ellinden: repository recovery failed; will retry");
                    }
                }
            });
            eprintln!(
                "ellinden: API/MCP listening on {}; private hooks on {}",
                config.api_listen, config.hooks_listen
            );
            let public = axum::serve(
                public_listener,
                public_router(PublicState {
                    app,
                    allowed_origins: config.allowed_origins.clone(),
                }),
            );
            let hooks = axum::serve(hook_listener, hook_router(hooks));
            tokio::select! {
                result = public => result?,
                result = hooks => result?,
                result = tokio::signal::ctrl_c() => result?,
            }
            maintenance.abort();
            retries.abort();
        }
    }
    Ok(())
}

fn expiry(now: i64, seconds: u64) -> deployment::Result<i64> {
    seconds
        .checked_mul(1000)
        .and_then(|value| i64::try_from(value).ok())
        .and_then(|value| now.checked_add(value))
        .filter(|value| *value > now)
        .ok_or_else(|| ApiError::invalid("ttl_seconds", "Expected a positive lifetime").into())
}

fn credential(
    principal: &ellinden_protocol::Principal,
    token: String,
) -> deployment::Result<Value> {
    let expires_at =
        OffsetDateTime::from_unix_timestamp_nanos(i128::from(principal.expires_at_ms) * 1_000_000)?
            .format(&Rfc3339)?;
    Ok(
        json!({"tenant_id": principal.tenant_id, "identity_id": principal.actor.identity_id, "kind": principal.actor.kind, "token_id": principal.token_id, "scope": principal.scope, "expires_at": expires_at, "token": token}),
    )
}
