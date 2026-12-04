-- Revert migration 0121 (`plugin_frame_sessions`, the sessions that let a
-- viewer's browser load a Plugin's UI page in a frame), so a server built
-- before it starts on this database again. Not a migration: the migrator
-- never runs this file. A second run changes nothing.
--
-- Before running it:
--   1. scale every Scarab server to zero (no server that ran 0121 may run
--      against the database while this runs, or after it);
--   2. back up the database.
-- Then run it, e.g. `psql "$DATABASE_URL" -v ON_ERROR_STOP=1 -f 0121_revert.sql`
-- (so psql exits non-zero when a statement fails).
--
-- What is lost: every frame session. A Run page open in a browser shows its
-- plugin frames again after a reload, once a server is back.
--
-- It refuses to run while an installed plugin's manifest, or a manifest in
-- an installation's upgrade history (`plugin_installation_versions`),
-- declares `ui` pages: a server before 0121 cannot read either. Uninstall
-- those plugins first; an uninstall deletes the installation and its
-- history. Upgrading to a manifest without `ui` is not enough, because the
-- old manifest stays in the history.
--
-- To go back further, run 0120_revert.sql next, then the scripts it names.

BEGIN;

SET LOCAL lock_timeout = '5s';

-- A server before 0121 knows no manifest `ui` field and could not read an
-- installation, or an upgrade history row, that has one.
DO $$
BEGIN
    IF EXISTS (
        SELECT 1 FROM plugin_installations WHERE manifest ? 'ui'
    ) OR EXISTS (
        SELECT 1 FROM plugin_installation_versions WHERE manifest ? 'ui'
    ) THEN
        RAISE EXCEPTION
            'a plugin installation declares UI pages (its manifest has `ui`); '
            'uninstall it before reverting 0121';
    END IF;
END
$$;

DROP TABLE IF EXISTS plugin_frame_sessions;

DELETE FROM _sqlx_migrations WHERE version = 121;

COMMIT;
