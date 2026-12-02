-- Revert migration 0118 (`runs.rearm_seq`, the count of human interventions
-- a Run's settle checks), so a server built before it starts on this
-- database again. Not a migration: the migrator never runs this file. A
-- second run changes nothing.
--
-- Before running it:
--   1. scale every Scarab server to zero (no server that ran 0118 may run
--      against the database while this runs, or after it);
--   2. back up the database.
-- Then run it, e.g. `psql "$DATABASE_URL" -v ON_ERROR_STOP=1 -f 0118_revert.sql`
-- (so psql exits non-zero when a statement fails).
--
-- What is lost: the counter. Upgrading again starts every Run at 0, which is
-- safe: a writer compares the value it read with the value it commits
-- against, never with a value from before the upgrade.
--
-- To go back further, run 0116_revert.sql next, then the scripts it names.

BEGIN;

SET LOCAL lock_timeout = '5s';

ALTER TABLE runs DROP COLUMN IF EXISTS rearm_seq;

DELETE FROM _sqlx_migrations WHERE version = 118;

COMMIT;
