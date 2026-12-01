-- Revert migration 0115 (`forge_org_memberships`: the orgs a Principal belongs to
-- as the forge reported it at sign-in), so a server built before it starts
-- on this database again. Not a migration: the migrator never runs this
-- file. A second run changes nothing.
--
-- Before running it:
--   1. scale every Scarab server to zero (no server that ran 0115 may run
--      against the database while this runs, or after it);
--   2. back up the database.
-- Then run it, e.g. `psql "$DATABASE_URL" -v ON_ERROR_STOP=1 -f 0115_revert.sql`
-- (so psql exits non-zero when a statement fails).
--
-- What is lost: the recorded memberships. A person with no role leaves the
-- org's Members page until they sign in again on a server that has 0115.
-- Roles are not touched.
--
-- To go back further, run 0114_revert.sql next, then the scripts it names.

BEGIN;

SET LOCAL lock_timeout = '5s';

DROP TABLE IF EXISTS forge_org_memberships;

DELETE FROM _sqlx_migrations WHERE version = 115;

COMMIT;
