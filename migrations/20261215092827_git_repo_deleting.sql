-- LOCAL DIVERGENCE (sumit-m/buzz): a repository delete marks its name row
-- while the relay removes the objects, then deletes the row. While marked,
-- the name takes no announcement, and a relay sweep finishes deletes whose
-- object removal failed.
SET LOCAL lock_timeout = '5s';
ALTER TABLE git_repo_names ADD COLUMN deleting_at TIMESTAMPTZ;
