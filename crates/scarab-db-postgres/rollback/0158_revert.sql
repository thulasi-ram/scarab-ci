-- Revert migration 0158 (the repository ids of library versions, trust grants
-- and cloud identity choices), so a server built before it starts on this
-- database again: such a server refuses to start on a database with a
-- migration it does not know. Not a migration: the migrator never runs this
-- file. A second run changes nothing.
--
-- An older server matches a grant or a choice by the source's name alone. So
-- one given to another repository than an installed version is from is deleted
-- first: the older server would give it to that version. An org admin gives it
-- again where it is wanted. The others stay.
--
-- Before running it:
--   1. scale every Scarab server to zero;
--   2. back up the database.
-- Then run it, e.g. `psql "$DATABASE_URL" -v ON_ERROR_STOP=1 -f 0158_revert.sql`
-- (so psql exits non-zero when a statement fails).
--
-- To go back further, run 0157_revert.sql next, then the scripts it names.

BEGIN;

SET LOCAL lock_timeout = '5s';

DO $$
BEGIN
    IF EXISTS (SELECT 1 FROM information_schema.columns
               WHERE table_schema = current_schema()
                 AND table_name = 'library_versions' AND column_name = 'repository_id') THEN
        DELETE FROM library_trusted_sources g
        WHERE EXISTS (
            SELECT 1 FROM library_installations i
            JOIN library_versions v ON v.org = i.org AND v.content_hash = i.content_hash
            WHERE i.org = g.org
              AND scarab_library_trust_key(regexp_replace(v.source, '@[^@/]*$', ''))
                = scarab_library_trust_key(g.source)
              AND v.repository_id IS DISTINCT FROM g.repository_id);
        DELETE FROM library_source_grants g
        WHERE EXISTS (
            SELECT 1 FROM library_installations i
            JOIN library_versions v ON v.org = i.org AND v.content_hash = i.content_hash
            WHERE i.org = g.org
              AND scarab_library_trust_key(regexp_replace(v.source, '@[^@/]*$', ''))
                = scarab_library_trust_key(g.source)
              AND v.repository_id IS DISTINCT FROM g.repository_id);
        DELETE FROM library_cloud_identities g
        WHERE EXISTS (
            SELECT 1 FROM library_installations i
            JOIN library_versions v ON v.org = i.org AND v.content_hash = i.content_hash
            WHERE i.org = g.org
              AND scarab_library_trust_key(regexp_replace(v.source, '@[^@/]*$', ''))
                = scarab_library_trust_key(g.source)
              AND v.repository_id IS DISTINCT FROM g.repository_id);
    END IF;
END $$;

ALTER TABLE library_versions DROP COLUMN IF EXISTS repository_id;
ALTER TABLE library_trusted_sources DROP COLUMN IF EXISTS repository_id;
ALTER TABLE library_source_grants DROP COLUMN IF EXISTS repository_id;
ALTER TABLE IF EXISTS library_cloud_identities DROP COLUMN IF EXISTS repository_id;

DELETE FROM _sqlx_migrations WHERE version = 158;

COMMIT;
