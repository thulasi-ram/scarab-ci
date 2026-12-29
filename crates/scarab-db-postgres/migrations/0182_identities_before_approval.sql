-- ADR 0107: a cloud identity a Step may have before anyone approves the Run.
-- `cloud_identities.usable_before_approval` is set when an identity is made and
-- never changes; no UPDATE names it, an older server's included. The CHECK
-- keeps it to the scopes that name an Environment.
--
-- `step_credential_exchanges.before_approval_environment_id` is the
-- Environment's id in the exchange of such an identity, whose certificate says
-- `before-approval-<id>`. `environment_id` and `environment_name` are then
-- NULL, so an older server that answers the exchange signs a certificate that
-- names no Environment (`none`), never one that says the Environment admitted
-- the Step. A row lives about a minute, so there is nothing to fill in.
--
-- Expand step (ADR-0003): a constant default, which rewrites no table, and a
-- nullable column; no backfill. See rollback/0182_revert.sql.

SET LOCAL lock_timeout = '5s';

ALTER TABLE cloud_identities
    ADD COLUMN usable_before_approval BOOLEAN NOT NULL DEFAULT false,
    ADD CONSTRAINT cloud_identities_before_approval_scope CHECK (
        NOT usable_before_approval OR scope LIKE 'env:%' OR scope LIKE 'orgenv:%'
    );

ALTER TABLE step_credential_exchanges
    ADD COLUMN before_approval_environment_id TEXT,
    ADD CONSTRAINT step_credential_exchanges_one_environment CHECK (
        before_approval_environment_id IS NULL
        OR (environment_id IS NULL AND environment_name IS NULL)
    );
