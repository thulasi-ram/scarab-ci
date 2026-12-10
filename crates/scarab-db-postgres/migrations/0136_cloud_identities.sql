-- Cloud identities (ADR-0090): an org-defined, named right to act as one
-- role in an outside cloud, defined at a secret scope and resolved most
-- specific first, as a secret is.
--
-- `scope` is the scope's flat key as the identity was made
-- (`org:{org}`, `repo:{org}/{project}`, `orgenv:{org}/{environment}`,
-- `env:{org}/{project}/{environment}`), the Project spelled as it was then.
-- `scope_match` is the same key with the Project in ASCII lower case:
-- a Project is matched ignoring ASCII case, so lookups and the unique name
-- per scope use it.
--
-- `id` is opaque (`ci` + 24 characters of lowercase base32): it is the
-- subject of every credential Scarab signs for the identity, so it names
-- no repository and cannot be guessed. A `token` identity has an audience
-- and no plugin or settings; a `certificate` identity has the name of the
-- PluginInstallation that serves it, that plugin's settings (a JSON
-- object, opaque to core) and no audience.
--
-- Expand step (ADR-0003): a new table. A server built before this
-- migration does not start on a database that has it (the migrator finds a
-- migration it does not know); see rollback/0136_revert.sql.

SET LOCAL lock_timeout = '5s';

CREATE TABLE IF NOT EXISTS cloud_identities (
    id TEXT PRIMARY KEY CHECK (id ~ '^ci[a-z2-7]{24}$'),
    org TEXT NOT NULL,
    scope TEXT NOT NULL,
    scope_match TEXT NOT NULL,
    name TEXT NOT NULL CHECK (name ~ '^[a-z0-9][a-z0-9-]{0,62}$'),
    form TEXT NOT NULL CHECK (form IN ('token', 'certificate')),
    audience TEXT,
    plugin TEXT,
    settings JSONB NOT NULL DEFAULT '{}'::jsonb,
    created_by TEXT NOT NULL,
    -- Unix ms, as every other table here.
    created_at BIGINT NOT NULL,
    updated_at BIGINT NOT NULL,
    CONSTRAINT cloud_identities_form_parts CHECK (
        jsonb_typeof(settings) = 'object'
        AND (
            (form = 'token' AND audience IS NOT NULL AND plugin IS NULL
                AND settings = '{}'::jsonb)
            OR (form = 'certificate' AND audience IS NULL AND plugin IS NOT NULL)
        )
    ),
    CONSTRAINT cloud_identities_name_per_scope UNIQUE (org, scope_match, name)
);
