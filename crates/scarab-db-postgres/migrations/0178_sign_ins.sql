-- The log of sign-ins and sign-outs: one row each, and one for each refused
-- sign-in, or for several counted together (`count`). Rows older than
-- SCARAB_RETENTION_SIGN_IN_DAYS are deleted, so there is no trigger against it.
--
-- `kind` is signed_in, signed_out or refused. A refused row names no person and
-- has a `reason`. `session_hash` is the SHA-256 of the session id, as in
-- org_security_events. No client address is kept.
--
-- Expand step (ADR-0003): a new, empty table; a server from before this
-- migration writes no row. See rollback/0178_revert.sql.

SET LOCAL lock_timeout = '5s';

CREATE TABLE sign_ins (
    seq          BIGSERIAL PRIMARY KEY,
    at           BIGINT  NOT NULL,
    kind         TEXT    NOT NULL,
    principal_id TEXT,
    provider     TEXT,
    login_kind   TEXT,
    reason       TEXT,
    count        INTEGER NOT NULL DEFAULT 1,
    session_hash TEXT
);

CREATE INDEX sign_ins_principal_idx ON sign_ins (principal_id, seq DESC);
