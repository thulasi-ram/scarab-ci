-- Revert migration 0186 (service accounts), so a server built before it
-- starts on this database again: such a server refuses to start on a database
-- with a migration it does not know. Not a migration: the migrator never runs
-- this file. A second run changes nothing.
--
-- Before running it:
--   1. scale every Scarab server to zero (no server that ran 0186 may run
--      against the database while this runs, or after it);
--   2. back up the database.
-- Then run it, e.g. `psql "$DATABASE_URL" -v ON_ERROR_STOP=1 -f 0186_revert.sql`
-- (so psql exits non-zero when a statement fails).
--
-- What is lost: every service account with its roles. Their tokens are
-- revoked, as are the API tokens people made for an agent: an older server
-- refuses both kinds. The Principals stay, so no name is given out again; a
-- later upgrade takes them for people, though nobody can sign in as one.
--
-- To go back further, run 0185_revert.sql next, then the scripts it names.

BEGIN;

SET LOCAL lock_timeout = '5s';

UPDATE api_tokens SET revoked_at = (extract(epoch FROM now()) * 1000)::BIGINT
 WHERE kind IN ('service', 'agent') AND revoked_at IS NULL;

DROP TABLE IF EXISTS service_account_roles;
DROP TABLE IF EXISTS service_accounts;
ALTER TABLE principals DROP COLUMN IF EXISTS kind;

DELETE FROM _sqlx_migrations WHERE version = 186;

COMMIT;
