//! Process-lifetime **counters** behind `GET /metrics` (ADR-0053).
//!
//! The gauges on `/metrics` are read live from the durable store on each scrape,
//! which is the right shape for *state* — runs by status, outbox depth — but it
//! cannot express an **event that already happened and left no distinguishing
//! state**. A commit-status post the forge rejected leaves its outbox row
//! looking exactly like one that simply hasn't been tried yet, so the backlog
//! gauge alone can't tell "busy" from "permanently broken" (ba921db: a GitHub
//! App missing `statuses:write` looked like nothing was happening at all).
//!
//! Those get monotonic process-global counters — the same shape every Prometheus
//! client library uses. Global rather than threaded through state because the
//! increments happen in the converged driver's outbox drain, which has no
//! `AppState`; they reset on restart, as counters are expected to, and `rate()`
//! over them is the alertable signal ("Scarab can't post statuses").

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, PoisonError};

use scarab_db_postgres::event_log::EventLog;
use scarab_db_postgres::run_expiry::RunExpiryReport;

/// Commit-status posts the forge rejected (any `ForgePort::set_status` error).
static FORGE_STATUS_FAILURES: AtomicU64 = AtomicU64::new(0);

/// Commit-status outbox messages retired as poison after `MAX_DELIVERY_ATTEMPTS`
/// — each one is a status that will NEVER reach the forge.
static FORGE_STATUS_DEAD_LETTERED: AtomicU64 = AtomicU64::new(0);

/// Count one rejected commit-status post.
pub fn record_forge_status_failure() {
    FORGE_STATUS_FAILURES.fetch_add(1, Ordering::Relaxed);
}

/// Count one commit-status message dead-lettered as poison.
pub fn record_forge_status_dead_lettered() {
    FORGE_STATUS_DEAD_LETTERED.fetch_add(1, Ordering::Relaxed);
}

/// Rejected commit-status posts since process start.
pub fn forge_status_failures() -> u64 {
    FORGE_STATUS_FAILURES.load(Ordering::Relaxed)
}

/// Commit-status messages dead-lettered since process start.
pub fn forge_status_dead_lettered() -> u64 {
    FORGE_STATUS_DEAD_LETTERED.load(Ordering::Relaxed)
}

/// Audit records the server lost: what they record was done, and the log did
/// not take them. The stores count their own
/// ([`EventLog::lost`]); `/metrics` shows the sum, from 0, so that an
/// alert can be written before anything fails.
static SECURITY_EVENTS_LOST: AtomicU64 = AtomicU64::new(0);
static SIGN_IN_RECORDS_LOST: AtomicU64 = AtomicU64::new(0);
static PLUGIN_JOURNAL_LOST: AtomicU64 = AtomicU64::new(0);

/// Count one security event the log did not take, about something done.
pub fn record_security_event_lost() {
    SECURITY_EVENTS_LOST.fetch_add(1, Ordering::Relaxed);
}

/// Count one record of a refused sign-in the log did not take.
pub fn record_sign_in_record_lost() {
    SIGN_IN_RECORDS_LOST.fetch_add(1, Ordering::Relaxed);
}

/// Count `records` of what plugins did that were not written to a journal.
pub fn record_plugin_journal_lost(records: usize) {
    PLUGIN_JOURNAL_LOST.fetch_add(records as u64, Ordering::Relaxed);
}

/// Sensitive reads refused for want of a valid credential, which get no line in
/// the access log: whoever can reach the server could fill it.
static ACCESS_REFUSED_UNAUTHENTICATED: AtomicU64 = AtomicU64::new(0);

/// Count one such read.
pub fn record_access_refused_unauthenticated() {
    ACCESS_REFUSED_UNAUTHENTICATED.fetch_add(1, Ordering::Relaxed);
}

/// Security events lost since process start.
pub fn security_events_lost() -> u64 {
    SECURITY_EVENTS_LOST.load(Ordering::Relaxed) + EventLog::Security.lost()
}

/// Sign-in records lost since process start.
pub fn sign_in_records_lost() -> u64 {
    SIGN_IN_RECORDS_LOST.load(Ordering::Relaxed) + EventLog::SignIns.lost()
}

/// Marked (reachable) workspace objects the LAST CAS GC pass found MISSING
/// from cold storage — the torn-cold alarm (ticket d4d3b95). Unlike the
/// counters above these are **gauge-like: SET per pass, not accumulated**, so
/// recovery (a repaired cold tier) is visible as the value returning to zero.
/// Non-zero means reachable data survives only on the warm volume.
static CAS_GC_COLD_RESIDUE: AtomicU64 = AtomicU64::new(0);

/// Same, for residue the pass SUPPRESSED because its first-marking root is
/// younger than the grace window (an ADR-0064 cold flush possibly in flight).
/// Counted so a persistently-young hole is still watchable, just not alarmed.
static CAS_GC_COLD_RESIDUE_SUPPRESSED: AtomicU64 = AtomicU64::new(0);

/// Whether THIS replica's most recent CAS GC pass held the sweep lease
/// (1 = leader, 0 = non-leader), so a scrape can tell whose residue numbers
/// are live: the residue gauges are leader-reported; non-leaders hold 0.
static CAS_GC_LEADER: AtomicU64 = AtomicU64::new(0);

/// Whether the last leader pass's Depot durable-index probe (the `/have`
/// durable answer, ADR-0067) FAILED (1) or succeeded / was not needed (0). A
/// probe error does not suppress the torn-durability detector — but with the
/// probe down the detector cannot subtract pack-durable content, so this
/// gauge is what lets a scrape tell "real torn cold" from "the probe is down
/// and the residue may be pack-durable false positives". Leader-reported like
/// the residue gauges; non-leaders hold 0 (ticket 231040a).
static CAS_GC_DEPOT_PROBE_FAILED: AtomicU64 = AtomicU64::new(0);

/// Record one CAS GC pass's torn-cold residue (alarmed, suppressed).
/// Leader-reported; non-leaders hold 0 (ticket 231040a).
pub fn set_cas_gc_cold_residue(alarmed: u64, suppressed: u64) {
    CAS_GC_COLD_RESIDUE.store(alarmed, Ordering::Relaxed);
    CAS_GC_COLD_RESIDUE_SUPPRESSED.store(suppressed, Ordering::Relaxed);
}

/// Record whether this replica held the CAS GC lease on its last sweep pass.
pub fn set_cas_gc_leader(leader: bool) {
    CAS_GC_LEADER.store(leader as u64, Ordering::Relaxed);
}

/// Record whether the last CAS GC pass's Depot durable-index probe failed.
/// Stored per pass like the residue gauges: 1 on a probe error, 0 on success
/// or when no probe was made (no Depot configured / non-leader).
pub fn set_cas_gc_depot_probe_failed(failed: bool) {
    CAS_GC_DEPOT_PROBE_FAILED.store(failed as u64, Ordering::Relaxed);
}

/// Torn-cold residue the last CAS GC pass alarmed on.
pub fn cas_gc_cold_residue() -> u64 {
    CAS_GC_COLD_RESIDUE.load(Ordering::Relaxed)
}

/// Torn-cold residue the last CAS GC pass suppressed as possibly-in-flight.
pub fn cas_gc_cold_residue_suppressed() -> u64 {
    CAS_GC_COLD_RESIDUE_SUPPRESSED.load(Ordering::Relaxed)
}

/// 1 if this replica's last CAS GC pass held the sweep lease, else 0.
pub fn cas_gc_leader() -> u64 {
    CAS_GC_LEADER.load(Ordering::Relaxed)
}

/// 1 if the last CAS GC pass's Depot durable-index probe failed, else 0.
pub fn cas_gc_depot_probe_failed() -> u64 {
    CAS_GC_DEPOT_PROBE_FAILED.load(Ordering::Relaxed)
}

/// Committed fences expired by the depot expiry pass (git-bug 6499fb1) —
/// each one is a fence whose four row families were deleted in one victim
/// transaction (the bytes go to the Depot's rowless reclaimer).
static DEPOT_EXPIRED_FENCES: AtomicU64 = AtomicU64::new(0);

/// Expiry passes that met a Postgres error. Fail-closed: a victim with an
/// error keeps its rows, and a deadlock (40P01) or a lost connection ends the
/// pass. The next cadence retries.
static DEPOT_EXPIRY_PASS_SKIPPED: AtomicU64 = AtomicU64::new(0);

/// Expiry passes that did nothing because another session held the pass lock.
static DEPOT_EXPIRY_LOCK_BUSY: AtomicU64 = AtomicU64::new(0);

/// Expiry candidates a pass NOMINATED but declined without expiring — the
/// victim transaction's re-read said no (a live borrower, a rerun flip, a
/// record gone since nomination). Steady growth here while
/// `scarab_depot_expired_fences_total` stays flat is the starved-window
/// signal (git-bug a543fef): the batch window full of undeletable
/// candidates, genuinely-expired victims queued invisibly behind it.
static DEPOT_EXPIRY_SKIPPED_CANDIDATES: AtomicU64 = AtomicU64::new(0);

/// Whether the LAST expiry pass found the pre-epoch reachability floor held
/// (1) — some pre-epoch run still non-terminal / within the workspace TTL /
/// pinned, so pre-epoch committed content stayed untouchable — or drained
/// (0). Gauge-like, set per pass; time heals it to 0 and it stays there.
static DEPOT_EXPIRY_FLOOR_HELD: AtomicU64 = AtomicU64::new(0);

/// What `SCARAB_DEPOT_EXPIRY` says, as the `mode` label; empty before the
/// server has read it, and always in the Depot.
static DEPOT_EXPIRY_MODE: Mutex<&'static str> = Mutex::new("");

/// What the last `report` pass counted: stored outputs past their retention, and
/// those of them that could go now. `None` in the other modes.
static DEPOT_EXPIRY_REPORT: Mutex<Option<(i64, i64)>> = Mutex::new(None);

/// What `SCARAB_RUN_EXPIRY` says, as the `mode` label; empty before the server
/// has read it, and always in the Depot.
static RUN_EXPIRY_MODE: Mutex<&'static str> = Mutex::new("");

/// What this replica's last report on old Runs counted.
static RUN_EXPIRY_REPORT: Mutex<Option<RunExpiryReport>> = Mutex::new(None);

/// Record the mode of the report on old Runs.
pub fn set_run_expiry_mode(mode: &'static str) {
    *RUN_EXPIRY_MODE
        .lock()
        .unwrap_or_else(PoisonError::into_inner) = mode;
}

/// Record what a report on old Runs counted; `None` when it could not be made, so
/// that the numbers of an earlier one are not taken for new.
pub fn set_run_expiry_report(report: Option<RunExpiryReport>) {
    *RUN_EXPIRY_REPORT
        .lock()
        .unwrap_or_else(PoisonError::into_inner) = report;
}

/// Record the mode of depot expiry.
pub fn set_depot_expiry_mode(mode: &'static str) {
    *DEPOT_EXPIRY_MODE
        .lock()
        .unwrap_or_else(PoisonError::into_inner) = mode;
}

/// Record what a `report` pass counted.
pub fn set_depot_expiry_report(past_ttl: i64, ready: i64) {
    *DEPOT_EXPIRY_REPORT
        .lock()
        .unwrap_or_else(PoisonError::into_inner) = Some((past_ttl, ready));
}

/// What the last `report` pass counted: `(past_ttl, ready)`.
pub fn depot_expiry_report() -> Option<(i64, i64)> {
    *DEPOT_EXPIRY_REPORT
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
}

/// Count one expired committed fence.
pub fn record_depot_fence_expired() {
    DEPOT_EXPIRED_FENCES.fetch_add(1, Ordering::Relaxed);
}

/// Count one expiry pass that found the pass lock held.
pub fn record_depot_expiry_lock_busy() {
    DEPOT_EXPIRY_LOCK_BUSY.fetch_add(1, Ordering::Relaxed);
}

/// Expiry passes that found the pass lock held, since process start.
pub fn depot_expiry_lock_busy() -> u64 {
    DEPOT_EXPIRY_LOCK_BUSY.load(Ordering::Relaxed)
}

/// Count one aborted/skipped expiry pass.
pub fn record_depot_expiry_pass_skipped() {
    DEPOT_EXPIRY_PASS_SKIPPED.fetch_add(1, Ordering::Relaxed);
}

/// Count one pass's nominated-but-declined expiry candidates.
pub fn record_depot_expiry_candidates_skipped(n: u32) {
    DEPOT_EXPIRY_SKIPPED_CANDIDATES.fetch_add(u64::from(n), Ordering::Relaxed);
}

/// Record whether the last expiry pass held the pre-epoch floor.
pub fn set_depot_expiry_floor_held(held: bool) {
    DEPOT_EXPIRY_FLOOR_HELD.store(held as u64, Ordering::Relaxed);
}

/// Committed fences expired since process start.
pub fn depot_expired_fences() -> u64 {
    DEPOT_EXPIRED_FENCES.load(Ordering::Relaxed)
}

/// Expiry passes aborted/skipped since process start.
pub fn depot_expiry_pass_skipped() -> u64 {
    DEPOT_EXPIRY_PASS_SKIPPED.load(Ordering::Relaxed)
}

/// Nominated-but-declined expiry candidates since process start.
pub fn depot_expiry_skipped_candidates() -> u64 {
    DEPOT_EXPIRY_SKIPPED_CANDIDATES.load(Ordering::Relaxed)
}

/// 1 if the last expiry pass found the pre-epoch floor held, else 0.
pub fn depot_expiry_floor_held() -> u64 {
    DEPOT_EXPIRY_FLOOR_HELD.load(Ordering::Relaxed)
}

/// Secrets rows still sealed under a NON-active master key (git-bug f37463a),
/// SET by the boot rewrap sweep on this replica, plus the log value-ledger
/// generations sealed under one (git-bug 2d78464: they cannot be rewrapped
/// and are purged within a day of their step's end). Zero (with no
/// unreadable-row warnings) is the operator's "safe to drop the old key"
/// signal; non-zero after a rotation deploy means unreadable rows (the
/// pre-rotation key is gone, or corruption), ledgers of recent steps, or a
/// sweep that has not run since the last write.
static SECRETS_ROWS_UNDER_NONACTIVE_KEY: AtomicU64 = AtomicU64::new(0);

/// Set the count of secrets rows under a non-active master key (per sweep).
pub fn set_secrets_rows_under_nonactive_key(n: u64) {
    SECRETS_ROWS_UNDER_NONACTIVE_KEY.store(n, Ordering::Relaxed);
}

/// Secrets rows under a non-active master key, as of the last boot sweep.
pub fn secrets_rows_under_nonactive_key() -> u64 {
    SECRETS_ROWS_UNDER_NONACTIVE_KEY.load(Ordering::Relaxed)
}

/// What the event relay shows on this replica.
#[derive(Default)]
struct EventRelay {
    leader: bool,
    /// For each log, by name: the unix ms up to which everything written to
    /// it needs no more work. Empty while another replica sends.
    done_until: std::collections::BTreeMap<&'static str, i64>,
    sent: u64,
    failures: u64,
    stand_ins: u64,
}

/// `None` while no address is set, and then no series exists.
static EVENT_RELAY: Mutex<Option<EventRelay>> = Mutex::new(None);

fn with_event_relay<T>(f: impl FnOnce(&mut EventRelay) -> T) -> T {
    let mut relay = EVENT_RELAY.lock().unwrap_or_else(PoisonError::into_inner);
    f(relay.get_or_insert_with(EventRelay::default))
}

/// Whether this replica is the one that sends events.
pub fn set_event_relay_leader(leader: bool) {
    with_event_relay(|relay| {
        relay.leader = leader;
        relay.done_until.clear();
    });
}

/// Everything written to `log` before `at_ms` was sent, whole or as a
/// stand-in, or is of a kind that is not.
pub fn set_event_relay_done_until(log: &'static str, at_ms: i64) {
    with_event_relay(|relay| relay.done_until.insert(log, at_ms));
}

/// The receiver took an event.
pub fn record_event_sent() {
    with_event_relay(|relay| relay.sent += 1);
}

/// A try to send an event got no 2xx.
pub fn record_event_failure() {
    with_event_relay(|relay| relay.failures += 1);
}

/// The receiver refuses an event, and took a stand-in for it.
pub fn record_event_stand_in() {
    with_event_relay(|relay| relay.stand_ins += 1);
}

/// The event relay's series, as they are at `now_ms`. How far it is behind
/// grows between two reads whatever the reason, a loop that hangs among them.
fn render_event_relay(out: &mut String, now_ms: i64) {
    let relay = EVENT_RELAY.lock().unwrap_or_else(PoisonError::into_inner);
    let Some(relay) = relay.as_ref() else { return };
    out.push_str(&format!(
        "# HELP scarab_event_relay_leader Whether this replica sends events to the webhook (1) or another one does (0).
# TYPE scarab_event_relay_leader gauge
scarab_event_relay_leader {}
# HELP scarab_event_relay_sent_total Events the webhook took.
# TYPE scarab_event_relay_sent_total counter
scarab_event_relay_sent_total {}
# HELP scarab_event_relay_failures_total Tries to send an event that got no 2xx answer.
# TYPE scarab_event_relay_failures_total counter
scarab_event_relay_failures_total {}
# HELP scarab_event_relay_stand_ins_total Events the webhook refuses, for which it took a stand-in without their names.
# TYPE scarab_event_relay_stand_ins_total counter
scarab_event_relay_stand_ins_total {}
# HELP scarab_event_relay_behind_seconds Seconds since everything in the log was sent. Only on the replica that sends.
# TYPE scarab_event_relay_behind_seconds gauge
",
        u8::from(relay.leader),
        relay.sent,
        relay.failures,
        relay.stand_ins,
    ));
    for (log, until) in &relay.done_until {
        let behind = (now_ms - until).max(0) / 1000;
        out.push_str(&format!(
            "scarab_event_relay_behind_seconds{{log=\"{log}\"}} {behind}\n"
        ));
    }
}

/// Append the counters to a Prometheus text exposition body.
pub fn render(out: &mut String) {
    out.push_str(&format!(
        "# HELP scarab_forge_status_failures_total Commit-status posts rejected by the forge.
# TYPE scarab_forge_status_failures_total counter
scarab_forge_status_failures_total {}
# HELP scarab_forge_status_dead_lettered_total Commit-status messages retired as poison (never posted).
# TYPE scarab_forge_status_dead_lettered_total counter
scarab_forge_status_dead_lettered_total {}
",
        forge_status_failures(),
        forge_status_dead_lettered()
    ));
    out.push_str(&format!(
        "# HELP scarab_security_events_lost_total Security events the log did not take, about something that was done.
# TYPE scarab_security_events_lost_total counter
scarab_security_events_lost_total {}
# HELP scarab_sign_in_records_lost_total Sign-ins, sign-outs and refused sign-ins the sign-in log did not take.
# TYPE scarab_sign_in_records_lost_total counter
scarab_sign_in_records_lost_total {}
# HELP scarab_plugin_journal_lost_total Records of what plugins called, or were refused, that were not written to a journal.
# TYPE scarab_plugin_journal_lost_total counter
scarab_plugin_journal_lost_total {}
# HELP scarab_access_refused_unauthenticated_total Sensitive reads refused for want of a valid credential. Counted while SCARAB_ACCESS_LOG is sensitive.
# TYPE scarab_access_refused_unauthenticated_total counter
scarab_access_refused_unauthenticated_total {}
",
        security_events_lost(),
        sign_in_records_lost(),
        PLUGIN_JOURNAL_LOST.load(Ordering::Relaxed),
        ACCESS_REFUSED_UNAUTHENTICATED.load(Ordering::Relaxed),
    ));
    out.push_str(&format!(
        "# HELP scarab_cas_gc_cold_residue Reachable workspace objects the last GC pass found missing from cold storage (torn cold tier; alarmed).
# TYPE scarab_cas_gc_cold_residue gauge
scarab_cas_gc_cold_residue {}
# HELP scarab_cas_gc_cold_residue_suppressed Torn-cold residue suppressed as possibly an in-flight flush (first-marking root younger than the grace window).
# TYPE scarab_cas_gc_cold_residue_suppressed gauge
scarab_cas_gc_cold_residue_suppressed {}
# HELP scarab_cas_gc_leader Whether this replica's last CAS GC pass held the sweep lease (1 = leader; the residue gauges above are live here, non-leaders hold 0).
# TYPE scarab_cas_gc_leader gauge
scarab_cas_gc_leader {}
# HELP scarab_cas_gc_depot_probe_failed Whether the last CAS GC pass's Depot durable-index probe failed (when 1, residue alarms may be pack-durable false positives — fix the probe first).
# TYPE scarab_cas_gc_depot_probe_failed gauge
scarab_cas_gc_depot_probe_failed {}
",
        cas_gc_cold_residue(),
        cas_gc_cold_residue_suppressed(),
        cas_gc_leader(),
        cas_gc_depot_probe_failed()
    ));
    out.push_str(&format!(
        "# HELP scarab_depot_expired_fences_total Committed fences expired by the retention pass (pointers deleted; bytes left rowless for the Depot reclaimer).
# TYPE scarab_depot_expired_fences_total counter
scarab_depot_expired_fences_total {}
# HELP scarab_depot_expiry_pass_skipped_total Expiry passes that met a Postgres error or a deadlock; what a pass could not expire keeps its rows, the next cadence retries.
# TYPE scarab_depot_expiry_pass_skipped_total counter
scarab_depot_expiry_pass_skipped_total {}
# HELP scarab_depot_expiry_lock_busy_total Expiry passes that did nothing because another session (a server or the Depot) held the pass lock.
# TYPE scarab_depot_expiry_lock_busy_total counter
scarab_depot_expiry_lock_busy_total {}
# HELP scarab_depot_expiry_skipped_candidates_total Expiry candidates nominated but declined by the victim transaction (live borrower, rerun flip, record gone); climbing while expired_fences stays flat means the nomination window is full of undeletable candidates.
# TYPE scarab_depot_expiry_skipped_candidates_total counter
scarab_depot_expiry_skipped_candidates_total {}
# HELP scarab_depot_expiry_floor_held Whether the last expiry pass found the pre-epoch reachability floor held (1 = pre-epoch committed content untouchable while some pre-epoch run is still reachable).
# TYPE scarab_depot_expiry_floor_held gauge
scarab_depot_expiry_floor_held {}
",
        depot_expired_fences(),
        depot_expiry_pass_skipped(),
        depot_expiry_lock_busy(),
        depot_expiry_skipped_candidates(),
        depot_expiry_floor_held()
    ));
    let mode = *DEPOT_EXPIRY_MODE
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    if !mode.is_empty() {
        out.push_str(&format!(
            "# HELP scarab_depot_expiry_mode What SCARAB_DEPOT_EXPIRY is set to, as the mode label.
# TYPE scarab_depot_expiry_mode gauge
scarab_depot_expiry_mode{{mode=\"{mode}\"}} 1
"
        ));
    }
    if let Some((past_ttl, ready)) = depot_expiry_report() {
        out.push_str(&format!(
            "# HELP scarab_depot_expiry_past_ttl_records Stored outputs past their retention, as of the last hourly count (report mode only).
# TYPE scarab_depot_expiry_past_ttl_records gauge
scarab_depot_expiry_past_ttl_records {past_ttl}
# HELP scarab_depot_expiry_ready_records Stored outputs past their retention that nothing holds: the ones mode on would delete first (report mode only).
# TYPE scarab_depot_expiry_ready_records gauge
scarab_depot_expiry_ready_records {ready}
"
        ));
    }
    render_run_expiry(out);
    out.push_str(&format!(
        "# HELP scarab_secrets_rows_under_nonactive_key Secrets rows and log value-ledger generations still sealed under a non-active master key as of this replica's boot (0 = rotation drained, old key safe to drop).
# TYPE scarab_secrets_rows_under_nonactive_key gauge
scarab_secrets_rows_under_nonactive_key {}
",
        secrets_rows_under_nonactive_key()
    ));
    // The control plane's own view of the ADR-0061 tiering. The workspace
    // *service* exports the same counters from its own `/metrics`, and both are
    // wanted: these say what the CONTROL PLANE saw of the service (writes it
    // could not seed, reads it had to serve from cold storage directly), which is
    // the only place a service that is up-but-unreachable-from-here shows up at
    // all.
    {
        let tier = scarab_storage::tiered::counters();
        out.push_str(&format!(
            "# HELP scarab_workspace_warm_write_failed_total Snapshot writes that reached cold but not the workspace service (durable; a cache miss to come).
# TYPE scarab_workspace_warm_write_failed_total counter
scarab_workspace_warm_write_failed_total {}
# HELP scarab_workspace_cold_fallback_total Snapshot reads served from cold storage because the workspace service did not have them.
# TYPE scarab_workspace_cold_fallback_total counter
scarab_workspace_cold_fallback_total {}
# HELP scarab_workspace_warm_read_failed_total Snapshot reads where the workspace service ERRORED and cold storage answered instead (ADR-0061 D1.6).
# TYPE scarab_workspace_warm_read_failed_total counter
scarab_workspace_warm_read_failed_total {}
",
            tier.warm_write_failed,
            tier.cold_fallback,
            tier.warm_read_failed,
        ));
    }
    let since_epoch = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH);
    render_event_relay(
        out,
        since_epoch.map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX)),
    );
}

/// The mode of the report on old Runs, and the numbers of the last one on the
/// replica that made it.
fn render_run_expiry(out: &mut String) {
    let mode = *RUN_EXPIRY_MODE
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    if !mode.is_empty() {
        out.push_str(&format!(
            "# HELP scarab_run_expiry_mode What SCARAB_RUN_EXPIRY is set to, as the mode label.
# TYPE scarab_run_expiry_mode gauge
scarab_run_expiry_mode{{mode=\"{mode}\"}} 1
"
        ));
    }
    let last = RUN_EXPIRY_REPORT
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let Some(report) = last.as_ref() else {
        return;
    };
    if let Some(old) = &report.old {
        out.push_str(&format!(
            "# HELP scarab_run_expiry_past_ttl_runs Runs that ended longer ago than SCARAB_RETENTION_RUN_DAYS, as of this replica's last daily report. None is deleted.
# TYPE scarab_run_expiry_past_ttl_runs gauge
scarab_run_expiry_past_ttl_runs {}
# HELP scarab_run_expiry_ready_runs Those of them that nothing holds.
# TYPE scarab_run_expiry_ready_runs gauge
scarab_run_expiry_ready_runs {}
# HELP scarab_run_expiry_kept_runs Those of them that would stay, by reason.
# TYPE scarab_run_expiry_kept_runs gauge
scarab_run_expiry_kept_runs{{reason=\"deploy\"}} {}
scarab_run_expiry_kept_runs{{reason=\"approved\"}} {}
scarab_run_expiry_kept_runs{{reason=\"fork_approved\"}} {}
scarab_run_expiry_kept_runs{{reason=\"pinned\"}} {}
# HELP scarab_run_expiry_waiting_runs Those of them whose files are not deleted yet.
# TYPE scarab_run_expiry_waiting_runs gauge
scarab_run_expiry_waiting_runs{{for=\"logs\"}} {}
scarab_run_expiry_waiting_runs{{for=\"artifacts\"}} {}
scarab_run_expiry_waiting_runs{{for=\"outputs\"}} {}
",
            old.past,
            old.free,
            old.deploy,
            old.approved,
            old.fork_approved,
            old.pinned,
            old.logs,
            old.artifacts,
            old.outputs,
        ));
    }
    out.push_str(
        "# HELP scarab_run_expiry_table_bytes The size of each table with rows of Runs, with its indexes.
# TYPE scarab_run_expiry_table_bytes gauge
",
    );
    for (table, bytes) in &report.table_bytes {
        out.push_str(&format!(
            "scarab_run_expiry_table_bytes{{table=\"{table}\"}} {bytes}\n"
        ));
    }
}

#[cfg(test)]
mod tests {
    use scarab_db_postgres::run_expiry::OldRuns;

    use super::*;

    /// Kills: the counts of an earlier report shown after a later one could not
    /// count, or could not be made.
    #[test]
    fn a_failed_count_of_old_runs_takes_the_earlier_one_away() {
        let shown = |report| {
            set_run_expiry_report(report);
            let mut out = String::new();
            render_run_expiry(&mut out);
            out
        };
        let counted = RunExpiryReport {
            table_bytes: vec![("runs".into(), 8192)],
            old: Some(OldRuns {
                past: 7,
                ..Default::default()
            }),
            ..Default::default()
        };
        let failed = RunExpiryReport {
            old: None,
            ..counted.clone()
        };
        let (runs, size) = (
            "scarab_run_expiry_past_ttl_runs 7\n",
            "scarab_run_expiry_table_bytes{table=\"runs\"} 8192\n",
        );
        let all = shown(Some(counted));
        assert!(all.contains(runs) && all.contains(size), "{all}");
        let sizes = shown(Some(failed));
        assert!(sizes.contains(size), "{sizes}");
        assert!(!sizes.contains("_runs"), "{sizes}");
        assert_eq!(shown(None), "");
    }

    /// Kills: an alert that fires on an install without a webhook, or on a
    /// replica that no longer sends; a gauge that stands still with the relay.
    /// The relay's numbers are one per process, as each test is under nextest.
    #[test]
    fn the_relay_shows_how_far_behind_it_is_only_while_it_sends() {
        let shown = |now_ms| {
            let mut out = String::new();
            render_event_relay(&mut out, now_ms);
            out
        };
        assert_eq!(shown(61_000), "");
        set_event_relay_leader(true);
        set_event_relay_done_until("run", 1_000);
        let behind = "scarab_event_relay_behind_seconds{log=\"run\"}";
        for (now_ms, seconds) in [(61_000, 60), (121_000, 120)] {
            let shown = shown(now_ms);
            assert!(shown.contains(&format!("{behind} {seconds}\n")), "{shown}");
        }
        set_event_relay_leader(false);
        let shown = shown(121_000);
        assert!(shown.contains("scarab_event_relay_leader 0\n"), "{shown}");
        assert!(!shown.contains(behind), "{shown}");
    }
}
