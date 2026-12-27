-- git-bug 5a02e90: a request that mints an API token may carry an Idempotency
-- key, so that sending it again after a lost answer leaves one token and not
-- two. `mint_key` is the SHA-256, in hex, of the key with the person who sent
-- it; `mint_request` is the SHA-256 of what the request asked for. The key
-- itself is not stored. One row for each token minted with a key, in the
-- transaction that writes the token.
--
-- Expand step (ADR-0003): a new table, so no row of `api_tokens` is read or
-- rewritten. Its foreign key takes a SHARE ROW EXCLUSIVE lock on `api_tokens`
-- for a moment and waits at most 5 s for it; on a busy database the start then
-- fails with `canceling statement due to lock timeout` and the Pod's restart
-- runs it again. A server from before this migration does not know the table,
-- so while one still runs a key sent to it is ignored.
-- `rollback/0176_revert.sql` undoes it.

SET LOCAL lock_timeout = '5s';

CREATE TABLE api_token_mint_keys (
    mint_key     TEXT PRIMARY KEY,
    mint_request TEXT NOT NULL,
    token_id     TEXT NOT NULL REFERENCES api_tokens (id) ON DELETE CASCADE
);
