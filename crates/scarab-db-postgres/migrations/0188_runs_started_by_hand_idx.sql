-- no-transaction
--
-- The Runs one person started by hand in a repository, newest first, for the
-- Run pipeline page's "Recently run by you" and its branch list. Without it a
-- person with no such Run has every Run of the repository read for them. The
-- index holds the `manual` Runs only. `rollback/0188_revert.sql` undoes it.
--
-- Built CONCURRENTLY, one statement in this file, and built again at start
-- when a build left it invalid: see 0160.
CREATE INDEX CONCURRENTLY IF NOT EXISTS runs_started_by_hand_idx
    ON runs (tenant_org, lower(tenant_project COLLATE "C"), origin_actor, created_at DESC, id DESC)
    WHERE origin_trigger_kind = 'manual';
