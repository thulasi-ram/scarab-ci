-- Revert migration 0128 (`forge_repos.hook_moved_at`, when each bound
-- repo's webhook moved off the shared endpoint), so a server built before
-- it starts on this database again. Not a migration: the migrator never
-- runs this file. A second run changes nothing.
--
-- Before running it:
--   1. scale every Scarab server to zero (no server that ran 0128 may run
--      against the database while this runs, or after it);
--   2. back up the database.
-- Then run it, e.g. `psql "$DATABASE_URL" -v ON_ERROR_STOP=1 -f 0128_revert.sql`
-- (so psql exits non-zero when a statement fails).
--
-- What changes: nothing else is stored in the column. A copy of an event
-- sent to both hooks during a move that reaches the connection's endpoint
-- after the mark, before the shared endpoint records the other copy, can
-- start a second Run again.
--
-- To go back further, run 0127_revert.sql next, then the scripts it names.

BEGIN;

SET LOCAL lock_timeout = '5s';

ALTER TABLE forge_repos DROP COLUMN IF EXISTS hook_moved_at;

DELETE FROM _sqlx_migrations WHERE version = 128;

COMMIT;
