-- What a Run needs when it is not known who started it, in an Environment that
-- refuses self-approval (ADR-0112): `two_approvals` (default, as before) or
-- `usual_approvals`.
--
-- Expand step (ADR-0003): a column with a constant default, so no row is
-- rewritten. A server from before it does not read it and asks for two people.
--
-- `rollback/0194_revert.sql` keeps the column.

SET LOCAL lock_timeout = '5s';

ALTER TABLE org_environments
    ADD COLUMN IF NOT EXISTS unknown_starter TEXT NOT NULL DEFAULT 'two_approvals'
        CHECK (unknown_starter IN ('two_approvals', 'usual_approvals'));
