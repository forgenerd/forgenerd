-- Directory inside a git app's repository to build from (monorepos); NULL = the root.
ALTER TABLE apps ADD COLUMN build_dir TEXT;
