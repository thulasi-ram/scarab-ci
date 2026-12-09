-- Revert migration 0133 (`diagnoses`, `periodic_claims`,
-- `forge_repos.forge_repo_id_unproven`), so a server
-- built before it starts on this database again. Not a migration: the
-- migrator never runs this file. A second run changes nothing.
--
-- Before running it:
--   1. scale every Scarab server to zero (no server that ran 0133 may run
--      against the database while this runs, or after it);
--   2. back up the database.
-- Then run it, e.g. `psql "$DATABASE_URL" -v ON_ERROR_STOP=1 -f 0133_revert.sql`
-- (so psql exits non-zero when a statement fails).
--
-- What is lost: every Diagnosis, open and closed, and the mark on ids a
-- Repair set without comparing the owner (they then read as not read by an
-- admin, as before). A Repair already applied
-- stays applied (it changed `forge_repos`), and its record stays in the
-- OrgSecurityEventLog. An open problem is found again by a server that has
-- this migration.
--
-- To go back further, run 0132_revert.sql next, then the scripts it names.

BEGIN;

SET LOCAL lock_timeout = '5s';

DROP TABLE IF EXISTS periodic_claims;
DROP TABLE IF EXISTS diagnoses;

-- The 0131 trigger as 0131 made it, before the column it names goes.
CREATE OR REPLACE FUNCTION forge_repos_moved() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    IF NEW.connection_id IS DISTINCT FROM OLD.connection_id THEN
        NEW.hook := NULL;
        NEW.hook_moved_at := NULL;
        NEW.forge_repo_id := NULL;
        NEW.forge_repo_id_by_admin := false;
    END IF;
    RETURN NEW;
END $$;
ALTER TABLE forge_repos DROP COLUMN IF EXISTS forge_repo_id_unproven;

DELETE FROM _sqlx_migrations WHERE version = 133;

COMMIT;
