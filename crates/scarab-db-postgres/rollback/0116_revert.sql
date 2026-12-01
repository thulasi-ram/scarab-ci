-- Revert migrations 0116 (`step_runs_pending_gate_idx`) and 0117
-- (`events_gate_failed_idx`), the two indexes of the waiting and rejected
-- gate lists, so a server built before them starts on this database again.
-- Not a migration: the migrator never runs this file. A second run changes
-- nothing.
--
-- Before running it:
--   1. scale every Scarab server to zero (no server that ran 0116 may run
--      against the database while this runs, or after it);
--   2. back up the database.
-- Then run it, e.g. `psql "$DATABASE_URL" -v ON_ERROR_STOP=1 -f 0116_revert.sql`
-- (so psql exits non-zero when a statement fails).
--
-- What is lost: nothing but the two indexes. Upgrading again builds them
-- again.
--
-- To go back further, run 0115_revert.sql next, then the scripts it names.

BEGIN;

-- Each DROP waits at most 5 seconds for its lock: a server still running
-- against the database holds one, and the script then stops with
-- `canceling statement due to lock timeout` and changes nothing. Scale the
-- servers to zero and run it again.
SET LOCAL lock_timeout = '5s';

DROP INDEX IF EXISTS step_runs_pending_gate_idx;
DROP INDEX IF EXISTS events_gate_failed_idx;

DELETE FROM _sqlx_migrations WHERE version IN (116, 117);

COMMIT;
