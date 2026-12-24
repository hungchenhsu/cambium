//! Tenant-scoped metadata, token authorization, and durable operation state.

use async_trait::async_trait;
use ellinden_protocol::{
    Actor, ApiError, ErrorCode, IdentityId, IdentityKind, Principal, RepositoryId, Scope, TenantId,
    TokenId,
};
use serde::{Deserialize, Serialize};

pub mod compaction;
pub mod lifecycle;
pub mod operations;
pub mod postgres;
pub mod sqlite;
pub use postgres::PostgresStore;
pub use sqlite::SqliteStore;

#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    #[error(transparent)]
    Request(#[from] ApiError),
    #[error("metadata storage failed")]
    Database(#[from] sqlx::Error),
    #[error("metadata migration failed")]
    Migration(#[from] sqlx::migrate::MigrateError),
    #[error("invalid stored metadata")]
    Corrupt,
}

impl StoreError {
    pub fn code(&self) -> ErrorCode {
        match self {
            Self::Request(error) => error.code,
            _ => ErrorCode::Internal,
        }
    }

    /// A category for host operators that never includes connection URLs,
    /// credentials or stored values.
    pub fn diagnostic(&self) -> Option<String> {
        let Self::Database(error) = self else {
            return None;
        };
        Some(match error {
            sqlx::Error::Io(error) => format!("connection failed: {:?}", error.kind()),
            sqlx::Error::Tls(_) => "TLS failed".into(),
            sqlx::Error::PoolTimedOut => "timed out waiting for a connection".into(),
            sqlx::Error::Database(error) => match error.code() {
                Some(code) => format!("database error with SQLSTATE {code}"),
                None => "database error".into(),
            },
            sqlx::Error::Protocol(_) => "protocol error".into(),
            sqlx::Error::Configuration(_) => "invalid connection configuration".into(),
            _ => "other storage error".into(),
        })
    }
}

pub type StoreResult<T> = Result<T, StoreError>;

#[derive(Clone, Copy)]
pub struct TokenHash(pub [u8; 32]);

impl std::fmt::Debug for TokenHash {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("TokenHash([redacted])")
    }
}

#[derive(Clone, Debug)]
pub struct TokenSettings {
    pub human_max_lifetime_ms: i64,
    pub agent_max_lifetime_ms: i64,
    pub max_delegation_depth: usize,
}

impl Default for TokenSettings {
    fn default() -> Self {
        Self {
            human_max_lifetime_ms: 30 * 24 * 60 * 60 * 1000,
            agent_max_lifetime_ms: 24 * 60 * 60 * 1000,
            max_delegation_depth: 64,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct IdentityRecord {
    pub tenant_id: TenantId,
    pub id: IdentityId,
    pub kind: IdentityKind,
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub owner_id: Option<IdentityId>,
    pub created_at_ms: i64,
    pub created_by: Actor,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub disabled_at_ms: Option<i64>,
}

#[derive(Clone, Debug)]
pub struct Bootstrap {
    pub tenant_slug: String,
    pub human_name: String,
    pub token_hash: TokenHash,
    pub expires_at_ms: i64,
}

/// Host-only issue of an agent token, creating what it needs (ADR-0035).
#[derive(Clone, Debug)]
pub struct ConnectAgent {
    /// Created when no tenant has this slug.
    pub tenant_slug: String,
    /// The person responsible for the agent. `None` means the tenant's first
    /// enabled human, or `Operator` in a new tenant.
    pub human_name: Option<String>,
    /// Reused when this person already has an agent with this name.
    pub agent_name: String,
    pub token_hash: TokenHash,
    pub scope: Scope,
    pub expires_at_ms: i64,
}

#[derive(Clone, Debug)]
pub struct CreateIdentity {
    pub kind: IdentityKind,
    pub name: String,
    pub owner_id: Option<IdentityId>,
}

#[derive(Clone, Debug)]
pub struct MintToken {
    pub identity_id: IdentityId,
    pub token_hash: TokenHash,
    pub scope: Scope,
    pub repositories: Option<Vec<RepositoryId>>,
    pub expires_at_ms: i64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RepositoryRecord {
    pub tenant_id: TenantId,
    pub id: RepositoryId,
    pub name: String,
    pub default_branch: String,
    pub active_generation: i64,
    pub next_generation: i64,
    pub state: String,
    pub fenced: bool,
    pub created_at_ms: i64,
    pub created_by: Actor,
}

/// The instance that the single-backend configuration describes (ADR-0026).
pub const DEFAULT_INSTANCE: &str = "default";

impl RepositoryRecord {
    pub fn backend_id(&self) -> String {
        format!("{}/{}/g{}", self.tenant_id, self.id, self.active_generation)
    }
}

/// Deployment methods are deliberately named separately from tenant operations.
#[async_trait]
pub trait Store: Send + Sync {
    /// Closes every connection. Later calls fail.
    async fn close(&self);
    async fn deployment_bootstrap(
        &self,
        request: &Bootstrap,
        now_ms: i64,
    ) -> StoreResult<Principal>;
    async fn deployment_authenticate(&self, hash: TokenHash, now_ms: i64)
    -> StoreResult<Principal>;
    async fn deployment_issue_human_token(
        &self,
        tenant: &TenantId,
        request: &MintToken,
        now_ms: i64,
    ) -> StoreResult<Principal>;
    /// Creates whatever is missing of the tenant, the person and the agent, and
    /// issues the agent's token, in one transaction. Host-only.
    async fn deployment_connect_agent(
        &self,
        request: &ConnectAgent,
        now_ms: i64,
    ) -> StoreResult<Principal>;
    async fn create_identity(
        &self,
        principal: &Principal,
        request: &CreateIdentity,
        now_ms: i64,
    ) -> StoreResult<IdentityRecord>;
    async fn get_identity(&self, tenant: &TenantId, id: &IdentityId)
    -> StoreResult<IdentityRecord>;
    async fn mint_token(
        &self,
        principal: &Principal,
        request: &MintToken,
        now_ms: i64,
    ) -> StoreResult<Principal>;
    async fn revoke_token(
        &self,
        principal: &Principal,
        token: &TokenId,
        now_ms: i64,
    ) -> StoreResult<()>;
    async fn disable_identity(
        &self,
        principal: &Principal,
        identity: &IdentityId,
        now_ms: i64,
    ) -> StoreResult<()>;
    /// Reserves a repository whose first generation is on the instance
    /// `default`, as before ADR-0026.
    async fn reserve_repository(
        &self,
        principal: &Principal,
        name: &str,
        default_branch: &str,
        now_ms: i64,
    ) -> StoreResult<RepositoryRecord> {
        self.reserve_repository_on(principal, name, default_branch, DEFAULT_INSTANCE, now_ms)
            .await
    }
    /// Reserves a repository whose first generation is on `instance`
    /// (ADR-0026).
    async fn reserve_repository_on(
        &self,
        principal: &Principal,
        name: &str,
        default_branch: &str,
        instance: &str,
        now_ms: i64,
    ) -> StoreResult<RepositoryRecord>;
    /// The instances that hold a generation that is not deleted, across every
    /// tenant (ADR-0026). Startup refuses a configuration that lacks one.
    async fn deployment_generation_instances(&self) -> StoreResult<Vec<String>>;
    async fn get_repository(
        &self,
        tenant: &TenantId,
        id: &RepositoryId,
    ) -> StoreResult<RepositoryRecord>;
    /// The backend instance that holds a generation (ADR-0026). A generation
    /// keeps its instance for its whole life.
    async fn generation_instance(
        &self,
        tenant: &TenantId,
        id: &RepositoryId,
        generation: i64,
    ) -> StoreResult<String>;
    async fn mark_repository_ready(
        &self,
        principal: &Principal,
        id: &RepositoryId,
        now_ms: i64,
    ) -> StoreResult<()>;
}
