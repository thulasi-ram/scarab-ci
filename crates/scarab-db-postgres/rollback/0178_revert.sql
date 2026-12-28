-- Revert migration 0178 (the log of sign-ins), so a server built before it
-- starts on this database again: such a server refuses to start on a database
-- with a migration it does not know. Not a migration: the migrator never runs
-- this file. A second run changes nothing.
--
-- It deletes every sign-in record. To keep them, copy the table first, e.g.
-- `\copy sign_ins TO 'sign_ins.csv' CSV HEADER`.
--
-- Before running it:
--   1. scale every Scarab server to zero;
--   2. back up the database.
-- Then run it, e.g. `psql "$DATABASE_URL" -v ON_ERROR_STOP=1 -f 0178_revert.sql`
-- (so psql exits non-zero when a statement fails).
--
-- To go back further, run 0177_revert.sql next, then the scripts it names.

BEGIN;

SET LOCAL lock_timeout = '5s';

DROP TABLE IF EXISTS sign_ins;

DELETE FROM _sqlx_migrations WHERE version = 178;

COMMIT;
