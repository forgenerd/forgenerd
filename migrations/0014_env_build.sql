-- Environment variables also passed to git app builds (Docker build args or Railpack
-- build secrets), for values a framework bakes in at build time.
ALTER TABLE env_vars ADD COLUMN build BOOLEAN NOT NULL DEFAULT 0;
