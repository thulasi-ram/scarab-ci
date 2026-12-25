-- no-transaction
--
-- git-bug da1c99d: each drainer claims the pending messages of one kind,
-- oldest first. `idx_outbox_pending` holds every message that was not
-- dispatched, of all kinds and with the dead-lettered ones, which are kept for
-- good, so each claim read all of them. This index holds the pending messages
-- only, by kind. `rollback/0169_revert.sql` undoes it.
--
-- No migration drops `idx_outbox_pending`: a build that fails leaves this
-- index invalid, and the outbox would then have none. The server drops the old
-- one at start, once this one is valid (`drop_replaced_outbox_index` in
-- src/lib.rs).
--
-- Built CONCURRENTLY, one statement in this file, and built again at start
-- when a build left it invalid: see 0160.
CREATE INDEX CONCURRENTLY IF NOT EXISTS outbox_pending_kind_idx
    ON outbox (kind, id) WHERE dispatched_at IS NULL AND dead_lettered_at IS NULL;
