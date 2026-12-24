//! The single authorization and operation path used by HTTP and MCP.

mod history;

use crate::responses as body;
use std::{
    collections::HashMap,
    io::Write as _,
    sync::{Arc, LazyLock, Mutex, Weak, mpsc},
};

use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use ellinden_backend::{
    Backend, BackendError, BackendRepositoryId, CommitRequest, FileChange, FileMode, GitIdentity,
};
use ellinden_protocol::{
    ApiError, ErrorCode, ObjectId, Principal, RepositoryId, RequestId, Scope, TenantId, Warning,
    WarningCode, bytes::decode_pair,
};
use ellinden_store::{
    IdentityRecord, RepositoryRecord, StoreError, TokenHash,
    compaction::CompactionStore,
    operations::{Claim, Completion, OperationKey, ProvenanceClaims, ProvenanceRecord},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};
use time::{OffsetDateTime, format_description::well_known::Rfc3339};
use tokio::sync::{Mutex as AsyncMutex, OwnedMutexGuard};

use crate::{
    objects::{GitObjects, TreeEntry, collisions, validate_path},
    requests::{self, Operation},
    secrets::{ResponseCipher, new_token, token_hash},
};

pub trait Clock: Send + Sync {
    fn now_ms(&self) -> i64;
}
pub struct SystemClock;
impl Clock for SystemClock {
    fn now_ms(&self) -> i64 {
        (OffsetDateTime::now_utc().unix_timestamp_nanos() / 1_000_000) as i64
    }
}

type RepositoryLocks = HashMap<(TenantId, RepositoryId), Weak<AsyncMutex<()>>>;

// A stalled collector must not hold up a commit that has already landed.
static PROVENANCE_LOG: LazyLock<Option<mpsc::SyncSender<String>>> = LazyLock::new(|| {
    let (sender, receiver) = mpsc::sync_channel::<String>(64);
    std::thread::Builder::new()
        .name("provenance-log".into())
        .spawn(move || {
            for line in receiver {
                let _ = writeln!(std::io::stderr().lock(), "{line}");
            }
        })
        .ok()
        .map(|_| sender)
});

fn log_provenance_error(sender: &mpsc::SyncSender<String>, id: &RequestId, error: StoreError) {
    // Display only includes the public classification. Drop the observation if
    // the bounded queue is full or its worker is unavailable.
    let _ = sender.try_send(format!(
        "ellinden: provenance record failed request_id={id} error={error}"
    ));
}

pub struct App {
    pub store: Arc<dyn CompactionStore>,
    pub backends: crate::backends::Backends,
    pub clock: Arc<dyn Clock>,
    pub lifecycle: crate::lifecycle::LifecycleSettings,
    pub max_backups: usize,
    pub compaction: crate::compaction::CompactionSettings,
    cipher: ResponseCipher,
    /// The public Git base URL of each instance, without a trailing slash.
    public_git_urls: std::collections::BTreeMap<String, String>,
    /// The instance that new repositories are created on (ADR-0026).
    pub new_repositories: String,
    locks: Mutex<RepositoryLocks>,
    lifecycle_locks: Mutex<RepositoryLocks>,
}

#[derive(Clone, Debug)]
pub struct Reply {
    pub status: u16,
    pub body: Value,
    pub request_id: RequestId,
    pub replayed: bool,
}

impl Reply {
    pub fn error(error: ApiError, request_id: RequestId) -> Self {
        Self {
            status: error.code.status(),
            body: json!(error.response(request_id.clone())),
            request_id,
            replayed: false,
        }
    }
}

pub(crate) struct Reservation<'a> {
    principal: &'a Principal,
    key: &'a OperationKey,
    run_id: &'a RequestId,
    request_id: &'a RequestId,
    pub(crate) saved: Option<Value>,
}

impl App {
    pub fn new(
        store: Arc<dyn CompactionStore>,
        backend: Arc<dyn Backend>,
        clock: Arc<dyn Clock>,
        response_key: &[u8; 32],
        git_base_url: String,
    ) -> Self {
        Self::with_backends(
            store,
            crate::backends::Backends::single(backend),
            clock,
            response_key,
            [(crate::backends::DEFAULT_INSTANCE.to_owned(), git_base_url)].into(),
        )
    }

    /// An app over named backend instances, with each instance's public Git
    /// base URL (ADR-0026).
    pub fn with_backends(
        store: Arc<dyn CompactionStore>,
        backends: crate::backends::Backends,
        clock: Arc<dyn Clock>,
        response_key: &[u8; 32],
        public_git_urls: std::collections::BTreeMap<String, String>,
    ) -> Self {
        Self {
            store,
            backends,
            clock,
            lifecycle: crate::lifecycle::LifecycleSettings::default(),
            max_backups: crate::backups::MAX_BACKUPS,
            compaction: crate::compaction::CompactionSettings::default(),
            cipher: ResponseCipher::new(response_key),
            public_git_urls: public_git_urls
                .into_iter()
                .map(|(name, url)| (name, url.trim_end_matches('/').to_owned()))
                .collect(),
            new_repositories: crate::backends::DEFAULT_INSTANCE.to_owned(),
            locks: Mutex::new(HashMap::new()),
            lifecycle_locks: Mutex::new(HashMap::new()),
        }
    }

    pub(crate) fn has_public_url(&self, instance: &str) -> bool {
        self.public_git_urls.contains_key(instance)
    }

    pub async fn authenticate(&self, token: &str) -> Result<Principal, ApiError> {
        self.store
            .deployment_authenticate(token_hash(token)?, self.clock.now_ms())
            .await
            .map_err(store_error)
    }

    /// The service owner must hold the deployment lock before calling this.
    /// Never run it concurrently with admitted operations.
    pub async fn recover_at_startup(&self) -> Result<(), ApiError> {
        self.store
            .deployment_recover_operations(self.clock.now_ms())
            .await
            .map_err(store_error)?;
        self.store
            .deployment_recover_compactions(self.clock.now_ms())
            .await
            .map_err(store_error)?;
        self.resume_repositories().await
    }

    /// Finishes interrupted creations and deletions. One repository's failure
    /// does not stop the others: work on an instance that has not passed its
    /// checks waits for a later pass, and any other failure is returned after
    /// every repository has been tried (ADR-0026).
    pub async fn resume_repositories(&self) -> Result<(), ApiError> {
        let mut failure = None;
        for record in self
            .store
            .deployment_pending_repositories()
            .await
            .map_err(store_error)?
        {
            if let Err(error) = self.resume_repository(&record).await
                && !self.waits_for_instance(&record, &error).await
            {
                failure.get_or_insert(error);
            }
        }
        failure.map_or(Ok(()), Err)
    }

    async fn resume_repository(&self, record: &RepositoryRecord) -> Result<(), ApiError> {
        let _lifecycle = self.lifecycle_lock(&record.tenant_id, &record.id).await?;
        let _guard = self.repository_lock(&record.tenant_id, &record.id).await?;
        let record = self
            .store
            .get_repository_including_deleted(&record.tenant_id, &record.id)
            .await
            .map_err(store_error)?;
        match record.state.as_str() {
            "creating" => {
                let id = backend_id(&record)?;
                self.backend_for(&id)
                    .await?
                    .create_repository(&id, &record.default_branch)
                    .await
                    .map_err(backend_error)?;
                self.store
                    .finish_repository_creation(&record.tenant_id, &record.id, self.clock.now_ms())
                    .await
                    .map_err(store_error)?;
            }
            "deleting" => {
                self.delete_generations(&record.tenant_id, &record.id)
                    .await?
            }
            _ => {}
        }
        Ok(())
    }

    /// Cancellation of a connection must not abandon an admitted mutation.
    pub async fn call(
        self: &Arc<Self>,
        token: String,
        name: String,
        input: Value,
        header_key: Option<String>,
    ) -> Reply {
        let app = self.clone();
        let request_id = RequestId::new();
        let task_id = request_id.clone();
        match tokio::spawn(async move {
            app.call_inner(&token, &name, input, header_key, task_id)
                .await
        })
        .await
        {
            Ok(reply) => reply,
            Err(_) => Reply::error(internal(), request_id),
        }
    }

    async fn call_inner(
        &self,
        token: &str,
        name: &str,
        mut input: Value,
        header_key: Option<String>,
        request_id: RequestId,
    ) -> Reply {
        let result = async {
            let principal = self.authenticate(token).await?;
            let object = input
                .as_object_mut()
                .ok_or_else(|| ApiError::invalid("body", "Expected an object"))?;
            let body_key = object
                .remove("idempotency_key")
                .map(|v| {
                    v.as_str()
                        .map(str::to_owned)
                        .ok_or_else(|| ApiError::invalid("idempotency_key", "Expected a string"))
                })
                .transpose()?;
            if header_key.is_some() && body_key.is_some() && header_key != body_key {
                return Err(ApiError::invalid(
                    "idempotency_key",
                    "Header and body keys must match",
                ));
            }
            let operation: Operation =
                serde_json::from_value(json!({"operation": name, "input": input}))
                    .map_err(|e| ApiError::invalid("body", &e.to_string()))?;
            self.authorize(&principal, &operation).await?;
            if !operation.mutating() {
                let body = self.execute(&principal, &operation, None).await?;
                return Ok(Reply {
                    status: 200,
                    body,
                    request_id: request_id.clone(),
                    replayed: false,
                });
            }
            let key = OperationKey {
                key: header_key
                    .or(body_key)
                    .unwrap_or_else(|| request_id.to_string()),
                fingerprint: Sha256::digest(
                    serde_json::to_vec(&("POST", format!("/v1/operations/{name}"), &input))
                        .map_err(|_| internal())?,
                )
                .into(),
            };
            match self
                .store
                .claim_operation(&principal, &key, self.clock.now_ms())
                .await
                .map_err(store_error)?
            {
                Claim::Replay {
                    status,
                    encrypted_response,
                } => {
                    let body =
                        self.cipher
                            .decrypt(&principal, &key, status, &encrypted_response)?;
                    Ok(Reply {
                        status,
                        body,
                        request_id: request_id.clone(),
                        replayed: true,
                    })
                }
                Claim::Run {
                    run_id,
                    reservation,
                } => {
                    let reservation = Reservation {
                        principal: &principal,
                        key: &key,
                        run_id: &run_id,
                        request_id: &request_id,
                        saved: reservation,
                    };
                    let outcome = self
                        .execute(&principal, &operation, Some(reservation))
                        .await;
                    let cacheable = outcome
                        .as_ref()
                        .map_or_else(|e| e.code.cacheable(), |_| true);
                    let mut reply = match outcome {
                        Ok(body) => Reply {
                            status: 200,
                            body,
                            request_id: request_id.clone(),
                            replayed: false,
                        },
                        Err(error) => Reply::error(error, request_id.clone()),
                    };
                    let completion = if cacheable {
                        match self
                            .cipher
                            .encrypt(&principal, &key, reply.status, &reply.body)
                        {
                            Ok(encrypted_response) => Some(Completion {
                                status: reply.status,
                                encrypted_response,
                            }),
                            Err(error) => {
                                reply = Reply::error(error, request_id.clone());
                                None
                            }
                        }
                    } else {
                        None
                    };
                    loop {
                        let saved = self
                            .store
                            .finish_operation(
                                &principal,
                                &key,
                                &run_id,
                                completion.as_ref(),
                                self.clock.now_ms(),
                            )
                            .await;
                        match saved {
                            Ok(()) => break,
                            // Keep the admitted task alive through a temporary database outage.
                            // A process crash is handled by startup recovery instead.
                            Err(StoreError::Database(_)) => {
                                tokio::time::sleep(std::time::Duration::from_secs(1)).await
                            }
                            Err(error) => return Err(store_error(error)),
                        }
                    }
                    Ok(reply)
                }
            }
        }
        .await;
        result.unwrap_or_else(|error| Reply::error(error, request_id))
    }

    pub async fn repository_lock(
        &self,
        tenant: &TenantId,
        repository: &RepositoryId,
    ) -> Result<OwnedMutexGuard<()>, ApiError> {
        let lock = {
            let mut locks = self.locks.lock().map_err(|_| internal())?;
            locks.retain(|_, value| value.strong_count() > 0);
            let entry = locks
                .entry((tenant.clone(), repository.clone()))
                .or_default();
            let lock = entry
                .upgrade()
                .unwrap_or_else(|| Arc::new(AsyncMutex::new(())));
            *entry = Arc::downgrade(&lock);
            lock
        };
        Ok(lock.lock_owned().await)
    }

    pub async fn lifecycle_lock(
        &self,
        tenant: &TenantId,
        repository: &RepositoryId,
    ) -> Result<OwnedMutexGuard<()>, ApiError> {
        let lock = {
            let mut locks = self.lifecycle_locks.lock().map_err(|_| internal())?;
            locks.retain(|_, value| value.strong_count() > 0);
            let entry = locks
                .entry((tenant.clone(), repository.clone()))
                .or_default();
            let lock = entry
                .upgrade()
                .unwrap_or_else(|| Arc::new(AsyncMutex::new(())));
            *entry = Arc::downgrade(&lock);
            lock
        };
        Ok(lock.lock_owned().await)
    }

    pub async fn authorized_repository(
        &self,
        principal: &Principal,
        id: &RepositoryId,
        scope: Scope,
    ) -> Result<RepositoryRecord, ApiError> {
        if !principal.can_see(id) {
            return Err(not_found());
        }
        let repository = self
            .store
            .get_repository(&principal.tenant_id, id)
            .await
            .map_err(store_error)?;
        principal.require(scope)?;
        Ok(repository)
    }

    async fn authorize(
        &self,
        principal: &Principal,
        operation: &Operation,
    ) -> Result<(), ApiError> {
        if let Some(id) = operation.repository() {
            if matches!(operation, Operation::DeleteRepository(_)) {
                if !principal.can_see(id) {
                    return Err(not_found());
                }
                self.store
                    .get_repository_including_deleted(&principal.tenant_id, id)
                    .await
                    .map_err(store_error)?;
                principal.require(operation.scope())?;
            } else {
                self.authorized_repository(principal, id, operation.scope())
                    .await?;
            }
        } else {
            match operation {
                Operation::MintToken(input) => {
                    let request = token_request(input, TokenHash([0; 32]), self.clock.now_ms())?;
                    self.store
                        .check_mint_token(principal, &request, self.clock.now_ms())
                        .await
                        .map_err(store_error)?;
                }
                Operation::GetIdentity(input) | Operation::DisableIdentity(input) => {
                    self.store
                        .get_identity(&principal.tenant_id, &input.identity_id)
                        .await
                        .map_err(store_error)?;
                }
                Operation::RevokeToken(input) => {
                    self.store
                        .token_identity(&principal.tenant_id, &input.token_id)
                        .await
                        .map_err(store_error)?;
                }
                Operation::CreateRepository(_) if principal.repositories.is_some() => {
                    return Err(ApiError::new(ErrorCode::PermissionDenied));
                }
                _ => {}
            }
            principal.require(operation.scope())?;
        }
        Ok(())
    }

    pub(crate) async fn save(
        &self,
        reservation: &Reservation<'_>,
        value: &Value,
    ) -> Result<(), ApiError> {
        self.store
            .reserve_operation(
                reservation.principal,
                reservation.key,
                reservation.run_id,
                value,
                self.clock.now_ms(),
            )
            .await
            .map_err(store_error)
    }

    async fn execute(
        &self,
        principal: &Principal,
        operation: &Operation,
        mut reservation: Option<Reservation<'_>>,
    ) -> Result<Value, ApiError> {
        let lifecycle_repository = match operation {
            Operation::DeleteRepository(input) => Some(&input.repository_id),
            // Manual compaction also expires branches. Serialize it with the
            // worker so an in-flight copy cannot target a replacement owner.
            Operation::RequestCompaction(input) => Some(&input.repository_id),
            _ => None,
        };
        let _lifecycle = match lifecycle_repository {
            Some(id) => Some(self.lifecycle_lock(&principal.tenant_id, id).await?),
            None => None,
        };
        let _guard = if operation.mutating() {
            if let Some(id) = operation.repository() {
                Some(self.repository_lock(&principal.tenant_id, id).await?)
            } else {
                None
            }
        } else {
            None
        };
        let principal = self
            .store
            .revalidate(
                &principal.tenant_id,
                &principal.token_id,
                self.clock.now_ms(),
            )
            .await
            .map_err(store_error)?;
        self.authorize(&principal, operation).await?;
        match operation {
            Operation::CreateRepository(input) => {
                let default_branch = validate_branch(&input.default_branch)?;
                let reservation = reservation.as_mut().ok_or_else(internal)?;
                let record = match &reservation.saved {
                    Some(value) => {
                        let id: RepositoryId =
                            serde_json::from_value(value["repository_id"].clone())
                                .map_err(|_| internal())?;
                        self.store
                            .get_repository(&principal.tenant_id, &id)
                            .await
                            .map_err(store_error)?
                    }
                    None => {
                        // Reserve nothing while the instance cannot take the
                        // repository; a retry may then succeed (ADR-0026).
                        if self.backends.get(&self.new_repositories).is_none() {
                            return Err(ApiError::new(ErrorCode::BackendUnavailable));
                        }
                        let record = self
                            .store
                            .reserve_repository_on(
                                &principal,
                                &input.name,
                                &default_branch,
                                &self.new_repositories,
                                self.clock.now_ms(),
                            )
                            .await
                            .map_err(store_error)?;
                        self.save(reservation, &json!({"repository_id": record.id}))
                            .await?;
                        record
                    }
                };
                let _guard = self
                    .repository_lock(&principal.tenant_id, &record.id)
                    .await?;
                let record = self
                    .store
                    .get_repository(&principal.tenant_id, &record.id)
                    .await
                    .map_err(store_error)?;
                if record.state == "deleting" {
                    return Err(ApiError::new(ErrorCode::RepositoryBusy));
                }
                let id = backend_id(&record)?;
                self.backend_for(&id)
                    .await?
                    .create_repository(&id, &record.default_branch)
                    .await
                    .map_err(backend_error)?;
                self.store
                    .finish_repository_creation(
                        &principal.tenant_id,
                        &record.id,
                        self.clock.now_ms(),
                    )
                    .await
                    .map_err(store_error)?;
                self.repository_body(
                    &self
                        .store
                        .get_repository(&principal.tenant_id, &record.id)
                        .await
                        .map_err(store_error)?,
                )
                .await
                .map(|body| json!(body))
            }
            Operation::GetRepository(input) => {
                let repository = self
                    .authorized_repository(&principal, &input.repository_id, Scope::RepoRead)
                    .await?;
                self.repository_body(&repository)
                    .await
                    .map(|body| json!(body))
            }
            Operation::ListRepositories(input) => self.list_repositories(&principal, input).await,
            Operation::DeleteRepository(input) => {
                let current = self
                    .store
                    .get_repository_including_deleted(&principal.tenant_id, &input.repository_id)
                    .await
                    .map_err(store_error)?;
                if current.state == "deleted" {
                    return Ok(json!(body::DeletedRepository {
                        deleted: true,
                        repository_id: input.repository_id.clone()
                    }));
                }
                self.store
                    .begin_repository_deletion(
                        &principal,
                        &input.repository_id,
                        self.clock.now_ms(),
                    )
                    .await
                    .map_err(store_error)?;
                self.delete_generations(&principal.tenant_id, &input.repository_id)
                    .await?;
                Ok(json!(body::DeletedRepository {
                    deleted: true,
                    repository_id: input.repository_id.clone()
                }))
            }
            Operation::RequestCompaction(input) => {
                let repository = self
                    .readable_repository(&principal, &input.repository_id)
                    .await?;
                self.request_compaction(
                    &principal,
                    &repository,
                    reservation.as_ref().ok_or_else(internal)?,
                )
                .await
            }
            Operation::GetReclamation(input) => {
                let repository = self
                    .readable_repository(&principal, &input.repository_id)
                    .await?;
                self.reclamation_json(&repository, input).await
            }
            Operation::CreateEphemeralBranch(_)
            | Operation::GetBranch(_)
            | Operation::ListBranches(_)
            | Operation::ExtendBranch(_)
            | Operation::PromoteBranch(_)
            | Operation::RestoreBranch(_) => {
                self.execute_branch(&principal, operation, reservation.as_ref())
                    .await
            }
            Operation::WriteChangeset(input) => {
                self.write_changeset(
                    &principal,
                    input,
                    reservation.as_ref().ok_or_else(internal)?,
                )
                .await
            }
            Operation::ReadFile(input) => {
                let repository = self
                    .readable_repository(&principal, &input.repository_id)
                    .await?;
                self.check_branch_available(&repository, &input.revision)
                    .await?;
                let backend_id = backend_id(&repository)?;
                let backend = self.backend_for(&backend_id).await?;
                let objects = GitObjects {
                    backend: backend.as_ref(),
                    repository: &backend_id,
                };
                let revision = objects
                    .resolve(&input.revision)
                    .await
                    .map_err(backend_error)?;
                let path = decode_pair(input.path.as_deref(), input.path_b64.as_deref(), "path")?;
                let (entry, contents) = objects
                    .file(&revision, &path)
                    .await
                    .map_err(backend_error)?;
                Ok(json!(body::FileBody {
                    entry: entry_body(&entry),
                    revision,
                    contents: body::Contents::encode(&contents, input.always_base64),
                }))
            }
            Operation::GetCommitProvenance(input) => {
                let repository = self
                    .readable_repository(&principal, &input.repository_id)
                    .await?;
                let record = self
                    .store
                    .get_commit_provenance(&principal.tenant_id, &repository.id, &input.commit_id)
                    .await
                    .map_err(store_error)?;
                provenance_json(&record)
            }
            Operation::ListCommits(input) => self.list_commits(&principal, input).await,
            Operation::ListTree(input) => self.list_tree(&principal, input).await,
            Operation::Diff(input) => self.diff(&principal, input).await,
            Operation::CreateIdentity(input) => {
                let record = self
                    .store
                    .create_identity(
                        &principal,
                        &ellinden_store::CreateIdentity {
                            kind: input.kind,
                            name: input.name.clone(),
                            owner_id: input.owner_id.clone(),
                        },
                        self.clock.now_ms(),
                    )
                    .await
                    .map_err(store_error)?;
                identity_json(&record)
            }
            Operation::GetIdentity(input) => identity_json(
                &self
                    .store
                    .get_identity(&principal.tenant_id, &input.identity_id)
                    .await
                    .map_err(store_error)?,
            ),
            Operation::MintToken(input) => {
                let secret = new_token()?;
                let request = token_request(input, token_hash(&secret)?, self.clock.now_ms())?;
                let minted = self
                    .store
                    .mint_token(&principal, &request, self.clock.now_ms())
                    .await
                    .map_err(store_error)?;
                Ok(json!(body::TokenBody {
                    token_id: minted.token_id,
                    identity_id: minted.actor.identity_id,
                    kind: minted.actor.kind,
                    scope: minted.scope,
                    expires_at: timestamp(minted.expires_at_ms)?,
                    token: secret,
                    repositories: minted.repositories,
                }))
            }
            Operation::RevokeToken(input) => {
                self.store
                    .revoke_token(&principal, &input.token_id, self.clock.now_ms())
                    .await
                    .map_err(store_error)?;
                Ok(json!(body::RevokedToken {
                    revoked: true,
                    token_id: input.token_id.clone()
                }))
            }
            Operation::DisableIdentity(input) => {
                self.store
                    .disable_identity(&principal, &input.identity_id, self.clock.now_ms())
                    .await
                    .map_err(store_error)?;
                Ok(json!(body::DisabledIdentity {
                    disabled: true,
                    identity_id: input.identity_id.clone()
                }))
            }
        }
    }

    pub async fn delete_generations(
        &self,
        tenant: &TenantId,
        repository: &RepositoryId,
    ) -> Result<(), ApiError> {
        for id in self
            .store
            .generation_ids(tenant, repository)
            .await
            .map_err(store_error)?
        {
            let id = id.try_into().map_err(backend_error)?;
            self.backend_for(&id)
                .await?
                .delete_repository(&id)
                .await
                .map_err(backend_error)?;
        }
        self.store
            .finish_repository_deletion(tenant, repository, self.clock.now_ms())
            .await
            .map_err(store_error)
    }

    pub(crate) async fn readable_repository(
        &self,
        principal: &Principal,
        id: &RepositoryId,
    ) -> Result<RepositoryRecord, ApiError> {
        let repository = self
            .authorized_repository(principal, id, Scope::RepoRead)
            .await?;
        if repository.state != "ready" {
            return Err(ApiError::new(ErrorCode::RepositoryBusy));
        }
        Ok(repository)
    }

    async fn repository_body(
        &self,
        record: &RepositoryRecord,
    ) -> Result<body::RepositoryBody, ApiError> {
        let slug = self
            .store
            .tenant_slug(&record.tenant_id)
            .await
            .map_err(store_error)?;
        // Clients reach a repository at its active generation's instance.
        let instance = self.instance_for(&backend_id(record)?).await?;
        let git_base_url = self
            .public_git_urls
            .get(&instance)
            .ok_or_else(|| ApiError::new(ErrorCode::BackendUnavailable))?;
        Ok(body::RepositoryBody {
            repository_id: record.id.clone(),
            name: record.name.clone(),
            default_branch: record.default_branch.clone(),
            state: record.state.clone(),
            created_at: timestamp(record.created_at_ms)?,
            created_by: record.created_by.clone(),
            git_url: format!("{git_base_url}/{slug}/{}.git", record.name),
        })
    }

    async fn list_repositories(
        &self,
        principal: &Principal,
        input: &requests::ListRepositories,
    ) -> Result<Value, ApiError> {
        check_limit(input.limit)?;
        let mut after = input
            .page_token
            .as_ref()
            .map(|value| decode_cursor::<RepositoryId>(value))
            .transpose()?;
        let mut items = Vec::new();
        loop {
            let rows = self
                .store
                .list_repositories(&principal.tenant_id, after.as_ref(), 1001)
                .await
                .map_err(store_error)?;
            if rows.is_empty() {
                break;
            }
            for row in &rows {
                after = Some(row.id.clone());
                if principal.can_see(&row.id) {
                    items.push(self.repository_body(row).await?);
                    if items.len() > input.limit as usize {
                        break;
                    }
                }
            }
            if items.len() > input.limit as usize || rows.len() < 1001 {
                break;
            }
        }
        let truncated = items.len() > input.limit as usize;
        items.truncate(input.limit as usize);
        let next_page_token = if truncated {
            Some(encode_cursor(
                &items.last().ok_or_else(internal)?.repository_id,
            )?)
        } else {
            None
        };
        Ok(json!(body::RepositoryList {
            repositories: items,
            truncated,
            next_page_token
        }))
    }

    async fn write_changeset(
        &self,
        principal: &Principal,
        input: &requests::WriteChangeset,
        reservation: &Reservation<'_>,
    ) -> Result<Value, ApiError> {
        let repository = self
            .readable_repository(principal, &input.repository_id)
            .await?;
        if repository.fenced {
            return Err(ApiError::new(ErrorCode::RepositoryBusy));
        }
        let backend_id = backend_id(&repository)?;
        let backend = self.backend_for(&backend_id).await?;
        let branch = validate_branch(&input.branch)?;
        let claims = provenance_claims(input.provenance.as_ref())?;
        self.check_branch_available(&repository, &branch).await?;
        let request: CommitRequest = if let Some(saved) = &reservation.saved {
            serde_json::from_value(saved["commit"].clone()).map_err(|_| internal())?
        } else {
            let expected_parent = match &input.expected {
                Some(requests::ExpectedTip::Absent) => None,
                Some(requests::ExpectedTip::At(id)) => Some(id.clone()),
                None => backend
                    .list_refs(&backend_id, std::slice::from_ref(&branch))
                    .await
                    .map_err(backend_error)?
                    .refs
                    .into_iter()
                    .find(|r| r.name == branch)
                    .map(|r| r.object_id),
            };
            let identity = self
                .store
                .get_identity(&principal.tenant_id, &principal.actor.identity_id)
                .await
                .map_err(store_error)?;
            let fallback = GitIdentity {
                name: identity.name,
                email: format!("{}@ellinden.invalid", principal.actor.identity_id),
                timestamp_seconds: self.clock.now_ms().div_euclid(1000),
                utc_offset_seconds: 0,
            };
            let author = input
                .author
                .as_ref()
                .map(git_identity)
                .transpose()?
                .unwrap_or_else(|| fallback.clone());
            let committer = input
                .committer
                .as_ref()
                .map(git_identity)
                .transpose()?
                .unwrap_or(fallback);
            let changes = input
                .changes
                .iter()
                .map(file_change)
                .collect::<Result<Vec<_>, _>>()?;
            if changes.is_empty() {
                return Err(ApiError::invalid(
                    "changes",
                    "At least one change is required",
                ));
            }
            let request = CommitRequest {
                branch: branch.clone(),
                expected_parent,
                message: input.message.clone(),
                author,
                committer,
                changes,
            };
            self.save(reservation, &json!({"commit": request})).await?;
            request
        };
        let result = backend
            .create_commit(&backend_id, &request)
            .await
            .map_err(|error| {
                let mut error = backend_error(error);
                if error.code == ErrorCode::RefConflict {
                    error.details.insert("ref".into(), json!(branch));
                    if let Some(expected) = &request.expected_parent {
                        error.details.insert("expected".into(), json!(expected));
                    }
                }
                error
            })?;
        // Activity is informational and cannot turn an applied write into a failure.
        let _ = self
            .store
            .record_branch_activity(
                principal,
                &repository.id,
                std::slice::from_ref(&branch),
                self.clock.now_ms(),
            )
            .await;
        let objects = GitObjects {
            backend: backend.as_ref(),
            repository: &backend_id,
        };
        // Provenance is recorded after the commit lands and cannot undo it (ADR-0018).
        let recorded = self
            .store
            .record_commit_provenance(
                principal,
                &repository.id,
                &result.commit_id,
                &claims,
                self.clock.now_ms(),
            )
            .await
            .unwrap_or_else(|error| {
                if let Some(sender) = PROVENANCE_LOG.as_ref() {
                    log_provenance_error(sender, reservation.request_id, error);
                }
                false
            });
        // Warning derivation must not turn an applied commit into a cached failure.
        let (path_collision_check_complete, warnings) =
            match objects.tree(&result.commit_id, true).await {
                Ok(entries) => (true, collision_warnings(&entries)),
                Err(_) => (false, Vec::new()),
            };
        Ok(json!(body::ChangesetBody {
            commit_id: result.commit_id,
            tree_id: result.tree_id,
            provenance_recorded: recorded,
            parent_commit_id: result.parent_commit_id,
            path_collision_check_complete,
            warnings
        }))
    }

    async fn list_tree(
        &self,
        principal: &Principal,
        input: &requests::ListTree,
    ) -> Result<Value, ApiError> {
        check_limit(input.limit)?;
        let repository = self
            .readable_repository(principal, &input.repository_id)
            .await?;
        self.check_branch_available(&repository, &input.revision)
            .await?;
        let backend_id = backend_id(&repository)?;
        let backend = self.backend_for(&backend_id).await?;
        let objects = GitObjects {
            backend: backend.as_ref(),
            repository: &backend_id,
        };
        let binding = json!([
            principal.tenant_id,
            input.repository_id,
            input.revision,
            input.recursive
        ]);
        let (revision, offset) = match input.page_token.as_deref() {
            Some(token) => {
                let cursor: TreeCursor = decode_cursor(token)?;
                cursor.check(&binding)?;
                (cursor.first, cursor.offset)
            }
            None => (
                objects
                    .resolve(&input.revision)
                    .await
                    .map_err(backend_error)?,
                0,
            ),
        };
        let entries = objects
            .tree(&revision, input.recursive)
            .await
            .map_err(backend_error)?;
        let (items, next_page_token) = page(
            entries.iter().map(entry_body).collect(),
            offset,
            input.limit,
            TreeCursor {
                binding,
                first: revision.clone(),
                second: None,
                offset,
            },
        )?;
        Ok(json!(body::TreeBody {
            entries: items,
            revision,
            truncated: next_page_token.is_some(),
            next_page_token,
            warnings: collision_warnings(&entries)
        }))
    }

    async fn diff(&self, principal: &Principal, input: &requests::Diff) -> Result<Value, ApiError> {
        check_limit(input.limit)?;
        let repository = self
            .readable_repository(principal, &input.repository_id)
            .await?;
        self.check_branch_available(&repository, &input.from)
            .await?;
        self.check_branch_available(&repository, &input.to).await?;
        let backend_id = backend_id(&repository)?;
        let backend = self.backend_for(&backend_id).await?;
        let objects = GitObjects {
            backend: backend.as_ref(),
            repository: &backend_id,
        };
        let binding = json!([
            principal.tenant_id,
            input.repository_id,
            input.from,
            input.to
        ]);
        let (from, to, offset) = match input.page_token.as_deref() {
            Some(token) => {
                let cursor: TreeCursor = decode_cursor(token)?;
                cursor.check(&binding)?;
                (
                    cursor.first,
                    cursor
                        .second
                        .ok_or_else(|| ApiError::invalid("page_token", "Invalid diff cursor"))?,
                    cursor.offset,
                )
            }
            None => (
                objects.resolve(&input.from).await.map_err(backend_error)?,
                objects.resolve(&input.to).await.map_err(backend_error)?,
                0,
            ),
        };
        let differences = objects.diff(&from, &to).await.map_err(backend_error)?;
        let values = differences
            .iter()
            .map(|item| body::DiffEntry {
                path: body::Path::encode(&item.path),
                old: item.old.as_ref().map(entry_body),
                new: item.new.as_ref().map(entry_body),
            })
            .collect();
        let (entries, next_page_token) = page(
            values,
            offset,
            input.limit,
            TreeCursor {
                binding,
                first: from.clone(),
                second: Some(to.clone()),
                offset,
            },
        )?;
        Ok(json!(body::DiffBody {
            entries,
            from,
            to,
            truncated: next_page_token.is_some(),
            next_page_token
        }))
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct TreeCursor {
    binding: Value,
    first: ObjectId,
    second: Option<ObjectId>,
    offset: usize,
}
impl TreeCursor {
    fn check(&self, expected: &Value) -> Result<(), ApiError> {
        if &self.binding != expected {
            return Err(ApiError::invalid(
                "page_token",
                "Cursor belongs to a different request",
            ));
        }
        Ok(())
    }
}
fn page<T>(
    values: Vec<T>,
    offset: usize,
    limit: u32,
    mut cursor: TreeCursor,
) -> Result<(Vec<T>, Option<String>), ApiError> {
    if offset > values.len() {
        return Err(ApiError::invalid(
            "page_token",
            "Cursor is outside the result",
        ));
    }
    let end = (offset + limit as usize).min(values.len());
    let truncated = end < values.len();
    let next_page_token = if truncated {
        cursor.offset = end;
        Some(encode_cursor(&cursor)?)
    } else {
        None
    };
    Ok((
        values.into_iter().skip(offset).take(end - offset).collect(),
        next_page_token,
    ))
}
pub(crate) fn encode_cursor<T: Serialize>(value: &T) -> Result<String, ApiError> {
    Ok(URL_SAFE_NO_PAD.encode(serde_json::to_vec(value).map_err(|_| internal())?))
}
pub(crate) fn decode_cursor<T: for<'de> Deserialize<'de>>(value: &str) -> Result<T, ApiError> {
    if value.len() > 8192 {
        return Err(ApiError::invalid("page_token", "Cursor is too long"));
    }
    URL_SAFE_NO_PAD
        .decode(value)
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .ok_or_else(|| ApiError::invalid("page_token", "Invalid cursor"))
}
pub(crate) fn check_limit(limit: u32) -> Result<(), ApiError> {
    if !(1..=1000).contains(&limit) {
        return Err(ApiError::invalid("limit", "Expected 1 to 1000"));
    }
    Ok(())
}

pub fn backend_id(repository: &RepositoryRecord) -> Result<BackendRepositoryId, ApiError> {
    repository.backend_id().try_into().map_err(backend_error)
}
pub fn validate_branch(value: &str) -> Result<String, ApiError> {
    let full = if value.starts_with("refs/heads/") {
        value.to_owned()
    } else {
        format!("refs/heads/{value}")
    };
    if value.starts_with("refs/") && !value.starts_with("refs/heads/")
        || full.contains('\u{fffd}')
        || gix_validate::reference::name(full.as_str().into()).is_err()
    {
        return Err(ApiError::invalid(
            "branch",
            "Expected a UTF-8 branch under refs/heads/",
        ));
    }
    Ok(full)
}
fn file_change(input: &requests::FileChange) -> Result<FileChange, ApiError> {
    let (path, path_b64) = match input {
        requests::FileChange::Put { path, path_b64, .. }
        | requests::FileChange::Delete { path, path_b64 } => (path, path_b64),
    };
    let path = decode_pair(path.as_deref(), path_b64.as_deref(), "path")?;
    validate_path(&path).map_err(backend_error)?;
    match input {
        requests::FileChange::Put {
            contents,
            contents_b64,
            mode,
            ..
        } => Ok(FileChange::Put {
            path,
            contents: decode_pair(contents.as_deref(), contents_b64.as_deref(), "contents")?,
            mode: mode.unwrap_or(FileMode::Regular),
        }),
        requests::FileChange::Delete { .. } => Ok(FileChange::Delete { path }),
    }
}
fn git_identity(input: &requests::GitIdentity) -> Result<GitIdentity, ApiError> {
    let parsed = OffsetDateTime::parse(&input.time, &Rfc3339)
        .map_err(|_| ApiError::invalid("time", "Expected an RFC 3339 timestamp"))?;
    if parsed.nanosecond() != 0 {
        return Err(ApiError::invalid(
            "time",
            "Git timestamps have whole-second precision",
        ));
    }
    Ok(GitIdentity {
        name: input.name.clone(),
        email: input.email.clone(),
        timestamp_seconds: parsed.unix_timestamp(),
        utc_offset_seconds: parsed.offset().whole_seconds(),
    })
}
fn token_request(
    input: &requests::MintToken,
    hash: TokenHash,
    now_ms: i64,
) -> Result<ellinden_store::MintToken, ApiError> {
    let millis = i64::try_from(input.ttl_seconds)
        .ok()
        .and_then(|v| v.checked_mul(1000))
        .filter(|v| *v > 0)
        .ok_or_else(|| ApiError::invalid("ttl_seconds", "Expected a positive duration"))?;
    let expires_at_ms = now_ms
        .checked_add(millis)
        .ok_or_else(|| ApiError::invalid("ttl_seconds", "Duration is too large"))?;
    Ok(ellinden_store::MintToken {
        identity_id: input.identity_id.clone(),
        token_hash: hash,
        scope: input.scope,
        repositories: input.repositories.clone(),
        expires_at_ms,
    })
}
fn provenance_claims(input: Option<&requests::Provenance>) -> Result<ProvenanceClaims, ApiError> {
    let check = |field: &str, value: &Option<String>| match value {
        Some(value)
            if value.is_empty()
                || value.len() > 255
                || !value.bytes().all(|b| (b' '..=b'~').contains(&b)) =>
        {
            Err(ApiError::invalid(
                field,
                "Expected 1 to 255 printable ASCII characters",
            ))
        }
        _ => Ok(value.clone()),
    };
    let Some(input) = input else {
        return Ok(ProvenanceClaims::default());
    };
    Ok(ProvenanceClaims {
        model: check("provenance.model", &input.model)?,
        session_id: check("provenance.session_id", &input.session_id)?,
    })
}
fn provenance_json(record: &ProvenanceRecord) -> Result<Value, ApiError> {
    Ok(json!(body::ProvenanceBody {
        commit_id: record.commit_id.clone(),
        recorded_at: timestamp(record.recorded_at_ms)?,
        recorded_by: record.recorded_by.clone(),
        claims: body::Claims {
            model: record.claims.model.clone(),
            session_id: record.claims.session_id.clone()
        }
    }))
}
fn identity_json(record: &IdentityRecord) -> Result<Value, ApiError> {
    Ok(json!(body::IdentityBody {
        identity_id: record.id.clone(),
        kind: record.kind,
        name: record.name.clone(),
        created_at: timestamp(record.created_at_ms)?,
        created_by: record.created_by.clone(),
        owner_id: record.owner_id.clone(),
        disabled_at: record.disabled_at_ms.map(timestamp).transpose()?
    }))
}
pub fn timestamp(milliseconds: i64) -> Result<String, ApiError> {
    OffsetDateTime::from_unix_timestamp_nanos(i128::from(milliseconds) * 1_000_000)
        .map_err(|_| internal())?
        .format(&Rfc3339)
        .map_err(|_| internal())
}
fn entry_body(entry: &TreeEntry) -> body::Entry {
    body::Entry {
        object_id: entry.object_id.clone(),
        mode: format!("{:06o}", entry.mode),
        path: body::Path::encode(&entry.path),
    }
}

fn collision_warnings(entries: &[TreeEntry]) -> Vec<Warning> {
    let groups = collisions(entries);
    if groups.is_empty() {
        return Vec::new();
    }
    let paths: Vec<Vec<_>> = groups
        .into_iter()
        .map(|paths| {
            paths
                .into_iter()
                .map(|path| body::Path::encode(&path))
                .collect()
        })
        .collect();
    let mut details = serde_json::Map::new();
    details.insert("groups".into(), json!(paths));
    vec![Warning::new(WarningCode::PathCollision, details)]
}
pub fn store_error(error: StoreError) -> ApiError {
    match error {
        StoreError::Request(error) => error,
        _ => internal(),
    }
}
pub fn backend_error(error: BackendError) -> ApiError {
    match error {
        BackendError::RepositoryNotFound | BackendError::ObjectNotFound => not_found(),
        BackendError::StaleExpectation { actual } => {
            let mut e = ApiError::new(ErrorCode::RefConflict);
            if let Some(actual) = actual {
                e.details.insert("actual".into(), json!(actual));
            }
            e
        }
        BackendError::InvalidRequest { field, reason } => ApiError::invalid(&field, &reason),
        BackendError::UnsupportedPath { path } => {
            let mut e = ApiError::new(ErrorCode::UnsupportedPath);
            let v = json!(ellinden_protocol::bytes::PathValue::from_bytes(&path));
            e.details = v.as_object().cloned().unwrap_or_default();
            e
        }
        BackendError::TooLarge { limit } => {
            let mut e = ApiError::new(ErrorCode::PayloadTooLarge);
            e.details.insert("limit_bytes".into(), json!(limit));
            e
        }
        BackendError::Contention => ApiError::new(ErrorCode::Contention),
        BackendError::Unavailable => ApiError::new(ErrorCode::BackendUnavailable),
        BackendError::RepositorySealed => ApiError::new(ErrorCode::RepositoryBusy),
        BackendError::Internal => internal(),
    }
}
pub fn internal() -> ApiError {
    ApiError::new(ErrorCode::Internal)
}
pub fn not_found() -> ApiError {
    ApiError::new(ErrorCode::NotFound)
}

#[cfg(test)]
mod provenance_log_tests {
    use super::*;

    #[test]
    fn a_full_log_queue_does_not_block_a_completed_write() {
        let (sender, receiver) = mpsc::sync_channel(1);
        sender.send(String::from("previous failure")).unwrap();
        let (done, completion) = mpsc::channel();
        let producer = std::thread::spawn(move || {
            log_provenance_error(&sender, &RequestId::new(), StoreError::Corrupt);
            done.send(()).unwrap();
        });
        let result = completion.recv_timeout(std::time::Duration::from_secs(3));
        drop(receiver);
        producer.join().unwrap();
        result.expect("a stalled log consumer blocked the producer");
    }
}
