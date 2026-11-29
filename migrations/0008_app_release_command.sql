-- Optional command run once from each newly built image, before its container starts
-- taking traffic (e.g. database migrations). NULL = no release step.
ALTER TABLE apps ADD COLUMN release_command TEXT;
