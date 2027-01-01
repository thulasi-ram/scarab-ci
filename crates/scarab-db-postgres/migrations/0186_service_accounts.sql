-- ADR-0110: service accounts, each a Principal of one org for an agent or a
-- service that acts for no one person.
--
-- - `principals.kind`: `person` or `service_account`. Every Principal there
--   is now is a person.
-- - `service_accounts`: one row per service account. A deleted one keeps its
--   row and its Principal, so history shows its name and the handle
--   (`principals_handle_key`) is never given out again.
-- - `service_account_roles`: its roles, on its org (`project` empty) or on
--   one repository of it. Not in `rbac_bindings`: whatever reads the roles
--   of people never finds one. There is no org column, so a role in another
--   org cannot be stored.
--
-- A server from before this migration reads none of it, and refuses the
-- tokens of a service account: it does not know their kind.
--
-- Locks: a column with a constant default is added to `principals` without a
-- rewrite. `rollback/0186_revert.sql` undoes it.

SET LOCAL lock_timeout = '5s';

ALTER TABLE principals ADD COLUMN kind TEXT NOT NULL DEFAULT 'person';

CREATE TABLE service_accounts (
    principal_id TEXT   PRIMARY KEY REFERENCES principals (id),
    org          TEXT   NOT NULL,
    name         TEXT   NOT NULL,
    -- A person's id or a member group's: whom to ask about it.
    contact      TEXT   NOT NULL,
    created_by   TEXT   NOT NULL,
    created_at   BIGINT NOT NULL,
    disabled_at  BIGINT,
    deleted_at   BIGINT
);
CREATE INDEX service_accounts_org ON service_accounts (org);

CREATE TABLE service_account_roles (
    principal_id TEXT   NOT NULL REFERENCES service_accounts (principal_id),
    project      TEXT   NOT NULL DEFAULT '',
    role         TEXT   NOT NULL,
    given_by     TEXT   NOT NULL,
    given_at     BIGINT NOT NULL
);
-- A forge names a repository ignoring case, so `web` and `Web` are one.
CREATE UNIQUE INDEX service_account_roles_scope
    ON service_account_roles (principal_id, lower(project));
