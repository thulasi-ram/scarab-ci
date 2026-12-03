-- Allowed failures (ADR-0088). `attempts.allowed_failure` marks an Attempt
-- that failed with an exit code its Step's author allowed. A Step is an
-- allowed failure while it is `failed` and its latest Attempt carries the
-- mark: its dependents run and the Run does not fail on it. The mark is set
-- in the same commit as the Step's move to `failed`, and that move first
-- clears it on the Step's latest Attempt, so a Step that fails without a new
-- Attempt (a shared service that never became ready) is never read as
-- allowed. `attempts.exit_code` is the exit code of an Attempt's process,
-- when it exited non-zero and the backend reported it, so an allowed failure
-- can be audited.
--
-- Expand step (ADR-0003): a NOT NULL column with a constant default and a
-- nullable column, both on `attempts`, which Postgres 11 and later add in
-- the catalog without rewriting a row. Existing Attempts are not allowed and
-- have no exit code. A server built before these columns ignores them, and
-- an Attempt it inserts takes the default `false`, so it can never write an
-- allowed failure. The one ALTER takes an ACCESS EXCLUSIVE lock on
-- `attempts` for that moment and waits at most 5 s for it; on a busy
-- database the start then fails with `canceling statement due to lock
-- timeout` and the Pod's restart runs it again.
--
-- During a rolling upgrade, a server built before this migration cannot
-- read the stored Pipeline of a Run that uses `allow_failure` or reads
-- `run.steps`: it refuses the Steps it would launch for that Run (they fail
-- as Config) and refuses the reads that need the Pipeline, so such a Run
-- fails rather than passing. Finish the upgrade before using
-- `allow_failure`.

SET LOCAL lock_timeout = '5s';

ALTER TABLE attempts
    ADD COLUMN exit_code INTEGER,
    ADD COLUMN allowed_failure BOOLEAN NOT NULL DEFAULT false;
