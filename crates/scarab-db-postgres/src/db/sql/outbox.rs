//! The statements that look for pending outbox messages by their kind or
//! count them. Each repeats the predicate of `outbox_pending_kind_idx`
//! (migration 0169), so Postgres reads that index and never the messages
//! dispatched or dead-lettered long ago. Last, [`PRUNE_SENT`] deletes sent ones.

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

/// When the oldest pending message of the kinds `$1` was written: the first
/// entry of each kind in the index.
pub const OLDEST_PENDING: &str = concat!(
    "SELECT min(oldest.created_at) AS at
     FROM unnest($1::text[]) AS k(kind)
     CROSS JOIN LATERAL (
         SELECT created_at FROM outbox
         WHERE outbox.kind = k.kind AND ",
    pending!(),
    " ORDER BY id LIMIT 1) oldest"
);

/// `prune_sent_outbox`'s statement: `$1` the message to go on after, `$2` the
/// time on the server's clock, `$3` how long a message is kept, `$4` how many
/// to look at. It walks the table by `id`, because by Run it would ask at every
/// pass, for each Run that ever ended, whether it still has messages.
///
/// A message is written before its Run ends or soon after, so a window of messages
/// that are all too young is the last one. `created_at` is not a condition of `seen`: to
/// find `$4` old messages Postgres would read all the young ones. A message dated
/// after Postgres's clock was written by a server whose clock was ahead. Its date
/// says nothing about those behind it, so the walk goes on.
pub const PRUNE_SENT: &str = concat!(
    "WITH clock AS (SELECT (extract(epoch FROM now()) * 1000)::bigint AS at),
     cut AS (SELECT LEAST($2, at) - $3 AS until FROM clock),
     seen AS MATERIALIZED (
         SELECT id, run_id, kind, created_at, dispatched_at, dead_lettered_at
         FROM outbox WHERE id > $1 ORDER BY id LIMIT $4),
     gone AS (
         DELETE FROM outbox o USING seen s JOIN runs r ON r.id = s.run_id
         WHERE o.id = s.id
           AND s.dispatched_at IS NOT NULL AND s.dead_lettered_at IS NULL
           AND s.kind <> 'refusal_status'
           AND r.status IN ",
    ended!(),
    "      AND r.updated_at <= (SELECT until FROM cut)
         RETURNING o.id)
     SELECT (SELECT count(*) FROM gone) AS deleted, max(seen.id) AS last,
            count(*) = $4 AND bool_or(seen.created_at <= (SELECT until FROM cut)
                                      OR seen.created_at > (SELECT at FROM clock)) AS more
     FROM seen"
);
