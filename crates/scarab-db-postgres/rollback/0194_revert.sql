-- Revert migration 0194 (`org_environments.unknown_starter`), so a server built
-- before it starts on this database again: such a server refuses to start on a
-- database with a migration it does not know. Not a migration: the migrator
-- never runs this file. A second run changes nothing.
--
-- Before running it:
--   1. scale every Scarab server to zero;
--   2. back up the database.
-- Then run it, e.g. `psql "$DATABASE_URL" -v ON_ERROR_STOP=1 -f 0194_revert.sql`
-- (so psql exits non-zero when a statement fails).
--
-- What is kept: the column, which an older server ignores. Until the next
-- upgrade a Run with an unknown starter needs two approvals in every
-- Environment that refuses self-approval. To see which ones ask for less:
--   SELECT org, name FROM org_environments WHERE unknown_starter = 'usual_approvals';
-- After the next upgrade the setting is as it was.
--
-- To go back further, run 0193_revert.sql next, then the scripts it names.

BEGIN;

SET LOCAL lock_timeout = '5s';

DELETE FROM _sqlx_migrations WHERE version = 194;

COMMIT;
