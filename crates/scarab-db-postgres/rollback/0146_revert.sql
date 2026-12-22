-- Revert migration 0146 (named plugin connections:
-- `plugin_slot_connections`), so a server built before it starts on this
-- database again: such a server refuses to start on a database with a
-- migration it does not know. Not a migration: the migrator never runs this
-- file. A second run changes nothing.
--
-- Each slot's connection named `default` goes back to `plugin_connections`.
-- Connections of any other name are deleted: the older schema holds one per
-- slot. Their secrets stay in the SecretProvider until the orphan sweep
-- deletes them. Only a slot whose manifest declares `multiple` can hold such
-- a connection, and this script refuses to run while an installation's
-- manifest, or a version an upgrade replaced, declares `multiple`: the older
-- server cannot read that manifest. Upgrade each such installation to a
-- release of its plugin without `multiple` (refused while the slot holds a
-- connection other than `default`, so remove those first), or uninstall it;
-- an installation whose replaced versions declare it must be uninstalled.
--
-- It also refuses while a migration after 0146 is still recorded. Run
-- before 0150_revert.sql, it would drop the suspended connections with
-- their table; 0150_revert.sql would then find no suspension to refuse
-- on, and the older server would call a connection an admin had
-- suspended.
--
-- Before running it:
--   1. scale every Scarab server to zero (no server that ran 0146 may run
--      against the database while this runs, or after it);
--   2. back up the database;
--   3. run 0154_revert.sql, 0153_revert.sql, 0152_revert.sql,
--      0151_revert.sql, 0150_revert.sql, 0148_revert.sql and
--      0147_revert.sql first, in that order.
-- Then run it, e.g. `psql "$DATABASE_URL" -v ON_ERROR_STOP=1 -f 0146_revert.sql`
-- (so psql exits non-zero when a statement fails).
--
-- To go back further, run 0145_revert.sql next, then the scripts it names.

BEGIN;

SET LOCAL lock_timeout = '5s';

DO $$
DECLARE
    later TEXT;
BEGIN
    SELECT string_agg(version::TEXT, ', ' ORDER BY version DESC) INTO later
      FROM _sqlx_migrations
     WHERE version > 146;
    IF later IS NOT NULL THEN
        RAISE EXCEPTION 'migrations after 0146 are still recorded (%): run their revert '
            'scripts first, newest first; nothing was changed', later;
    END IF;

    IF EXISTS (
        SELECT 1
          FROM plugin_installations i,
               jsonb_array_elements(i.manifest->'connections') s
         WHERE (s->>'multiple')::boolean
    ) OR EXISTS (
        SELECT 1
          FROM plugin_installation_versions v,
               jsonb_array_elements(v.manifest->'connections') s
         WHERE (s->>'multiple')::boolean
    ) THEN
        RAISE EXCEPTION 'a plugin manifest declares `multiple` on a connection slot, which a '
            'server before migration 0146 cannot read: upgrade each such installation to a '
            'release without `multiple` (remove its connections other than `default` first), '
            'or uninstall it; nothing was changed';
    END IF;

    IF to_regclass('plugin_slot_connections') IS NOT NULL THEN
        -- As migrations 0056 and 0138 left it, constraint names included.
        CREATE TABLE IF NOT EXISTS plugin_connections (
            installation_id TEXT   NOT NULL
                REFERENCES plugin_installations (id) ON DELETE CASCADE,
            slot            TEXT   NOT NULL CHECK (slot <> ''),
            base_url        TEXT   NOT NULL
                CHECK (base_url LIKE 'http://%' OR base_url LIKE 'https://%'),
            auth_scheme     TEXT   NOT NULL CHECK (auth_scheme IN ('bearer', 'none')),
            credential_ref  TEXT   NOT NULL UNIQUE,
            ca_pem          TEXT,
            updated_by      TEXT   NOT NULL,
            updated_at      BIGINT NOT NULL,
            PRIMARY KEY (installation_id, slot)
        );
        INSERT INTO plugin_connections
            (installation_id, slot, base_url, auth_scheme, credential_ref, ca_pem, updated_by,
             updated_at)
        SELECT installation_id, slot, base_url, auth_scheme, credential_ref, ca_pem, updated_by,
               updated_at
          FROM plugin_slot_connections
         WHERE name = 'default'
        ON CONFLICT DO NOTHING;
        DROP TABLE plugin_slot_connections;
    END IF;
END
$$;

DELETE FROM _sqlx_migrations WHERE version = 146;

COMMIT;
