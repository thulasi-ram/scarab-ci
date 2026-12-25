//! The statements that look for pending outbox messages by their kind or
//! count them. Each repeats the predicate of `outbox_pending_kind_idx`
//! (migration 0169), so Postgres reads that index and never the messages
//! dispatched or dead-lettered long ago. Public so the contract tests can
//! read the plan of the text the store sends.

/// Neither dispatched nor dead-lettered: the predicate of
/// `outbox_pending_kind_idx`, word for word.
macro_rules! pending {
    () => {
        "dispatched_at IS NULL AND dead_lettered_at IS NULL"
    };
}

/// `claim_outbox`'s statement: `$1` the owner, `$2` the most messages, `$3`
/// how long the claim hides them. `$kind` is one more test of a message.
macro_rules! claim {
    ($kind:literal) => {
        concat!(
            "WITH fresh AS (
                 SELECT id FROM outbox
                 WHERE ",
            pending!(),
            $kind,
            " AND (claimed_until IS NULL
                        OR claimed_until <= (extract(epoch from now()) * 1000)::bigint)
                   AND claimed_by IS NULL
                 ORDER BY id FOR UPDATE SKIP LOCKED LIMIT $2),
             lapsed AS (
                 SELECT id, claimed_until FROM outbox
                 WHERE ",
            pending!(),
            $kind,
            " AND (claimed_until IS NULL
                        OR claimed_until <= (extract(epoch from now()) * 1000)::bigint)
                   AND claimed_by IS NOT NULL
                 ORDER BY claimed_until, id FOR UPDATE SKIP LOCKED LIMIT $2),
             picked AS (
                 SELECT id FROM (
                     SELECT id, row_number() OVER (ORDER BY id) AS rn, 0 AS class FROM fresh
                     UNION ALL
                     SELECT id, row_number() OVER (ORDER BY claimed_until, id) AS rn, 1 AS class FROM lapsed
                 ) u
                 ORDER BY rn, class LIMIT $2)
             UPDATE outbox
             SET claimed_by = $1,
                 claimed_until = (extract(epoch from now()) * 1000)::bigint + $3
             WHERE id IN (SELECT id FROM picked)
             RETURNING id, run_id, kind, payload, idempotency_key, created_at"
        )
    };
}

/// Claim messages of kind `$4`. A text of its own: with
/// `$4 IS NULL OR kind = $4` for both, a plan kept for every value of `$4`
/// cannot look the kind up in the index.
pub const CLAIM_OF_KIND: &str = claim!(" AND kind = $4");

/// Claim messages of any kind.
pub const CLAIM_OF_ANY_KIND: &str = claim!("");

/// Whether Run `$1` has a pending message of one of the kinds `$2`.
pub const RUN_HAS_PENDING: &str = concat!(
    "SELECT EXISTS (
         SELECT 1 FROM outbox
         WHERE run_id = $1 AND kind = ANY($2) AND ",
    pending!(),
    ")"
);

/// How many messages are pending.
pub const COUNT_PENDING: &str = concat!("SELECT count(*) AS n FROM outbox WHERE ", pending!());
