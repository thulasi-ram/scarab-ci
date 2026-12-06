-- Revert migration 0130 (a library trust names its source's host, owner
-- and repository ignoring case), so a server built before it starts on this
-- database again. Not a migration: the migrator never runs this file. A
-- second run changes nothing.
--
-- Before running it:
--   1. scale every Scarab server to zero (no server that ran 0130 may run
--      against the database while this runs, or after it);
--   2. back up the database.
-- Then run it, e.g. `psql "$DATABASE_URL" -v ON_ERROR_STOP=1 -f 0130_revert.sql`
-- (so psql exits non-zero when a statement fails).
--
-- What changes: the trust rows 0130 set aside go back, unless a row of the
-- same exact source (and grant) is there now. A set-aside row goes back
-- only while its group's kept row (same org, key and grant) is still
-- there: a trust an admin removed on the newer server stays removed, so
-- its other spelling does not give a library forge credentials again
-- (pre-release review 0.14.0 B-7). The older server compares trust by the
-- exact source again, so a trust spelled differently from the source a
-- library was fetched from stops applying to it.
--
-- To go back further, run 0129_revert.sql next, then the scripts it names.

BEGIN;

SET LOCAL lock_timeout = '5s';

DROP INDEX IF EXISTS library_trusted_sources_key;
DROP INDEX IF EXISTS library_source_grants_key;

DO $$
BEGIN
    IF to_regclass('library_trust_case_duplicates') IS NOT NULL THEN
        INSERT INTO library_trusted_sources
        SELECT (jsonb_populate_record(NULL::library_trusted_sources, d.row_data)).*
        FROM library_trust_case_duplicates d
        WHERE d.source_table = 'library_trusted_sources'
          AND EXISTS (SELECT 1 FROM library_trusted_sources t
                      WHERE t.org = d.row_data->>'org'
                        AND scarab_library_trust_key(t.source)
                            = scarab_library_trust_key(d.row_data->>'source'))
        ON CONFLICT DO NOTHING;
        INSERT INTO library_source_grants
        SELECT (jsonb_populate_record(NULL::library_source_grants, d.row_data)).*
        FROM library_trust_case_duplicates d
        WHERE d.source_table = 'library_source_grants'
          AND EXISTS (SELECT 1 FROM library_source_grants g
                      WHERE g.org = d.row_data->>'org'
                        AND g.trust_grant = d.row_data->>'trust_grant'
                        AND scarab_library_trust_key(g.source)
                            = scarab_library_trust_key(d.row_data->>'source'))
        ON CONFLICT DO NOTHING;
    END IF;
END $$;

DROP TABLE IF EXISTS library_trust_case_duplicates;

DROP FUNCTION IF EXISTS scarab_library_trust_key(TEXT);

DELETE FROM _sqlx_migrations WHERE version = 130;

COMMIT;
