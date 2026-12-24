-- ADR-0037: only backups name an original branch.
ALTER TABLE branches ADD COLUMN backup_of TEXT;
CREATE INDEX branch_backups ON branches(tenant_id, repository_id, backup_of, start_commit)
    WHERE state = 'active' AND backup_of IS NOT NULL;
