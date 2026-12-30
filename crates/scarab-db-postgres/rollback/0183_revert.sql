-- Revert migration 0183 (who ended a session, and Idempotency keys that outlive
-- their API token), so a server built before it starts on this database again:
-- such a server refuses to start on a database with a migration it does not
-- know. Not a migration: the migrator never runs this file. A second run
-- changes nothing.
--
-- What is lost: who ended each session that somebody ended (the records stay,
-- of kind `ended`), and when each Idempotency key was first used. The keys stay,
-- those of deleted API tokens too, so a request sent again still mints no second
-- token. To keep the names, copy them first, e.g. `\copy (SELECT * FROM sign_ins
-- WHERE ended_by IS NOT NULL) TO 'ended.csv' CSV HEADER` on one line.
--
-- The foreign key from `api_token_mint_keys` to `api_tokens` is not put back:
-- only its delete rule did anything, and the older server deletes no token.
--
-- Before running it:
--   1. scale every Scarab server to zero;
--   2. back up the database.
-- Then run it, e.g. `psql "$DATABASE_URL" -v ON_ERROR_STOP=1 -f 0183_revert.sql`
-- (so psql exits non-zero when a statement fails).
--
-- To go back further, run 0182_revert.sql next, then the scripts it names.

BEGIN;

SET LOCAL lock_timeout = '5s';

ALTER TABLE IF EXISTS sign_ins DROP COLUMN IF EXISTS ended_by;

ALTER TABLE IF EXISTS api_token_mint_keys DROP COLUMN IF EXISTS first_used_at;

DELETE FROM _sqlx_migrations WHERE version = 183;

COMMIT;
