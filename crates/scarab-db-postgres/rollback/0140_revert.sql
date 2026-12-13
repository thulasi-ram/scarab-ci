-- Revert migration 0140 (`replace-waiting`: `runs.commit_points`,
-- `runs.arrived_at`, `runs.replaced_while`, `org_environments.replace_waiting_runs`), so a
-- server built before it starts on this database again: such a server
-- refuses to start on a database with a migration it does not know. Not a
-- migration: the migrator never runs this file. A second run changes
-- nothing.
--
-- Runs stored with policy `replace-waiting` read as `queue` on the older
-- server. Where a replaced Run was stopped, and each Environment's setting,
-- are lost.
--
-- Before running it:
--   1. scale every Scarab server to zero (no server that ran 0140 may run
--      against the database while this runs, or after it);
--   2. back up the database.
-- Then run it, e.g. `psql "$DATABASE_URL" -v ON_ERROR_STOP=1 -f 0140_revert.sql`
-- (so psql exits non-zero when a statement fails).
--
-- To go back further, run 0139_revert.sql next, then the scripts it names.

BEGIN;

SET LOCAL lock_timeout = '5s';

ALTER TABLE runs DROP COLUMN IF EXISTS commit_points;
ALTER TABLE runs DROP COLUMN IF EXISTS arrived_at;
ALTER TABLE runs DROP COLUMN IF EXISTS replaced_while;
ALTER TABLE org_environments DROP COLUMN IF EXISTS replace_waiting_runs;

DELETE FROM _sqlx_migrations WHERE version = 140;

COMMIT;
