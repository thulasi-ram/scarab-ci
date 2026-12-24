-- Revert migration 0165 (`depot_fence_borrows.via_chain` and the row
-- '#complete'), so a server built before it starts on this database again:
-- such a server refuses to start on a database with a migration it does not
-- know. Not a migration: the migrator never runs this file. A second run
-- changes nothing.
--
-- The column and the row stay. Older servers do not read them, and what
-- `scarab-server depot repair-records` wrote there is true for as long as the rows
-- are: without it `depot verify` of a later version would report files at risk
-- that are not.
--
-- An older server does not look for the row '#complete'. So do not give it a
-- dump that was taken while `depot repair-records` ran: with an empty
-- `depot_fence_borrows` it deletes files that are still needed.
--
-- Before running it:
--   1. scale every Scarab server to zero;
--   2. back up the database.
-- Then run it, e.g. `psql "$DATABASE_URL" -v ON_ERROR_STOP=1 -f 0165_revert.sql`
-- (so psql exits non-zero when a statement fails).
--
-- To go back further, run 0164_revert.sql next, then the scripts it names.

BEGIN;

SET LOCAL lock_timeout = '5s';

DELETE FROM _sqlx_migrations WHERE version = 165;

COMMIT;
