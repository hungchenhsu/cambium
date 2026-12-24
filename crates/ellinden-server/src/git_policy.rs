//! Tenant policy for signed backend hooks. Context contains IDs, never credentials.

use std::sync::Arc;

use async_trait::async_trait;
use base64::{Engine as _, engine::general_purpose::STANDARD};
use ellinden_backend::{BackendRepositoryId, git_policy::*};
use ellinden_protocol::{
    ApiError, ErrorCode, IdentityId, IdentityKind, Principal, RepositoryId, Scope, TenantId,
    TokenId,
};
use ellinden_store::lifecycle::BACKUP_PREFIX;
use serde::{Deserialize, Serialize};

use crate::service::{App, backend_id};

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ClientContext {
    tenant_id: TenantId,
    token_id: TokenId,
    identity_id: IdentityId,
    repository_id: RepositoryId,
    backend_id: BackendRepositoryId,
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum Context {
    Client(ClientContext),
    Copy(ellinden_store::compaction::CopyToken),
}

/// Answers the hooks of one backend instance: the instance whose key signed
/// the call (ADR-0026).
pub struct Policy {
    pub app: Arc<App>,
    instance: String,
}

impl Policy {
    /// The policy for the single instance named `default`.
    pub fn new(app: Arc<App>) -> Self {
        Self::for_instance(app, crate::backends::DEFAULT_INSTANCE)
    }

    pub fn for_instance(app: Arc<App>, instance: &str) -> Self {
        Self {
            app,
            instance: instance.to_owned(),
        }
    }

    /// Until an instance's checks pass, every hook call signed by its keys is
    /// refused, and fails closed (ADR-0026).
    fn instance_ready(&self) -> Result<(), GitDenial> {
        match self.app.backends.get(&self.instance) {
            Some(_) => Ok(()),
            None => Err(GitDenial::Unavailable),
        }
    }

    /// A hook may act only on a generation recorded on its signer's instance.
    /// The caller has already checked the token and the repository.
    async fn on_this_instance(&self, repository: &BackendRepositoryId) -> Result<(), GitDenial> {
        let instance = self
            .app
            .instance_for(repository)
            .await
            .map_err(|e| denial(e.code))?;
        if instance != self.instance {
            return Err(GitDenial::NotFound);
        }
        Ok(())
    }

    async fn internal_context(
        &self,
        bytes: &[u8],
        repository: &BackendRepositoryId,
    ) -> Result<bool, GitDenial> {
        if bytes.len() > 8192 {
            return Err(GitDenial::Unauthorized);
        }
        let context: Context =
            serde_json::from_slice(bytes).map_err(|_| GitDenial::Unauthorized)?;
        let Context::Copy(context) = context else {
            return Ok(false);
        };
        let current = self
            .app
            .store
            .revalidate_copy_token(&context.tenant_id, &context.id, self.app.clock.now_ms())
            .await
            .map_err(|e| denial(e.code()))?;
        if current.destination_backend_id != repository.as_str()
            || current.compaction_id != context.compaction_id
            || current.repository_id != context.repository_id
            || current.destination_backend_id != context.destination_backend_id
        {
            return Err(GitDenial::NotFound);
        }
        self.on_this_instance(repository).await?;
        Ok(true)
    }

    async fn context(
        &self,
        bytes: &[u8],
        repository: &BackendRepositoryId,
        scope: Scope,
    ) -> Result<(ClientContext, Principal), GitDenial> {
        if bytes.len() > 8192 {
            return Err(GitDenial::Unauthorized);
        }
        let context: Context =
            serde_json::from_slice(bytes).map_err(|_| GitDenial::Unauthorized)?;
        let Context::Client(context) = context else {
            return Err(GitDenial::Unauthorized);
        };
        if &context.backend_id != repository {
            return Err(GitDenial::NotFound);
        }
        // The context is unsigned bytes the backend echoes back. Bind the
        // generation it names to the repository it authorizes, so a context
        // cannot point one repository's grant at another's generation.
        match crate::backends::generation_of(repository) {
            Some((tenant, id, _)) if tenant == context.tenant_id && id == context.repository_id => {
            }
            _ => return Err(GitDenial::NotFound),
        }
        let principal = self
            .app
            .store
            .revalidate(
                &context.tenant_id,
                &context.token_id,
                self.app.clock.now_ms(),
            )
            .await
            .map_err(|e| denial(e.code()))?;
        if principal.actor.identity_id != context.identity_id {
            return Err(GitDenial::Unauthorized);
        }
        self.app
            .authorized_repository(&principal, &context.repository_id, scope)
            .await
            .map_err(|e| denial(e.code))?;
        self.on_this_instance(repository).await?;
        Ok((context, principal))
    }
}

#[async_trait]
impl GitPolicy for Policy {
    async fn authorize(&self, request: &GitRequest) -> Result<GitGrant, GitDenial> {
        self.instance_ready()?;
        let values: Vec<_> = request
            .headers
            .iter()
            .filter(|(name, _)| name.eq_ignore_ascii_case("authorization"))
            .map(|(_, value)| value.as_slice())
            .collect();
        if values.len() != 1 {
            return Err(GitDenial::Unauthorized);
        }
        let secret = git_credential(values[0])?;
        if secret.starts_with("eli_") {
            let hash = crate::internal_copy::copy_token_hash(&secret)
                .map_err(|_| GitDenial::Unauthorized)?;
            let token = self
                .app
                .store
                .authenticate_copy_token(hash, self.app.clock.now_ms())
                .await
                .map_err(|e| denial(e.code()))?;
            let path = request.path.strip_prefix('/').unwrap_or(&request.path);
            let path = path.strip_suffix(".git").unwrap_or(path);
            if path != token.destination_backend_id {
                return Err(GitDenial::NotFound);
            }
            let repository = token
                .destination_backend_id
                .clone()
                .try_into()
                .map_err(|_| GitDenial::Unavailable)?;
            self.on_this_instance(&repository).await?;
            let actor = format!("copy:{}", token.compaction_id);
            let context =
                serde_json::to_vec(&Context::Copy(token)).map_err(|_| GitDenial::Unavailable)?;
            return Ok(GitGrant {
                repository,
                actor,
                context,
            });
        }
        // Authentication precedes parsing or looking up a repository path.
        let principal = self
            .app
            .authenticate(&secret)
            .await
            .map_err(|e| denial(e.code))?;
        let path = request.path.strip_prefix('/').unwrap_or(&request.path);
        let path = path.strip_suffix(".git").unwrap_or(path);
        let mut parts = path.split('/');
        let (Some(slug), Some(name), None) = (parts.next(), parts.next(), parts.next()) else {
            return Err(GitDenial::NotFound);
        };
        if self
            .app
            .store
            .tenant_slug(&principal.tenant_id)
            .await
            .map_err(|e| denial(e.code()))?
            != slug
        {
            return Err(GitDenial::NotFound);
        }
        let repository = self
            .app
            .store
            .find_repository(&principal.tenant_id, name)
            .await
            .map_err(|e| denial(e.code()))?;
        let scope = match request.operation {
            GitOperation::Read => Scope::RepoRead,
            GitOperation::Write => Scope::RepoWrite,
        };
        principal
            .require_repository(&repository.id, scope)
            .map_err(|e| denial(e.code))?;
        if repository.state != "ready" {
            return Err(GitDenial::NotFound);
        }
        let backend_id = backend_id(&repository).map_err(|_| GitDenial::Unavailable)?;
        self.on_this_instance(&backend_id).await?;
        let context = ClientContext {
            tenant_id: principal.tenant_id,
            token_id: principal.token_id,
            identity_id: principal.actor.identity_id.clone(),
            repository_id: repository.id,
            backend_id: backend_id.clone(),
        };
        Ok(GitGrant {
            repository: backend_id,
            actor: principal.actor.identity_id.to_string(),
            context: serde_json::to_vec(&Context::Client(context))
                .map_err(|_| GitDenial::Unavailable)?,
        })
    }

    async fn visible_refs(
        &self,
        bytes: &[u8],
        repository: &BackendRepositoryId,
        refs: &[String],
    ) -> Result<Vec<String>, GitDenial> {
        self.instance_ready()?;
        if self.internal_context(bytes, repository).await? {
            return Ok(refs.to_vec());
        }
        let (context, _) = self.context(bytes, repository, Scope::RepoRead).await?;
        let blocked = self
            .app
            .store
            .blocked_branch_names(
                &context.tenant_id,
                &context.repository_id,
                self.app.clock.now_ms(),
            )
            .await
            .map_err(|e| denial(e.code()))?;
        Ok(refs
            .iter()
            .filter(|name| !name.starts_with("refs/ellinden/") && !blocked.contains(name))
            .cloned()
            .collect())
    }

    async fn pre_receive(
        &self,
        bytes: &[u8],
        repository: &BackendRepositoryId,
        commands: &[GitCommand],
    ) -> Result<Vec<Option<String>>, GitDenial> {
        self.instance_ready()?;
        if self.internal_context(bytes, repository).await? {
            return Ok(vec![None; commands.len()]);
        }
        let (context, mut principal) = self.context(bytes, repository, Scope::RepoWrite).await?;
        // Internal copies must return before this lock. Serialize backup decisions with restore.
        let guard = if commands.iter().any(|c| {
            destructive_branch(c) || (c.name.starts_with(BACKUP_PREFIX) && c.new.is_none())
        }) {
            let guard = self
                .app
                .repository_lock(&context.tenant_id, &context.repository_id)
                .await
                .map_err(|e| denial(e.code))?;
            principal = self.context(bytes, repository, Scope::RepoWrite).await?.1;
            Some(Arc::new(guard))
        } else {
            None
        };
        let current = self
            .app
            .store
            .get_repository(&principal.tenant_id, &context.repository_id)
            .await
            .map_err(|e| denial(e.code()))?;
        if current.state != "ready"
            || current.fenced
            || backend_id(&current).map_err(|_| GitDenial::Unavailable)? != *repository
        {
            return Ok(vec![
                Some(
                    "Repository generation changed or is busy; retry the push".into()
                );
                commands.len()
            ]);
        }
        let blocked = self
            .app
            .store
            .blocked_branch_names(
                &principal.tenant_id,
                &context.repository_id,
                self.app.clock.now_ms(),
            )
            .await
            .map_err(|e| denial(e.code()))?;
        let human = principal.actor.kind == IdentityKind::Human;
        let mut decisions = vec![None; commands.len()];
        let mut candidates = Vec::new();
        for (index, command) in commands.iter().enumerate() {
            let name = &command.name;
            let reason = if name.contains('\u{fffd}') {
                Some("Use a valid UTF-8 ref name")
            } else if name.starts_with("refs/ellinden/")
                || name.starts_with("refs/ellinden-rescue/")
            {
                Some("Reserved ref namespace. Push to a branch instead")
            } else if blocked.contains(name) {
                Some("Branch unavailable. Use a new name or retry after reclamation")
            } else if name.starts_with(BACKUP_PREFIX) {
                if human
                    && principal.scope.includes(Scope::RepoAdmin)
                    && command.old.is_some()
                    && command.new.is_none()
                {
                    let owner = self
                        .app
                        .store
                        .branch_owner(&current.tenant_id, &current.id, name)
                        .await;
                    if let Ok(Some(b)) = owner
                        && b.backup_of.is_some()
                        && b.state == "active"
                        && b.expires_at_ms > self.app.clock.now_ms()
                        && command.old.as_ref() == Some(&b.start_commit)
                    {
                        // The ref disappears only after this hook and its lock are gone.
                        // Another push must not count on the backup in the meantime.
                        self.app
                            .store
                            .release_backup(&current.tenant_id, &b.id, self.app.clock.now_ms())
                            .await
                            .map_err(|e| denial(e.code()))?;
                        continue;
                    }
                }
                Some("Backups are read-only. Ask a human repo admin to delete a live backup")
            } else if name == &current.default_branch && command.new.is_none() {
                Some("Keep the default branch. Push to another branch")
            } else if !human && name == &current.default_branch && command.force {
                Some("Only a person can rewrite the default branch. Push to another branch")
            } else if !human && name.starts_with("refs/tags/") && command.old.is_some() {
                Some("Only a person can change a tag. Create a new tag")
            } else if !human && !name.starts_with("refs/heads/") && rewrites(command) {
                Some("Only a person can rewrite or delete this ref. It has no backup")
            } else {
                if destructive_branch(command) {
                    candidates.push(index);
                }
                None
            };
            decisions[index] = reason.map(str::to_owned);
        }
        if candidates.is_empty() {
            return Ok(decisions);
        }
        let mut refuse_all = |reason: &str| {
            for index in &candidates {
                decisions[*index] = Some(reason.to_owned());
            }
        };
        // Every check costs the backend a round trip, and the hook has a deadline.
        if candidates.len() > 100 {
            refuse_all("Limit of 100 rewritten or deleted branches per push. Split the push");
            return Ok(decisions);
        }
        let names: Vec<_> = candidates
            .iter()
            .map(|index| commands[*index].name.clone())
            .collect();
        let (Ok(mut refs), Ok(tips)) = (
            self.app.backup_refs(&current).await,
            self.app.ref_values(repository, &names).await,
        ) else {
            refuse_all(BACKUP_FAILED);
            return Ok(decisions);
        };
        let slots = self
            .app
            .backup_slots(&current, &principal.actor.identity_id, &refs)
            .await;
        // Git can land any subset. Do not rely on a ref this push can remove.
        for (command, decision) in commands.iter().zip(&decisions) {
            if decision.is_none() && rewrites(command) {
                refs.remove(&command.name);
            }
        }
        let mut plans = Vec::new();
        for index in candidates {
            let command = &commands[index];
            let old = command.old.as_ref().ok_or(GitDenial::Unavailable)?;
            if tips.get(&command.name) != Some(old) {
                decisions[index] = Some("Cannot confirm the old tip. Fetch and retry".into());
                continue;
            }
            match self
                .app
                .plan_backup(&current, &refs, &command.name, old)
                .await
            {
                Ok(Some(plan)) => plans.push((index, plan)),
                Ok(None) => {}
                Err(_) => decisions[index] = Some(BACKUP_FAILED.into()),
            }
        }
        for (position, (index, plan)) in plans.iter().enumerate() {
            let reason = match slots {
                _ if plans.len() > 20 => "Limit of 20 backups per push. Split the push",
                Err(_) => BACKUP_FAILED,
                Ok(remaining) if position >= remaining => {
                    "Too many live backups. Wait for expiry or ask an admin to delete some"
                }
                Ok(_) => {
                    // Finish even if the backend gives up on this hook call, so that a retry
                    // does not find a half-made backup.
                    let (app, principal, plan, guard) = (
                        self.app.clone(),
                        principal.clone(),
                        plan.clone(),
                        guard.clone(),
                    );
                    let made = tokio::spawn(async move {
                        let _guard = guard;
                        app.create_backup(&principal, &plan).await
                    });
                    if matches!(made.await, Ok(Ok(()))) {
                        continue;
                    }
                    BACKUP_FAILED
                }
            };
            decisions[*index] = Some(reason.into());
        }
        Ok(decisions)
    }

    async fn post_receive(
        &self,
        bytes: &[u8],
        repository: &BackendRepositoryId,
        commands: &[GitCommand],
    ) -> Result<(), GitDenial> {
        self.instance_ready()?;
        if self.internal_context(bytes, repository).await? {
            return Ok(());
        }
        // No lifecycle decision depends on this best-effort notification.
        let (context, principal) = self.context(bytes, repository, Scope::RepoWrite).await?;
        self.app
            .store
            .record_branch_activity(
                &principal,
                &context.repository_id,
                &commands
                    .iter()
                    .map(|command| command.name.clone())
                    .collect::<Vec<_>>(),
                self.app.clock.now_ms(),
            )
            .await
            .map_err(|e| denial(e.code()))?;
        Ok(())
    }
}

const BACKUP_FAILED: &str = "Cannot protect the old tip. Retry the push";

fn destructive_branch(command: &GitCommand) -> bool {
    command.name.starts_with("refs/heads/") && rewrites(command)
}

fn rewrites(command: &GitCommand) -> bool {
    command.old.is_some() && (command.force || command.new.is_none())
}

pub fn bearer(value: &[u8]) -> Result<String, ApiError> {
    let value =
        std::str::from_utf8(value).map_err(|_| ApiError::new(ErrorCode::Unauthenticated))?;
    let (scheme, secret) = value
        .split_once(' ')
        .ok_or_else(|| ApiError::new(ErrorCode::Unauthenticated))?;
    if !scheme.eq_ignore_ascii_case("bearer")
        || secret.is_empty()
        || secret.bytes().any(|byte| byte.is_ascii_whitespace())
    {
        return Err(ApiError::new(ErrorCode::Unauthenticated));
    }
    Ok(secret.to_owned())
}

fn git_credential(value: &[u8]) -> Result<String, GitDenial> {
    if let Ok(secret) = bearer(value) {
        return Ok(secret);
    }
    let value = std::str::from_utf8(value).map_err(|_| GitDenial::Unauthorized)?;
    let (scheme, encoded) = value.split_once(' ').ok_or(GitDenial::Unauthorized)?;
    if !scheme.eq_ignore_ascii_case("basic") {
        return Err(GitDenial::Unauthorized);
    }
    let decoded = STANDARD
        .decode(encoded)
        .map_err(|_| GitDenial::Unauthorized)?;
    let decoded = std::str::from_utf8(&decoded).map_err(|_| GitDenial::Unauthorized)?;
    let (_, secret) = decoded.split_once(':').ok_or(GitDenial::Unauthorized)?;
    Ok(secret.to_owned())
}

fn denial(code: ErrorCode) -> GitDenial {
    match code {
        ErrorCode::Unauthenticated => GitDenial::Unauthorized,
        ErrorCode::PermissionDenied => GitDenial::Forbidden,
        ErrorCode::NotFound => GitDenial::NotFound,
        _ => GitDenial::Unavailable,
    }
}
