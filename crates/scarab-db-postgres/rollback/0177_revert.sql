-- Revert migration 0177 (a cloud identity's targets), so a server built before
-- it starts on this database again: such a server refuses to start on a
-- database with a migration it does not know. Not a migration: the migrator
-- never runs this file. A second run changes nothing.
--
-- It refuses while any identity has targets, and names them: dropping the
-- column loses their settings, and an older server has no use for them. First,
-- on the server that runs 0177, make each one an identity with no targets
-- (`PUT /v1/orgs/{org}/cloud-identities/{id}` with `"targets": null` and its
-- settings or its audience) or delete it.
--
-- Before running it:
--   1. scale every Scarab server to zero;
--   2. back up the database.
-- Then run it, e.g. `psql "$DATABASE_URL" -v ON_ERROR_STOP=1 -f 0177_revert.sql`
-- (so psql exits non-zero when a statement fails).
--
-- To go back further, run 0176_revert.sql next, then the scripts it names.

BEGIN;

SET LOCAL lock_timeout = '5s';

DO $$
DECLARE
    with_targets TEXT;
BEGIN
    IF EXISTS (SELECT 1 FROM information_schema.columns
               WHERE table_schema = current_schema()
                 AND table_name = 'cloud_identities' AND column_name = 'targets') THEN
        SELECT string_agg(format('%s (%s at %s)', id, name, scope), ', ' ORDER BY id)
          INTO with_targets
          FROM cloud_identities
         WHERE targets IS NOT NULL;
        IF with_targets IS NOT NULL THEN
            RAISE EXCEPTION 'cloud identities with targets exist: %. Take the targets off each one on a server that runs 0177, then run this again', with_targets;
        END IF;
    END IF;
END
$$;

ALTER TABLE IF EXISTS cloud_identities
    DROP CONSTRAINT IF EXISTS cloud_identities_targets,
    DROP COLUMN IF EXISTS targets;

ALTER TABLE IF EXISTS step_credential_exchanges
    DROP COLUMN IF EXISTS target;

DELETE FROM _sqlx_migrations WHERE version = 177;

COMMIT;
