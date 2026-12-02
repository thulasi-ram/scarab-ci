-- `runs.rearm_seq` counts the human interventions committed on a Run: each
-- Rerun, Retry and cancel adds one in the same transaction that writes it
-- (git-bug 05a9dc5, 9e01721). Every writer that ends a Run (the settle, a
-- budget failure, a dead-letter, a cancel) reads the counter before it
-- decides and commits only while it is unchanged, so a Run is never settled
-- over a Rerun the settle did not see.
--
-- Expand step (ADR-0003): a NOT NULL column with a constant default, which
-- Postgres 11 and later add in the catalog without rewriting a row. Existing
-- Runs start at 0. A server built before this column ignores it. The ALTER
-- takes an ACCESS EXCLUSIVE lock on `runs` for that moment and waits at most
-- 5 s for it; on a busy database the start then fails with `canceling
-- statement due to lock timeout` and the Pod's restart runs it again.

SET LOCAL lock_timeout = '5s';

ALTER TABLE runs ADD COLUMN rearm_seq BIGINT NOT NULL DEFAULT 0;
