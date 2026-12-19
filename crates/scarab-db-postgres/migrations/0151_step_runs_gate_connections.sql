-- ADR 0097 §3, §5 (s5): the connection each plugin gate chose in every slot
-- its installation's manifest declared when the Run was created, as a JSON
-- object {"<slot>": "<name>"}: the name the Step named, or `default`.
-- Written once, by Run creation, beside `gate_releaser`. NULL on every other
-- Step, on gates created before this migration or by an older server still
-- running, and on a guarded-off gate whose choice was not decided: a slot
-- the object does not hold reads as `default`.
--
-- Expand step (ADR-0003): a nullable column, nothing rewritten. No index:
-- every reader finds the gate by `gate_releaser`
-- (step_runs_gate_releaser_idx, 0073) or by its run and step. A server built
-- before this migration does not start on a database that has it; see
-- rollback/0151_revert.sql.

SET LOCAL lock_timeout = '5s';

ALTER TABLE step_runs ADD COLUMN IF NOT EXISTS gate_connections JSONB;
