-- Preview environments: a git app deployed per open pull request of a parent app.
-- RESTRICT, not CASCADE: deleting a parent deletes its previews explicitly first, so
-- their containers and volumes are removed too.
ALTER TABLE apps ADD COLUMN preview_of TEXT REFERENCES apps(id) ON DELETE RESTRICT;
ALTER TABLE apps ADD COLUMN pr_number INTEGER;
-- Which kind of git host sent the pull request ('github', 'gitea' or 'gitlab'): the
-- hourly check asks that host's API whether the pull request is still open.
ALTER TABLE apps ADD COLUMN pr_host TEXT;
ALTER TABLE apps ADD COLUMN previews_enabled BOOLEAN NOT NULL DEFAULT 0;
-- Each preview is a full build and container: an app runs at most this many at a time.
ALTER TABLE apps ADD COLUMN max_previews INTEGER NOT NULL DEFAULT 3;
CREATE UNIQUE INDEX apps_preview_pr ON apps(preview_of, pr_number) WHERE preview_of IS NOT NULL;

-- The environment each new preview starts with. Separate from env_vars so a key such
-- as DATABASE_URL can hold a different value for previews than for production.
CREATE TABLE preview_env_vars (
    id TEXT PRIMARY KEY,
    app_id TEXT NOT NULL REFERENCES apps(id) ON DELETE CASCADE,
    key TEXT NOT NULL,
    value_enc TEXT NOT NULL,
    is_secret BOOLEAN NOT NULL DEFAULT 1,
    build BOOLEAN NOT NULL DEFAULT 0,
    UNIQUE(app_id, key)
);
