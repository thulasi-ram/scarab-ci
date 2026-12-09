-- GitHub Apps an Org registered for itself (git-bug 0765b19).
--
-- A server had one GitHub App (SCARAB_GITHUB_APP_ID), so every GitHub
-- connection minted with its key and every delivery was verified with one
-- secret. An Org admin now registers the Org's own Apps; each one serves
-- that Org only. Its key and webhook secret live in the secret store (the
-- `_forge` scope), never here.
--
-- A connection names a registered App through its credential reference,
-- `github-app:<app id>`; any other reference is the server's App, as
-- before. `github_app_id` is that id, generated from the reference, so the
-- foreign key refuses a connection that names an App nobody registered and
-- the delete of an App a connection still names.
--
-- Expand step (ADR-0003): a new table and a generated nullable column. No
-- row changes: every existing connection keeps the server's App. A server
-- built before this migration does not start on a database that has it
-- (the migrator finds a migration it does not know); see
-- rollback/0134_revert.sql.

SET LOCAL lock_timeout = '5s';

CREATE TABLE IF NOT EXISTS github_apps (
    app_id BIGINT PRIMARY KEY,
    org TEXT NOT NULL,
    slug TEXT NOT NULL,
    name TEXT NOT NULL,
    owner_login TEXT NOT NULL,
    -- GitHub's id of the account that owns the App: the account an
    -- installation delivery is believed for while the Org records none.
    owner_id BIGINT NOT NULL,
    html_url TEXT NOT NULL,
    key_version BIGINT NOT NULL DEFAULT 1,
    previous_hook_secret_until BIGINT,
    hook_confirmed BOOLEAN NOT NULL DEFAULT FALSE,
    registered_by TEXT NOT NULL,
    registered_at BIGINT NOT NULL,
    key_replaced_at BIGINT,
    -- Until when (unix ms) one replica holds the right to rotate the
    -- webhook secret: rotations run one at a time.
    hook_rotating_until BIGINT
);

CREATE INDEX IF NOT EXISTS github_apps_org_idx ON github_apps (org);

-- Before 0134 a credential reference `github-app:<id>` meant nothing to
-- the server; a connection holding one would fail the foreign key below
-- with a bare constraint error. Name them instead.
DO $$
DECLARE
    unregistered TEXT;
BEGIN
    SELECT string_agg(format('%s (%s)', c.id, c.credential_ref), ', ' ORDER BY c.id)
      INTO unregistered
      FROM forge_connections c
     WHERE c.credential_ref ~ '^github-app:[0-9]{1,18}$'
       AND NOT EXISTS (
           SELECT 1 FROM github_apps a WHERE a.app_id = substr(c.credential_ref, 12)::BIGINT
       );
    IF unregistered IS NOT NULL THEN
        RAISE EXCEPTION 'connections name a GitHub App nobody registered: %. Set each one''s credential reference to the server''s App (github-app) or delete it, then start the server again', unregistered;
    END IF;
END
$$;

ALTER TABLE forge_connections
    ADD COLUMN IF NOT EXISTS github_app_id BIGINT
        GENERATED ALWAYS AS (
            CASE WHEN credential_ref ~ '^github-app:[0-9]{1,18}$'
                 THEN substr(credential_ref, 12)::BIGINT
            END
        ) STORED
        REFERENCES github_apps (app_id);

CREATE INDEX IF NOT EXISTS forge_connections_github_app_idx
    ON forge_connections (github_app_id) WHERE github_app_id IS NOT NULL;
