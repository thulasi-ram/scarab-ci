-- Revert migration 0153 (`depot_packs.dedup_scope`), so a server built
-- before it starts on this database again: such a server refuses to start
-- on a database with a migration it does not know. Not a migration: the
-- migrator never runs this file. A second run changes nothing.
--
-- A server before 0153 shares stored content across Orgs again: a drain is
-- told that any Org's blob is already durable. Nothing it published is
-- affected.
--
-- Before running it:
--   1. scale every Scarab server and the Data Depot to zero (nothing that
--      ran 0153 may run against the database while this runs, or after it:
--      a Depot that knows the column fails every drain without it);
--   2. back up the database;
--   3. run 0155_revert.sql and 0154_revert.sql first, whichever were
--      applied.
-- Then run it, e.g. `psql "$DATABASE_URL" -v ON_ERROR_STOP=1 -f 0153_revert.sql`
-- (so psql exits non-zero when a statement fails).
--
-- To go back further, run 0152_revert.sql next, then the scripts it names.

BEGIN;

SET LOCAL lock_timeout = '5s';

ALTER TABLE depot_packs DROP COLUMN IF EXISTS dedup_scope;

DELETE FROM _sqlx_migrations WHERE version = 153;

COMMIT;
