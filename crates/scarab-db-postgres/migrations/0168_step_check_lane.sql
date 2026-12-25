-- The Check lane a Step counts toward, beside its spec. The server reads it
-- with every claim, every pass over a Run's Steps and every page of the Run
-- list, and a spec is often large enough to be stored out of line: reading
-- one short name out of it made Postgres fetch and unpack the whole spec.
--
-- NULL for a Step in the default lane, whose verdict is the Run's status, and
-- for every Step stored before this migration: no released server before it
-- accepts `check_lane:`, so no Step of theirs has a lane.
--
-- Expand step (ADR-0003): a nullable column with no default, which Postgres
-- adds in the catalog without rewriting a row. The ALTER takes an ACCESS
-- EXCLUSIVE lock on `step_runs` for that moment and waits at most 5 s for it;
-- on a busy database the start then fails with `canceling statement due to
-- lock timeout` and the Pod's restart runs it again.
-- `rollback/0168_revert.sql` undoes it.

SET LOCAL lock_timeout = '5s';

ALTER TABLE step_runs ADD COLUMN check_lane TEXT;
