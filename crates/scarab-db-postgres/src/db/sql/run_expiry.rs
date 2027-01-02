//! The statements of the daily report on old Runs. They read and never write.

/// Why Run `r` stays though it is past its period, NULL when nothing holds it.
/// The first reason that holds counts, so each Run is counted once.
///
/// The approval of a fork's Run is the same event as that of any other Gate; the
/// Run's compiled Pipeline says which Step is which. An approval of a Step that
/// it does not list counts as that of another Gate.
macro_rules! kept_for {
    () => {
        "CASE
             WHEN r.is_deploy_run THEN 'deploy'
             WHEN EXISTS (SELECT 1 FROM events e
                          WHERE e.run_id = r.id AND e.payload ? 'GateApproved') THEN
                 CASE WHEN EXISTS (
                     SELECT 1 FROM events e
                     WHERE e.run_id = r.id AND e.payload ? 'GateApproved'
                       AND NOT EXISTS (
                           SELECT 1
                           FROM jsonb_array_elements(
                                    CASE WHEN jsonb_typeof(r.ir->'steps') = 'array'
                                         THEN r.ir->'steps' ELSE '[]'::jsonb END) s,
                                jsonb_array_elements(
                                    CASE WHEN jsonb_typeof(s->'origin') = 'array'
                                         THEN s->'origin' ELSE '[]'::jsonb END) o
                           WHERE s->>'id' = e.payload->'GateApproved'->>'step'
                             AND o->>'kind' = 'fork_run_approval_gate'))
                 THEN 'approved' ELSE 'fork_approved' END
             WHEN r.snapshots_pinned_at IS NOT NULL THEN 'pinned'
             WHEN EXISTS (SELECT 1 FROM log_chunks c WHERE c.run_id = r.id)
               OR EXISTS (SELECT 1 FROM log_prune_pending p WHERE p.run_id = r.id)
               OR EXISTS (SELECT 1 FROM log_redeletes p WHERE p.run_id = r.id) THEN 'logs'
             WHEN EXISTS (SELECT 1 FROM artifacts a WHERE a.run_id = r.id) THEN 'artifacts'
             WHEN EXISTS (SELECT 1 FROM depot_drain_records d WHERE d.run = r.id) THEN 'outputs'
         END"
    };
}

/// How many Runs ended a period or longer ago, how many of them nothing holds,
/// and how many stay for each reason. `$1` is the time on the server's clock and
/// `$2` the period. `updated_at` of a Run that ended is when it did.
/// `runs_finished_idx` finds the Runs and `events_gate_approved_idx` the
/// approvals.
pub const PAST_PERIOD: &str = concat!(
    "WITH counted AS (
         SELECT ",
    kept_for!(),
    " AS reason, count(*) AS n
         FROM runs r
         WHERE r.status IN ",
    ended!(),
    "      AND r.updated_at <= LEAST($1, (extract(epoch FROM now()) * 1000)::bigint) - $2
         GROUP BY 1)
     SELECT COALESCE(sum(n), 0)::bigint AS past,
            COALESCE(sum(n) FILTER (WHERE reason IS NULL), 0)::bigint AS free,
            COALESCE(sum(n) FILTER (WHERE reason = 'deploy'), 0)::bigint AS deploy,
            COALESCE(sum(n) FILTER (WHERE reason = 'approved'), 0)::bigint AS approved,
            COALESCE(sum(n) FILTER (WHERE reason = 'fork_approved'), 0)::bigint AS fork_approved,
            COALESCE(sum(n) FILTER (WHERE reason = 'pinned'), 0)::bigint AS pinned,
            COALESCE(sum(n) FILTER (WHERE reason = 'logs'), 0)::bigint AS logs,
            COALESCE(sum(n) FILTER (WHERE reason = 'artifacts'), 0)::bigint AS artifacts,
            COALESCE(sum(n) FILTER (WHERE reason = 'outputs'), 0)::bigint AS outputs
     FROM counted"
);

/// How many Runs ended, and when the first of them did. From `runs_finished_idx`
/// alone.
pub const ENDED: &str = concat!(
    "SELECT count(*) AS ended, min(updated_at) AS first_ended_at FROM runs WHERE status IN ",
    ended!()
);

/// The size of each table named in `$1`, with its indexes and what it stores out
/// of line, the largest first. Reads no table.
pub const TABLE_SIZES: &str = "SELECT c.relname::text AS name,
            pg_total_relation_size(c.oid) AS bytes
     FROM pg_class c
     WHERE c.oid = ANY (SELECT to_regclass(t)::oid FROM unnest($1::text[]) t)
     ORDER BY bytes DESC, name";
