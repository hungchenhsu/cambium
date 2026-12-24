//! Branch protection and restore share the repository lock and creation receipts.

use std::collections::HashMap;

use ellinden_backend::{RefExpectation, RefRejection, RefUpdate};
use ellinden_protocol::{
    ApiError, BranchId, ErrorCode, IdentityId, IdentityKind, ObjectId, Principal,
};
use ellinden_store::{
    RepositoryRecord,
    lifecycle::{BACKUP_PREFIX, BranchCreation},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::{
    requests::Branch,
    responses::RestoredBranch,
    service::{
        App, Reservation, backend_error, backend_id, internal, not_found, store_error,
        validate_branch,
    },
};

/// Live backups that one repository may hold. One identity may use half of them.
pub(crate) const MAX_BACKUPS: usize = 2000;
/// A live backup of the same commit counts only while it lasts almost as long as a new one:
/// a tenth of the time less, and never more than this.
const REUSE_MS: i64 = 3600 * 1000;
/// How long a push that its hook has allowed is expected to need at most to land.
const PENDING_MS: i64 = 10 * 60 * 1000;

#[derive(Serialize, Deserialize)]
struct Restore {
    expected: Option<ObjectId>,
    backup: Option<BranchCreation>,
}

impl App {
    pub(crate) async fn backup_refs(
        &self,
        repo: &RepositoryRecord,
    ) -> Result<HashMap<String, ObjectId>, ApiError> {
        let id = backend_id(repo)?;
        let snapshot = self
            .backend_for(&id)
            .await?
            .list_refs(&id, &[BACKUP_PREFIX.into(), repo.default_branch.clone()])
            .await
            .map_err(backend_error)?;
        Ok(snapshot
            .refs
            .into_iter()
            .map(|r| (r.name, r.object_id))
            .collect())
    }

    pub(crate) async fn backup_slots(
        &self,
        repo: &RepositoryRecord,
        identity: &IdentityId,
        refs: &HashMap<String, ObjectId>,
    ) -> Result<usize, ApiError> {
        let present = refs.keys().cloned().collect();
        let (all, own) = self
            .store
            .live_backup_count(
                &repo.tenant_id,
                &repo.id,
                identity,
                &present,
                self.clock.now_ms(),
            )
            .await
            .map_err(store_error)?;
        Ok(self
            .max_backups
            .saturating_sub(all)
            .min((self.max_backups / 2).saturating_sub(own)))
    }

    // The caller has already classified a default branch rewrite against its new tip.
    pub(crate) async fn plan_backup(
        &self,
        repo: &RepositoryRecord,
        refs: &HashMap<String, ObjectId>,
        name: &str,
        old: &ObjectId,
    ) -> Result<Option<BranchCreation>, ApiError> {
        let id = backend_id(repo)?;
        if name != repo.default_branch
            && let Some(default) = refs.get(&repo.default_branch)
            && self
                .backend_for(&id)
                .await?
                .is_ancestor(&id, old, default)
                .await
                .map_err(backend_error)?
        {
            // A backup of the default branch's current tip means that a push may be about to
            // move it away from there, so being contained in it protects nothing. A backup
            // that was deleted just now counts too, because that push may still be under way.
            let now = self.clock.now_ms();
            let moving = self
                .store
                .live_backups(&repo.tenant_id, &repo.id, &repo.default_branch, None, now)
                .await
                .map_err(store_error)?
                .iter()
                .any(|b| {
                    let released = b.backup_released_at_ms;
                    b.start_commit == *default
                        && (refs.contains_key(&b.name)
                            || released.is_some_and(|at| now.saturating_sub(at) < PENDING_MS))
                });
            if !moving {
                return Ok(None);
            }
        }
        let existing = self
            .store
            .live_backups(
                &repo.tenant_id,
                &repo.id,
                name,
                Some(old),
                self.clock.now_ms(),
            )
            .await
            .map_err(store_error)?;
        let mut expires_at_ms =
            self.branch_deadline(self.lifecycle.max_ttl_seconds.min(7 * 24 * 3600))?;
        let mut owner_id = None;
        if let Some(owner) = self
            .store
            .branch_owner(&repo.tenant_id, &repo.id, name)
            .await
            .map_err(store_error)?
        {
            if owner.state != "active" {
                return Err(ApiError::new(ErrorCode::RepositoryBusy));
            }
            expires_at_ms = expires_at_ms.min(owner.expires_at_ms);
            owner_id = Some(owner.id);
        }
        let grace = ((expires_at_ms - self.clock.now_ms()) / 10).clamp(0, REUSE_MS);
        if existing.iter().any(|b| {
            refs.get(&b.name) == Some(old)
                && b.expires_at_ms >= expires_at_ms - grace
                // A backup of an earlier branch could not be restored onto this one.
                && (owner_id.is_none() || b.backup_owner_id == owner_id)
        }) {
            return Ok(None);
        }
        let id = BranchId::new();
        Ok(Some(BranchCreation {
            name: format!("{BACKUP_PREFIX}{id}"),
            id,
            repository_id: repo.id.clone(),
            backup_of: Some(name.into()),
            backup_owner_id: owner_id,
            start_commit: old.clone(),
            expires_at_ms,
        }))
    }

    pub(crate) async fn create_backup(
        &self,
        principal: &Principal,
        creation: &BranchCreation,
    ) -> Result<(), ApiError> {
        if !self.backends.all(|c| c.durable_ref_creation) {
            return Err(internal());
        }
        let record = self
            .store
            .reserve_branch(principal, creation, self.clock.now_ms())
            .await
            .map_err(store_error)?;
        if record.state != "creating" || !self.resolve_creation(&record).await? {
            return Err(ApiError::new(ErrorCode::RepositoryBusy));
        }
        if record.expires_at_ms <= self.clock.now_ms() {
            return Err(ApiError::new(ErrorCode::BranchExpired));
        }
        Ok(())
    }

    pub(crate) async fn restore_branch(
        &self,
        principal: &Principal,
        input: &Branch,
        reservation: &Reservation<'_>,
    ) -> Result<Value, ApiError> {
        let repo = self
            .readable_repository(principal, &input.repository_id)
            .await?;
        if repo.fenced {
            return Err(ApiError::new(ErrorCode::RepositoryBusy));
        }
        let source = self
            .store
            .get_branch(&repo.tenant_id, &repo.id, &input.branch_id)
            .await
            .map_err(store_error)?;
        let name = source
            .backup_of
            .as_deref()
            .ok_or_else(|| ApiError::invalid("branch_id", "Expected a backup"))?;
        if validate_branch(name)? != name || source.name != format!("{BACKUP_PREFIX}{}", source.id)
        {
            return Err(internal());
        }
        let id = backend_id(&repo)?;
        let wanted = &source.start_commit;
        if source.state != "active"
            || source.expires_at_ms <= self.clock.now_ms()
            || self.ref_value(&id, &source.name).await?.as_ref() != Some(wanted)
        {
            return Err(not_found());
        }
        self.check_branch_available(&repo, name).await?;
        // A newer ephemeral branch only shares the name, and would take the commits with it
        // when it expires.
        if self
            .store
            .branch_owner(&repo.tenant_id, &repo.id, name)
            .await
            .map_err(store_error)?
            .is_some_and(|b| Some(&b.id) != source.backup_owner_id.as_ref())
        {
            return Err(ApiError::invalid(
                "branch_id",
                "A newer ephemeral branch uses this name. Restore a newer backup, or fetch this one under another name",
            ));
        }
        let success = json!(RestoredBranch {
            name: name.into(),
            commit_id: wanted.clone()
        });
        let current = self.ref_value(&id, name).await?;
        if current.as_ref() == Some(wanted) {
            return Ok(success);
        }
        if let Some(saved) = &reservation.saved {
            let saved: Restore = serde_json::from_value(saved.clone()).map_err(|_| internal())?;
            if current != saved.expected {
                return Err(conflict(name, saved.expected, current));
            }
            // Resolve a lost creation reply before looking for a live duplicate.
            if let Some(plan) = saved.backup
                && let Some(record) = self
                    .store
                    .branch_owner(&repo.tenant_id, &repo.id, &plan.name)
                    .await
                    .map_err(store_error)?
                && record.state == "creating"
            {
                self.resolve_creation(&record).await?;
            }
        }
        let backend = self.backend_for(&id).await?;
        let mut backup = None;
        if let Some(old) = &current
            && !backend
                .is_ancestor(&id, old, wanted)
                .await
                .map_err(backend_error)?
        {
            if name == repo.default_branch && principal.actor.kind != IdentityKind::Human {
                return Err(ApiError::new(ErrorCode::PermissionDenied));
            }
            let refs = self.backup_refs(&repo).await?;
            backup = self.plan_backup(&repo, &refs, name, old).await?;
            if backup.is_some()
                && self
                    .backup_slots(&repo, &principal.actor.identity_id, &refs)
                    .await?
                    == 0
            {
                // Not cached, because a slot can become free.
                return Err(ApiError::new(ErrorCode::RepositoryBusy));
            }
        }
        let plan = Restore {
            expected: current.clone(),
            backup,
        };
        self.save(reservation, &json!(plan)).await?;
        if let Some(creation) = &plan.backup {
            self.create_backup(principal, creation).await?;
        }
        if source.expires_at_ms <= self.clock.now_ms()
            || self.ref_value(&id, &source.name).await?.as_ref() != Some(wanted)
        {
            return Err(not_found());
        }
        let outcomes = backend
            .update_refs(
                &id,
                &[RefUpdate {
                    name: name.into(),
                    expected: current
                        .clone()
                        .map(RefExpectation::At)
                        .unwrap_or(RefExpectation::Absent),
                    new: Some(wanted.clone()),
                }],
            )
            .await
            .map_err(backend_error)?;
        if outcomes.len() != 1 || outcomes[0].name != name {
            return Err(internal());
        }
        match outcomes[0].rejection {
            None => {
                let _ = self
                    .store
                    .record_branch_activity(
                        principal,
                        &repo.id,
                        &[name.to_owned()],
                        self.clock.now_ms(),
                    )
                    .await;
                Ok(success)
            }
            Some(RefRejection::Stale | RefRejection::AlreadyExists) => {
                let actual = self.ref_value(&id, name).await?;
                if actual.as_ref() == Some(wanted) {
                    Ok(success)
                } else {
                    Err(conflict(name, current, actual))
                }
            }
            Some(_) => Err(internal()),
        }
    }
}

fn conflict(name: &str, expected: Option<ObjectId>, actual: Option<ObjectId>) -> ApiError {
    let mut error = ApiError::new(ErrorCode::RefConflict);
    error.details.insert("ref".into(), json!(name));
    if let Some(old) = expected {
        error.details.insert("expected".into(), json!(old));
    }
    if let Some(new) = actual {
        error.details.insert("actual".into(), json!(new));
    }
    error
}
