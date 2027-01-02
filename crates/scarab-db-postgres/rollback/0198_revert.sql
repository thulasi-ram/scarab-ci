-- Revert migration 0198 (`run_file_deletion_objects` and
-- `run_file_deletion_rechecks`), so a server built before it starts on this
-- database again: such a server refuses to start on a database with a migration it
-- does not know. Not a migration: the migrator never runs this file. A second run
-- changes nothing.
--
-- Before running it:
--   1. scale every Scarab server to zero;
--   2. back up the database.
-- Then run it, e.g. `psql "$DATABASE_URL" -v ON_ERROR_STOP=1 -f 0198_revert.sql`
-- (so psql exits non-zero when a statement fails).
--
-- What goes: what the unfinished deletions have counted until now, and what the look
-- after a finished one found. What was deleted stays deleted.
--
-- To go back further, run 0197_revert.sql next, then the scripts it names.

BEGIN;

SET LOCAL lock_timeout = '5s';

DROP TABLE IF EXISTS run_file_deletion_rechecks;
DROP TABLE IF EXISTS run_file_deletion_objects;

DELETE FROM _sqlx_migrations WHERE version = 198;

COMMIT;
