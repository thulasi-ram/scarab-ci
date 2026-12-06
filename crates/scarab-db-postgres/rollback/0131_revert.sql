-- Revert migration 0131 (`forge_repos.forge_repo_id`, each bound
-- repository's forge id, and the trigger that clears it and the hook when a
-- repository moves to another connection), so a server built before it
-- starts on this database again. Not a migration: the migrator never runs
-- this file. A second run changes nothing.
--
-- Before running it:
--   1. scale every Scarab server to zero (no server that ran 0131 may run
--      against the database while this runs, or after it);
--   2. back up the database.
-- Then run it, e.g. `psql "$DATABASE_URL" -v ON_ERROR_STOP=1 -f 0131_revert.sql`
-- (so psql exits non-zero when a statement fails).
--
-- What changes: the recorded ids, and whether an admin's act read them,
-- are dropped, so a repository deleted and
-- created again on the forge under the same name takes the Project's
-- deliveries again. A repository moved to another connection by a server
-- built before 0.14.0 keeps the hook state of the connection it left. If
-- 0131 runs again later, every id is read again from the forge.
--
-- To go back further, run 0130_revert.sql next, then the scripts it names.

BEGIN;

SET LOCAL lock_timeout = '5s';

DROP TRIGGER IF EXISTS forge_repos_moved ON forge_repos;
DROP FUNCTION IF EXISTS forge_repos_moved();
DROP INDEX IF EXISTS forge_repos_forge_repo_id_idx;
ALTER TABLE forge_repos DROP COLUMN IF EXISTS forge_repo_id,
    DROP COLUMN IF EXISTS forge_repo_id_by_admin;

DELETE FROM _sqlx_migrations WHERE version = 131;

COMMIT;
