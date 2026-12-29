-- Revert migration 0182 (cloud identities usable before approval), so a server
-- built before it starts on this database again: such a server refuses to start
-- on a database with a migration it does not know. Not a migration: the
-- migrator never runs this file. A second run changes nothing.
--
-- It refuses while any identity is usable before approval, and names them.
-- Without the column each would become an ordinary identity with the id it has:
-- the cloud rule for a plan's role, if it pins that id alone, would then admit
-- approved Steps only, and nobody chose that. First delete them on the server
-- that runs 0182 (`DELETE /v1/orgs/{org}/cloud-identities/{id}`): the mark
-- cannot be taken off one.
--
-- Let the Runs that use one end, or cancel them, before that: an older server
-- refuses their Steps, their Reruns and their Retries.
--
-- Before running it:
--   1. scale every Scarab server to zero;
--   2. back up the database.
-- Then run it, e.g. `psql "$DATABASE_URL" -v ON_ERROR_STOP=1 -f 0182_revert.sql`
-- (so psql exits non-zero when a statement fails).
--
-- To go back further, run 0181_revert.sql next, then the scripts it names.

BEGIN;

SET LOCAL lock_timeout = '5s';

DO $$
DECLARE
    marked TEXT;
BEGIN
    IF EXISTS (SELECT 1 FROM information_schema.columns
               WHERE table_schema = current_schema()
                 AND table_name = 'cloud_identities'
                 AND column_name = 'usable_before_approval') THEN
        SELECT string_agg(format('%s (%s at %s)', id, name, scope), ', ' ORDER BY id)
          INTO marked
          FROM cloud_identities
         WHERE usable_before_approval;
        IF marked IS NOT NULL THEN
            RAISE EXCEPTION 'cloud identities usable before approval exist: %. Delete each one on a server that runs 0182, then run this again', marked;
        END IF;
    END IF;
END
$$;

ALTER TABLE IF EXISTS cloud_identities
    DROP CONSTRAINT IF EXISTS cloud_identities_before_approval_scope,
    DROP COLUMN IF EXISTS usable_before_approval;

ALTER TABLE IF EXISTS step_credential_exchanges
    DROP CONSTRAINT IF EXISTS step_credential_exchanges_one_environment,
    DROP COLUMN IF EXISTS before_approval_environment_id;

DELETE FROM _sqlx_migrations WHERE version = 182;

COMMIT;
