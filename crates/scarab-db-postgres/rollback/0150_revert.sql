-- Revert migration 0150 (a plugin connection's `suspended_at` and
-- `suspended_by`), so a server built before it starts on this database
-- again: such a server refuses to start on a database with a migration it
-- does not know. Not a migration: the migrator never runs this file. A
-- second run changes nothing.
--
-- It refuses to run while a connection is suspended, whatever its
-- installation's state: a server before 0150 would call it, as soon as its
-- installation is enabled. Resume or remove each suspended connection
-- first.
--
-- Before running it:
--   1. scale every Scarab server to zero (no server that ran 0150 may run
--      against the database while this runs, or after it);
--   2. back up the database;
--   3. run 0154_revert.sql, 0153_revert.sql, 0152_revert.sql and
--      0151_revert.sql first.
-- Then run it, e.g. `psql "$DATABASE_URL" -v ON_ERROR_STOP=1 -f 0150_revert.sql`
-- (so psql exits non-zero when a statement fails).
--
-- To go back further, run 0148_revert.sql next, then the scripts it names.

BEGIN;

SET LOCAL lock_timeout = '5s';

DO $$
BEGIN
    IF EXISTS (
        SELECT 1 FROM information_schema.columns
         WHERE table_schema = current_schema()
           AND table_name = 'plugin_slot_connections'
           AND column_name = 'suspended_at'
    ) THEN
        -- Nested: a second run never reads a column the first dropped.
        IF EXISTS (SELECT 1 FROM plugin_slot_connections WHERE suspended_at IS NOT NULL) THEN
            RAISE EXCEPTION 'a plugin connection is suspended, and a server before migration '
                '0150 would call it: resume or remove each suspended connection; nothing was '
                'changed';
        END IF;
        ALTER TABLE plugin_slot_connections
            DROP CONSTRAINT IF EXISTS plugin_slot_connections_suspended_check,
            DROP COLUMN IF EXISTS suspended_at,
            DROP COLUMN IF EXISTS suspended_by;
    END IF;
END
$$;

DELETE FROM _sqlx_migrations WHERE version = 150;

COMMIT;
