-- no-transaction
--
-- git-bug 899d10e: before a commit status is posted, and again after it, the
-- server looks for the other Runs of the same commit. Without this index each
-- look reads the whole `runs` table. `origin_sha` does not change after a
-- Run's creation. `rollback/0172_revert.sql` undoes it.
--
-- Built CONCURRENTLY, one statement in this file, and built again at start
-- when a build left it invalid: see 0160.
CREATE INDEX CONCURRENTLY IF NOT EXISTS runs_origin_sha_idx
    ON runs (origin_sha) WHERE origin_sha IS NOT NULL;
