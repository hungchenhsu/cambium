-- ADR-0037: only backups name an original branch.
ALTER TABLE branches ADD COLUMN backup_of TEXT;
-- When a push was allowed to delete the backup. It may still land, so no longer rely on it.
ALTER TABLE branches ADD COLUMN backup_released_at_ms INTEGER;
CREATE INDEX branch_backups ON branches(tenant_id, repository_id, backup_of, start_commit)
    WHERE state = 'active' AND backup_of IS NOT NULL;
