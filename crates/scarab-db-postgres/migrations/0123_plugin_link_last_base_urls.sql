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
-- server still runs (a rolling upgrade), it sets any slot to any base URL
-- with no passkey, and upgrades to a manifest that adds a slot with none.
-- It writes and keeps nothing here: a slot it set keeps the row from
-- before (or none), and a slot it cleared, or an upgrade it made dropped,
-- loses its binding but not that row. So a slot it set and then cleared
-- counts as never set when it had no row, or as cleared from the older
-- base URL it had before, not from the one the old server set. A slot it
-- set and left set stands as set: the newer server reads the binding
-- first. Finish the rollout before relying on the rule, and check the link
-- slots changed during it.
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
