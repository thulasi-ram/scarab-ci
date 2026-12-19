-- no-transaction
--
-- ADR 0097 §6 (s2): the newest broker call of each connection (the admin
-- list's last call) and the journal read filtered by slot and connection,
-- without walking an installation's 14 days of rows.
--
-- Built CONCURRENTLY, so the broker keeps appending while it builds; that
-- cannot run in a transaction, hence the directive on the first line and one
-- statement in this file. A build that fails or is stopped leaves an invalid
-- index behind, which `IF NOT EXISTS` passes over when this file runs again;
-- the server drops it and builds it again at start, after the migrations
-- (`CONCURRENT_INDEXES` in src/lib.rs).
CREATE INDEX CONCURRENTLY IF NOT EXISTS plugin_broker_journal_connection_idx
    ON plugin_broker_journal (installation_id, slot, connection, id DESC);
