-- ADR-0102 (git-bug 6cba003, e2b1bc6): a readable address of a Plugin
-- endpoint, which an org admin can point at another installation.
--
-- - `plugin_endpoint_addresses`: one row per address an org ever had. A row
--   is never deleted. It keeps the id of an uninstalled installation, so it
--   has no foreign key; `plugin_installation_names` says that the id is gone,
--   when, and what the installation was called.
-- - `endpoint_path` on codes and grants: the endpoint the person agreed to.
--   NULL for a row written before this migration or by an older server, whose
--   `resource` names the path itself.
--
-- Expand step (ADR-0003): a new table and index, and two nullable columns; no
-- existing row is written. The index is built over the live grants while
-- writes to `oauth_grants` wait; the timeout bounds the wait for the locks, as
-- for every migration since 0110.

SET LOCAL lock_timeout = '5s';

CREATE TABLE plugin_endpoint_addresses (
    org             TEXT   NOT NULL,
    label           TEXT   NOT NULL CHECK (label ~ '^[a-z0-9]([a-z0-9-]{0,61}[a-z0-9])?$'),
    installation_id TEXT   NOT NULL,
    endpoint_path   TEXT   NOT NULL,
    -- One more with each change: a change names the version it was judged
    -- against.
    version         BIGINT NOT NULL,
    set_by          TEXT   NOT NULL,
    set_at          BIGINT NOT NULL,
    -- An admin stopped using it; a move sets it back to NULL.
    stopped_at      BIGINT,
    PRIMARY KEY (org, label)
);
-- An endpoint has at most one address in use.
CREATE UNIQUE INDEX plugin_endpoint_addresses_endpoint
    ON plugin_endpoint_addresses (installation_id, endpoint_path) WHERE stopped_at IS NULL;

ALTER TABLE oauth_authorization_codes ADD COLUMN endpoint_path TEXT;
ALTER TABLE oauth_grants ADD COLUMN endpoint_path TEXT;

-- A move revokes an org's live grants at one address, on any host.
CREATE INDEX oauth_grants_live_org_idx ON oauth_grants (org) WHERE revoked_at IS NULL;
