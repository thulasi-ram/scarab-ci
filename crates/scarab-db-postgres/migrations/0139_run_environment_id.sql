-- The id of the Environment that admitted a Run at its creation (ADR-0090).
--
-- A Run records the Environment it deploys into by name
-- (`deploy_environment`). An Environment deleted and created again under
-- that name has another id (0137), and a cloud identity's credential names
-- the id: a launch that stamped the Environment it finds by name now would
-- give a Run created under the old Environment credentials for the new one.
-- With the id recorded, a launch or refresh that finds another id gives the
-- Step none of its cloud identities (`environment_replaced`).
--
-- NULL for a Run created before this migration, and for one created by a
-- server with no governance store: such a Run keeps the Environment it
-- finds by name, as before.
--
-- Expand step (ADR-0003): one nullable column added, nothing dropped. A
-- server built before this migration does not start on a database that has
-- it (the migrator finds a migration it does not know), and one already
-- running in a rolling upgrade writes no id, which reads as a Run from
-- before; see rollback/0139_revert.sql.

SET LOCAL lock_timeout = '5s';

ALTER TABLE runs ADD COLUMN IF NOT EXISTS deploy_environment_id TEXT;
