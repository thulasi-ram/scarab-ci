-- ADR 0097 §6 (s2): the connection a broker call named. Written on every new
-- row (`default` for the short route); NULL on rows written before this
-- migration, and by an older server still running, which read as `default`,
-- and on a row whose path did not parse (its slot is empty).
--
-- Expand step (ADR-0003): a nullable column, nothing rewritten. A server
-- built before this migration does not start on a database that has it; see
-- rollback/0147_revert.sql.

SET LOCAL lock_timeout = '5s';

ALTER TABLE plugin_broker_journal ADD COLUMN IF NOT EXISTS connection TEXT;
