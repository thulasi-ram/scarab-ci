-- Revert migration 0124 (`plugin_last_storages`, the last storage of each
-- plugin installation that ever had one), so a server built before it
-- starts on this database again. Not a migration: the migrator never runs
-- this file. A second run changes nothing.
--
-- Before running it:
--   1. scale every Scarab server to zero (no server that ran 0124 may run
--      against the database while this runs, or after it);
--   2. back up the database.
-- Then run it, e.g. `psql "$DATABASE_URL" -v ON_ERROR_STOP=1 -f 0124_revert.sql`
-- (so psql exits non-zero when a statement fails).
--
-- What is lost: the last storage of every installation whose storage was
-- removed. The current storage stays. A server before 0124 asks for no
-- passkey to set storage on an installation that has none; if 0124 runs
-- again later, an installation whose storage was removed before this
-- revert counts as never having had storage, and setting it needs no
-- passkey.
--
-- To go back further, run 0123_revert.sql next, then the scripts it names.

BEGIN;

SET LOCAL lock_timeout = '5s';

DROP TABLE IF EXISTS plugin_last_storages;

DELETE FROM _sqlx_migrations WHERE version = 124;

COMMIT;
