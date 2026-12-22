-- Revert migration 0152 (link bindings and last base URLs keyed by
-- connection), so a server built before it starts on this database again:
-- such a server refuses to start on a database with a migration it does not
-- know. Not a migration: the migrator never runs this file. A second run
-- changes nothing.
--
-- Each link slot's `default` row is kept, keyed by the slot again. Rows of
-- any other connection are deleted: the older key holds one per slot. Only
-- a slot whose manifest names `per_connection_of` can hold such a row, and
-- this script refuses to run while an installation's manifest, or a version
-- an upgrade replaced, names it: the older server cannot read that
-- manifest. Upgrade each such installation to a release of its plugin
-- without `per_connection_of` (refused while the slot holds a link for a
-- connection other than `default`, so clear those first), or uninstall it;
-- an installation whose replaced versions name it must be uninstalled.
--
-- Before running it:
--   1. scale every Scarab server to zero (no server that ran 0152 may run
--      against the database while this runs, or after it);
--   2. back up the database;
--   3. run 0157_revert.sql, 0156_revert.sql, 0155_revert.sql, 0154_revert.sql
--      and 0153_revert.sql first, in that order, whichever were applied.
-- Then run it, e.g. `psql "$DATABASE_URL" -v ON_ERROR_STOP=1 -f 0152_revert.sql`
-- (so psql exits non-zero when a statement fails).
--
-- To go back further, run 0151_revert.sql next, then the scripts it names.

BEGIN;

SET LOCAL lock_timeout = '5s';

DO $$
BEGIN
    IF EXISTS (
        SELECT 1 FROM plugin_installations
         WHERE jsonb_path_exists(manifest, '$.links.*.per_connection_of')
    ) OR EXISTS (
        SELECT 1 FROM plugin_installation_versions
         WHERE jsonb_path_exists(manifest, '$.links.*.per_connection_of')
    ) THEN
        RAISE EXCEPTION 'a plugin manifest names `per_connection_of` on a link slot, which a '
            'server before migration 0152 cannot read: upgrade each such installation to a '
            'release without it (clear its links other than `default` first), or uninstall '
            'it; nothing was changed';
    END IF;

    IF EXISTS (
        SELECT 1 FROM information_schema.columns
         WHERE table_schema = current_schema()
           AND table_name = 'plugin_link_bindings' AND column_name = 'connection'
    ) THEN
        DELETE FROM plugin_link_bindings WHERE connection <> 'default';
        ALTER TABLE plugin_link_bindings DROP CONSTRAINT plugin_link_bindings_pkey;
        ALTER TABLE plugin_link_bindings
            ADD CONSTRAINT plugin_link_bindings_pkey PRIMARY KEY (installation_id, slot);
        ALTER TABLE plugin_link_bindings DROP COLUMN connection;
    END IF;

    IF EXISTS (
        SELECT 1 FROM information_schema.columns
         WHERE table_schema = current_schema()
           AND table_name = 'plugin_link_last_base_urls' AND column_name = 'connection'
    ) THEN
        DELETE FROM plugin_link_last_base_urls WHERE connection <> 'default';
        ALTER TABLE plugin_link_last_base_urls DROP CONSTRAINT plugin_link_last_base_urls_pkey;
        ALTER TABLE plugin_link_last_base_urls
            ADD CONSTRAINT plugin_link_last_base_urls_pkey PRIMARY KEY (installation_id, slot);
        ALTER TABLE plugin_link_last_base_urls DROP COLUMN connection;
    END IF;
END
$$;

DELETE FROM _sqlx_migrations WHERE version = 152;

COMMIT;
