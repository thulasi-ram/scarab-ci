-- Whether whoever asked for a Run counts as an approver of its Environment
-- approval gates (ADR-0112): `allow` (default, as before) or `refuse`.
--
-- Expand step (ADR-0003): a column with a constant default, so no row is
-- rewritten. A server from before it does not read it: it counts the approval
-- and launches the Step. Set `refuse` once every server runs this version.
--
-- `rollback/0191_revert.sql` keeps the column.

SET LOCAL lock_timeout = '5s';

ALTER TABLE org_environments
    ADD COLUMN IF NOT EXISTS self_approval TEXT NOT NULL DEFAULT 'allow'
        CHECK (self_approval IN ('allow', 'refuse'));
