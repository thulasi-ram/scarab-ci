-- Since when nothing could tell who is in an org's forge account (git-bug
-- 22a5941), in unix ms: the first check in a row that the forge did not answer,
-- or when the org's last connection went. NULL while the checks work.
--
-- Expand step (ADR-0003): a nullable column with no default, so no row is
-- rewritten. An older server neither sets nor clears it; the next check of a
-- newer one does.
--
-- `rollback/0199_revert.sql` keeps the column.

SET LOCAL lock_timeout = '5s';

ALTER TABLE orgs ADD COLUMN IF NOT EXISTS members_unchecked_since BIGINT;
