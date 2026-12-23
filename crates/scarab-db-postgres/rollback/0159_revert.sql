-- Revert migration 0159 (a cloud identity limited to one library), so a server
-- built before it starts on this database again: such a server refuses to
-- start on a database with a migration it does not know. Not a migration: the
-- migrator never runs this file. A second run changes nothing.
--
-- It refuses while any identity has a limit, and names them: an older server
-- does not read the limit, and would give the identity to any Step that asks
-- for it. First, on the server that runs 0159, take the limit off each one
-- (`PUT /v1/orgs/{org}/cloud-identities/{id}` with `"only_library": null`) or
-- delete it, and change what the cloud lets it do if it needs to.
--
-- Before running it:
--   1. scale every Scarab server to zero;
--   2. back up the database.
-- Then run it, e.g. `psql "$DATABASE_URL" -v ON_ERROR_STOP=1 -f 0159_revert.sql`
-- (so psql exits non-zero when a statement fails).
--
-- To go back further, run 0158_revert.sql next, then the scripts it names.

BEGIN;

SET LOCAL lock_timeout = '5s';

DO $$
DECLARE
    limited TEXT;
BEGIN
    IF EXISTS (SELECT 1 FROM information_schema.columns
               WHERE table_schema = current_schema()
                 AND table_name = 'cloud_identities' AND column_name = 'library_source') THEN
        SELECT string_agg(format('%s (%s at %s)', id, name, scope), ', ' ORDER BY id)
          INTO limited
          FROM cloud_identities
         WHERE library_source IS NOT NULL;
        IF limited IS NOT NULL THEN
            RAISE EXCEPTION 'cloud identities limited to a library exist: %. Take the limit off each one on a server that runs 0159, then run this again', limited;
        END IF;
    END IF;
END
$$;

ALTER TABLE IF EXISTS cloud_identities
    DROP CONSTRAINT IF EXISTS cloud_identities_library_limit,
    DROP COLUMN IF EXISTS library_repository_id,
    DROP COLUMN IF EXISTS library_source;

DELETE FROM _sqlx_migrations WHERE version = 159;

COMMIT;
