-- Revert migration 0190 (`all_orgs_roles`), so a server built before it
-- starts on this database again: such a server refuses to start on a database
-- with a migration it does not know. Not a migration: the migrator never runs
-- this file. A second run changes nothing.
--
-- Before running it:
--   1. scale every Scarab server to zero;
--   2. back up the database.
-- Then run it, e.g. `psql "$DATABASE_URL" -v ON_ERROR_STOP=1 -f 0190_revert.sql`
-- (so psql exits non-zero when a statement fails).
--
-- What is kept: the table `all_orgs_roles`, which an older server ignores. The
-- people in it have only their roles in each org until the next upgrade, and
-- then their role on all orgs again. To take it from them for good, run
-- `DELETE FROM all_orgs_roles;` first.
--
-- To go back further, run 0189_revert.sql next, then the scripts it names.

BEGIN;

SET LOCAL lock_timeout = '5s';

DELETE FROM _sqlx_migrations WHERE version = 190;

COMMIT;
