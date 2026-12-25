-- Revert migration 0173 (`runs.start_key` and `runs.start_request`), so a
-- server built before it starts on this database again: such a server refuses
-- to start on a database with a migration it does not know. Not a migration:
-- the migrator never runs this file. A second run changes nothing.
--
-- What is lost: every Idempotency key. A request sent again with its key,
-- to the older server or after another upgrade, starts a second Run.
--
-- Before running it:
--   1. scale every Scarab server to zero (a server that knows the columns
--      cannot start a Run without them);
--   2. back up the database;
--   3. run 0174_revert.sql.
-- Then run it, e.g. `psql "$DATABASE_URL" -v ON_ERROR_STOP=1 -f 0173_revert.sql`
-- (so psql exits non-zero when a statement fails).
--
-- To go back further, run 0172_revert.sql next, then the scripts it names.

BEGIN;

SET LOCAL lock_timeout = '5s';

ALTER TABLE runs
    DROP COLUMN IF EXISTS start_key,
    DROP COLUMN IF EXISTS start_request;

DELETE FROM _sqlx_migrations WHERE version = 173;

COMMIT;
