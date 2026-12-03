-- Revert migration 0119 (`attempts.exit_code` and
-- `attempts.allowed_failure`, ADR-0088), so a server built before it starts
-- on this database again. Not a migration: the migrator never runs this
-- file. A second run changes nothing.
--
-- Before running it:
--   1. cancel the in-flight Runs whose Pipeline uses `allow_failure` or
--      reads `run.steps`, or let them finish: the older server cannot read
--      their stored Pipeline, so it fails the Steps it would launch for them
--      (as Config);
--   2. scale every Scarab server to zero (no server that ran 0119 may run
--      against the database while this runs, or after it);
--   3. back up the database.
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

ALTER TABLE attempts
    DROP COLUMN IF EXISTS exit_code,
    DROP COLUMN IF EXISTS allowed_failure;

DELETE FROM _sqlx_migrations WHERE version = 119;

COMMIT;
