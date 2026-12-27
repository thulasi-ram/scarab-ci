-- Revert migration 0176 (`api_token_mint_keys`), so a server built before it
-- starts on this database again: such a server refuses to start on a database
-- with a migration it does not know. Not a migration: the migrator never runs
-- this file. A second run changes nothing.
--
-- What is lost: the Idempotency keys of minted API tokens. The tokens stay. A
-- request sent again with its key mints a second token.
--
-- Before running it:
--   1. scale every Scarab server to zero;
--   2. back up the database.
-- Then run it, e.g. `psql "$DATABASE_URL" -v ON_ERROR_STOP=1 -f 0176_revert.sql`
-- (so psql exits non-zero when a statement fails).
--
-- To go back further, run 0175_revert.sql next, then the scripts it names.

BEGIN;

SET LOCAL lock_timeout = '5s';

DROP TABLE IF EXISTS api_token_mint_keys;

DELETE FROM _sqlx_migrations WHERE version = 176;

COMMIT;
