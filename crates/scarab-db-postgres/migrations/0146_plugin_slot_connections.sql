-- ADR 0097 §1, §5, §8 (s1): a connection slot may hold several named
-- connections. Bindings are keyed (installation_id, slot, name); each binding
-- that existed becomes the connection named `default`.
--
-- Not expand-only. The rows move to plugin_slot_connections and
-- plugin_connections is dropped, so a server from before this migration that
-- is still running (a RollingUpdate) fails every connection read and write
-- instead of reading one row of a slot that now holds several. Its broker
-- answers 503 until it is replaced. The chart's default `Recreate` has no
-- such window. A server built before this migration does not start on a
-- database that has it; see rollback/0146_revert.sql.
--
-- A new table and a copy, not `ALTER … RENAME`, so the constraint names
-- (`…_pkey`, `…_credential_ref_key`, the checks) are the new table's own.

SET LOCAL lock_timeout = '5s';

-- Locks plugin_installations (the foreign key) before plugin_connections,
-- the order a bind and an uninstall take them in.
CREATE TABLE plugin_slot_connections (
    installation_id TEXT   NOT NULL REFERENCES plugin_installations (id) ON DELETE CASCADE,
    slot            TEXT   NOT NULL CHECK (slot <> ''),
    -- A DNS-1123 label: safe in a broker path, a URL path parameter and a
    -- journal row without encoding. No default: every writer names it.
    name            TEXT   NOT NULL CHECK (name ~ '^[a-z0-9]([a-z0-9-]{0,61}[a-z0-9])?$'),
    base_url        TEXT   NOT NULL CHECK (base_url LIKE 'http://%' OR base_url LIKE 'https://%'),
    -- `none` is a passthrough connection (ADR-0090, migration 0138).
    auth_scheme     TEXT   NOT NULL CHECK (auth_scheme IN ('bearer', 'none')),
    -- The SecretProvider key of the credential; unique across every
    -- connection, so no connection can be served another's credential.
    credential_ref  TEXT   NOT NULL UNIQUE,
    -- The ONLY trust anchors for `base_url` when set; NULL = platform roots.
    ca_pem          TEXT,
    updated_by      TEXT   NOT NULL,
    updated_at      BIGINT NOT NULL,
    PRIMARY KEY (installation_id, slot, name)
);

-- An older server still running may be binding or unbinding a connection
-- right now. EXCLUSIVE waits for its transaction and keeps the next one out
-- until this one commits, so no write lands between the copy and the DROP
-- (where it would be lost). It still lets reads through until the DROP. A
-- deadlock with an older server's uninstall aborts this migration; the next
-- start runs it again.
LOCK TABLE plugin_connections IN EXCLUSIVE MODE;

INSERT INTO plugin_slot_connections
    (installation_id, slot, name, base_url, auth_scheme, credential_ref, ca_pem, updated_by,
     updated_at)
SELECT installation_id, slot, 'default', base_url, auth_scheme, credential_ref, ca_pem,
       updated_by, updated_at
  FROM plugin_connections;

DROP TABLE plugin_connections;
