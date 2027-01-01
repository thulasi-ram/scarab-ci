-- Revert migration 0189 (`sign_in_reads`), so a server built before it
-- starts on this database again: such a server refuses to start on a database
-- with a migration it does not know. Not a migration: the migrator never runs
-- this file. A second run changes nothing.
--
-- Before running it:
--   1. scale every Scarab server to zero;
--   2. back up the database.
-- Then run it, e.g. `psql "$DATABASE_URL" -v ON_ERROR_STOP=1 -f 0189_revert.sql`
-- (so psql exits non-zero when a statement fails).
--
-- What is kept: the table `sign_in_reads`, which an older server ignores. Dropping
-- it would make the next upgrade choose again, and people have signed in by
-- then, so an install where a role is needed to read would open to everyone.
--
-- Until the next upgrade everyone who signs in can read every org, also where
-- that was off: a server built before 0189 knows no other way.
--
-- To go back further, run 0188_revert.sql next, then the scripts it names.

BEGIN;

SET LOCAL lock_timeout = '5s';

DELETE FROM _sqlx_migrations WHERE version = 189;

COMMIT;
