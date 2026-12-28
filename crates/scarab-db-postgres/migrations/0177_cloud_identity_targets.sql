-- ADR 0105: a cloud identity's targets. `targets` is an object of a target's
-- name to its plugin settings (a `certificate` identity) or to
-- `{"audience": "..."}` (a `token` one). NULL: an identity with no targets,
-- as every one before.
--
-- An identity with targets has its settings nowhere else: `settings` is `{}`,
-- and a token's `audience` is the fixed `scarab:targets`, which no cloud
-- accepts. A server from before this migration reads the row as an identity
-- with no settings, or with that audience: it lists the org's identities, and
-- the CHECK refuses what it would write over the row.
--
-- `step_credential_exchanges.target` is the target an exchange's certificate
-- names; NULL names none. A row lives about a minute, so there is nothing to
-- fill in.
--
-- Expand step (ADR-0003): nullable columns, no backfill. See
-- rollback/0177_revert.sql.

SET LOCAL lock_timeout = '5s';

ALTER TABLE cloud_identities
    ADD COLUMN targets JSONB,
    ADD CONSTRAINT cloud_identities_targets CHECK (
        targets IS NULL
        OR (
            jsonb_typeof(targets) = 'object'
            AND targets <> '{}'::jsonb
            AND settings = '{}'::jsonb
            AND (form <> 'token' OR audience = 'scarab:targets')
        )
    );

ALTER TABLE step_credential_exchanges
    ADD COLUMN target TEXT;
