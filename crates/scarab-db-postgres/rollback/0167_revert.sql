-- Revert migration 0167 (`runs.forge_repo_id`), so a server built before it
-- starts on this database again: such a server refuses to start on a database
-- with a migration it does not know. Not a migration: the migrator never runs
-- this file. A second run changes nothing.
--
-- What is lost: which repository on the forge each Run was created from. After
-- another upgrade, the cloud identity tokens of those Runs name no repository
-- id.
--
-- Before running it:
--   1. scale every Scarab server to zero (a server that knows the column
--      cannot create a Run without it);
--   2. back up the database.
-- Then run it, e.g. `psql "$DATABASE_URL" -v ON_ERROR_STOP=1 -f 0167_revert.sql`
-- (so psql exits non-zero when a statement fails).
--
-- To go back further, run 0166_revert.sql next, then the scripts it names.

BEGIN;

SET LOCAL lock_timeout = '5s';

ALTER TABLE runs DROP COLUMN IF EXISTS forge_repo_id;

DELETE FROM _sqlx_migrations WHERE version = 167;

COMMIT;
