-- Revert migration 0127 (a secret's Project matched by name ignoring
-- case), so a server built before it starts on this database again. Not a
-- migration: the migrator never runs this file. A second run changes
-- nothing.
--
-- Before running it:
--   1. scale every Scarab server to zero (no server that ran 0127 may run
--      against the database while this runs, or after it);
--   2. back up the database.
-- Then run it, e.g. `psql "$DATABASE_URL" -v ON_ERROR_STOP=1 -f 0127_revert.sql`
-- (so psql exits non-zero when a statement fails).
--
-- What changes: the secrets 0127 set aside go back, still sealed as they
-- were, unless a row of the same exact scope and key is there now, or the
-- row belongs to an Environment deleted since (`env:{org}/{project}/{name}`
-- with no `org_environments` row `(org, name)`): deleting an Environment
-- deleted its secrets, so such a row is dropped with the table. A
-- set-aside row also goes back only while its group's kept row (the same
-- key under the same scope, its Project ignoring case) is still there: a
-- value an admin deleted on the newer server stays deleted, and is not
-- delivered again at the next upgrade (pre-release review 0.14.0 B-7). The
-- older server reads secrets by the exact scope again, so a value stored
-- under a Project spelled differently from its repository stops being
-- delivered to that repository's Runs. A value a newer server wrote for a
-- new key is spelled as its Project and keeps being delivered.
--
-- A newer server's secret store creates the function and the index again
-- when it next starts.
--
-- To go back further, run 0126_revert.sql next, then the scripts it names.

BEGIN;

SET LOCAL lock_timeout = '5s';

DROP INDEX IF EXISTS secrets_scope_match_key;

DO $$
BEGIN
    IF to_regclass('secret_project_case_duplicates') IS NOT NULL
       AND to_regclass('secrets') IS NOT NULL THEN
        INSERT INTO secrets
        SELECT (jsonb_populate_record(NULL::secrets, d.row_data)).*
        FROM secret_project_case_duplicates d
        CROSS JOIN LATERAL (
            SELECT substr(d.row_data->>'scope', 5) AS rest
        ) r
        WHERE EXISTS (SELECT 1 FROM secrets s
                      WHERE s.key = d.row_data->>'key'
                        AND scarab_secret_scope_match(s.scope)
                            = scarab_secret_scope_match(d.row_data->>'scope'))
          AND (NOT starts_with(d.row_data->>'scope', 'env:')
           OR EXISTS (
                SELECT 1 FROM org_environments e
                WHERE e.org = split_part(r.rest, '/', 1)
                  -- The Environment: what follows the org and the Project.
                  AND e.name = substr(r.rest,
                                      length(split_part(r.rest, '/', 1))
                                        + length(split_part(r.rest, '/', 2)) + 3)
           ))
        ON CONFLICT DO NOTHING;
    END IF;
END $$;

DROP TABLE IF EXISTS secret_project_case_duplicates;

DROP FUNCTION IF EXISTS scarab_secret_scope_match(TEXT);

DELETE FROM _sqlx_migrations WHERE version = 127;

COMMIT;
