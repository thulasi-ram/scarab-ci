-- Revert migration 0197 (`run_file_deletions`, `run_file_deletion_kinds` and the
-- trigger `runs_files_being_deleted`), so a server built before it starts on this
-- database again: such a server refuses to start on a database with a migration it
-- does not know. Not a migration: the migrator never runs this file. A second run
-- changes nothing.
--
-- Before running it:
--   1. scale every Scarab server to zero;
--   2. back up the database;
--   3. keep the record of the deletions that were asked for, as it goes:
--      \copy run_file_deletions TO 'run_file_deletions.csv' CSV HEADER
--      \copy run_file_deletion_kinds TO 'run_file_deletion_kinds.csv' CSV HEADER
-- Then run it, e.g. `psql "$DATABASE_URL" -v ON_ERROR_STOP=1 -f 0197_revert.sql`
-- (so psql exits non-zero when a statement fails).
--
-- What goes: both tables with their rows. The audit log keeps who asked and when.
-- What was deleted stays deleted.
--
-- It stops while a deletion is not finished, as the files of that Run could be read
-- again. Start the newer server and let it finish, or accept it:
--   PGOPTIONS='-c scarab.drop_unfinished_deletions=yes' psql …
-- To see them:
--   SELECT run_id, reason FROM run_file_deletions WHERE finished_at IS NULL;
--
-- To go back further, run 0196_revert.sql next, then the scripts it names.

BEGIN;

SET LOCAL lock_timeout = '5s';

DO $$
BEGIN
    IF to_regclass('run_file_deletions') IS NOT NULL
       AND current_setting('scarab.drop_unfinished_deletions', true) IS DISTINCT FROM 'yes' THEN
        -- Nested: a second run never reads a table the first dropped.
        IF EXISTS (SELECT 1 FROM run_file_deletions WHERE finished_at IS NULL) THEN
            RAISE EXCEPTION 'files of a Run are still being deleted, and a server before '
                'migration 0197 would show them again: let the deletion finish, or set '
                'scarab.drop_unfinished_deletions to yes; nothing was changed';
        END IF;
    END IF;
END
$$;

DROP TRIGGER IF EXISTS runs_files_being_deleted ON runs;
DROP FUNCTION IF EXISTS runs_files_being_deleted();
DROP TABLE IF EXISTS run_file_deletion_kinds;
DROP TABLE IF EXISTS run_file_deletions;
DROP FUNCTION IF EXISTS run_file_deletions_are_a_record();

DELETE FROM _sqlx_migrations WHERE version = 197;

COMMIT;
