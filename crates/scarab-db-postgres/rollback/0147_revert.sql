-- Revert migration 0147 (`plugin_broker_journal.connection`), so a server
-- built before it starts on this database again: such a server refuses to
-- start on a database with a migration it does not know. Not a migration:
-- the migrator never runs this file. A second run changes nothing.
--
-- Which connection each broker call named is lost; the rows stay.
--
-- Before running it:
--   1. scale every Scarab server to zero (no server that ran 0147 may run
--      against the database while this runs, or after it);
--   2. back up the database;
--   3. run 0148_revert.sql first (its index is on this column).
-- Then run it, e.g. `psql "$DATABASE_URL" -v ON_ERROR_STOP=1 -f 0147_revert.sql`
-- (so psql exits non-zero when a statement fails).
--
-- To go back further, run 0146_revert.sql next, then the scripts it names.

BEGIN;

SET LOCAL lock_timeout = '5s';

ALTER TABLE plugin_broker_journal DROP COLUMN IF EXISTS connection;

DELETE FROM _sqlx_migrations WHERE version = 147;

COMMIT;
