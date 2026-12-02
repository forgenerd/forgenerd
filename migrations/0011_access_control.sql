-- A custom domain either serves the app (NULL) or 301-redirects to another hostname of
-- the same app, keeping the path and query.
ALTER TABLE domains ADD COLUMN redirect_to TEXT;
-- HTTP basic auth in front of every public hostname of an app, enforced by Caddy.
-- The password is stored only as a bcrypt hash, the one format Caddy accepts.
ALTER TABLE apps ADD COLUMN basic_auth_user TEXT;
ALTER TABLE apps ADD COLUMN basic_auth_hash TEXT;
