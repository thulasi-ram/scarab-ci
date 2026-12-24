-- no-transaction
--
-- git-bug 0bd6b39: a drain does not store the directories that a finished drain
-- of its Run has stored, so the Depot looks for the records of the Run at the
-- drain's first directory and again when it is recorded. Without this index
-- each look reads every drain record. A drain adds one entry per record. `rollback/0166_revert.sql` undoes it.
--
-- Built CONCURRENTLY, one statement in this file, and built again at start
-- when a build left it invalid: see 0160.
CREATE INDEX CONCURRENTLY IF NOT EXISTS depot_drain_records_run_idx
    ON depot_drain_records (run);
