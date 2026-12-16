-- `org_visits`: who signed in and opened an org's pages, and when. The
-- server records a row when a person signed in through the browser opens
-- the org's repositories, a repository's Runs or a Run, at most once every
-- 15 minutes per person and org on each server process. An org admin reads
-- them to find people who use the org and hold no role in it.
--
-- A row grants nothing: roles come only from `rbac_bindings`.
--
-- `org` is the org name as the server spells it. `first_seen_at` and
-- `last_seen_at` are milliseconds; an upsert keeps the first and moves the
-- latest forward. Each write also deletes the org's rows last seen more
-- than 90 days earlier.
--
-- Locks: a new table takes no lock on another table beyond the foreign
-- key's brief one on `principals`. The timeout bounds the wait anyway, as
-- for every migration since 0110.

SET LOCAL lock_timeout = '5s';

CREATE TABLE org_visits (
    org           TEXT   NOT NULL,
    principal_id  TEXT   NOT NULL REFERENCES principals (id),
    first_seen_at BIGINT NOT NULL,
    last_seen_at  BIGINT NOT NULL,
    PRIMARY KEY (org, principal_id)
);

-- A merge moves one Principal's rows.
CREATE INDEX org_visits_principal ON org_visits (principal_id);
