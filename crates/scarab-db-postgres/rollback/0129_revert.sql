-- Revert migration 0129 (role bindings matched by the Project's name
-- ignoring case), so a server built before it starts on this database
-- again. Not a migration: the migrator never runs this file. A second run
-- changes nothing.
--
-- Before running it:
--   1. scale every Scarab server to zero (no server that ran 0129 may run
--      against the database while this runs, or after it);
--   2. back up the database.
-- Then run it, e.g. `psql "$DATABASE_URL" -v ON_ERROR_STOP=1 -f 0129_revert.sql`
-- (so psql exits non-zero when a statement fails).
--
-- What changes: the rows 0129 set aside go back into `rbac_bindings`,
-- unless a row of the same exact name is there now. A set-aside row goes
-- back only while its group's kept row (same subject, org and name
-- ignoring case) is still there: a binding the newer server deleted (an
-- imported role of someone who left the org, or of an unlinked account)
-- stays deleted, and does not come back at the next upgrade (pre-release
-- review 0.14.0 B-7). A revoke keeps its row, so a revoked binding's
-- other spellings go back. The older server
-- matches bindings by the exact name again, so a binding whose name is
-- spelled differently from its Project's stops granting its role there. A
-- row a newer server wrote is spelled as its Project and keeps applying.
--
-- To go back further, run 0128_revert.sql next, then the scripts it names.

BEGIN;

SET LOCAL lock_timeout = '5s';

DROP INDEX IF EXISTS rbac_bindings_project_key;

DO $$
BEGIN
    IF to_regclass('rbac_binding_case_duplicates') IS NOT NULL THEN
        INSERT INTO rbac_bindings
        SELECT (jsonb_populate_record(NULL::rbac_bindings, d.row_data)).*
        FROM rbac_binding_case_duplicates d
        WHERE EXISTS (SELECT 1 FROM rbac_bindings b
                      WHERE b.subject = d.row_data->>'subject'
                        AND b.org = d.row_data->>'org'
                        AND lower(b.project COLLATE "C")
                            = lower((d.row_data->>'project') COLLATE "C"))
        ON CONFLICT DO NOTHING;
    END IF;
END $$;

DROP TABLE IF EXISTS rbac_binding_case_duplicates;

DELETE FROM _sqlx_migrations WHERE version = 129;

COMMIT;
