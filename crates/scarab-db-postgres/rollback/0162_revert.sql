-- Revert migration 0162 (`chart_items`, `chart_applies`), so a server built
-- before it starts on this database again: such a server refuses to start on
-- a database with a migration it does not know. Not a migration: the
-- migrator never runs this file. A second run changes nothing.
--
-- Run 0163_revert.sql first: with row 163 left, a server before 0162 still
-- does not start.
--
-- The Environments and Policies the Helm chart owns keep their settings and
-- can be edited in the UI. Which ones the chart owns is lost: after the next
-- upgrade each needs `take_over: true` in the values. An approver nobody was
-- yet (`~person:…`, `~group:…`, `~forge_group:…`) stays in the list as an
-- entry nobody can meet; list people there instead.
--
-- Before running it:
--   1. scale every Scarab server to zero;
--   2. back up the database.
-- Then run it, e.g. `psql "$DATABASE_URL" -v ON_ERROR_STOP=1 -f 0162_revert.sql`
-- (so psql exits non-zero when a statement fails).
--
-- To go back further, run 0161_revert.sql next, then the scripts it names.

BEGIN;

SET LOCAL lock_timeout = '5s';

DROP TABLE IF EXISTS chart_items;
DROP TABLE IF EXISTS chart_applies;

DELETE FROM _sqlx_migrations WHERE version = 162;

COMMIT;
