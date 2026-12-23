-- Revert migration 0163 (`plugin_endpoint_addresses`, and `endpoint_path` on
-- authorization codes and grants), so a server built before it starts on this
-- database again: such a server refuses to start on a database with a
-- migration it does not know. Not a migration: the migrator never runs this
-- file. A second run changes nothing.
--
-- Run 0164_revert.sql first: with row 164 left, a server before 0163 still
-- does not start.
--
-- What is lost: every org's readable addresses of Plugin endpoints. A server
-- before 0163 answers 404 at them, and an app connected through one has to
-- be connected again at the endpoint's long address. Its grants are refused
-- there and end at their next refresh.
--
-- Before running it:
--   1. scale every Scarab server to zero;
--   2. back up the database.
-- Then run it, e.g. `psql "$DATABASE_URL" -v ON_ERROR_STOP=1 -f 0163_revert.sql`
-- (so psql exits non-zero when a statement fails).
--
-- To go back further, run 0162_revert.sql next, then the scripts it names.

BEGIN;

SET LOCAL lock_timeout = '5s';

DROP INDEX IF EXISTS oauth_grants_live_org_idx;
ALTER TABLE IF EXISTS oauth_grants DROP COLUMN IF EXISTS endpoint_path;
ALTER TABLE IF EXISTS oauth_authorization_codes DROP COLUMN IF EXISTS endpoint_path;
DROP TABLE IF EXISTS plugin_endpoint_addresses;

DELETE FROM _sqlx_migrations WHERE version = 163;

COMMIT;
