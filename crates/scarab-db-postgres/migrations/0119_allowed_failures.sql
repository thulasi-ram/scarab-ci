-- Allowed failures (ADR-0088). `step_runs.allowed_failure` marks a Step
-- that is `failed` with an exit code its author allowed: its dependents run
-- and the Run does not fail on it. It is set in the same commit as the move
-- to `failed`, and every later status change clears it.
-- `attempts.exit_code` is the exit code of an Attempt's process, when it
-- exited non-zero and the backend reported it, so an allowed failure can be
-- audited.
--
-- Expand step (ADR-0003): a NOT NULL column with a constant default and a
-- nullable column, which Postgres 11 and later add in the catalog without
-- rewriting a row. Existing Steps are not allowed failures and existing
-- Attempts have no exit code. A server built before these columns ignores
-- them. Each ALTER takes an ACCESS EXCLUSIVE lock on its table for that
-- moment and waits at most 5 s for it; on a busy database the start then
-- fails with `canceling statement due to lock timeout` and the Pod's restart
-- runs it again.

SET LOCAL lock_timeout = '5s';

ALTER TABLE step_runs ADD COLUMN allowed_failure BOOLEAN NOT NULL DEFAULT false;
ALTER TABLE attempts ADD COLUMN exit_code INTEGER;
