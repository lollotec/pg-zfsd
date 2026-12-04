-- pg-zfsd state schema (DESIGN.md §3). SQLite, WAL mode, file mode 0600.
-- Foreign keys are enforced (PRAGMA foreign_keys=ON on every connection). Instance references
-- to templates use the default RESTRICT, so a template still in use can never be deleted; import
-- job history goes with its template.

CREATE TABLE templates (
    id          TEXT PRIMARY KEY,               -- uuid
    name        TEXT NOT NULL,
    status      TEXT NOT NULL CHECK (status IN ('importing','ready','failed','gc')),
    pg_major    INTEGER NOT NULL,
    dataset     TEXT NOT NULL,
    snapshot    TEXT NOT NULL,                  -- <dataset>@ready
    created_at  INTEGER NOT NULL,
    error       TEXT
);
CREATE INDEX templates_name ON templates(name, created_at);

-- The "latest" pointer per template name; flipped atomically when an import completes.
CREATE TABLE template_heads (
    name        TEXT PRIMARY KEY,
    template_id TEXT NOT NULL REFERENCES templates(id)
);

CREATE TABLE instances (
    id                 TEXT PRIMARY KEY,
    name               TEXT NOT NULL UNIQUE,
    template_name      TEXT NOT NULL,
    template_id        TEXT NOT NULL REFERENCES templates(id),
    origin_template_id TEXT NOT NULL REFERENCES templates(id),
    status             TEXT NOT NULL CHECK (status IN
                         ('provisioning','ready','refreshing','stopped','destroying','failed','lost')),
    desired            TEXT NOT NULL DEFAULT 'running' CHECK (desired IN ('running','stopped')),
    port               INTEGER NOT NULL UNIQUE,
    password           TEXT NOT NULL,
    pending_source     TEXT REFERENCES templates(id),  -- target of an in-flight refresh
    restart_attempts   INTEGER NOT NULL DEFAULT 0,
    error              TEXT,
    expires_at         INTEGER,
    created_at         INTEGER NOT NULL
);

CREATE TABLE import_jobs (
    id          TEXT PRIMARY KEY,
    template_id TEXT NOT NULL REFERENCES templates(id) ON DELETE CASCADE,
    source      TEXT NOT NULL,
    status      TEXT NOT NULL CHECK (status IN ('running','succeeded','failed')),
    log_path    TEXT NOT NULL,
    error       TEXT,
    started_at  INTEGER NOT NULL,
    finished_at INTEGER
);
