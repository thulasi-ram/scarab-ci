-- Revert migration 0134 (`github_apps`, the GitHub Apps Orgs registered,
-- and `forge_connections.github_app_id`), so a server built before it
-- (0.15.0) starts on this database again: such a server refuses to start on
-- a database with a migration it does not know. Not a migration: the
-- migrator never runs this file. A second run changes nothing.
--
-- It refuses while any App is registered, and names them. A server built
-- before 0134 knows only the server's App: it would sign a registered App's
-- connections' tokens with the server's App id and key (every token request
-- then fails), answer 401 to that App's deliveries, and its connection
-- delete would look for the App's key under a handle that is not the key's.
-- First, on the server that runs 0134, for each App the error names: move
-- each of its connections to the server's App or delete them (Settings >
-- Connections), then remove the App there, which deletes its key and
-- webhook secret from the secret store.
--
-- Before running it:
--   1. scale every Scarab server to zero (no server that ran 0134 may run
--      against the database while this runs, or after it);
--   2. back up the database.
-- Then run it, e.g. `psql "$DATABASE_URL" -v ON_ERROR_STOP=1 -f 0134_revert.sql`
-- (so psql exits non-zero when a statement fails).
--
-- To go back further, run 0133_revert.sql next, then the scripts it names.

BEGIN;

SET LOCAL lock_timeout = '5s';

DO $$
DECLARE
    registered TEXT;
BEGIN
    IF to_regclass('github_apps') IS NOT NULL THEN
        SELECT string_agg(format('%s (org %s)', app_id, org), ', ' ORDER BY app_id)
          INTO registered
          FROM github_apps;
        IF registered IS NOT NULL THEN
            RAISE EXCEPTION 'GitHub Apps are registered: %. Move or delete their connections and remove each App in Settings > Connections on a server that runs 0134, then run this again', registered;
        END IF;
    END IF;
END
$$;

DROP INDEX IF EXISTS forge_connections_github_app_idx;
ALTER TABLE forge_connections DROP COLUMN IF EXISTS github_app_id;
DROP TABLE IF EXISTS github_apps;

DELETE FROM _sqlx_migrations WHERE version = 134;

COMMIT;
