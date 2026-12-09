-- Revert migration 0135 (`connection_move` Diagnoses, the `expired`
-- reason, `forge_repos.reach_unproven_from`), so a server built before it
-- starts on this database again. Not a migration: the migrator never runs
-- this file. A second run changes nothing.
--
-- Before running it:
--   1. scale every Scarab server to zero (no server that ran 0135 may run
--      against the database while this runs, or after it);
--   2. back up the database.
-- Then run it, e.g. `psql "$DATABASE_URL" -v ON_ERROR_STOP=1 -f 0135_revert.sql`
-- (so psql exits non-zero when a statement fails).
--
-- What is lost: every move Diagnosis, open and closed, and the mark of a
-- binding an operator moved without reading the forge. A move already
-- applied stays applied (it changed `forge_repos`), and its record stays in
-- the OrgSecurityEventLog.
--
-- To go back further, run 0134_revert.sql next, then the scripts it names.

BEGIN;

SET LOCAL lock_timeout = '5s';

DELETE FROM diagnoses WHERE kind = 'connection_move' OR cleared_because = 'expired';
ALTER TABLE diagnoses DROP CONSTRAINT IF EXISTS diagnoses_cleared_because_check;
ALTER TABLE diagnoses ADD CONSTRAINT diagnoses_cleared_because_check CHECK (cleared_because IN
    ('condition_gone', 'superseded', 'project_disabled', 'project_moved', 'repository_gone'));

-- The 0133 trigger as 0133 made it, before the column it names goes.
CREATE OR REPLACE FUNCTION forge_repos_moved() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    IF NEW.connection_id IS DISTINCT FROM OLD.connection_id THEN
        NEW.hook := NULL;
        NEW.hook_moved_at := NULL;
        NEW.forge_repo_id := NULL;
        NEW.forge_repo_id_by_admin := false;
        NEW.forge_repo_id_unproven := false;
    END IF;
    RETURN NEW;
END $$;
ALTER TABLE forge_repos DROP COLUMN IF EXISTS reach_unproven_from;

DELETE FROM _sqlx_migrations WHERE version = 135;

COMMIT;
