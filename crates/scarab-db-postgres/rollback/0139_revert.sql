-- Revert migration 0139 (`runs.deploy_environment_id`), so a server built
-- before it starts on this database again: such a server refuses to start on
-- a database with a migration it does not know. Not a migration: the
-- migrator never runs this file. A second run changes nothing.
--
-- The recorded Environment ids are lost: going forward again, every Run
-- created before then keeps the Environment it finds by name, as a Run from
-- before 0139 does.
--
-- Before running it:
--   1. scale every Scarab server to zero (no server that ran 0139 may run
--      against the database while this runs, or after it);
--   2. back up the database.
-- Then run it, e.g. `psql "$DATABASE_URL" -v ON_ERROR_STOP=1 -f 0139_revert.sql`
-- (so psql exits non-zero when a statement fails).
--
-- To go back further, run 0138_revert.sql next, then the scripts it names.

BEGIN;

SET LOCAL lock_timeout = '5s';

ALTER TABLE runs DROP COLUMN IF EXISTS deploy_environment_id;

DELETE FROM _sqlx_migrations WHERE version = 139;

COMMIT;
