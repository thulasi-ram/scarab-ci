-- Revert migration 0193 (`sign_ins.client_address`), so a server built before it
-- starts on this database again: such a server refuses to start on a database
-- with a migration it does not know. Not a migration: the migrator never runs
-- this file. A second run changes nothing.
--
-- Before running it:
--   1. scale every Scarab server to zero;
--   2. back up the database.
-- Then run it, e.g. `psql "$DATABASE_URL" -v ON_ERROR_STOP=1 -f 0193_revert.sql`
-- (so psql exits non-zero when a statement fails).
--
-- What is kept: the column with its addresses. An older server writes none, and
-- deletes the rows with their age as before. To erase the addresses now:
--   UPDATE sign_ins SET client_address = NULL WHERE client_address IS NOT NULL;
--
-- To go back further, run 0192_revert.sql next, then the scripts it names.

BEGIN;

SET LOCAL lock_timeout = '5s';

DELETE FROM _sqlx_migrations WHERE version = 193;

COMMIT;
