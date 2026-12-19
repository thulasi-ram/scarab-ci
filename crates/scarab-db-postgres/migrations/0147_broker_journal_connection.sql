-- ADR 0097 §6 (s2): the connection a broker call named. `default` on rows
-- written before this migration, and by an older server still running: the
-- short route, the only one an older server has, reaches `default`. Empty
-- on a row whose path did not parse (its slot is empty too).
--
-- Expand step (ADR-0003): a column with a constant default, which Postgres
-- adds without rewriting the table. A server built before this migration
-- does not start on a database that has it; see rollback/0147_revert.sql.

SET LOCAL lock_timeout = '5s';

ALTER TABLE plugin_broker_journal
    ADD COLUMN IF NOT EXISTS connection TEXT NOT NULL DEFAULT 'default';
