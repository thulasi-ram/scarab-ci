-- Revert migration 0157 (`library_cloud_identities`), so a server built before
-- it starts on this database again: such a server refuses to start on a
-- database with a migration it does not know. Not a migration: the migrator
-- never runs this file. A second run changes nothing.
--
-- The cloud identity each org chose for its libraries is lost: after a new
-- upgrade an org admin chooses them again. The grants an install gave stay,
-- where 0095 keeps them.
--
-- Before running it:
--   1. put each library that has a `permissions:` list back to an earlier
--      version without one, or remove it: a server from before 0.26.0
--      refuses every Pipeline that invokes such a library;
--   2. let the Runs that use one finish, or cancel them: an older server
--      fails their Steps;
--   3. scale every Scarab server to zero;
--   4. back up the database.
-- Then run it, e.g. `psql "$DATABASE_URL" -v ON_ERROR_STOP=1 -f 0157_revert.sql`
-- (so psql exits non-zero when a statement fails).
--
-- To go back further, run 0156_revert.sql next, then the scripts it names.

BEGIN;

SET LOCAL lock_timeout = '5s';

DROP TABLE IF EXISTS library_cloud_identities;

DELETE FROM _sqlx_migrations WHERE version = 157;

COMMIT;
