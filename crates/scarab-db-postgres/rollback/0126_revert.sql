-- Revert migration 0126 (Project overlays and privilege grants matched by
-- name ignoring case), so a server built before it starts on this database
-- again. Not a migration: the migrator never runs this file. A second run
-- changes nothing.
--
-- Before running it:
--   1. scale every Scarab server to zero (no server that ran 0126 may run
--      against the database while this runs, or after it);
--   2. back up the database.
-- Then run it, e.g. `psql "$DATABASE_URL" -v ON_ERROR_STOP=1 -f 0126_revert.sql`
-- (so psql exits non-zero when a statement fails).
--
-- What changes: the rows 0126 set aside go back into their tables, unless
-- their Environment is gone or a row of the same exact name is there now.
-- A set-aside row goes back only while its group's kept row (same org,
-- Environment and name ignoring case) is still there: an overlay or grant
-- an admin deleted on the newer server stays deleted, and does not come
-- back at the next upgrade (pre-release review 0.14.0 B-7).
-- The older server matches overlays and grants by the exact name again, so
-- a row whose name is spelled differently from its Project's stops applying
-- to that Project's Runs (an overlay's stricter rules are then shown but
-- not in force). A row a newer server wrote is spelled as its Project and
-- keeps applying.
--
-- To go back further, run 0125_revert.sql next, then the scripts it names.

BEGIN;

SET LOCAL lock_timeout = '5s';

DROP INDEX IF EXISTS environment_project_overlays_project_key;
DROP INDEX IF EXISTS environment_project_privilege_grants_project_key;

DO $$
BEGIN
    IF to_regclass('environment_project_case_duplicates') IS NOT NULL THEN
        INSERT INTO environment_project_overlays
        SELECT (jsonb_populate_record(NULL::environment_project_overlays, d.row_data)).*
        FROM environment_project_case_duplicates d
        WHERE d.source_table = 'environment_project_overlays'
          AND EXISTS (SELECT 1 FROM org_environments e
                      WHERE e.org = d.row_data->>'org' AND e.name = d.row_data->>'environment')
          AND EXISTS (SELECT 1 FROM environment_project_overlays o
                      WHERE o.org = d.row_data->>'org'
                        AND o.environment = d.row_data->>'environment'
                        AND lower(o.project COLLATE "C")
                            = lower((d.row_data->>'project') COLLATE "C"))
        ON CONFLICT DO NOTHING;

        INSERT INTO environment_project_privilege_grants
        SELECT (jsonb_populate_record(NULL::environment_project_privilege_grants, d.row_data)).*
        FROM environment_project_case_duplicates d
        WHERE d.source_table = 'environment_project_privilege_grants'
          AND EXISTS (SELECT 1 FROM org_environments e
                      WHERE e.org = d.row_data->>'org' AND e.name = d.row_data->>'environment')
          AND EXISTS (SELECT 1 FROM environment_project_privilege_grants g
                      WHERE g.org = d.row_data->>'org'
                        AND g.environment = d.row_data->>'environment'
                        AND lower(g.project COLLATE "C")
                            = lower((d.row_data->>'project') COLLATE "C"))
        ON CONFLICT DO NOTHING;
    END IF;
END $$;

DROP TABLE IF EXISTS environment_project_case_duplicates;

DELETE FROM _sqlx_migrations WHERE version = 126;

COMMIT;
