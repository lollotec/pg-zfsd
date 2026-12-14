-- An instance's own resource limits (JSON, pgzfs_types::ResourceLimits), over the daemon's
-- [resources] defaults for its template. '{}' means none of its own.
ALTER TABLE instances ADD COLUMN resources TEXT NOT NULL DEFAULT '{}';
