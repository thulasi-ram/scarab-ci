-- GitHub issue 402 and git-bug 952e804: somebody ends a person's sessions, and
-- the retention pass deletes API tokens that ended 30 days ago.
--
-- `sign_ins.ended_by` is the id of the Principal who ended the session, in a
-- row of the new kind `ended`. It is NULL in every other row.
--
-- `api_token_mint_keys.token_id` no longer references `api_tokens`. The foreign
-- key deleted the row of an Idempotency key with its token, and the same
-- request sent again would then have minted a second token. The row now outlives
-- the token, and a key whose token is gone is still a used one, until the
-- retention pass deletes it 400 days after `first_used_at`. A row from before this
-- migration counts from now.
--
-- Expand step (ADR-0003): a nullable column, a column whose default is worked
-- out once, and a constraint less, so no row is read or rewritten. Dropping the
-- constraint locks `api_tokens` too, for a moment. A server from before this
-- migration never deletes a token, so it does not need the constraint. It leaves
-- `first_used_at` to the default, reads the new kind as text, and finds no token
-- for a key whose token is gone; it then cannot take the key and answers
-- `idempotency_key_in_progress`, so it mints nothing either. See
-- rollback/0183_revert.sql.

-- The column is not called `created_at`: 0.33 joins this table to `api_tokens` and
-- reads that name without its table.

SET LOCAL lock_timeout = '5s';

ALTER TABLE sign_ins ADD COLUMN ended_by TEXT;

ALTER TABLE api_token_mint_keys
    ADD COLUMN first_used_at BIGINT NOT NULL DEFAULT ((extract(epoch FROM now()) * 1000)::bigint),
    DROP CONSTRAINT IF EXISTS api_token_mint_keys_token_id_fkey;
