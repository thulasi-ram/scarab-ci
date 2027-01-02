-- Revert migration 0195 (the trigger `events_append_only`), so a server built
-- before it starts on this database again: such a server refuses to start on a
-- database with a migration it does not know. Not a migration: the migrator
-- never runs this file. A second run changes nothing.
--
-- Before running it:
--   1. scale every Scarab server to zero;
--   2. back up the database.
-- Then run it, e.g. `psql "$DATABASE_URL" -v ON_ERROR_STOP=1 -f 0195_revert.sql`
-- (so psql exits non-zero when a statement fails).
--
-- What goes: the trigger and its function. Until the next upgrade nothing in
-- the database refuses to change or delete a Run event. No event is touched.
--
-- To go back further, run 0194_revert.sql next, then the scripts it names.

BEGIN;

SET LOCAL lock_timeout = '5s';

DROP TRIGGER IF EXISTS events_append_only ON events;
DROP FUNCTION IF EXISTS events_append_only();

DELETE FROM _sqlx_migrations WHERE version = 195;

COMMIT;
