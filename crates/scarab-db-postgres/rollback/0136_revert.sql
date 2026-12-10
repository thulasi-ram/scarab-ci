-- Revert migration 0136 (`cloud_identities`), so a server built before it
-- (0.17.0) starts on this database again: such a server refuses to start on
-- a database with a migration it does not know. Not a migration: the
-- migrator never runs this file. A second run changes nothing.
--
-- It refuses while any cloud identity exists, and names them: dropping one
-- loses its id, which a cloud's trust rule pins, and a new identity made
-- after going forward again gets a new id. First, on the server that runs
-- 0136, delete each identity the error names
-- (`DELETE /v1/orgs/{org}/cloud-identities/{id}`).
--
-- Before running it:
--   1. scale every Scarab server to zero (no server that ran 0136 may run
--      against the database while this runs, or after it);
--   2. back up the database.
-- Then run it, e.g. `psql "$DATABASE_URL" -v ON_ERROR_STOP=1 -f 0136_revert.sql`
-- (so psql exits non-zero when a statement fails).
--
-- To go back further, run 0135_revert.sql next, then the scripts it names.

BEGIN;

SET LOCAL lock_timeout = '5s';

DO $$
DECLARE
    defined TEXT;
BEGIN
    IF to_regclass('cloud_identities') IS NOT NULL THEN
        SELECT string_agg(format('%s (%s at %s)', id, name, scope), ', ' ORDER BY id)
          INTO defined
          FROM cloud_identities;
        IF defined IS NOT NULL THEN
            RAISE EXCEPTION 'cloud identities exist: %. Delete each one on a server that runs 0136, then run this again', defined;
        END IF;
    END IF;
END
$$;

DROP TABLE IF EXISTS cloud_identities;

DELETE FROM _sqlx_migrations WHERE version = 136;

COMMIT;
