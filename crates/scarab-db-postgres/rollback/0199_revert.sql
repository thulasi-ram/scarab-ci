-- Revert migration 0199 (`orgs.members_unchecked_since`), so a server built
-- before it starts on this database again: such a server refuses to start on a
-- database with a migration it does not know. Not a migration: the migrator
-- never runs this file. A second run changes nothing.
--
-- Before running it:
--   1. scale every Scarab server to zero;
--   2. back up the database.
-- Then run it, e.g. `psql "$DATABASE_URL" -v ON_ERROR_STOP=1 -f 0199_revert.sql`
-- (so psql exits non-zero when a statement fails).
--
-- What is kept: the column, which an older server ignores, and the security
-- events. Roles that ended with an org's last connection do not come back;
-- "Re-sync collaborators" gives them again. Until the next upgrade, removing an
-- org's last connection leaves the roles its forge gave, and nobody checks them.
--
-- To go back further, run the script with the next lower number, then the scripts
-- it names.

BEGIN;

SET LOCAL lock_timeout = '5s';

DELETE FROM _sqlx_migrations WHERE version = 199;

COMMIT;
