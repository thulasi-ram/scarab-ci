-- Revert migration 0145 (`run_file_inputs`), so a server built before it
-- starts on this database again: such a server refuses to start on a
-- database with a migration it does not know. Not a migration: the migrator
-- never runs this file. A second run changes nothing.
--
-- Before running it:
--   1. scale every Scarab server to zero (no server that ran 0145 may run
--      against the database while this runs, or after it);
--   2. back up the database.
-- Then run it, e.g. `psql "$DATABASE_URL" -v ON_ERROR_STOP=1 -f 0145_revert.sql`
-- (so psql exits non-zero when a statement fails).
--
-- What is lost: which Data Depot tree root holds each Run's file input. The
-- files stay in the Depot until their fences expire with the Run's others.
-- Claimed Uploads stay claimed.
--
-- To go back further, run 0144_revert.sql next, then the scripts it names.

BEGIN;

SET LOCAL lock_timeout = '5s';

DROP INDEX IF EXISTS uploads_claimed_expiry;
DROP INDEX IF EXISTS uploads_claimed_by_run;
DROP TABLE IF EXISTS run_file_inputs;

DELETE FROM _sqlx_migrations WHERE version = 145;

COMMIT;
