use super::*;
use crate::lifecycle::{BACKUP_PREFIX, BranchCreation, BranchRecord, LifecycleStore};
use ellinden_protocol::{BranchId, IdentityId, ObjectId};

fn branch(row: &PgRow) -> StoreResult<BranchRecord> {
    Ok(BranchRecord {
        tenant_id: parse(row.try_get("tenant_id")?)?,
        id: parse(row.try_get("id")?)?,
        repository_id: parse(row.try_get("repository_id")?)?,
        name: row.try_get("name")?,
        backup_of: row.try_get("backup_of")?,
        backup_owner_id: row
            .try_get::<Option<String>, _>("backup_owner_id")?
            .map(parse)
            .transpose()?,
        backup_released_at_ms: row.try_get("backup_released_at_ms")?,
        start_commit: parse(row.try_get("start_commit")?)?,
        creation_backend_id: row.try_get("creation_backend_id")?,
        expires_at_ms: row.try_get("expires_at_ms")?,
        state: row.try_get("state")?,
        created_at_ms: row.try_get("created_at_ms")?,
        created_by: actor(row)?,
        last_activity_at_ms: row.try_get("last_activity_at_ms")?,
    })
}

#[async_trait]
impl LifecycleStore for PostgresStore {
    async fn reserve_branch(
        &self,
        principal: &Principal,
        input: &BranchCreation,
        now_ms: i64,
    ) -> StoreResult<BranchRecord> {
        let mut tx = self.writer.begin().await?;
        let (principal, _) = self
            .resolve(&mut tx, &principal.tenant_id, &principal.token_id, now_ms)
            .await?;
        principal.require_repository(&input.repository_id, Scope::RepoWrite)?;
        let row = sqlx::query(
            "SELECT * FROM repositories WHERE tenant_id = $1 AND id = $2 AND state = 'ready'",
        )
        .bind(principal.tenant_id.as_str())
        .bind(input.repository_id.as_str())
        .fetch_optional(&mut *tx)
        .await?
        .ok_or_else(|| request(ErrorCode::NotFound))?;
        let repo = repository(&row)?;
        if repo.fenced {
            return Err(request(ErrorCode::RepositoryBusy));
        }
        if let Some(row) = sqlx::query("SELECT * FROM branches WHERE tenant_id = $1 AND id = $2")
            .bind(principal.tenant_id.as_str())
            .bind(input.id.as_str())
            .fetch_optional(&mut *tx)
            .await?
        {
            let existing = branch(&row)?;
            if existing.repository_id != input.repository_id
                || existing.name != input.name
                || existing.backup_of != input.backup_of
                || existing.backup_owner_id != input.backup_owner_id
                || existing.start_commit != input.start_commit
            {
                return Err(StoreError::Corrupt);
            }
            return Ok(existing);
        }
        if input.expires_at_ms <= now_ms {
            return Err(request(ErrorCode::BranchExpired));
        }
        // A lost receipt may still activate the first backup. Wait for recovery.
        if let Some(original) = &input.backup_of {
            let pending: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM branches WHERE tenant_id = $1 AND repository_id = $2 AND backup_of = $3 AND start_commit = $4 AND state = 'creating' AND expires_at_ms > $5)")
                .bind(principal.tenant_id.as_str()).bind(repo.id.as_str()).bind(original)
                .bind(input.start_commit.as_str()).bind(now_ms).fetch_one(&mut *tx).await?;
            if pending {
                return Err(request(ErrorCode::RepositoryBusy));
            }
        }
        let backend = format!(
            "{}/{}/g{}",
            principal.tenant_id, repo.id, repo.active_generation
        );
        sqlx::query("INSERT INTO branches (tenant_id, id, repository_id, name, expires_at_ms, state, created_at_ms, created_by, created_by_kind, updated_at_ms, updated_by, updated_by_kind, creation_backend_id, start_commit, backup_of, backup_owner_id) VALUES ($1, $2, $3, $4, $5, 'creating', $6, $7, $8, $9, $10, $11, $12, $13, $14, $15)")
            .bind(principal.tenant_id.as_str()).bind(input.id.as_str()).bind(repo.id.as_str()).bind(&input.name).bind(input.expires_at_ms).bind(now_ms).bind(principal.actor.identity_id.as_str()).bind(kind_name(principal.actor.kind)).bind(now_ms).bind(principal.actor.identity_id.as_str()).bind(kind_name(principal.actor.kind)).bind(&backend).bind(input.start_commit.as_str()).bind(&input.backup_of).bind(input.backup_owner_id.as_ref().map(BranchId::as_str)).execute(&mut *tx).await.map_err(map_unique)?;
        let row = sqlx::query("SELECT * FROM branches WHERE tenant_id = $1 AND id = $2")
            .bind(principal.tenant_id.as_str())
            .bind(input.id.as_str())
            .fetch_one(&mut *tx)
            .await?;
        tx.commit().await?;
        branch(&row)
    }

    async fn finish_branch_creation(
        &self,
        tenant: &TenantId,
        id: &BranchId,
        created: bool,
        now_ms: i64,
    ) -> StoreResult<()> {
        if created {
            sqlx::query("UPDATE branches SET state = 'active', updated_at_ms = $1, updated_by = 'idn_00000000000000000000000000', updated_by_kind = 'system' WHERE tenant_id = $2 AND id = $3 AND state = 'creating'")
                .bind(now_ms).bind(tenant.as_str()).bind(id.as_str()).execute(&self.writer).await?;
        } else {
            sqlx::query(
                "DELETE FROM branches WHERE tenant_id = $1 AND id = $2 AND state = 'creating'",
            )
            .bind(tenant.as_str())
            .bind(id.as_str())
            .execute(&self.writer)
            .await?;
        }
        Ok(())
    }

    async fn get_branch(
        &self,
        tenant: &TenantId,
        repo: &RepositoryId,
        id: &BranchId,
    ) -> StoreResult<BranchRecord> {
        let row = sqlx::query(
            "SELECT * FROM branches WHERE tenant_id = $1 AND repository_id = $2 AND id = $3",
        )
        .bind(tenant.as_str())
        .bind(repo.as_str())
        .bind(id.as_str())
        .fetch_optional(&self.readers)
        .await?
        .ok_or_else(|| request(ErrorCode::NotFound))?;
        branch(&row)
    }

    async fn list_branches(
        &self,
        tenant: &TenantId,
        repo: &RepositoryId,
        after: Option<&BranchId>,
        limit: u32,
    ) -> StoreResult<Vec<BranchRecord>> {
        let rows = sqlx::query("SELECT * FROM branches WHERE tenant_id = $1 AND repository_id = $2 AND id > $3 ORDER BY id LIMIT $4")
            .bind(tenant.as_str()).bind(repo.as_str()).bind(after.map(BranchId::as_str).unwrap_or("")).bind(i64::from(limit.min(1001))).fetch_all(&self.readers).await?;
        rows.iter().map(branch).collect()
    }

    async fn branch_owner(
        &self,
        tenant: &TenantId,
        repo: &RepositoryId,
        name: &str,
    ) -> StoreResult<Option<BranchRecord>> {
        let row = sqlx::query("SELECT * FROM branches WHERE tenant_id = $1 AND repository_id = $2 AND name = $3 AND state IN ('creating', 'active', 'expiring')")
            .bind(tenant.as_str()).bind(repo.as_str()).bind(name).fetch_optional(&self.readers).await?;
        row.as_ref().map(branch).transpose()
    }

    async fn live_backups(
        &self,
        tenant: &TenantId,
        repo: &RepositoryId,
        original: &str,
        commit: Option<&ObjectId>,
        now_ms: i64,
    ) -> StoreResult<Vec<BranchRecord>> {
        let rows = sqlx::query("SELECT * FROM branches WHERE tenant_id = $1 AND repository_id = $2 AND backup_of IS NOT NULL AND ARRAY[tenant_id, repository_id, backup_of] = ARRAY[$1, $2, $3::text] AND state = 'active' AND expires_at_ms > $4 AND ($5::text IS NULL OR (start_commit = $5 AND backup_released_at_ms IS NULL)) ORDER BY id")
            .bind(tenant.as_str()).bind(repo.as_str()).bind(original).bind(now_ms)
            .bind(commit.map(ObjectId::as_str)).fetch_all(&self.readers).await?;
        rows.iter().map(branch).collect()
    }

    async fn release_backup(
        &self,
        tenant: &TenantId,
        id: &BranchId,
        now_ms: i64,
    ) -> StoreResult<()> {
        sqlx::query("UPDATE branches SET backup_released_at_ms = $1 WHERE tenant_id = $2 AND id = $3 AND backup_of IS NOT NULL")
            .bind(now_ms).bind(tenant.as_str()).bind(id.as_str()).execute(&self.writer).await?;
        Ok(())
    }

    async fn live_backup_count(
        &self,
        tenant: &TenantId,
        repo: &RepositoryId,
        identity: &IdentityId,
        present: &HashSet<String>,
        now_ms: i64,
    ) -> StoreResult<(usize, usize)> {
        let rows: Vec<(String, String, String)> = sqlx::query_as("SELECT name, state, created_by FROM branches WHERE tenant_id = $1 AND repository_id = $2 AND backup_of IS NOT NULL AND state IN ('active', 'creating') AND expires_at_ms > $3")
            .bind(tenant.as_str()).bind(repo.as_str()).bind(now_ms).fetch_all(&self.readers).await?;
        let live = || {
            rows.iter()
                .filter(|(name, state, _)| state == "creating" || present.contains(name))
        };
        Ok((
            live().count(),
            live().filter(|(_, _, by)| by == identity.as_str()).count(),
        ))
    }

    async fn change_branch(
        &self,
        principal: &Principal,
        repo: &RepositoryId,
        id: &BranchId,
        expires_at_ms: Option<i64>,
        now_ms: i64,
    ) -> StoreResult<BranchRecord> {
        let mut tx = self.writer.begin().await?;
        let (principal, _) = self
            .resolve(&mut tx, &principal.tenant_id, &principal.token_id, now_ms)
            .await?;
        principal.require_repository(repo, Scope::RepoWrite)?;
        let row = sqlx::query(
            "SELECT * FROM repositories WHERE tenant_id = $1 AND id = $2 AND state = 'ready'",
        )
        .bind(principal.tenant_id.as_str())
        .bind(repo.as_str())
        .fetch_optional(&mut *tx)
        .await?
        .ok_or_else(|| request(ErrorCode::NotFound))?;
        if repository(&row)?.fenced {
            return Err(request(ErrorCode::RepositoryBusy));
        }
        let row = sqlx::query(
            "SELECT * FROM branches WHERE tenant_id = $1 AND repository_id = $2 AND id = $3",
        )
        .bind(principal.tenant_id.as_str())
        .bind(repo.as_str())
        .bind(id.as_str())
        .fetch_optional(&mut *tx)
        .await?
        .ok_or_else(|| request(ErrorCode::NotFound))?;
        let current = branch(&row)?;
        if current.backup_of.is_some() || current.name.starts_with(BACKUP_PREFIX) {
            return Err(invalid(
                "branch_id",
                "A backup cannot be extended or promoted",
            ));
        }
        if current.state == "promoted" && expires_at_ms.is_none() {
            return Ok(current);
        }
        if current.state == "promoted" {
            return Err(invalid("branch_id", "A promoted branch has no TTL"));
        }
        if current.state == "expiring"
            || current.state == "expired"
            || current.expires_at_ms <= now_ms
        {
            return Err(request(ErrorCode::BranchExpired));
        }
        if current.state != "active" {
            return Err(request(ErrorCode::RepositoryBusy));
        }
        let state = if expires_at_ms.is_some() {
            "active"
        } else {
            "promoted"
        };
        let expiry = expires_at_ms
            .unwrap_or(current.expires_at_ms)
            .max(current.expires_at_ms);
        sqlx::query("UPDATE branches SET state = $1, expires_at_ms = $2, updated_at_ms = $3, updated_by = $4, updated_by_kind = $5 WHERE tenant_id = $6 AND id = $7")
            .bind(state).bind(expiry).bind(now_ms).bind(principal.actor.identity_id.as_str()).bind(kind_name(principal.actor.kind)).bind(principal.tenant_id.as_str()).bind(id.as_str()).execute(&mut *tx).await?;
        let row = sqlx::query("SELECT * FROM branches WHERE tenant_id = $1 AND id = $2")
            .bind(principal.tenant_id.as_str())
            .bind(id.as_str())
            .fetch_one(&mut *tx)
            .await?;
        tx.commit().await?;
        branch(&row)
    }

    async fn pending_branches(
        &self,
        tenant: &TenantId,
        repo: &RepositoryId,
        now_ms: i64,
    ) -> StoreResult<Vec<BranchRecord>> {
        let rows = sqlx::query("SELECT * FROM branches WHERE tenant_id = $1 AND repository_id = $2 AND (state IN ('creating', 'expiring') OR (state = 'active' AND expires_at_ms <= $3)) ORDER BY seq")
            .bind(tenant.as_str()).bind(repo.as_str()).bind(now_ms).fetch_all(&self.readers).await?;
        rows.iter().map(branch).collect()
    }

    async fn begin_branch_expiry(
        &self,
        tenant: &TenantId,
        id: &BranchId,
        now_ms: i64,
    ) -> StoreResult<()> {
        sqlx::query("UPDATE branches SET state = 'expiring', updated_at_ms = $1, updated_by = 'idn_00000000000000000000000000', updated_by_kind = 'system' WHERE tenant_id = $2 AND id = $3 AND state = 'active' AND expires_at_ms <= $4")
            .bind(now_ms).bind(tenant.as_str()).bind(id.as_str()).bind(now_ms).execute(&self.writer).await?;
        Ok(())
    }

    async fn finish_branch_expiry(
        &self,
        tenant: &TenantId,
        id: &BranchId,
        now_ms: i64,
    ) -> StoreResult<()> {
        let mut tx = self.writer.begin().await?;
        sqlx::query("INSERT INTO expiries (tenant_id, branch_id, repository_id, recorded_at_ms, created_by, created_by_kind, updated_at_ms, updated_by, updated_by_kind) SELECT tenant_id, id, repository_id, $1, 'idn_00000000000000000000000000', 'system', $2, 'idn_00000000000000000000000000', 'system' FROM branches WHERE tenant_id = $3 AND id = $4 AND state = 'expiring' ON CONFLICT (tenant_id, branch_id) DO NOTHING")
            .bind(now_ms).bind(now_ms).bind(tenant.as_str()).bind(id.as_str()).execute(&mut *tx).await?;
        sqlx::query("UPDATE branches SET state = 'expired', updated_at_ms = $1, updated_by = 'idn_00000000000000000000000000', updated_by_kind = 'system' WHERE tenant_id = $2 AND id = $3 AND state = 'expiring'")
            .bind(now_ms).bind(tenant.as_str()).bind(id.as_str()).execute(&mut *tx).await?;
        tx.commit().await?;
        Ok(())
    }

    async fn expired_branch_names(
        &self,
        tenant: &TenantId,
        repo: &RepositoryId,
    ) -> StoreResult<Vec<String>> {
        Ok(sqlx::query_scalar("SELECT DISTINCT b.name FROM branches b JOIN expiries e ON e.tenant_id = b.tenant_id AND e.branch_id = b.id WHERE b.tenant_id = $1 AND b.repository_id = $2 AND e.reclaimed_at_ms IS NULL AND NOT EXISTS(SELECT 1 FROM branches newer WHERE newer.tenant_id = b.tenant_id AND newer.repository_id = b.repository_id AND newer.name = b.name AND newer.seq > b.seq AND newer.state IN ('creating', 'active', 'promoted'))")
            .bind(tenant.as_str()).bind(repo.as_str()).fetch_all(&self.readers).await?)
    }

    async fn deployment_lifecycle_repositories(
        &self,
        now_ms: i64,
    ) -> StoreResult<Vec<RepositoryRecord>> {
        let rows = sqlx::query("SELECT * FROM repositories r WHERE r.state = 'ready' AND (EXISTS(SELECT 1 FROM branches b WHERE b.tenant_id = r.tenant_id AND b.repository_id = r.id AND b.state IN ('creating', 'active', 'expiring')) OR EXISTS(SELECT 1 FROM expiries e WHERE e.tenant_id = r.tenant_id AND e.repository_id = r.id AND e.reclaimed_at_ms IS NULL) OR EXISTS(SELECT 1 FROM compactions c WHERE c.tenant_id = r.tenant_id AND c.repository_id = r.id AND (c.completed_at_ms IS NULL OR r.orphan_sweep_after_ms <= $1)))")
            .bind(now_ms).fetch_all(&self.readers).await?;
        rows.iter().map(repository).collect()
    }
}
