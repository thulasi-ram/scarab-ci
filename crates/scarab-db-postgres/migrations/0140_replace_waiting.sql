-- Concurrency policy `replace-waiting` (ADR-0092): a newer Run of a group
-- replaces every older Run of it that also holds the policy and has not
-- reached its commit point.
--
-- - runs.commit_points: the ids of the gates and Steps that are the Run's
--   commit point, decided at creation. Written only for a Run whose policy
--   is `replace-waiting`; NULL means the Run is never replaceable, which is
--   how every Run created before this migration reads.
-- - runs.replaced_while: where a Run a newer one replaced was stopped:
--   `queued`, `awaiting_approval` or `before_commit_point`. Written with
--   `superseded_by`, cleared with it.
-- - org_environments.replace_waiting_runs: `allow` (default) or `refuse`;
--   on `refuse` a Run of the Environment neither replaces nor is replaced.
--
-- Expand step (ADR-0003): nullable or defaulted columns and one partial
-- index, nothing dropped. A server built before this migration does not
-- start on a database that has it; see rollback/0140_revert.sql. One
-- already running in a rolling upgrade reads `replace-waiting` as `queue`.

SET LOCAL lock_timeout = '5s';

ALTER TABLE runs
    ADD COLUMN IF NOT EXISTS commit_points TEXT[],
    ADD COLUMN IF NOT EXISTS replaced_while TEXT
        CHECK (replaced_while IN ('queued', 'awaiting_approval', 'before_commit_point'));

ALTER TABLE org_environments
    ADD COLUMN IF NOT EXISTS replace_waiting_runs TEXT NOT NULL DEFAULT 'allow'
        CHECK (replace_waiting_runs IN ('allow', 'refuse'));

CREATE INDEX IF NOT EXISTS runs_replace_waiting_idx ON runs (concurrency_group, created_at)
    WHERE concurrency_policy = 'replace-waiting';
