-- Revert migration 0198 (`run_file_deletion_objects` and
-- `run_file_deletion_rechecks`), so a server built before it starts on this
-- database again: such a server refuses to start on a database with a migration it
-- does not know. Not a migration: the migrator never runs this file. A second run
-- changes nothing.
--
-- Before running it:
--   1. scale every Scarab server to zero;
--   2. back up the database.
-- Then run it, e.g. `psql "$DATABASE_URL" -v ON_ERROR_STOP=1 -f 0198_revert.sql`
-- (so psql exits non-zero when a statement fails).
--
-- It stops while a deletion is not finished, or while the last look after one is due
-- (an hour after it finished): the servers before it count nothing and look only once. Start
-- the newer server and let it finish, or accept it:
--   PGOPTIONS='-c scarab.drop_unfinished_deletions=yes' psql …
--
-- What goes: what the unfinished deletions have counted until now, and what the look
-- after a finished one found. What was deleted stays deleted.
--
-- To go back further, run 0197_revert.sql next, then the scripts it names.

BEGIN;

SET LOCAL lock_timeout = '5s';

DO $$
BEGIN
    IF to_regclass('run_file_deletion_rechecks') IS NOT NULL
       AND current_setting('scarab.drop_unfinished_deletions', true) IS DISTINCT FROM 'yes' THEN
        -- Nested: a second run never reads a table the first dropped.
        IF EXISTS (SELECT 1 FROM run_file_deletions WHERE finished_at IS NULL)
           OR EXISTS (SELECT 1 FROM run_file_deletion_rechecks WHERE checked_at IS NULL) THEN
            RAISE EXCEPTION 'files of a Run are still being deleted: let the deletion finish '
                'and wait an hour, or set scarab.drop_unfinished_deletions to yes; nothing '
                'was changed';
        END IF;
    END IF;
END
$$;

ALTER TABLE IF EXISTS run_file_deletion_kinds DROP COLUMN IF EXISTS listed_at;
DROP TABLE IF EXISTS run_file_deletion_rechecks;
DROP TABLE IF EXISTS run_file_deletion_objects;

DELETE FROM _sqlx_migrations WHERE version = 198;

COMMIT;
