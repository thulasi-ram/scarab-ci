-- Revert migration 0144 (`uploads`), so a server built before it starts on
-- this database again: such a server refuses to start on a database with a
-- migration it does not know. Not a migration: the migrator never runs this
-- file. A second run changes nothing.
--
-- Before running it:
--   1. scale every Scarab server to zero (no server that ran 0144 may run
--      against the database while this runs, or after it);
--   2. back up the database.
-- Then run it, e.g. `psql "$DATABASE_URL" -v ON_ERROR_STOP=1 -f 0144_revert.sql`
-- (so psql exits non-zero when a statement fails).
--
-- What is lost: the Upload rows. Their files stay in object storage under
-- `uploads/` until the bucket's lifecycle rule removes them (2 days). A
-- server before 0144 starts no Run with a file input, so nothing reads them.
--
-- To go back further, run 0143_revert.sql next, then the scripts it names.

BEGIN;

SET LOCAL lock_timeout = '5s';

DROP TABLE IF EXISTS uploads;

DELETE FROM _sqlx_migrations WHERE version = 144;

COMMIT;
