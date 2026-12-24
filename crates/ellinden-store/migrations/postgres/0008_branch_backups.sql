-- A full Git ref can exceed the B-tree tuple limit.
ALTER TABLE branches ADD COLUMN backup_of TEXT COLLATE "C";
-- The ephemeral branch that had the name, if any. A later one is another branch.
ALTER TABLE branches ADD COLUMN backup_owner_id TEXT COLLATE "C";
-- When a push was allowed to delete the backup. It may still land, so no longer rely on it.
ALTER TABLE branches ADD COLUMN backup_released_at_ms BIGINT;
CREATE INDEX branch_backups ON branches USING hash ((ARRAY[tenant_id, repository_id, backup_of]))
    WHERE state = 'active' AND backup_of IS NOT NULL;
