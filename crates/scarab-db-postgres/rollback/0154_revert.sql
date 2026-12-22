-- Revert migration 0154 (the values of `depot_packs.dedup_scope` for packs
-- committed before 0153), so a server built before it starts on this
-- database again: such a server refuses to start on a database with a
-- migration it does not know. Not a migration: the migrator never runs this
-- file. A second run changes nothing.
--
-- The values stay: they are right, and 0153_revert.sql drops the column.
--
-- Before running it:
--   1. scale every Scarab server and the Data Depot to zero;
--   2. back up the database;
--   3. run 0155_revert.sql first, if 0155 was applied.
-- Then run it, e.g. `psql "$DATABASE_URL" -v ON_ERROR_STOP=1 -f 0154_revert.sql`
-- (so psql exits non-zero when a statement fails).
--
-- To go back further, run 0153_revert.sql next, then the scripts it names.

BEGIN;

SET LOCAL lock_timeout = '5s';

DELETE FROM _sqlx_migrations WHERE version = 154;

COMMIT;
