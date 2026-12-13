-- Concurrency policy `replace-waiting` (ADR-0092): a newer Run of a group
-- replaces every older Run of it that also holds the policy and has not
-- reached its commit point.
--
-- - runs.commit_points: the ids of the gates and Steps that are the Run's
--   commit point, decided at creation. Written only for a Run whose policy
--   is `replace-waiting`; NULL means the Run is never replaceable, which is
--   how every Run created before this migration reads.
-- - runs.arrived_at: when the Run's trigger arrived (epoch ms; for a
--   webhook, its delivery row's time), written with the commit point. It
--   orders the Runs of a group: newer means arrived later, whichever Run's
--   creation finished first.
-- - runs.replaced_while: where a Run a newer one replaced was stopped:
--   `queued`, `awaiting_approval` or `before_commit_point`. Written with
--   `superseded_by`, cleared with it. No CHECK: on `runs` one would make
--   this ALTER read every row under its lock; the server reads a value it
--   does not know as none.
-- - org_environments.replace_waiting_runs: `allow` (default) or `refuse`;
--   on `refuse` a Run of the Environment neither replaces nor is replaced.
--
-- Expand step (ADR-0003): nullable or defaulted columns, nothing dropped;
-- the index the newer Run's lookup uses is 0141, built CONCURRENTLY. A server built before this migration does not
-- start on a database that has it; see rollback/0140_revert.sql. One
-- already running in a rolling upgrade reads `replace-waiting` as `queue`.

SET LOCAL lock_timeout = '5s';

ALTER TABLE runs
    ADD COLUMN IF NOT EXISTS commit_points TEXT[],
    ADD COLUMN IF NOT EXISTS arrived_at BIGINT,
    ADD COLUMN IF NOT EXISTS replaced_while TEXT;

ALTER TABLE org_environments
    ADD COLUMN IF NOT EXISTS replace_waiting_runs TEXT NOT NULL DEFAULT 'allow'
        CHECK (replace_waiting_runs IN ('allow', 'refuse'));
