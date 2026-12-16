-- Revert migration 0142 (`org_visits`: who signed in and opened an org's
-- pages), so a server built before it starts on this database again: such
-- a server refuses to start on a database with a migration it does not
-- know. Not a migration: the migrator never runs this file. A second run
-- changes nothing.
--
-- Before running it:
--   1. scale every Scarab server to zero (no server that ran 0142 may run
--      against the database while this runs, or after it);
--   2. back up the database.
-- Then run it, e.g. `psql "$DATABASE_URL" -v ON_ERROR_STOP=1 -f 0142_revert.sql`
-- (so psql exits non-zero when a statement fails).
--
-- What is lost: the recorded visits. The org's "Signed in, no role" list is
-- empty until people open the org again on a server that has 0142. Roles
-- are not touched.
--
-- To go back further, run 0141_revert.sql next, then the scripts it names.

BEGIN;

SET LOCAL lock_timeout = '5s';

DROP TABLE IF EXISTS org_visits;

DELETE FROM _sqlx_migrations WHERE version = 142;

COMMIT;
