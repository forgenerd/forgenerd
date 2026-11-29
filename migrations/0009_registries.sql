-- Credentials for private container registries, matched to images by registry host
-- (e.g. ghcr.io, registry.gitlab.com, docker.io). One login per host.
CREATE TABLE registries (
    id TEXT PRIMARY KEY,
    host TEXT NOT NULL UNIQUE,
    username TEXT NOT NULL,
    password_enc TEXT NOT NULL,
    created_at DATETIME NOT NULL DEFAULT CURRENT_TIMESTAMP
);
