-- Revert migration 0132 (`runs_tenant_project_key_idx`, the repository runs
-- list's index by the folded Project name), so a server built before it
-- starts on this database again. Not a migration: the migrator never runs
-- this file. A second run changes nothing.
--
-- Before running it:
--   1. scale every Scarab server to zero (no server that ran 0132 may run
--      against the database while this runs, or after it);
--   2. back up the database.
-- Then run it, e.g. `psql "$DATABASE_URL" -v ON_ERROR_STOP=1 -f 0132_revert.sql`
-- (so psql exits non-zero when a statement fails).
--
-- What is lost: nothing but the index. Upgrading again builds it again.
--
-- To go back further, run 0131_revert.sql next, then the scripts it names.

BEGIN;

-- The DROP waits at most 5 seconds for its lock: a server still running
-- against the database holds one, and the script then stops with
-- `canceling statement due to lock timeout` and changes nothing. Scale the
-- servers to zero and run it again.
SET LOCAL lock_timeout = '5s';

DROP INDEX IF EXISTS runs_tenant_project_key_idx;

DELETE FROM _sqlx_migrations WHERE version = 132;

COMMIT;
