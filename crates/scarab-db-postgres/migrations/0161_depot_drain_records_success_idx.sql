-- no-transaction
--
-- git-bug 06f4c08: every five minutes the expiry pass (depot_expiry.rs) looks
-- for the oldest success records past the pack TTL. Records that are old but
-- kept (a pinned Run, a longer retention profile, a live borrower) are looked
-- at on every pass; with this index their JSON is not read to see that they
-- are no error records. A drain adds one entry per record.
-- `rollback/0161_revert.sql` undoes it.
--
-- Built CONCURRENTLY, one statement in this file, and built again at start
-- when a build left it invalid: see 0160.
CREATE INDEX CONCURRENTLY IF NOT EXISTS depot_drain_records_success_idx
    ON depot_drain_records (posted_at) WHERE (record->>'error') IS NULL;
