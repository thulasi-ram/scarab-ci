-- Revert migration 0192 (`org_security_events_last_change_idx`), so a server built before it
-- starts on this database again: such a server refuses to start on a database
-- with a migration it does not know. Not a migration: the migrator never runs
-- this file. A second run changes nothing.
--
-- Before running it:
--   1. scale every Scarab server to zero;
--   2. back up the database.
-- Then run it, e.g. `psql "$DATABASE_URL" -v ON_ERROR_STOP=1 -f 0192_revert.sql`
-- (so psql exits non-zero when a statement fails).
--
-- To go back further, run 0191_revert.sql next, then the scripts it names.

BEGIN;

SET LOCAL lock_timeout = '5s';

DROP INDEX IF EXISTS org_security_events_last_change_idx;

DELETE FROM _sqlx_migrations WHERE version = 192;

COMMIT;
