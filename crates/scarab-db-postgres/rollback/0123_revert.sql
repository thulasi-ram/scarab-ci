-- Revert migration 0123 (`plugin_link_last_base_urls`, the last base URL of
-- each link slot that was ever set), so a server built before it starts on
-- this database again. Not a migration: the migrator never runs this file.
-- A second run changes nothing.
--
-- Before running it:
--   1. scale every Scarab server to zero (no server that ran 0123 may run
--      against the database while this runs, or after it);
--   2. back up the database.
-- Then run it, e.g. `psql "$DATABASE_URL" -v ON_ERROR_STOP=1 -f 0123_revert.sql`
-- (so psql exits non-zero when a statement fails).
--
-- What is lost: the last base URL of every cleared link slot. The current
-- bindings stay. A server before 0123 asks for no passkey to set any link
-- slot; if 0123 runs again later, a slot cleared before this revert counts
-- as never set, and setting it needs no passkey.
--
-- To go back further, run 0122_revert.sql next, then the scripts it names.

BEGIN;

SET LOCAL lock_timeout = '5s';

DROP TABLE IF EXISTS plugin_link_last_base_urls;

DELETE FROM _sqlx_migrations WHERE version = 123;

COMMIT;
