-- Revert migration 0156 (`org_groups`, `org_group_members`, `forge_groups`),
-- so a server built before it starts on this database again: such a server
-- refuses to start on a database with a migration it does not know. Not a
-- migration: the migrator never runs this file. A second run changes nothing.
--
-- The groups and who was in them are lost. An approver list keeps a group's
-- entry (`~g_…`, `~t_…`): an older server reads it as a person nobody is, so
-- a gate that needs it holds. List people there instead, before or after.
--
-- Before running it:
--   1. scale every Scarab server to zero;
--   2. back up the database.
-- Then run it, e.g. `psql "$DATABASE_URL" -v ON_ERROR_STOP=1 -f 0156_revert.sql`
-- (so psql exits non-zero when a statement fails).
--
-- To go back further, run 0155_revert.sql next, then the scripts it names.

BEGIN;

SET LOCAL lock_timeout = '5s';

DROP TABLE IF EXISTS org_group_members;
DROP TABLE IF EXISTS org_groups;
DROP TABLE IF EXISTS forge_groups;

DELETE FROM _sqlx_migrations WHERE version = 156;

COMMIT;
