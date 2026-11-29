-- Scheduled commands, run in a one-off container from an app's active image.
CREATE TABLE jobs (
    id TEXT PRIMARY KEY,
    app_id TEXT NOT NULL REFERENCES apps(id) ON DELETE CASCADE,
    command TEXT NOT NULL,                -- Passed to /bin/sh -c
    cron_expr TEXT NOT NULL,              -- 5 fields, UTC
    enabled BOOLEAN NOT NULL DEFAULT 1,
    created_at DATETIME NOT NULL DEFAULT CURRENT_TIMESTAMP
);

CREATE INDEX jobs_app ON jobs(app_id);

-- History of job executions, newest first in the API; pruned to the latest 50 per job.
CREATE TABLE job_runs (
    id TEXT PRIMARY KEY,
    job_id TEXT NOT NULL REFERENCES jobs(id) ON DELETE CASCADE,
    status TEXT NOT NULL,                 -- 'running' | 'succeeded' | 'failed'
    trigger TEXT NOT NULL,                -- 'schedule' | 'manual'
    output TEXT,                          -- Last lines of the command's output
    error TEXT,
    started_at DATETIME NOT NULL DEFAULT CURRENT_TIMESTAMP,
    finished_at DATETIME
);

CREATE INDEX job_runs_job ON job_runs(job_id, started_at);
