-- Revert migration 0143 (`oauth_loopback_redirects` and
-- `oauth_grants.loopback_redirect`), so a server built before it starts on
-- this database again: such a server refuses to start on a database with a
-- migration it does not know. Not a migration: the migrator never runs this
-- file. A second run changes nothing.
--
-- Before running it:
--   1. scale every Scarab server to zero (no server that ran 0143 may run
--      against the database while this runs, or after it);
--   2. back up the database.
-- Then run it, e.g. `psql "$DATABASE_URL" -v ON_ERROR_STOP=1 -f 0143_revert.sql`
-- (so psql exits non-zero when a statement fails).
--
-- What is lost: each org's choice. A server before 0143 lets every org's
-- people connect apps on their computers, so an org that had turned it off
-- has it on again. Grants already revoked stay revoked.
--
-- To go back further, run 0142_revert.sql next, then the scripts it names.

BEGIN;

SET LOCAL lock_timeout = '5s';

ALTER TABLE IF EXISTS oauth_grants DROP COLUMN IF EXISTS loopback_redirect;
DROP TABLE IF EXISTS oauth_loopback_redirects;

DELETE FROM _sqlx_migrations WHERE version = 143;

COMMIT;
