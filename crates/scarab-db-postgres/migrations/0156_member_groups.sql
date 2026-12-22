-- ADR-0098 (git-bug 7637936): an Environment's approvers may name a member
-- group. `approvers` stays one TEXT[]: a group's entry is its id, `~g_…` for
-- a group managed in Scarab and `~t_…` for a forge team, which no person's id
-- or handle can be.
--
-- New tables only, nothing to fill in. A server from before this migration
-- reads a group's entry as a person nobody is, so its gates hold.

SET LOCAL lock_timeout = '5s';

-- Groups an org's admins manage in Scarab.
CREATE TABLE org_groups (
    id         TEXT   PRIMARY KEY,
    org        TEXT   NOT NULL,
    name       TEXT   NOT NULL CHECK (char_length(name) BETWEEN 1 AND 64),
    created_by TEXT   NOT NULL,
    created_at BIGINT NOT NULL
);
CREATE UNIQUE INDEX org_groups_name ON org_groups (org, lower(name));

-- `added_at` is compared with the org's security log: a member who left the
-- org after it does not count, even if a server from before this migration
-- left the row here.
CREATE TABLE org_group_members (
    group_id     TEXT   NOT NULL REFERENCES org_groups (id) ON DELETE CASCADE,
    principal_id TEXT   NOT NULL REFERENCES principals (id),
    added_by     TEXT   NOT NULL,
    added_at     BIGINT NOT NULL,
    PRIMARY KEY (group_id, principal_id)
);
-- Offboarding and an identity merge find a person's rows.
CREATE INDEX org_group_members_principal ON org_group_members (principal_id);

-- Teams of the org's forge account that approvers may name, each with
-- Scarab's copy of its members. A row starts from a successful read.
CREATE TABLE forge_groups (
    id           TEXT    PRIMARY KEY,
    org          TEXT    NOT NULL,
    -- The forge, the account and the team, by the forge's own ids: a rename
    -- there changes none of them.
    forge_url    TEXT    NOT NULL,
    account_id   BIGINT  NOT NULL,
    team_id      BIGINT  NOT NULL,
    -- `acme/platform`: shown only.
    path         TEXT    NOT NULL,
    -- [{"id": "<account id>", "login": "<login>"}], and when the read that
    -- brought them began (unix ms, as every time here).
    members      JSONB   NOT NULL,
    read_at      BIGINT  NOT NULL,
    -- The last failed read since then: when, why, and whether the forge said
    -- the team is not there or not readable.
    failed_at    BIGINT,
    read_error   TEXT,
    unreadable   BOOLEAN NOT NULL DEFAULT false,
    -- When the last read of any outcome began. A replica claims a read by
    -- moving both; no read begins before `next_read_at`.
    tried_at     BIGINT  NOT NULL,
    next_read_at BIGINT  NOT NULL,
    created_by   TEXT    NOT NULL,
    created_at   BIGINT  NOT NULL,
    UNIQUE (org, forge_url, account_id, team_id)
);
