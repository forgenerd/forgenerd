-- Docker resources (containers, volumes, compose project, images) and S3 backup
-- prefixes are named after `resource_name`, fixed at creation. `name` can then be
-- changed freely: it drives the default hostname and the internal network alias.
ALTER TABLE apps ADD COLUMN resource_name TEXT NOT NULL DEFAULT '';
UPDATE apps SET resource_name = name;
CREATE UNIQUE INDEX idx_apps_resource_name ON apps(resource_name);
