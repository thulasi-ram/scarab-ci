-- Revert migration 0171 (`runs.status_claimed_at`), so a server built before it
-- starts on this database again: such a server refuses to start on a database
-- with a migration it does not know. Not a migration: the migrator never runs
-- this file. A second run changes nothing.
--
-- What is lost: nothing a server cannot find again. After another upgrade the
-- time of a Rerun or Retry made before is read from the Run's journal.
--
-- Before running it:
--   1. scale every Scarab server to zero (a server that knows the column
--      cannot rerun a Step or post a commit status without it);
--   2. back up the database.
-- Then run it, e.g. `psql "$DATABASE_URL" -v ON_ERROR_STOP=1 -f 0171_revert.sql`
-- (so psql exits non-zero when a statement fails).
--
-- To go back further, run 0169_revert.sql next, then the scripts it names.

BEGIN;

SET LOCAL lock_timeout = '5s';

ALTER TABLE runs DROP COLUMN IF EXISTS status_claimed_at;

DELETE FROM _sqlx_migrations WHERE version = 171;

COMMIT;
