-- The role a person holds on all orgs (ADR-0111 §2): Reader or Admin in every
-- org the server knows, one created later included. Not a row of
-- `rbac_bindings`: an older server would take a name that stands for every org
-- for an org. An older server ignores this table, which gives less access.
--
-- `rollback/0190_revert.sql` keeps the table, so the roles come back with a
-- second upgrade.

SET LOCAL lock_timeout = '5s';

CREATE TABLE IF NOT EXISTS all_orgs_roles (
    principal_id TEXT PRIMARY KEY REFERENCES principals (id),
    role         TEXT NOT NULL CHECK (role IN ('viewer', 'admin')),
    granted_by   TEXT NOT NULL,
    granted_at   BIGINT NOT NULL
);
