-- Revert migration 0122 (`plugin_link_bindings`, the base URLs org admins
-- bound to the link slots of Plugins' manifests), so a server built before
-- it starts on this database again. Not a migration: the migrator never
-- runs this file. A second run changes nothing.
--
-- Before running it:
--   1. scale every Scarab server to zero (no server that ran 0122 may run
--      against the database while this runs, or after it);
--   2. back up the database.
-- Then run it, e.g. `psql "$DATABASE_URL" -v ON_ERROR_STOP=1 -f 0122_revert.sql`
-- (so psql exits non-zero when a statement fails).
--
-- What is lost: every link binding. A Plugin's page shows no link until an
-- admin binds its slots again, once a server that knows them is back.
--
-- It refuses to run while an installed plugin's manifest, or a manifest in
-- an installation's upgrade history (`plugin_installation_versions`),
-- declares `links`: a server before 0122 cannot read either. Uninstall
-- those plugins first; an uninstall deletes the installation and its
-- history. Upgrading to a manifest without `links` is not enough, because
-- the old manifest stays in the history.
--
-- Run 0123_revert.sql first: it refuses while 0123's table
-- (`plugin_link_last_base_urls`) is still there.
--
-- To go back further, run 0121_revert.sql next, then the scripts it names.

BEGIN;

SET LOCAL lock_timeout = '5s';

-- 0123 builds on 0122: its revert runs first.
DO $$
BEGIN
    IF to_regclass('plugin_link_last_base_urls') IS NOT NULL THEN
        RAISE EXCEPTION
            'migration 0123 is still applied (plugin_link_last_base_urls exists); '
            'run 0123_revert.sql before reverting 0122';
    END IF;
END
$$;

-- A server before 0122 knows no manifest `links` field and could not read
-- an installation, or an upgrade history row, that has one.
DO $$
BEGIN
    IF EXISTS (
        SELECT 1 FROM plugin_installations WHERE manifest ? 'links'
    ) OR EXISTS (
        SELECT 1 FROM plugin_installation_versions WHERE manifest ? 'links'
    ) THEN
        RAISE EXCEPTION
            'a plugin installation declares link slots (its manifest has `links`); '
            'uninstall it before reverting 0122';
    END IF;
END
$$;

DROP TABLE IF EXISTS plugin_link_bindings;

DELETE FROM _sqlx_migrations WHERE version = 122;

COMMIT;
