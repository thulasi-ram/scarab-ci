-- Revert migration 0168 (`step_runs.check_lane`), so a server built before it
-- starts on this database again: such a server refuses to start on a database
-- with a migration it does not know. Not a migration: the migrator never runs
-- this file. A second run changes nothing.
--
-- What is lost: the Check lane of each Step. After another upgrade, a failure
-- in one of those lanes counts as a failure of its Run. The pending
-- `check_lane_changed` messages go too: the older server does not know the
-- kind, so it would count them as pending for good and never post them.
--
-- Before running it:
--   1. scale every Scarab server to zero (a server that knows the column
--      cannot create or claim a Step without it);
--   2. back up the database.
-- Then run it, e.g. `psql "$DATABASE_URL" -v ON_ERROR_STOP=1 -f 0168_revert.sql`
-- (so psql exits non-zero when a statement fails).
--
-- To go back further, run 0167_revert.sql next, then the scripts it names.

BEGIN;

SET LOCAL lock_timeout = '5s';

ALTER TABLE step_runs DROP COLUMN IF EXISTS check_lane;

DELETE FROM outbox
WHERE kind = 'check_lane_changed' AND dispatched_at IS NULL AND dead_lettered_at IS NULL;

DELETE FROM _sqlx_migrations WHERE version = 168;

COMMIT;
