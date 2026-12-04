-- The last base URL of each link slot that was ever set. A clear, and an
-- upgrade whose manifest drops the slot, delete the slot's row in
-- `plugin_link_bindings` but keep its row here, so the slot stands as
-- cleared rather than never set: setting it again to any other base URL
-- needs a step-up, as changing a set slot does. Setting a slot that was
-- never set, or setting it again to its last base URL, does not. A set
-- writes both tables; the rows go with their installation (CASCADE), so a
-- reinstall, which is its own approval, starts with no history.
--
-- A separate table, not a nullable `base_url` in `plugin_link_bindings`,
-- so a server built before this migration reads and writes the bindings
-- as before: it never sees a cleared row it cannot decode. While such a
-- server still runs (a rolling upgrade), a set it makes writes no last
-- base URL here; the newer server reads the binding first, so that slot
-- stands as set. A clear or an upgrade it makes keeps no last base URL, so
-- that slot may count as never set: finish the rollout before relying on
-- the rule.
--
-- `base_url` is a base URL as the server stored it in the binding.
--
-- Expand step (ADR-0003): one new table, filled from the current bindings
-- (one row per bound slot). No existing row is written.

SET LOCAL lock_timeout = '5s';

CREATE TABLE plugin_link_last_base_urls (
    installation_id TEXT NOT NULL REFERENCES plugin_installations (id) ON DELETE CASCADE,
    slot            TEXT NOT NULL CHECK (slot <> ''),
    base_url        TEXT NOT NULL CHECK (base_url LIKE 'http://%' OR base_url LIKE 'https://%'),
    PRIMARY KEY (installation_id, slot)
);

INSERT INTO plugin_link_last_base_urls (installation_id, slot, base_url)
SELECT installation_id, slot, base_url FROM plugin_link_bindings;
