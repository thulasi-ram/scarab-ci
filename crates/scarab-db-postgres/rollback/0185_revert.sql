-- Revert migration 0185 (`run_secret_inputs`), so a server built before it
-- starts on this database again: such a server refuses to start on a database
-- with a migration it does not know. Not a migration: the migrator never runs
-- this file. A second run changes nothing.
--
-- Before running it:
--   1. scale every Scarab server to zero (no server that ran 0185 may run
--      against the database while this runs, or after it);
--   2. back up the database.
-- Then run it, e.g. `psql "$DATABASE_URL" -v ON_ERROR_STOP=1 -f 0185_revert.sql`
-- (so psql exits non-zero when a statement fails).
--
-- What is lost: the value of every secret input. A Step that names one can no
-- longer be rerun or retried; start a new Run.
--
-- To go back further, run 0184_revert.sql next, then the scripts it names.

BEGIN;

SET LOCAL lock_timeout = '5s';

DROP TABLE IF EXISTS run_secret_inputs;

DELETE FROM _sqlx_migrations WHERE version = 185;

COMMIT;
