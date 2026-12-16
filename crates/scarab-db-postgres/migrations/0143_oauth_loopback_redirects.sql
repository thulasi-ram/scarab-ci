-- Whether an org lets apps on a person's computer connect to its plugin
-- endpoints through the OAuth authorization server: a client whose
-- redirect is http, or goes to a loopback host (`localhost`, `127.0.0.1`,
-- `[::1]`), such as Claude Code.
--
-- - `oauth_loopback_redirects`: one row per org, keyed by the org name as
--   `oauth_client_metadata_hosts` keys it. No row means allowed, as every
--   org was before this migration. The server also writes a row holding
--   `allowed = true` with no `updated_by` when it stores such a grant, so
--   that the switch turning off and the grant being stored take the same
--   row lock and one sees the other.
-- - `oauth_grants.loopback_redirect`: whether the code a grant came from
--   returned to such a redirect. NULL for every grant made before this
--   migration: turning the switch off revokes those too, since their
--   redirect was not recorded.
--
-- Expand step (ADR-0003): a new table and one nullable column; no existing
-- row is read or written. Adding the column takes a lock on `oauth_grants`
-- for a moment; the timeout bounds the wait, as for every migration since
-- 0110.

SET LOCAL lock_timeout = '5s';

CREATE TABLE oauth_loopback_redirects (
    org        TEXT    PRIMARY KEY,
    allowed    BOOLEAN NOT NULL,
    updated_by TEXT,
    updated_at BIGINT
);

ALTER TABLE oauth_grants ADD COLUMN loopback_redirect BOOLEAN;
