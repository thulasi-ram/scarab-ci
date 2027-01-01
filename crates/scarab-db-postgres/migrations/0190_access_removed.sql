-- When an install-wide Owner removed a person's access, and who did
-- (ADR-0111 §3). While `removed_at` is set the person cannot sign in, and no
-- session or API token of theirs works.
--
-- `rollback/0190_revert.sql` keeps both columns. An older server does not read
-- them: it lets such a person sign in.

SET LOCAL lock_timeout = '5s';

ALTER TABLE principals
    ADD COLUMN IF NOT EXISTS removed_at BIGINT,
    ADD COLUMN IF NOT EXISTS removed_by TEXT;
