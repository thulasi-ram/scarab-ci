-- Revert migration 0190 (`principals.removed_at` and `removed_by`), so a server
-- built before it starts on this database again: such a server refuses to start
-- on a database with a migration it does not know. Not a migration: the migrator
-- never runs this file. A second run changes nothing.
--
-- Before running it:
--   1. scale every Scarab server to zero;
--   2. back up the database.
-- Then run it, e.g. `psql "$DATABASE_URL" -v ON_ERROR_STOP=1 -f 0190_revert.sql`
-- (so psql exits non-zero when a statement fails).
--
-- What is kept: both columns, which an older server ignores. The sessions,
-- tokens, roles and passkeys a removal took stay gone, but an older server lets
-- the person sign in again, with no role. To keep them out meanwhile, block them
-- at the login provider. After the next upgrade they are refused again, with
-- whatever they were given in between.
--
-- To see who that is:
--   SELECT id, handle FROM principals WHERE removed_at IS NOT NULL;
--
-- To go back further, run 0189_revert.sql next, then the scripts it names.

BEGIN;

SET LOCAL lock_timeout = '5s';

DELETE FROM _sqlx_migrations WHERE version = 190;

COMMIT;
