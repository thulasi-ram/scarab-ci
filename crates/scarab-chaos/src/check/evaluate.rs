//! The invariants as a pure function of [`Facts`], and the N1 and D1
//! readers of the journal and the release log.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use super::facts::Facts;
use super::verdict::{Outcome, SnapshotSummary, Verdict};
use crate::fault::Fault;
use crate::finding::{Finding, Severity};
use crate::pods;
use crate::rows::{AttemptRow, EventRow};
use crate::scenario::Kind;

/// How old an uncommitted pack row of a recorded fence may be: the Depot's
/// 2 s idle-pack linger plus the drain client's 10 s record retry, with room
/// for a slow seal on a 2-vCPU VM.
pub const LINGER_BOUND_MS: i64 = 60_000;

/// Whether a pack created at `created_at` (unix seconds) is older than
/// [`LINGER_BOUND_MS`].
pub(crate) fn past_linger(created_at: i64, now_ms: i64) -> bool {
    created_at < (now_ms - LINGER_BOUND_MS) / 1000
}

/// A step container's (start, finish), unix ms.
type Interval = (Option<i64>, Option<i64>);

/// The causes the executor gives when it judges a node lost while the step's
/// egress still shows `running` (`settled_state` in
/// `crates/scarab-executor-k8s/src/status/settle.rs`). N1 fails on either.
pub const LOST_NODE_CAUSES: &[&str] = &["workspace snapshot lost", "egress sidecar died"];

/// The executor's cause when the Data Depot refused a drain because its warm
/// tier is out of space (`DEPOT_WARM_FULL_CAUSE` in
/// `crates/scarab-executor-k8s/src/drain.rs`, git-bug 6daae1d). It can come
/// after "workspace snapshot lost: ", but it is a full Depot, not a lost
/// node: N1 still fails on it, and names it.
pub const DEPOT_WARM_FULL: &str = "the Data Depot's warm tier is out of space";

/// The executor's cause when a drain helper's record POST failed
/// (`EXIT_DRAIN_RECORD_POST` in scarab-wsfetch). Any record POST failure
/// gives it, the Depot's `drain_state_incomplete` 422 at two Depot replicas
/// included, so it is NOT evidence of a second driver: D1 reports it as info.
pub const DRAIN_RECORD_POST_FAILED: &str = "drain helper exited 12 with no record posted";

/// One completed drain of a step Pod, from a server replica's `ws-timing`
/// line (`leg: drain`): `[start_ms, end_ms]`, unix ms.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DrainSpan {
    pub replica: String,
    pub pod: String,
    pub start_ms: i64,
    pub end_ms: i64,
}

/// The drain spans in `release-log.txt` (`<replica>: <JSON log line>`). The
/// executor logs `total_ms` as a string (it is a u128); a number is read too.
/// A drain that failed logs no `ws-timing` line, so it has no span.
pub fn drain_spans(log: &str) -> Vec<DrainSpan> {
    log.lines()
        .filter_map(|line| {
            let (replica, json) = line.split_once(": ")?;
            let v: serde_json::Value = serde_json::from_str(json.trim()).ok()?;
            let fields = &v["fields"];
            if fields["message"] != "ws-timing" || fields["leg"] != "drain" {
                return None;
            }
            let end_ms = crate::time::parse_rfc3339_ms(v["timestamp"].as_str()?)?;
            let total: i64 = match &fields["total_ms"] {
                serde_json::Value::String(s) => s.parse().ok()?,
                n => n.as_i64()?,
            };
            Some(DrainSpan {
                replica: replica.to_string(),
                pod: fields["pod"].as_str()?.to_string(),
                start_ms: end_ms - total,
                end_ms,
            })
        })
        .collect()
}

/// N1 over the journal: (Attempts finished, findings). Fails on a lost-node
/// cause, warns on any other failed Attempt.
pub fn lost_node_verdicts(events: &[EventRow]) -> (usize, Vec<Finding>) {
    let mut n = 0;
    let mut out = Vec::new();
    for e in events
        .iter()
        .filter(|e| event_kind(&e.payload) == "AttemptFinished")
    {
        n += 1;
        let body = e.payload.as_object().and_then(|m| m.values().next());
        let failure = body.and_then(|b| b.get("failure")).filter(|f| !f.is_null());
        let cause = event_field(&e.payload, "cause");
        let step = event_field(&e.payload, "step").unwrap_or("?");
        let att = event_field(&e.payload, "attempt").unwrap_or("?");
        if let Some(c) = cause.filter(|c| c.contains(DEPOT_WARM_FULL)) {
            out.push(fail(
                "N1",
                format!(
                    "run {} step {step} attempt {att} failed because the Data Depot's warm \
                     tier filled (not a lost node; check the Depot's volume): {c}",
                    e.run
                ),
            ));
        } else if let Some(c) = cause.filter(|c| LOST_NODE_CAUSES.iter().any(|l| c.contains(l))) {
            out.push(fail(
                "N1",
                format!(
                    "run {} step {step} attempt {att} finished with a lost-node verdict across the node pause: {c}",
                    e.run
                ),
            ));
        } else if failure.is_some() || cause.is_some() {
            out.push(warn(
                "N1",
                format!(
                    "run {} step {step} attempt {att} failed across the node pause ({}): {}",
                    e.run,
                    failure.map(|f| f.to_string()).unwrap_or_default(),
                    cause.unwrap_or("no cause")
                ),
            ));
        }
    }
    (n, out)
}

/// D1 over `release-log.txt`: (drain spans of `pods` read, findings). Fails
/// when two DIFFERENT replicas' drains of one Pod overlap in time (the
/// second driver of git-bug 068cc0b). Sequential drains by different
/// replicas (a re-drive after a failed record POST) pass. Each
/// [`DRAIN_RECORD_POST_FAILED`] line about one of `pods` is an info finding.
/// `pods` are the scenario's step Pods; the log's time range can reach
/// lines of an earlier scenario's Pods.
pub fn second_drain_drivers(log: &str, pods: &BTreeSet<String>) -> (usize, Vec<Finding>) {
    let mut out = Vec::new();
    let spans: Vec<DrainSpan> = drain_spans(log)
        .into_iter()
        .filter(|s| pods.contains(&s.pod))
        .collect();
    for (i, a) in spans.iter().enumerate() {
        for b in &spans[i + 1..] {
            if a.pod == b.pod
                && a.replica != b.replica
                && a.start_ms < b.end_ms
                && b.start_ms < a.end_ms
            {
                out.push(fail(
                    "D1",
                    format!(
                        "two replicas drained pod {} at once (git-bug 068cc0b): {} over [{}, {}] ms and {} over [{}, {}] ms",
                        a.pod, a.replica, a.start_ms, a.end_ms, b.replica, b.start_ms, b.end_ms
                    ),
                ));
            }
        }
    }
    for line in log.lines() {
        if line.contains(DRAIN_RECORD_POST_FAILED) && pods.iter().any(|p| line.contains(p.as_str()))
        {
            out.push(Finding {
                invariant: "D1".into(),
                severity: Severity::Info,
                detail: format!("a drain's record POST failed and was re-driven (not a second driver by itself): {line}"),
            });
        }
    }
    (spans.len(), out)
}

fn fail(inv: &str, detail: String) -> Finding {
    Finding {
        invariant: inv.into(),
        severity: Severity::Fail,
        detail,
    }
}

fn warn(inv: &str, detail: String) -> Finding {
    Finding {
        invariant: inv.into(),
        severity: Severity::Warn,
        detail,
    }
}

fn event_kind(p: &serde_json::Value) -> &str {
    match p {
        serde_json::Value::String(s) => s,
        serde_json::Value::Object(m) => m.keys().next().map(String::as_str).unwrap_or(""),
        _ => "",
    }
}

fn event_field<'a>(p: &'a serde_json::Value, field: &str) -> Option<&'a str> {
    p.as_object()?.values().next()?.get(field)?.as_str()
}

/// `a12` -> 12; anything else sorts last.
fn attempt_number(a: &str) -> u64 {
    a.trim_start_matches('a').parse().unwrap_or(u64::MAX)
}

const TERMINAL: &[&str] = &["Succeeded", "Failed", "Cancelled", "DeadLettered"];

/// Terminal `step_runs.status` values.
const STEP_TERMINAL: &[&str] = &["succeeded", "failed", "skipped", "cancelled"];

fn status_token(to: &str) -> String {
    match to {
        "DeadLettered" => "dead_lettered".into(),
        other => other.to_ascii_lowercase(),
    }
}

/// I1b's slack (ADR-0077 open question 1, answered 2026-11-01): Attempt N's
/// step container may still run this long past its Pod's
/// `terminationGracePeriodSeconds`, counted from the Pod's removal, while
/// Attempt N+1 runs.
pub const I1B_SLACK_SECS: i64 = 30;

/// The Kubernetes default `terminationGracePeriodSeconds`, for a Pod record
/// written before the watcher recorded it.
pub const DEFAULT_GRACE_SECS: i64 = 30;

/// What the watcher saw of one Attempt's Pod object going away.
#[derive(Debug, Clone, Default)]
struct PodLife {
    /// First record with a `deletionTimestamp`, or of the object gone.
    removal_ms: Option<i64>,
    /// First record of the object gone (`deleted`).
    gone_ms: Option<i64>,
    grace_secs: Option<i64>,
}

/// I1b's bound for an Attempt N whose step container overlapped N+1's:
/// `Some((until, anchor, bound_ms))` when N's container was seen running
/// later than `anchor + bound_ms`, else `None`.
///
/// The owner's rule counts the bound from N's Pod object being gone. The
/// watcher sees a container only through its Pod object, so once the object
/// is gone nothing more is seen and a bound counted from there could never
/// fail. The anchor is therefore the first sign of removal (the
/// `deletionTimestamp`, or the object gone if no record carried one), which
/// is never later than the object gone; a Pod that was never removed is
/// counted from N+1's start. `until` is N's container finish, else the
/// moment its object was gone (the last moment it could be seen), else the
/// last record of the run (it was still running when recording stopped).
fn i1b_overrun(
    life: &PodLife,
    end: Option<i64>,
    start_b: i64,
    last_record_ms: i64,
) -> Option<(i64, i64, i64)> {
    let grace = life.grace_secs.unwrap_or(DEFAULT_GRACE_SECS);
    let bound_ms = (grace + I1B_SLACK_SECS) * 1000;
    let anchor = life.removal_ms.unwrap_or(start_b);
    let until = end.or(life.gone_ms).unwrap_or(last_record_ms);
    (until > anchor + bound_ms).then_some((until, anchor, bound_ms))
}

/// Why `faults` did not exercise `kind`; empty when they did. Each fault must
/// have fired with its trigger condition still holding and landed inside the
/// window it names. A server signal must also have taken effect and hit the
/// replica the scenario names: rank 2 the producer's claim holder, rank 4
/// the leader, stopped past its TTL, then resumed. A leader whose lease no
/// peer took over was exercised: that is a liveness finding (L2), not a
/// missed window. `two-replicas` fires nothing.
pub fn exercised(kind: Kind, faults: &[Fault]) -> Vec<String> {
    if !kind.has_fault() {
        return faults
            .iter()
            .map(|x| {
                format!(
                    "{} {} fired in a scenario that has no fault",
                    x.action, x.pod
                )
            })
            .collect();
    }
    if faults.is_empty() {
        return vec!["no fault fired (the trigger never held, or every Run ended first)".into()];
    }
    let mut why = Vec::new();
    for x in faults {
        if !x.condition_held_at_fire {
            why.push(format!(
                "{} {}: the trigger condition no longer held when it fired",
                x.action, x.pod
            ));
        }
        if let Some(w) = kind.window() {
            match &x.landing {
                None => why.push(format!(
                    "{} {}: where it landed is unknown",
                    x.action, x.pod
                )),
                Some(l) if l.class != w.as_str() => why.push(format!(
                    "{} {}: landed {}, outside the {} window",
                    x.action,
                    x.pod,
                    l.class,
                    w.as_str()
                )),
                Some(_) => {}
            }
        }
        if kind.targets_servers() {
            match &x.signal {
                Some(sig) if sig.delivered => {}
                Some(sig) => why.push(format!(
                    "{} {}: SIG{} to PID {} did not take effect ({})",
                    x.action, x.pod, sig.signal, sig.pid, sig.evidence
                )),
                None => why.push(format!("{} {}: no signal was recorded", x.action, x.pod)),
            }
        }
        why.extend(
            crate::partition::not_cut(kind, x)
                .into_iter()
                .map(|w| format!("{} {}: {w}", x.action, x.pod)),
        );
        let role = x.victim_role.as_deref().unwrap_or("unknown");
        match kind {
            Kind::KillTailer if role != "tail-owner" => why.push(format!(
                "{} {}: the victim was the {role}, not the replica holding the target stream's tail \
                 lease (chosen by {})",
                x.action,
                x.pod,
                x.target_basis.as_deref().unwrap_or("?")
            )),
            Kind::KillServer if role != "claim-holder" => why.push(format!(
                "{} {}: the victim was the {role}, not the replica holding the producer's launch claim \
                 (chosen by {})",
                x.action,
                x.pod,
                x.target_basis.as_deref().unwrap_or("?")
            )),
            Kind::StopLeader => {
                // `leader-no-takeover` is exercised and judged by L2. Before
                // the fence's stall bound (git-bug aaf4e3e) a stop that landed
                // inside a fenced write held the lease row until the resume,
                // and this was the escape for it; now it is a finding.
                if role != "leader" && role != "leader-no-takeover" {
                    why.push(format!(
                        "{} {}: {role} (it was not the leader, or it did not stay stopped until its resume)",
                        x.action, x.pod
                    ));
                }
                match x.resumed_at_ms {
                    None => why.push(format!("{} {}: never resumed", x.action, x.pod)),
                    Some(r) if r - x.fired_at_ms <= crate::scenario::LEASE_TTL_SECS as i64 * 1000 => why.push(format!(
                        "{} {}: stopped {} ms, not past the {} s lease TTL",
                        x.action,
                        x.pod,
                        r - x.fired_at_ms,
                        crate::scenario::LEASE_TTL_SECS
                    )),
                    Some(_) => {}
                }
            }
            // Down for the whole planned time, so the consumer's fetches
            // failed for longer than its attempts used to cover (GH 298).
            Kind::DepotDown => {
                let held_ms = x.resumed_at_ms.map_or(0, |r| r - x.fired_at_ms);
                let want_ms = (crate::scenario::DEPOT_DOWN_SECS as i64) * 1000;
                if held_ms < want_ms {
                    why.push(format!(
                        "{} {}: the Depot was down {held_ms} ms, less than the planned {want_ms} ms",
                        x.action, x.pod
                    ));
                }
            }
            Kind::PauseNode => match &x.pause {
                None => why.push(format!("{} {}: no pause was recorded", x.action, x.pod)),
                Some(p) => {
                    if !p.paused {
                        why.push(format!("{} {}: docker did not report the node paused", x.action, x.pod));
                    }
                    // Past the lease TTL and the claim window, so the frozen
                    // servers' lease and claims lapse; short of the Pod's
                    // grace, which no freeze is meant to survive.
                    let held_ms = x.resumed_at_ms.map(|r| r - x.fired_at_ms).unwrap_or(0);
                    if held_ms <= (p.floor_secs as i64) * 1000 {
                        why.push(format!(
                            "{} {}: paused {held_ms} ms, not past the {} s lease TTL and claim window",
                            x.action, x.pod, p.floor_secs
                        ));
                    }
                    if held_ms >= (p.grace_secs as i64) * 1000 {
                        why.push(format!(
                            "{} {}: paused {held_ms} ms, not short of the Pod's {} s grace period (the kubelet \
                             kills the egress on the resume; pause-node checks a freeze shorter than that)",
                            x.action, x.pod, p.grace_secs
                        ));
                    }
                }
            },
            _ => {}
        }
    }
    why
}

/// The least each invariant must have looked at for `runs` Runs of the
/// workload, and why a count below it makes the scenario inconclusive. I1b,
/// I8 and I10 have none (I1b: no scenario here is built to cause a retry).
pub fn minimums(runs: usize, checked: &BTreeMap<String, usize>) -> Vec<String> {
    let attempts = runs * crate::scenario::Workload::STEPS;
    let want = [
        ("T1", runs, "one per scenario Run"),
        ("I3", runs, "one per scenario Run"),
        (
            "I1a",
            attempts,
            "the Pod of every Attempt, as the watcher saw it",
        ),
        ("I1c", attempts, "every Step of every Run"),
        ("I5", runs + attempts, "every Run row and Step row"),
        ("I4", attempts, "every green Attempt's snapshot, read back"),
    ];
    want.iter()
        .filter_map(|(inv, min, what)| {
            let n = checked.get(*inv).copied().unwrap_or(0);
            (n < *min).then(|| format!("{inv} looked at {n}, below its minimum of {min} ({what})"))
        })
        .collect()
}

pub fn evaluate(f: &Facts) -> Verdict {
    let mut findings = Vec::new();
    let mut checked: BTreeMap<String, usize> = BTreeMap::new();

    // I1a: one Pod UID per Attempt.
    let mut uids: BTreeMap<(String, String, String), HashSet<String>> = BTreeMap::new();
    for r in &f.pod_records {
        if let (Some(run), Some(step), Some(att)) = (&r.pod.run, &r.pod.step, &r.pod.attempt) {
            uids.entry((run.clone(), step.clone(), att.clone()))
                .or_default()
                .insert(r.pod.uid.clone());
        }
    }
    checked.insert("I1a".into(), uids.len());
    for ((run, step, att), set) in &uids {
        if set.len() > 1 {
            findings.push(fail(
                "I1a",
                format!(
                    "run {run} step {step} attempt {att} had {} Pod UIDs: {set:?}",
                    set.len()
                ),
            ));
        }
    }

    // I1b: step container intervals of consecutive Attempts do not overlap,
    // unless the earlier one was journalled finished or superseded, or its
    // Pod was gone, before the later one started; and then only within the
    // bound (`I1B_SLACK_SECS`).
    let mut intervals: BTreeMap<(String, String), BTreeMap<String, Interval>> = BTreeMap::new();
    let mut lives: HashMap<(String, String, String), PodLife> = HashMap::new();
    let last_record_ms = f.pod_records.iter().map(|r| r.at_ms).max().unwrap_or(0);
    for r in &f.pod_records {
        let (Some(run), Some(step), Some(att)) = (&r.pod.run, &r.pod.step, &r.pod.attempt) else {
            continue;
        };
        let life = lives
            .entry((run.clone(), step.clone(), att.clone()))
            .or_default();
        let gone = r.event == "deleted";
        if gone {
            life.gone_ms = Some(life.gone_ms.map_or(r.at_ms, |x| x.min(r.at_ms)));
        }
        if gone || r.pod.deleting {
            life.removal_ms = Some(life.removal_ms.map_or(r.at_ms, |x| x.min(r.at_ms)));
        }
        if r.pod.grace_secs.is_some() {
            life.grace_secs = r.pod.grace_secs;
        }
        let Some(c) = r.pod.container(pods::STEP_CONTAINER) else {
            continue;
        };
        let e = intervals
            .entry((run.clone(), step.clone()))
            .or_default()
            .entry(att.clone())
            .or_insert((None, None));
        if let Some(s) = c.started_at_ms {
            e.0 = Some(e.0.map_or(s, |x: i64| x.min(s)));
        }
        if let Some(t) = c.finished_at_ms {
            e.1 = Some(e.1.map_or(t, |x: i64| x.max(t)));
        }
    }
    // An Attempt the journal started but whose step container the watcher
    // never saw (its Pod deleted before a status was recorded, or a watch
    // gap) is still paired: with no interval, only the journal can show it
    // ended before the next one started.
    for e in &f.events {
        if event_kind(&e.payload) != "AttemptStarted" {
            continue;
        }
        if let (Some(step), Some(att)) = (
            event_field(&e.payload, "step"),
            event_field(&e.payload, "attempt"),
        ) {
            intervals
                .entry((e.run.clone(), step.into()))
                .or_default()
                .entry(att.into())
                .or_insert((None, None));
        }
    }
    let seq_of = |run: &str, kind: &str, step: &str, att: &str| -> Option<i64> {
        f.events
            .iter()
            .filter(|e| e.run == run && event_kind(&e.payload) == kind)
            .filter(|e| event_field(&e.payload, "step") == Some(step))
            .filter(|e| event_field(&e.payload, "attempt") == Some(att))
            .map(|e| e.seq)
            .min()
    };
    let mut pairs = 0;
    for ((run, step), by_att) in &intervals {
        let mut atts: Vec<(&String, &Interval)> = by_att.iter().collect();
        atts.sort_by_key(|(a, _)| attempt_number(a));
        for w in atts.windows(2) {
            pairs += 1;
            let ((a, (start_a, end_a)), (b, (start_b, _))) = (w[0], w[1]);
            let Some(start_b) = *start_b else { continue };
            let started_b = seq_of(run, "AttemptStarted", step, b);
            let ended_a = [
                seq_of(run, "AttemptFinished", step, a),
                seq_of(run, "AttemptSuperseded", step, a),
            ]
            .into_iter()
            .flatten()
            .min();
            let journalled_ended = matches!((ended_a, started_b), (Some(e), Some(s)) if e < s);
            if start_a.is_none() && end_a.is_none() {
                // a's step container was never seen: no interval to compare.
                if !journalled_ended {
                    findings.push(fail(
                        "I1b",
                        format!(
                            "run {run} step {step}: {b}'s step container started at {start_b}, {a}'s was never \
                             seen, and {a} was not journalled ended before {b} started"
                        ),
                    ));
                }
                continue;
            }
            let overlaps = match end_a {
                Some(end) => start_b < *end,
                // Attempt a's container started and never finished.
                None => start_a.is_some(),
            };
            if !overlaps {
                continue;
            }
            let life = lives
                .get(&(run.clone(), step.clone(), a.clone()))
                .cloned()
                .unwrap_or_default();
            let gone_first = life.gone_ms.is_some_and(|g| g <= start_b);
            if !journalled_ended && !gone_first {
                findings.push(fail(
                    "I1b",
                    format!(
                        "run {run} step {step}: {b}'s step container started at {start_b} before {a}'s \
                         ended ({end_a:?}), before {a} was journalled ended and before {a}'s Pod was gone"
                    ),
                ));
                continue;
            }
            match i1b_overrun(&life, *end_a, start_b, last_record_ms) {
                None => findings.push(warn(
                    "I1b",
                    format!(
                        "run {run} step {step}: {b}'s container started while {a}'s was still running, after \
                         {a} was journalled ended or its Pod was gone (allowed within the Pod's grace period \
                         + {I1B_SLACK_SECS} s)"
                    ),
                )),
                Some((until, anchor, bound_ms)) => findings.push(fail(
                    "I1b",
                    format!(
                        "run {run} step {step}: {a}'s step container was seen running until {until}, {} ms \
                         after its Pod's removal at {anchor}, past the bound of {bound_ms} ms (grace period \
                         + {I1B_SLACK_SECS} s), while {b} ran",
                        until - anchor
                    ),
                )),
            }
        }
    }
    checked.insert("I1b".into(), pairs);

    // I1c: no double execution.
    let mut steps_seen = 0;
    let mut by_step: BTreeMap<(String, String), Vec<&AttemptRow>> = BTreeMap::new();
    for a in &f.attempts {
        by_step
            .entry((a.run.clone(), a.step.clone()))
            .or_default()
            .push(a);
    }
    for ((run, step), atts) in &by_step {
        steps_seen += 1;
        let green: Vec<&str> = atts
            .iter()
            .filter(|a| a.outcome.as_deref() == Some("succeeded"))
            .map(|a| a.attempt.as_str())
            .collect();
        if green.len() > 1 {
            findings.push(fail(
                "I1c",
                format!(
                    "run {run} step {step}: {} succeeded Attempts {green:?}",
                    green.len()
                ),
            ));
        }
        if let Some(s) = f.steps.iter().find(|s| s.run == *run && s.step == *step) {
            if s.status == "succeeded" {
                match (&s.evidence_attempt, green.as_slice()) {
                    (Some(ev), [g]) if ev == g => {}
                    (ev, g) => findings.push(fail(
                        "I1c",
                        format!("run {run} step {step} is succeeded with evidence Attempt {ev:?} but succeeded Attempts {g:?}"),
                    )),
                }
            }
        }
    }
    // One AttemptStarted and one AttemptFinished per Attempt, counted over
    // the journal itself: an Attempt with no `attempts` row is counted too.
    let mut per_attempt: BTreeMap<(String, String, String, &str), usize> = BTreeMap::new();
    for e in &f.events {
        let kind = event_kind(&e.payload);
        if kind != "AttemptStarted" && kind != "AttemptFinished" {
            continue;
        }
        if let (Some(step), Some(att)) = (
            event_field(&e.payload, "step"),
            event_field(&e.payload, "attempt"),
        ) {
            *per_attempt
                .entry((e.run.clone(), step.into(), att.into(), kind))
                .or_default() += 1;
        }
    }
    for ((run, step, att, kind), n) in &per_attempt {
        if *n > 1 {
            findings.push(fail(
                "I1c",
                format!("run {run} step {step} attempt {att}: {n} {kind} events"),
            ));
        }
    }
    checked.insert("I1c".into(), steps_seen);

    // T1: exactly one terminal transition per Run.
    for r in &f.runs {
        let terminal: Vec<&EventRow> = f
            .events
            .iter()
            .filter(|e| e.run == r.id && event_kind(&e.payload) == "RunTransitioned")
            .filter(|e| event_field(&e.payload, "to").is_some_and(|t| TERMINAL.contains(&t)))
            .collect();
        let is_terminal = crate::env::TERMINAL_RUN_STATUSES.contains(&r.status.as_str());
        match (terminal.as_slice(), is_terminal) {
            ([], false) => {} // I3 reports it
            ([one], true) => {
                let to = event_field(&one.payload, "to").unwrap_or_default();
                if status_token(to) != r.status {
                    findings.push(fail(
                        "T1",
                        format!(
                            "run {}: journal says {to}, runs.status says {}",
                            r.id, r.status
                        ),
                    ));
                }
            }
            (many, _) => findings.push(fail(
                "T1",
                format!(
                    "run {}: {} terminal RunTransitioned events ({:?}), runs.status {}",
                    r.id,
                    many.len(),
                    many.iter()
                        .map(|e| event_field(&e.payload, "to"))
                        .collect::<Vec<_>>(),
                    r.status
                ),
            )),
        }
    }
    checked.insert("T1".into(), f.runs.len());

    // I5: the journal folds to the projected rows.
    let mut i5 = 0;
    for r in &f.runs {
        if r.status == "missing" {
            continue; // I3 and the minimums report a Run with no row
        }
        i5 += 1;
        let folded = f
            .events
            .iter()
            .filter(|e| e.run == r.id && event_kind(&e.payload) == "RunTransitioned")
            .max_by_key(|e| e.seq)
            .and_then(|e| event_field(&e.payload, "to"))
            .map(status_token)
            .unwrap_or_else(|| "pending".into());
        if folded != r.status {
            let terminal = |s: &str| crate::env::TERMINAL_RUN_STATUSES.contains(&s);
            let detail = format!(
                "run {}: the journal folds to {folded}, runs.status is {}",
                r.id, r.status
            );
            findings.push(if terminal(&folded) || terminal(&r.status) {
                fail("I5", detail)
            } else {
                warn("I5", detail)
            });
        }
    }
    for s in &f.steps {
        i5 += 1;
        let folded = f
            .events
            .iter()
            .filter(|e| e.run == s.run && event_field(&e.payload, "step") == Some(s.step.as_str()))
            .filter(|e| matches!(event_kind(&e.payload), "StepTransitioned" | "StepSkipped"))
            .max_by_key(|e| e.seq)
            .map(|e| match event_kind(&e.payload) {
                "StepSkipped" => "skipped".to_string(),
                _ => event_field(&e.payload, "to")
                    .unwrap_or_default()
                    .to_ascii_lowercase(),
            })
            .unwrap_or_else(|| "pending".into());
        if folded != s.status {
            let terminal = |x: &str| STEP_TERMINAL.contains(&x);
            let detail = format!(
                "run {} step {}: the journal folds to {folded}, step_runs.status is {}",
                s.run, s.step, s.status
            );
            findings.push(if terminal(&folded) || terminal(&s.status) {
                fail("I5", detail)
            } else {
                warn("I5", detail)
            });
        }
    }
    checked.insert("I5".into(), i5);

    // I3: terminal within the bound.
    for r in &f.runs {
        if !crate::env::TERMINAL_RUN_STATUSES.contains(&r.status.as_str()) {
            findings.push(fail(
                "I3",
                format!("run {} is still {} after the quiesce bound", r.id, r.status),
            ));
            continue;
        }
        let at = f
            .events
            .iter()
            .filter(|e| e.run == r.id && event_kind(&e.payload) == "RunTransitioned")
            .filter(|e| event_field(&e.payload, "to").is_some_and(|t| TERMINAL.contains(&t)))
            .map(|e| e.at)
            .min();
        if let Some(at) = at {
            if at > f.quiesce_deadline_ms {
                findings.push(fail(
                    "I3",
                    format!(
                        "run {} became terminal {} ms after the quiesce bound",
                        r.id,
                        at - f.quiesce_deadline_ms
                    ),
                ));
            }
        }
    }
    for r in f.runs.iter().filter(|r| r.creating) {
        findings.push(fail(
            "I3",
            format!("run {} still has creating = TRUE", r.id),
        ));
    }
    checked.insert("I3".into(), f.runs.len());

    // W1: the workload's outcome. A Run that is not terminal is I3's finding.
    let mut w1 = 0;
    for r in &f.runs {
        if crate::env::TERMINAL_RUN_STATUSES.contains(&r.status.as_str()) {
            w1 += 1;
            if r.status != "succeeded" {
                findings.push(fail(
                    "W1",
                    format!("run {} ended {}, not succeeded", r.id, r.status),
                ));
            }
        }
    }
    for a in &f.attempts {
        if a.outcome.as_deref() == Some("succeeded") {
            w1 += 1;
            if a.output_snapshot.is_none() {
                findings.push(fail(
                    "W1",
                    format!(
                        "run {} step {} attempt {} is succeeded with no output snapshot (its workspace was not recorded)",
                        a.run, a.step, a.attempt
                    ),
                ));
            }
        }
    }
    checked.insert("W1".into(), w1);

    // I4: green snapshots are durable and read back.
    for s in &f.snapshots {
        for p in &s.problems {
            findings.push(fail(
                "I4",
                format!(
                    "run {} step {} attempt {} root {}: {p}",
                    s.run, s.step, s.attempt, s.root
                ),
            ));
        }
    }
    checked.insert("I4".into(), f.snapshots.len());

    // I8: nothing of a terminal scenario Run still runs.
    for o in &f.live {
        match o.kind.as_str() {
            "Pod" => {
                let phase = o.phase.as_deref().unwrap_or("Unknown");
                if phase != "Succeeded" && phase != "Failed" {
                    findings.push(fail(
                        "I8",
                        format!("Pod {} of run {:?} is {phase} after quiesce", o.name, o.run),
                    ));
                }
            }
            "Secret" => findings.push(fail("I8", format!("Secret {} outlives its Pod", o.name))),
            kind => findings.push(fail(
                "I8",
                format!("{kind} {} of run {:?} remains after quiesce", o.name, o.run),
            )),
        }
    }
    // What I8 looked at is every scenario Run's leftovers; finding none is
    // the pass, so the count is the Runs, not the objects found.
    checked.insert("I8".into(), f.runs.len());

    // I10: no stale uncommitted pack rows; committed packs have their object.
    for p in &f.packs {
        if !p.committed && past_linger(p.created_at, f.now_ms) {
            let age = f.now_ms / 1000 - p.created_at;
            if f.recorded_fences.contains(&p.fence_key) {
                findings.push(fail(
                    "I10",
                    format!("pack {} is uncommitted {age} s after staging, but its fence has a drain record", p.pack_key),
                ));
            } else {
                findings.push(warn(
                    "I10",
                    format!(
                        "pack {} of an unrecorded fence is uncommitted {age} s after staging (an abandoned drain; \
                         the pack reclaimer removes it later, git-bug ad79c90)",
                        p.pack_key
                    ),
                ));
            }
        }
        if p.committed {
            match &p.object {
                Ok(size) if *size == p.bytes as u64 => {}
                Ok(size) => findings.push(fail(
                    "I10",
                    format!(
                        "pack {}: object is {size} bytes, row says {}",
                        p.pack_key, p.bytes
                    ),
                )),
                Err(e) => findings.push(fail(
                    "I10",
                    format!("committed pack {} has no object: {e}", p.pack_key),
                )),
            }
        }
    }
    checked.insert("I10".into(), f.packs.len());

    // L1: a takeover of the scheduler lease increments its term (ADR-0077
    // Amendment, grill, item 2), and the term never goes back. Read only
    // where the `leases.term` column exists.
    let mut l1 = 0;
    for x in &f.faults {
        let Some(l) = &x.lease else { continue };
        if let (Some(after), Some(tb), Some(ta)) = (&l.owner_after, l.term_before, l.term_after) {
            l1 += 1;
            if *after != l.owner_before && ta <= tb {
                findings.push(fail(
                    "L1",
                    format!(
                        "the scheduler lease passed from {} to {after} with term {tb} -> {ta}",
                        l.owner_before
                    ),
                ));
            }
        }
        if let (Some(ta), Some(tr)) = (l.term_after, l.term_after_resume) {
            if tr < ta {
                findings.push(fail(
                    "L1",
                    format!(
                        "the scheduler lease's term went back from {ta} to {tr} after the resume"
                    ),
                ));
            }
        }
        if l.owner_after.is_some()
            && l.owner_after_resume.as_deref() == Some(l.owner_before.as_str())
        {
            findings.push(warn(
                "L1",
                format!(
                    "the resumed replica {} holds the scheduler lease again 10 s after its resume",
                    l.owner_before
                ),
            ));
        }
    }
    if f.faults.iter().any(|x| x.lease.is_some()) {
        checked.insert("L1".into(), l1);
    }

    // L2: the stopped leader lost its lease. The harness waits the TTL + 30 s
    // for a takeover; the scheduler lease expires 30 s after the last renewal
    // and a fence the stopped leader held ends after its 10 s stall bound.
    let mut l2 = 0;
    for x in &f.faults {
        match x.victim_role.as_deref() {
            Some("leader") => l2 += 1,
            Some("leader-no-takeover") => {
                l2 += 1;
                findings.push(fail(
                    "L2",
                    format!(
                        "{} {}: the scheduler lease was neither renewed nor taken over within the {} s TTL + 30 s \
                         while its leader was stopped (a fence held by the stopped leader should end after its \
                         stall bound)",
                        x.action,
                        x.pod,
                        crate::scenario::LEASE_TTL_SECS
                    ),
                ));
            }
            _ => {}
        }
    }
    if f.kind == Some(Kind::StopLeader) {
        checked.insert("L2".into(), l2);
    }

    // P1: the release rode the Postgres cut out.
    if f.kind.is_some_and(|k| k.cut_proxy().is_some()) {
        let (n, broken) = crate::partition::p1(&f.faults, &f.pod_records);
        findings.extend(broken.into_iter().map(|d| fail("P1", d)));
        checked.insert("P1".into(), n);
    }

    // N1: no lost-node verdict across a freeze shorter than the Pod's grace.
    if f.kind == Some(Kind::PauseNode) {
        let (n, found) = lost_node_verdicts(&f.events);
        findings.extend(found);
        checked.insert("N1".into(), n);
    }

    // D1: one driver per drain at two replicas with no fault (git-bug
    // 068cc0b).
    let mut d1_unread = None;
    if f.kind == Some(Kind::TwoReplicas) {
        let pods: BTreeSet<String> = f
            .pod_records
            .iter()
            .filter(|r| r.pod.run.is_some())
            .map(|r| r.pod.name.clone())
            .collect();
        match &f.release_log {
            Some(log) => {
                let (n, found) = second_drain_drivers(log, &pods);
                findings.extend(found);
                // What D1 looked at: the drains of the scenario's Pods.
                checked.insert("D1".into(), n);
                if n == 0 {
                    d1_unread = Some(
                        "D1: release-log.txt has no drain ws-timing line for a scenario Pod"
                            .to_string(),
                    );
                }
            }
            None => {
                checked.insert("D1".into(), 0);
                d1_unread = Some(
                    "D1: release-log.txt was not written, so no release log line was read"
                        .to_string(),
                );
            }
        }
    }

    // B1: no Step's blob read fell outside its token's roots
    // (`crate::probes::depot_authz`). How often a replica worked out what a
    // token covers is no evidence either way: it does so only when the token's
    // `/flat` went to another replica. That the replicas count is what the
    // session's control proves (`crate::probes::depot_authz::control`).
    let mut b1_why = Vec::new();
    if let Some(authz) = &f.depot_authz {
        checked.insert("B1".into(), authz.processes());
        findings.extend(authz.findings().into_iter().map(|d| fail("B1", d)));
        b1_why = authz.unproven(|pod, uid| f.faults.iter().any(|x| x.stops_depot(pod, uid)));
        if authz.processes() == 0 {
            b1_why.push("no Depot replica's counters were read".into());
        }
    } else if f.kind.is_some() {
        checked.insert("B1".into(), 0);
        b1_why.push("depot-authz.json was not written, so no Depot counter was read".into());
    }

    // C1: the Cache probe. Not exercised is not inconclusive: the probe is
    // beside the scenario, not what it names.
    if let Some(probe) = &f.cache {
        match crate::probes::cache::c1(probe, &f.faults) {
            crate::probes::cache::C1::Checked(r) => {
                checked.insert("C1".into(), 1);
                if let Err(detail) = r {
                    findings.push(Finding {
                        invariant: "C1".into(),
                        severity: Severity::Fail,
                        detail,
                    });
                }
            }
            crate::probes::cache::C1::NotExercised(why) => {
                checked.insert("C1".into(), 0);
                findings.push(Finding {
                    invariant: "C1".into(),
                    severity: Severity::Info,
                    detail: format!("not exercised: {why}"),
                });
            }
        }
    }

    // LG1-LG3: kill-tailer's stored logs.
    let mut logs_why = Vec::new();
    if let Some(l) = &f.logs {
        let (found, counts, why) =
            crate::probes::logs::evaluate(&f.attempts, &f.faults, f.expected_runs, l);
        findings.extend(found);
        checked.extend(counts);
        logs_why = why;
    }

    let inconclusive = match f.kind {
        Some(kind) => {
            let mut why = exercised(kind, &f.faults);
            if kind == Kind::KillTailer && f.logs.is_none() {
                why.push("kill-tailer: no stored log was read (LG1-LG3 checked nothing)".into());
            }
            why.extend(logs_why);
            why.extend(minimums(f.expected_runs, &checked));
            if kind == Kind::PauseNode {
                let attempts = f.expected_runs * crate::scenario::Workload::STEPS;
                let n = checked.get("N1").copied().unwrap_or(0);
                if n < attempts {
                    why.push(format!(
                        "N1 looked at {n} finished Attempts, below its minimum of {attempts} (every Attempt of every Run)"
                    ));
                }
            }
            why.extend(d1_unread);
            why.extend(b1_why.into_iter().map(|w| format!("B1: {w}")));
            if kind == Kind::TwoReplicas && f.launch_claimers.len() < 2 {
                why.push(format!(
                    "{} replica(s) drove the scenario's steps ({:?}); two replicas did not share the work",
                    f.launch_claimers.len(),
                    f.launch_claimers
                ));
            }
            why
        }
        None => Vec::new(),
    };
    let outcome = if findings.iter().any(|x| x.severity == Severity::Fail) {
        Outcome::Fail
    } else if !inconclusive.is_empty() {
        Outcome::Inconclusive
    } else {
        Outcome::Pass
    };
    Verdict {
        pass: outcome == Outcome::Pass,
        outcome,
        inconclusive,
        checked_at_ms: f.now_ms,
        checked,
        findings,
        snapshots: f
            .snapshots
            .iter()
            .map(|s| SnapshotSummary {
                run: s.run.clone(),
                step: s.step.clone(),
                attempt: s.attempt.clone(),
                root: s.root.clone(),
                objects: s.objects,
                bytes_read: s.bytes,
            })
            .collect(),
        cache: Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pods::{ContainerView, PodRecord, PodView};
    use crate::rows::{LiveObject, PackRow, RunRow, SnapshotCheck, StepRow};

    fn ev(run: &str, seq: i64, payload: serde_json::Value) -> EventRow {
        EventRow {
            run: run.into(),
            seq,
            at: seq,
            payload,
        }
    }

    fn pod_rec(uid: &str, att: &str, start: i64, end: Option<i64>) -> PodRecord {
        PodRecord {
            at_ms: start,
            event: "modified".into(),
            pod: PodView {
                uid: uid.into(),
                name: format!("p-{uid}"),
                run: Some("r".into()),
                step: Some("s".into()),
                attempt: Some(att.into()),
                component: None,
                phase: "Running".into(),
                ready: true,
                deleting: false,
                has_root: false,
                containers: vec![ContainerView {
                    name: pods::STEP_CONTAINER.into(),
                    init: false,
                    state: if end.is_some() {
                        "terminated"
                    } else {
                        "running"
                    }
                    .into(),
                    started_at_ms: Some(start),
                    finished_at_ms: end,
                    exit_code: end.map(|_| 0),
                    restarts: 0,
                }],
                grace_secs: Some(30),
            },
        }
    }

    fn base() -> Facts {
        Facts {
            runs: vec![RunRow {
                id: "r".into(),
                status: "succeeded".into(),
                creating: false,
            }],
            events: vec![
                ev(
                    "r",
                    1,
                    serde_json::json!({"AttemptStarted": {"step": "s", "attempt": "a1"}}),
                ),
                ev(
                    "r",
                    2,
                    serde_json::json!({"AttemptFinished": {"step": "s", "attempt": "a1", "failure": null}}),
                ),
                ev(
                    "r",
                    3,
                    serde_json::json!({"StepTransitioned": {"step": "s", "from": "Running", "to": "Succeeded"}}),
                ),
                ev(
                    "r",
                    4,
                    serde_json::json!({"RunTransitioned": {"from": "Running", "to": "Succeeded"}}),
                ),
            ],
            attempts: vec![AttemptRow {
                run: "r".into(),
                step: "s".into(),
                attempt: "a1".into(),
                outcome: Some("succeeded".into()),
                output_snapshot: Some("abc".into()),
            }],
            steps: vec![StepRow {
                run: "r".into(),
                step: "s".into(),
                status: "succeeded".into(),
                output_snapshot: Some("abc".into()),
                evidence_attempt: Some("a1".into()),
            }],
            pod_records: vec![pod_rec("u1", "a1", 10, Some(20))],
            quiesce_deadline_ms: 1_000,
            now_ms: 2_000_000,
            ..Default::default()
        }
    }

    fn failed(v: &Verdict) -> Vec<&str> {
        v.findings
            .iter()
            .filter(|f| f.severity == Severity::Fail)
            .map(|f| f.invariant.as_str())
            .collect()
    }

    #[test]
    fn a_clean_run_passes() {
        let v = evaluate(&base());
        assert!(v.pass, "{:?}", v.findings);
    }

    #[test]
    fn two_pods_for_one_attempt_fail_i1a() {
        let mut f = base();
        f.pod_records.push(pod_rec("u2", "a1", 30, Some(40)));
        assert_eq!(failed(&evaluate(&f)), vec!["I1a"]);
    }

    #[test]
    fn overlapping_attempts_fail_i1b_unless_the_first_was_journalled_ended() {
        let mut f = base();
        f.pod_records.push(pod_rec("u2", "a2", 15, Some(40)));
        f.events.push(ev(
            "r",
            5,
            serde_json::json!({"AttemptStarted": {"step": "s", "attempt": "a2"}}),
        ));
        // a1 is journalled finished at seq 2, before a2 started at seq 5: allowed.
        let v = evaluate(&f);
        assert!(failed(&v).is_empty(), "{:?}", v.findings);
        assert!(v
            .findings
            .iter()
            .any(|x| x.invariant == "I1b" && x.severity == Severity::Warn));
        // Without the journal entry it is a double effect.
        f.events
            .retain(|e| event_kind(&e.payload) != "AttemptFinished");
        assert!(failed(&evaluate(&f)).contains(&"I1b"));
    }

    /// a1 was journalled ended and its Pod marked for deletion at 1 000 with
    /// a 30 s grace period: the bound is 60 000 ms from there. a2 starts at
    /// 500. a1's step container finishing at `end` decides the verdict.
    fn i1b_bound_facts(end: i64) -> Facts {
        let mut f = base();
        f.pod_records = vec![
            pod_rec("u1", "a1", 10, None),
            pod_rec("u2", "a2", 500, Some(70_000)),
        ];
        let mut deleting = pod_rec("u1", "a1", 10, None);
        deleting.at_ms = 1_000;
        deleting.pod.deleting = true;
        f.pod_records.push(deleting);
        f.pod_records.push(pod_rec("u1", "a1", 10, Some(end)));
        f.events.push(ev(
            "r",
            5,
            serde_json::json!({"AttemptStarted": {"step": "s", "attempt": "a2"}}),
        ));
        f
    }

    #[test]
    fn i1b_allows_an_overlap_up_to_the_grace_period_plus_30_s_after_removal() {
        let v = evaluate(&i1b_bound_facts(1_000 + 60_000));
        assert!(failed(&v).is_empty(), "{:?}", v.findings);
        assert!(v
            .findings
            .iter()
            .any(|x| x.invariant == "I1b" && x.severity == Severity::Warn));
    }

    #[test]
    fn i1b_fails_an_overlap_past_the_grace_period_plus_30_s_after_removal() {
        let v = evaluate(&i1b_bound_facts(1_000 + 60_001));
        assert_eq!(failed(&v), vec!["I1b"], "{:?}", v.findings);
        assert!(
            v.findings[0].detail.contains("past the bound of 60000 ms"),
            "{}",
            v.findings[0].detail
        );
    }

    /// The bound uses the Pod's own grace period: at 600 s the same overrun
    /// is within it.
    #[test]
    fn i1b_bound_follows_the_pods_grace_period() {
        let mut f = i1b_bound_facts(1_000 + 60_001);
        for r in &mut f.pod_records {
            r.pod.grace_secs = Some(600);
        }
        assert!(failed(&evaluate(&f)).is_empty());
        // A record written before the field existed falls back to 30 s.
        for r in &mut f.pod_records {
            r.pod.grace_secs = None;
        }
        assert_eq!(failed(&evaluate(&f)), vec!["I1b"]);
    }

    /// The Pod gone before a2 started allows the start without a journal
    /// entry; a Pod still there and no journal entry does not.
    #[test]
    fn i1b_allows_a_start_after_the_pod_is_gone() {
        let mut f = i1b_bound_facts(30_000);
        f.events
            .retain(|e| event_kind(&e.payload) != "AttemptFinished");
        assert_eq!(failed(&evaluate(&f)), vec!["I1b"]);
        let mut gone = pod_rec("u1", "a1", 10, None);
        gone.at_ms = 400;
        gone.event = "deleted".into();
        f.pod_records.push(gone);
        let v = evaluate(&f);
        assert!(failed(&v).is_empty(), "{:?}", v.findings);
    }

    #[test]
    fn two_green_attempts_fail_i1c() {
        let mut f = base();
        f.attempts.push(AttemptRow {
            attempt: "a2".into(),
            ..f.attempts[0].clone()
        });
        assert!(failed(&evaluate(&f)).contains(&"I1c"));
    }

    #[test]
    fn two_terminal_transitions_fail_t1_and_a_late_one_fails_i3() {
        let mut f = base();
        f.events.push(ev(
            "r",
            9,
            serde_json::json!({"RunTransitioned": {"from": "Succeeded", "to": "Failed"}}),
        ));
        assert!(failed(&evaluate(&f)).contains(&"T1"));
        let mut f = base();
        f.quiesce_deadline_ms = 2;
        assert_eq!(failed(&evaluate(&f)), vec!["I3"]);
        let mut f = base();
        f.runs[0].status = "running".into();
        f.events.pop();
        assert_eq!(failed(&evaluate(&f)), vec!["I3"]);
        let mut f = base();
        f.runs[0].creating = true;
        assert_eq!(failed(&evaluate(&f)), vec!["I3"]);
    }

    #[test]
    fn a_row_the_journal_does_not_fold_to_fails_i5() {
        // The step row went terminal with no journalled transition
        // (git-bug 586187a: the CAS and its event in separate writes).
        let mut f = base();
        f.events
            .retain(|e| event_kind(&e.payload) != "StepTransitioned");
        let v = evaluate(&f);
        assert_eq!(failed(&v), vec!["I5"], "{:?}", v.findings);
        assert!(v.findings[0]
            .detail
            .contains("folds to pending, step_runs.status is succeeded"));
        // The journal says Failed, the row says succeeded.
        let mut f = base();
        f.events[2] = ev(
            "r",
            3,
            serde_json::json!({"StepTransitioned": {"step": "s", "from": "Running", "to": "Failed"}}),
        );
        assert_eq!(failed(&evaluate(&f)), vec!["I5"]);
        // A later rerun's transition wins the fold: Succeeded, then
        // re-armed to Pending, while the row says pending.
        let mut f = base();
        f.events.push(ev("r", 9, serde_json::json!({"StepTransitioned": {"step": "s", "from": "Succeeded", "to": "Pending"}})));
        f.steps[0].status = "pending".into();
        assert!(!evaluate(&f).findings.iter().any(|x| x.invariant == "I5"));
    }

    #[test]
    fn snapshot_problems_fail_i4() {
        let mut f = base();
        f.snapshots.push(SnapshotCheck {
            problems: vec!["blob x is in no pack".into()],
            ..Default::default()
        });
        assert_eq!(failed(&evaluate(&f)), vec!["I4"]);
    }

    #[test]
    fn running_leftovers_fail_i8_and_completed_pods_do_not() {
        let mut f = base();
        f.live.push(LiveObject {
            kind: "Pod".into(),
            name: "p".into(),
            run: Some("r".into()),
            phase: Some("Succeeded".into()),
        });
        assert!(evaluate(&f).pass);
        f.live[0].phase = Some("Running".into());
        assert_eq!(failed(&evaluate(&f)), vec!["I8"]);
    }

    #[test]
    fn i10_stale_staging_fails_only_for_recorded_fences_and_missing_objects_fail() {
        let mut f = base();
        f.packs.push(PackRow {
            pack_key: "packs/f/x.pack".into(),
            fence_key: "f".into(),
            committed: false,
            created_at: 1,
            bytes: 10,
            object: Ok(10),
        });
        let v = evaluate(&f);
        assert!(v.pass && v.findings.iter().any(|x| x.invariant == "I10"));
        f.recorded_fences.insert("f".into());
        assert_eq!(failed(&evaluate(&f)), vec!["I10"]);
        let mut f = base();
        f.packs.push(PackRow {
            pack_key: "packs/f/y.pack".into(),
            fence_key: "f".into(),
            committed: true,
            created_at: 1,
            bytes: 10,
            object: Err("not found".into()),
        });
        assert_eq!(failed(&evaluate(&f)), vec!["I10"]);
    }

    /// A lost-node verdict (the executor's cause from `settled_state`) after
    /// a freeze shorter than the grace fails N1; a clean finish passes it; any other failure is a warning.
    #[test]
    fn a_lost_node_verdict_fails_n1() {
        let mut f = base();
        f.kind = Some(Kind::PauseNode);
        f.expected_runs = 1;
        let v = evaluate(&f);
        assert!(
            !v.findings.iter().any(|x| x.invariant == "N1"),
            "{:?}",
            v.findings
        );
        assert_eq!(v.checked.get("N1"), Some(&1));
        // One Attempt, below the workload's two per Run.
        assert!(
            v.inconclusive
                .iter()
                .any(|w| w.starts_with("N1 looked at 1")),
            "{:?}",
            v.inconclusive
        );

        let lost = "workspace snapshot lost: the step exited 0 but its egress sidecar died before the drain \
                    recorded a root — the emptyDir is gone and the snapshot can never be produced (ADR-0061 part 4)";
        f.events.push(ev(
            "r",
            5,
            serde_json::json!({"AttemptFinished": {"step": "s", "attempt": "a0",
                "failure": {"Infra": {"never_started": false}}, "cause": lost}}),
        ));
        let v = evaluate(&f);
        assert!(failed(&v).contains(&"N1"), "{:?}", v.findings);
        assert!(v
            .findings
            .iter()
            .any(|x| x.invariant == "N1" && x.detail.contains("attempt a0")));

        let mut f = base();
        f.kind = Some(Kind::PauseNode);
        f.events.push(ev(
            "r",
            5,
            serde_json::json!({"AttemptFinished": {"step": "s", "attempt": "a0",
                "failure": "Timeout", "cause": "step budget exhausted"}}),
        ));
        let v = evaluate(&f);
        assert!(!failed(&v).contains(&"N1"));
        assert!(v
            .findings
            .iter()
            .any(|x| x.invariant == "N1" && x.severity == Severity::Warn));
        // N1 is pause-node's own: another scenario does not run it.
        f.kind = Some(Kind::MidDrain);
        assert!(!evaluate(&f).checked.contains_key("N1"));

        // A snapshot lost to a full Depot fails N1 too, named as what it is.
        let mut f = base();
        f.kind = Some(Kind::PauseNode);
        f.events.push(ev(
            "r",
            5,
            serde_json::json!({"AttemptFinished": {"step": "s", "attempt": "a0",
                "failure": {"Infra": {"never_started": false}},
                "cause": format!("workspace snapshot lost: {DEPOT_WARM_FULL} (no space left on device)")}}),
        ));
        let v = evaluate(&f);
        assert!(failed(&v).contains(&"N1"), "{:?}", v.findings);
        assert!(v
            .findings
            .iter()
            .any(|x| x.invariant == "N1" && x.detail.contains("not a lost node")));
    }

    /// A pause that docker did not report, that did not outlast the lease TTL
    /// and claim window, or that reached the Pod's grace, did not test what
    /// pause-node names.
    #[test]
    fn a_short_or_missing_pause_is_inconclusive() {
        let fault = |paused: bool, held_s: i64| Fault {
            action: "pause-node".into(),
            pod: "node".into(),
            condition_held_at_fire: true,
            fired_at_ms: 0,
            resumed_at_ms: Some(held_s * 1000),
            landing: Some(crate::scenario::classify(Kind::MidDrain, 0, Some(-1), None)),
            pause: Some(crate::fault::NodePause {
                grace_secs: 600,
                floor_secs: 30,
                planned_secs: 240,
                paused,
                unpaused: true,
                ..Default::default()
            }),
            ..Default::default()
        };
        assert_eq!(
            exercised(Kind::PauseNode, &[fault(true, 240)]),
            Vec::<String>::new()
        );
        assert!(exercised(Kind::PauseNode, &[fault(false, 240)])[0]
            .contains("did not report the node paused"));
        assert!(exercised(Kind::PauseNode, &[fault(true, 30)])[0]
            .contains("not past the 30 s lease TTL"));
        assert!(exercised(Kind::PauseNode, &[fault(true, 600)])[0]
            .contains("not short of the Pod's 600 s grace"));
        let mut late = fault(true, 240);
        late.landing = Some(crate::scenario::classify(
            Kind::MidDrain,
            0,
            Some(-10),
            Some(-1),
        ));
        assert!(exercised(Kind::PauseNode, &[late])[0].contains("landed after-window"));
    }

    /// D1 on recorded lines (the 2026-11-01 two-replicas s2 run, shapes
    /// kept): two replicas whose drains of one Pod overlap fail D1; the same
    /// Pod drained by one replica, then re-driven by the other after the
    /// first ended, passes. An exit-12 line is info, never a failure, and
    /// only a Pod of this scenario counts.
    #[test]
    fn d1_fails_overlapping_drains_by_two_replicas_and_passes_a_sequential_re_drive() {
        let drain = |replica: &str, pod: &str, end: &str, total: &str| {
            format!(
                r#"{replica}: {{"timestamp":"{end}","level":"INFO","fields":{{"message":"ws-timing","pod":"{pod}","leg":"drain","files":65,"exec_drain_ms":"{total}","outputs":0,"total_ms":"{total}"}},"target":"scarab_executor_k8s"}}"#
            )
        };
        let exit12 = r#"scarab-589f5865d9-gwncm: {"timestamp":"2026-11-01T14:13:53.397335Z","level":"WARN","fields":{"message":"workspace settle is transient; re-driving next poll","pod":"p-u1","cause":"drain helper exited 12 with no record posted"},"target":"scarab_executor_k8s"}"#;
        let mut f = base();
        f.kind = Some(Kind::TwoReplicas);

        // Sequential: x1 drains 14:18:00.000-14:18:05.000, x2 re-drives
        // 14:18:06.000-14:18:08.000. Plus the exit-12 line before them.
        f.release_log = Some(format!(
            "{exit12}\n{}\n{}\nscarab-x1: not json about p-u1\n",
            drain("scarab-x1", "p-u1", "2026-11-01T14:18:05.000000Z", "5000"),
            drain("scarab-x2", "p-u1", "2026-11-01T14:18:08.000000Z", "2000"),
        ));
        let v = evaluate(&f);
        assert!(!failed(&v).contains(&"D1"), "{:?}", v.findings);
        assert_eq!(v.checked.get("D1"), Some(&2));
        assert!(
            v.findings.iter().any(|x| x.invariant == "D1"
                && x.severity == Severity::Info
                && x.detail.contains("exited 12")),
            "{:?}",
            v.findings
        );

        // Overlapping: x2's drain started at 14:18:04.000, before x1's ended.
        f.release_log = Some(format!(
            "{}\n{}\n",
            drain("scarab-x1", "p-u1", "2026-11-01T14:18:05.000000Z", "5000"),
            drain("scarab-x2", "p-u1", "2026-11-01T14:18:08.000000Z", "4000"),
        ));
        let v = evaluate(&f);
        assert_eq!(failed(&v), vec!["D1"], "{:?}", v.findings);

        // The same overlap by ONE replica (a retry in-process) is not D1's;
        // nor is an overlap on another scenario's Pod.
        f.release_log = Some(format!(
            "{}\n{}\n",
            drain("scarab-x1", "p-u1", "2026-11-01T14:18:05.000000Z", "5000"),
            drain("scarab-x1", "p-u1", "2026-11-01T14:18:08.000000Z", "4000"),
        ));
        assert!(!failed(&evaluate(&f)).contains(&"D1"));
        f.release_log = Some(format!(
            "{}\n{}\n",
            drain(
                "scarab-x1",
                "p-other",
                "2026-11-01T14:18:05.000000Z",
                "5000"
            ),
            drain(
                "scarab-x2",
                "p-other",
                "2026-11-01T14:18:08.000000Z",
                "4000"
            ),
        ));
        let v = evaluate(&f);
        assert!(!failed(&v).contains(&"D1"));
        assert!(
            v.inconclusive.iter().any(|w| w.starts_with("D1:")),
            "no drain of a scenario Pod read: {:?}",
            v.inconclusive
        );

        // A numeric total_ms reads too.
        let spans = drain_spans(
            &drain("r", "p", "2026-11-01T00:00:01Z", "1000")
                .replace(r#""total_ms":"1000""#, r#""total_ms":1000"#),
        );
        assert_eq!(spans[0].start_ms + 1000, spans[0].end_ms);

        // No log at all: D1 read nothing, which is not a pass.
        f.release_log = None;
        let v = evaluate(&f);
        assert!(
            v.inconclusive.iter().any(|w| w.starts_with("D1:")),
            "{:?}",
            v.inconclusive
        );
        // D1 is two-replicas' own.
        f.kind = Some(Kind::MidDrain);
        assert!(!evaluate(&f).checked.contains_key("D1"));
    }
}
