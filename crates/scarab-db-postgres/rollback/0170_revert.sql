-- Revert migration 0170 (`step_credential_exchanges.repository_id`), so a
-- server built before it starts on this database again: such a server refuses
-- to start on a database with a migration it does not know. Not a migration:
-- the migrator never runs this file. A second run changes nothing.
--
-- Nothing of value is lost: a row lives about a minute.
--
-- Before running it:
--   1. scale every Scarab server to zero (a server that knows the column
--      gives no `certificate` identity a credential without it);
--   2. back up the database.
-- Then run it, e.g. `psql "$DATABASE_URL" -v ON_ERROR_STOP=1 -f 0170_revert.sql`
-- (so psql exits non-zero when a statement fails).
--
-- To go back further, run 0169_revert.sql next, then the scripts it names.

BEGIN;

SET LOCAL lock_timeout = '5s';

ALTER TABLE step_credential_exchanges
    DROP COLUMN IF EXISTS repository_id;

DELETE FROM _sqlx_migrations WHERE version = 170;

COMMIT;
