-- Link bindings: an org admin's base URL for each link slot a Plugin's
-- manifest declares (`links`). A Plugin's UI page asks the Run page to open
-- a slot and a path; the page opens `base_url` + the path, and only for a
-- bound slot. One row per (installation, slot); the rows go with their
-- installation (CASCADE), and an upgrade deletes the rows of slots the new
-- manifest no longer declares.
--
-- `base_url` is `http(s)://host[:port][/prefix]` with no trailing `/`, no
-- userinfo, query or fragment (the server checks it as it checks a
-- connection's base URL). `updated_by` is the Principal subject that bound
-- it; `updated_at` is Unix ms.
--
-- Expand step (ADR-0003): one new table; no existing row is read or
-- written. A server built before this migration ignores the table, but it
-- cannot read an installation whose manifest has `links`: its manifest type
-- refuses a field it does not know, so its reads of that org's plugins
-- fail. Finish a rolling upgrade before installing, or upgrading to, a
-- plugin whose manifest has `links`. To run an older server again, run
-- rollback/0122_revert.sql, which refuses while any manifest has `links`.

SET LOCAL lock_timeout = '5s';

CREATE TABLE plugin_link_bindings (
    installation_id TEXT   NOT NULL REFERENCES plugin_installations (id) ON DELETE CASCADE,
    slot            TEXT   NOT NULL CHECK (slot <> ''),
    base_url        TEXT   NOT NULL CHECK (base_url LIKE 'http://%' OR base_url LIKE 'https://%'),
    updated_by      TEXT   NOT NULL,
    updated_at      BIGINT NOT NULL,
    PRIMARY KEY (installation_id, slot)
);
