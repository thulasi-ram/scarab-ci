-- Revert migration 0137 (`org_environments.id`), so a server built before it
-- starts on this database again: such a server refuses to start on a
-- database with a migration it does not know. Not a migration: the migrator
-- never runs this file. A second run changes nothing.
--
-- The ids are lost. Going forward again gives every Environment a new id, so
-- a cloud trust rule that pins an Environment id stops trusting Scarab's
-- credentials for it until the rule is changed to the new id.
--
-- Before running it:
--   1. scale every Scarab server to zero (no server that ran 0137 may run
--      against the database while this runs, or after it);
--   2. back up the database.
-- Then run it, e.g. `psql "$DATABASE_URL" -v ON_ERROR_STOP=1 -f 0137_revert.sql`
-- (so psql exits non-zero when a statement fails).
--
-- To go back further, run 0136_revert.sql next, then the scripts it names.

BEGIN;

SET LOCAL lock_timeout = '5s';

DROP INDEX IF EXISTS org_environments_id;
ALTER TABLE org_environments DROP COLUMN IF EXISTS id;
DROP FUNCTION IF EXISTS scarab_environment_id();

DELETE FROM _sqlx_migrations WHERE version = 137;

COMMIT;
