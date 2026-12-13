-- Revert migration 0141 (`runs_replace_waiting_idx`), so a server built
-- before it starts on this database again: such a server refuses to start on
-- a database with a migration it does not know. Not a migration: the
-- migrator never runs this file. A second run changes nothing.
--
-- Before running it:
--   1. scale every Scarab server to zero (no server that ran 0141 may run
--      against the database while this runs, or after it);
--   2. back up the database.
-- Then run it, e.g. `psql "$DATABASE_URL" -v ON_ERROR_STOP=1 -f 0141_revert.sql`
-- (so psql exits non-zero when a statement fails).
--
-- To go back further, run 0140_revert.sql next, then the scripts it names.

BEGIN;

SET LOCAL lock_timeout = '5s';

DROP INDEX IF EXISTS runs_replace_waiting_idx;

DELETE FROM _sqlx_migrations WHERE version = 141;

COMMIT;
