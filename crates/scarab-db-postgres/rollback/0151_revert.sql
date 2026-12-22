-- Revert migration 0151 (`step_runs.gate_connections`), so a server built
-- before it starts on this database again: such a server refuses to start
-- on a database with a migration it does not know. Not a migration: the
-- migrator never runs this file. A second run changes nothing.
--
-- Which connection each plugin gate chose is lost. A server before 0151
-- lists no `connections` on a pending wait, and a plugin then calls
-- `default`, so this script refuses to run while a plugin gate of a Run
-- that has not ended (its gate ended or not: the Run can still rerun it)
-- chose a connection other than `default`: let those Runs end, or cancel
-- them, first. It prints the ids of the ended Runs whose plugin gate chose
-- another connection (the first 200; the backup from step 2 below holds
-- every choice, in `step_runs.gate_connections`): after this revert, do not
-- rerun such a Run (a rerun reopens it, and its plugin would call
-- `default`).
--
-- Before running it:
--   1. scale every Scarab server to zero (no server that ran 0151 may run
--      against the database while this runs, or after it);
--   2. back up the database;
--   3. run 0154_revert.sql, 0153_revert.sql and 0152_revert.sql first,
--      whichever were applied.
-- Then run it, e.g. `psql "$DATABASE_URL" -v ON_ERROR_STOP=1 -f 0151_revert.sql`
-- (so psql exits non-zero when a statement fails).
--
-- To go back further, run 0150_revert.sql next, then the scripts it names.

BEGIN;

SET LOCAL lock_timeout = '5s';

DO $$
DECLARE
    ended TEXT[];
    shown CONSTANT INT := 200;
BEGIN
    -- PL/pgSQL plans each statement when it first runs, so the queries
    -- below do not fail on a second run, after the column is gone.
    IF EXISTS (
        SELECT 1 FROM information_schema.columns
         WHERE table_schema = current_schema()
           AND table_name = 'step_runs' AND column_name = 'gate_connections'
    ) THEN
        IF EXISTS (
            SELECT 1
              FROM step_runs s
              JOIN runs r ON r.id = s.run_id,
                   jsonb_each_text(s.gate_connections) c
             WHERE s.gate_kind = 'plugin'
               AND r.status IN ('pending', 'running', 'suspended')
               AND c.value <> 'default'
        ) THEN
            RAISE EXCEPTION 'a plugin gate of a Run that has not ended chose a connection other '
                'than `default`, which a server before migration 0151 would not tell its '
                'plugin: let those Runs end, or cancel them; nothing was changed';
        END IF;
        SELECT array_agg(DISTINCT s.run_id ORDER BY s.run_id) INTO ended
          FROM step_runs s
          JOIN runs r ON r.id = s.run_id,
               jsonb_each_text(s.gate_connections) c
         WHERE s.gate_kind = 'plugin'
           AND r.status NOT IN ('pending', 'running', 'suspended')
           AND c.value <> 'default';
        IF ended IS NOT NULL THEN
            RAISE NOTICE '% ended Runs have a plugin gate that chose a connection other than '
                '`default`: do not rerun them on a server before migration 0151, whose plugin '
                'would call `default`. Their ids: %', cardinality(ended),
                array_to_string(ended[1:shown], ', ')
                || CASE WHEN cardinality(ended) > shown
                     THEN format(', and %s more, in the backup', cardinality(ended) - shown)
                     ELSE '' END;
        END IF;
        ALTER TABLE step_runs DROP COLUMN gate_connections;
    END IF;
END
$$;

DELETE FROM _sqlx_migrations WHERE version = 151;

COMMIT;
