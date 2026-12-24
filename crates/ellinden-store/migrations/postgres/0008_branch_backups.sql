-- A full Git ref can exceed the B-tree tuple limit.
ALTER TABLE branches ADD COLUMN backup_of TEXT COLLATE "C";
CREATE INDEX branch_backups ON branches USING hash ((ARRAY[tenant_id, repository_id, backup_of]))
    WHERE state = 'active' AND backup_of IS NOT NULL;
