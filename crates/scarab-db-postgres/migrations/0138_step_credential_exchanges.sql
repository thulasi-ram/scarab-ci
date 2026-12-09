-- Step credential exchanges and passthrough plugin connections (ADR-0090).
--
-- A `certificate` cloud identity is served by a plugin: for each Step that
-- holds one, core starts an exchange, hands the plugin a single-use token,
-- signs the CSR the plugin sends with it, and lets the plugin send the
-- cloud the requests its manifest declares through a passthrough
-- connection. The plugin's calls may land on any server replica, so the
-- exchange is a row here.
--
-- `token_sha256` is the SHA-256 (hex) of the token, never the token: whoever
-- reads this table cannot take part in an exchange. `installation_id` is the
-- installation the exchange was started with; only its calls use the token.
-- The Step the certificate is for (`org` … `step_id`, the Environment or
-- none) and the identity's settings when the exchange started are copied
-- here, so signing and the broker's checks read one row. `certificate` is
-- the leaf core signed (DER), set once. `passthrough_calls` counts the
-- plugin's requests on its passthrough connection with this token; the
-- broker refuses one past the budget (`MAX_EXCHANGE_PASSTHROUGH_CALLS`,
-- 4). A row lives about a minute
-- (`expires_at`, unix ms), is deleted when core has the plugin's answer,
-- and expired rows are deleted when the next exchange starts.
--
-- A passthrough connection (`auth_scheme = 'none'`) stores no credential:
-- its `credential_ref` is a server-minted key that names no secret.
--
-- Expand step (ADR-0003): a new table and a wider check. A server built
-- before this migration does not start on a database that has it (the
-- migrator finds a migration it does not know); see
-- rollback/0138_revert.sql.

SET LOCAL lock_timeout = '5s';

CREATE TABLE IF NOT EXISTS step_credential_exchanges (
    token_sha256 TEXT PRIMARY KEY CHECK (token_sha256 ~ '^[0-9a-f]{64}$'),
    installation_id TEXT NOT NULL,
    identity_id TEXT NOT NULL CHECK (identity_id ~ '^ci[a-z2-7]{24}$'),
    identity_name TEXT NOT NULL,
    org TEXT NOT NULL,
    project TEXT NOT NULL,
    environment_id TEXT,
    environment_name TEXT,
    run_id TEXT NOT NULL,
    attempt_id TEXT NOT NULL,
    step_id TEXT NOT NULL,
    settings JSONB NOT NULL CHECK (jsonb_typeof(settings) = 'object'),
    certificate BYTEA,
    passthrough_calls INT NOT NULL DEFAULT 0 CHECK (passthrough_calls >= 0),
    created_at BIGINT NOT NULL,
    expires_at BIGINT NOT NULL,
    CONSTRAINT step_credential_exchanges_environment
        CHECK ((environment_id IS NULL) = (environment_name IS NULL))
);

CREATE INDEX IF NOT EXISTS step_credential_exchanges_expires_at
    ON step_credential_exchanges (expires_at);

ALTER TABLE plugin_connections
    DROP CONSTRAINT IF EXISTS plugin_connections_auth_scheme_check;
ALTER TABLE plugin_connections
    ADD CONSTRAINT plugin_connections_auth_scheme_check
    CHECK (auth_scheme IN ('bearer', 'none'));
