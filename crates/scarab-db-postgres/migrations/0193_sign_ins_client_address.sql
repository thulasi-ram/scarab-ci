-- The address a sign-in came from, where the operator asked for it
-- (`scarab.audit.clientAddress`, off by default). NULL in every other row: one
-- that counts several refused sign-ins, a sign-out, and a session that was ended.
--
-- It is personal data, so it is here, where rows are deleted after
-- SCARAB_RETENTION_SIGN_IN_DAYS, and in no log that keeps its rows for good.
--
-- Expand step (ADR-0003): a nullable column, so no row is rewritten. A server
-- from before it names its columns and leaves this one NULL.
--
-- `rollback/0193_revert.sql` keeps the column.

SET LOCAL lock_timeout = '5s';

ALTER TABLE sign_ins ADD COLUMN IF NOT EXISTS client_address TEXT;
