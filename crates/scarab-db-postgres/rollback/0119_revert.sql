-- Revert migration 0119 (`step_runs.allowed_failure` and
-- `attempts.exit_code`, ADR-0088), so a server built before it starts on
-- this database again. Not a migration: the migrator never runs this file.
-- A second run changes nothing.
--
-- Before running it:
--   1. scale every Scarab server to zero (no server that ran 0119 may run
--      against the database while this runs, or after it);
--   2. back up the database.
-- Then run it, e.g. `psql "$DATABASE_URL" -v ON_ERROR_STOP=1 -f 0119_revert.sql`
-- (so psql exits non-zero when a statement fails).
--
-- What is lost: the allowed-failure marks and the recorded exit codes. A
-- Step that was an allowed failure reads as an ordinary failed Step, so a
-- Run still in flight fails on it, and its Skipped dependents are not run
-- again. Settled Runs keep the status they settled with.
--
-- To go back further, run 0118_revert.sql next, then the scripts it names.

BEGIN;

SET LOCAL lock_timeout = '5s';

ALTER TABLE step_runs DROP COLUMN IF EXISTS allowed_failure;
ALTER TABLE attempts DROP COLUMN IF EXISTS exit_code;

DELETE FROM _sqlx_migrations WHERE version = 119;

COMMIT;
