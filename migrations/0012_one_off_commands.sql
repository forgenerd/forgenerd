-- Commands run once on demand in a one-off container from an app's active image.
-- Pruned to the latest 50 per app.
CREATE TABLE command_runs (
    id TEXT PRIMARY KEY,
    app_id TEXT NOT NULL REFERENCES apps(id) ON DELETE CASCADE,
    command TEXT NOT NULL,                -- Passed to /bin/sh -c
    status TEXT NOT NULL,                 -- 'running' | 'succeeded' | 'failed'
    output TEXT,                          -- Last lines of the command's output
    error TEXT,
    started_at DATETIME NOT NULL DEFAULT CURRENT_TIMESTAMP,
    finished_at DATETIME
);

CREATE INDEX command_runs_app ON command_runs(app_id, started_at);
