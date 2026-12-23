-- ADR-0101: the Environments and Policies the Helm chart owns, and what it
-- last wrote. New tables only, nothing to fill in. A server from before this
-- migration does not read them: it lets people edit a chart item, and the
-- next start of this version says so. `rollback/0162_revert.sql` undoes it.

SET LOCAL lock_timeout = '5s';

CREATE TABLE chart_items (
    org           TEXT   NOT NULL,
    kind          TEXT   NOT NULL CHECK (kind IN ('environment', 'policy')),
    -- The key of a Project's name (lowercase); '' for an Environment and for
    -- an Org's Policy.
    project       TEXT   NOT NULL DEFAULT '',
    name          TEXT   NOT NULL,
    -- The settings as last written, without the approvers.
    written       JSONB  NOT NULL,
    -- An Environment's approvers: [{"kind", "name", "id", "bound_at"}]. `id`
    -- is null while nobody of that name is known.
    approvers     JSONB  NOT NULL DEFAULT '[]',
    -- When the chart last changed the item (unix ms), its version then, and
    -- the SHA-256 of the values.
    applied_at    BIGINT NOT NULL,
    chart_version TEXT   NOT NULL,
    values_hash   TEXT   NOT NULL,
    PRIMARY KEY (org, kind, project, name)
);

-- The last values each Pod applied. A container that restarts in an old Pod
-- does not write its old values over a newer Pod's.
CREATE TABLE chart_applies (
    pod         TEXT   PRIMARY KEY,
    seq         BIGINT NOT NULL GENERATED ALWAYS AS IDENTITY,
    values_hash TEXT   NOT NULL,
    applied_at  BIGINT NOT NULL
);
