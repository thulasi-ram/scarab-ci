-- The last storage (claim and mount path) of each plugin installation that
-- ever had one. Removing the storage clears `storage_claim` and
-- `storage_mount_path` in `plugin_installations` but keeps the row here, so
-- the installation stands as having had storage rather than never having
-- had any: setting storage again to any other claim or mount path needs a
-- step-up, as moving set storage does. Setting storage on an installation
-- that never had any, or setting it again to its last storage, does not. A
-- set writes both tables; the row goes with its installation (CASCADE), so
-- a reinstall, which is its own approval, starts with no history.
--
-- A separate table, not more columns in `plugin_installations`, as 0123
-- keeps the links' last base URLs: a server built before this migration
-- reads and writes the installations as before. While such a server still
-- runs (a rolling upgrade), it sets storage on an installation that has
-- none to any claim with no passkey, as it did before. It writes and keeps
-- nothing here: storage it set keeps the row from before (or none), and
-- storage it removed loses its columns but not that row. So storage it set
-- and then removed counts as never set when there was no row, or as
-- removed from the older storage, not from the one the old server set.
-- Storage it set and left set stands as set: the newer server reads the
-- installation's columns first. Finish the rollout before relying on the
-- rule, and check the storage of installations changed during it.
--
-- `claim` and `mount_path` are as the server stored them in the
-- installation's columns.
--
-- Expand step (ADR-0003): one new table, filled from the current storage
-- (one row per installation that has storage). No existing row is written.

SET LOCAL lock_timeout = '5s';

CREATE TABLE plugin_last_storages (
    installation_id TEXT PRIMARY KEY REFERENCES plugin_installations (id) ON DELETE CASCADE,
    claim           TEXT NOT NULL CHECK (claim <> ''),
    mount_path      TEXT NOT NULL CHECK (mount_path LIKE '/%')
);

INSERT INTO plugin_last_storages (installation_id, claim, mount_path)
SELECT id, storage_claim, storage_mount_path FROM plugin_installations
 WHERE storage_claim IS NOT NULL;
