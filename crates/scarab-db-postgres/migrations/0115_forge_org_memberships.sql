-- `forge_org_memberships`: the orgs a Principal belongs to as the forge reported
-- it at sign-in (git-bug 205c39b). At each sign-in through a provider with a
-- `forge_url`, the server asks the forge which orgs the person is a member
-- of and records one row for each Scarab org whose connection serves that
-- forge account. The rows for that Principal and provider are replaced as a
-- set, so an org the person has left drops out at their next sign-in.
--
-- A row lists the person on the org's Members page. It grants nothing:
-- roles come only from `rbac_bindings`.
--
-- `org` is the org name as the connection spells it. `seen_at` is the
-- sign-in that reported it, in milliseconds.
--
-- Locks: a new table takes no lock on another table beyond the foreign
-- key's brief one on `principals`. The timeout bounds the wait anyway, as
-- for every migration since 0110.

SET LOCAL lock_timeout = '5s';

CREATE TABLE forge_org_memberships (
    org          TEXT   NOT NULL,
    principal_id TEXT   NOT NULL REFERENCES principals (id),
    provider     TEXT   NOT NULL,
    seen_at      BIGINT NOT NULL,
    PRIMARY KEY (org, principal_id, provider)
);

-- A sign-in replaces one Principal's rows for one provider.
CREATE INDEX forge_org_memberships_principal ON forge_org_memberships (principal_id, provider);
