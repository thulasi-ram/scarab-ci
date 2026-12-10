-- Revert migration 0138 (step credential exchanges and passthrough plugin
-- connections), so a server built before it starts on this database again:
-- such a server refuses to start on a database with a migration it does
-- not know. Not a migration: the migrator never runs this file. A second
-- run changes nothing.
--
-- Open exchanges are lost (each lives about a minute; a Step launching
-- while this runs fails its launch and is retried). Passthrough plugin
-- connections are deleted: an older server reads only `bearer`. Bind them
-- again after going forward.
--
-- Before running it:
--   1. scale every Scarab server to zero (no server that ran 0138 may run
--      against the database while this runs, or after it);
--   2. back up the database.
-- Then run it, e.g. `psql "$DATABASE_URL" -v ON_ERROR_STOP=1 -f 0138_revert.sql`
-- (so psql exits non-zero when a statement fails).
--
-- To go back further, run 0137_revert.sql next, then the scripts it names.

BEGIN;

SET LOCAL lock_timeout = '5s';

DROP TABLE IF EXISTS step_credential_exchanges;

DELETE FROM plugin_connections WHERE auth_scheme <> 'bearer';
ALTER TABLE plugin_connections
    DROP CONSTRAINT IF EXISTS plugin_connections_auth_scheme_check;
ALTER TABLE plugin_connections
    ADD CONSTRAINT plugin_connections_auth_scheme_check CHECK (auth_scheme = 'bearer');

DELETE FROM _sqlx_migrations WHERE version = 138;

COMMIT;
