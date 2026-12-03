-- Revert migration 0120 (`policies.source`, `policies.source_hash` and
-- `policy_versions.source`, the YAML a Policy was saved from), so a server
-- built before it starts on this database again. Not a migration: the
-- migrator never runs this file. A second run changes nothing.
--
-- Before running it:
--   1. scale every Scarab server to zero (no server that ran 0120 may run
--      against the database while this runs, or after it);
--   2. back up the database.
-- Then run it, e.g. `psql "$DATABASE_URL" -v ON_ERROR_STOP=1 -f 0120_revert.sql`
-- (so psql exits non-zero when a statement fails).
--
-- What is lost: the stored YAML of every Policy and Policy version, with its
-- comments. Each Policy keeps its body, so what the engine evaluates does
-- not change.
--
-- To go back further, run 0119_revert.sql next, then the scripts it names.

BEGIN;

SET LOCAL lock_timeout = '5s';

ALTER TABLE policies
    DROP COLUMN IF EXISTS source,
    DROP COLUMN IF EXISTS source_hash;

ALTER TABLE policy_versions DROP COLUMN IF EXISTS source;

DELETE FROM _sqlx_migrations WHERE version = 120;

COMMIT;
