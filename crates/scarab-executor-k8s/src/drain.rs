//! The workspace drain protocol's verdicts (ADR-0061, ADR-0064): classifying a
//! drain attempt from its record and exec outcome, and when a failing drain
//! stops being retried.

use crate::names::{pod_name_for, ANNOTATION_WS_DRAIN_DEPOT_FULL, STEP_CONTAINER};
use k8s_openapi::api::core::v1::Pod;

/// Is the named (init) container currently in a `running` state?
/// Why a `drive_workspace` call failed. `Transient` is the default (a store
/// blip, an exec hiccup): `poll` surfaces it as an error and re-drives.
/// `From<String>`/`From<&str>` keep every `?` inside `drive_workspace` — which
/// all yield string errors — compiling unchanged.
///
/// There used to be an `InputMissing` variant for "a CAS input this step needs is
/// gone". It is gone with the feed leg (ADR-0061 s3-feed): the *fetcher* is the
/// thing that now discovers a missing snapshot, from inside the Pod, and it
/// reports it by exiting non-zero. `pod_state` classifies that as
/// `Infra { never_started: true }` — deliberately the identical verdict this
/// variant produced, so nothing downstream of the executor changed.
pub(crate) enum DriveErr {
    Transient(String),
    /// The artifacts are a large archive and another one is in memory. Nothing
    /// failed: the Step gives up its save turn and is asked again.
    LargeCaptureBusy,
    /// A declared `outputs:` path was not produced (or is not a legal
    /// workspace-relative path) — permanent and author-fixable, so it fails the
    /// step with a developer verdict instead of retrying (ADR-0007 fail-closed).
    OutputContract(String),
    /// The step ran (and exited 0), but its evidence could not be made durable
    /// (ticket 4cf03d7): the drain kept failing past
    /// [`WS_DRAIN_ESCALATION_MS`]. The workspace lives
    /// on the Pod's emptyDir and the Depot cannot take it, so there is nothing
    /// left to wait for — `poll` fails the Attempt as
    /// `Infra { never_started: false }` WITH this cause, through the normal
    /// Failed path (author-gated `retry:` applies), never as a step-budget
    /// timeout.
    EvidenceLost {
        cause: String,
    },
}

impl std::fmt::Display for DriveErr {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            DriveErr::Transient(s)
            | DriveErr::OutputContract(s)
            | DriveErr::EvidenceLost { cause: s } => f.write_str(s),
            DriveErr::LargeCaptureBusy => {
                f.write_str("another large archive of artifacts is being stored")
            }
        }
    }
}

/// What a failed drain leg (ingest / prune / record against the Depot) means
/// for the Attempt right now — pure over `(first_failure_ms, now_ms)`, so
/// tests construct the interleaving instead of scheduling it.
///
/// Every drain-leg failure is transient (ingest/transport errors, error
/// records) and re-driven next poll — but bounded by TIME, not by count,
/// anchored on the [`ANNOTATION_WS_DRAIN_FIRST_FAILURE`] the caller records
/// at the first failure: past [`WS_DRAIN_ESCALATION_MS`] the verdict is
/// `EvidenceLost` carrying the LAST cause. Time, not count, because poll
/// cadence is an operator tunable — a count would make the escalation window
/// drift with config, and the 4cf03d7 ruling is about wall-clock promptness.
/// (The immediate-escalation arm died with the flush RPC: ADR-0067 part 4
/// left no Depot answer that means "this can never become durable as-is".)
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum DrainVerdict {
    /// Re-drive next poll (and record the first-failure annotation if absent).
    Transient,
    /// Fail the Attempt now, with the last cause.
    EvidenceLost,
}

pub(crate) fn drain_failure_verdict(first_failure_ms: Option<i64>, now_ms: i64) -> DrainVerdict {
    match first_failure_ms {
        Some(first) if now_ms.saturating_sub(first) > WS_DRAIN_ESCALATION_MS => {
            DrainVerdict::EvidenceLost
        }
        _ => DrainVerdict::Transient,
    }
}

/// Pick the `first_failure_ms` anchor for [`drain_failure_verdict`] (ticket
/// 66c93be) — pure over the annotation outcome and the fallback map, so the
/// anchor SELECTION is testable without a Pod, and the verdict function above
/// stays byte-identical (the fallback only changes how its input is obtained).
///
/// `annotation_anchor` is the durable Pod-annotation path's outcome:
/// - `Ok(ms)` — the annotation was read, or its if-absent write just landed.
///   The annotation is authoritative: it is used verbatim, and the fallback
///   map is neither seeded nor consulted (a stale entry from an earlier RBAC
///   outage is never promoted over the durable clock — the stray prune below
///   is the ONLY way this arm touches the map).
/// - `Err(patch error)` — the annotation could be neither read nor written.
///   The clock falls back to the in-process map: insert-if-absent with
///   `now_ms` (a later failed poll must observe the ORIGINAL fallback clock,
///   never restart it), and the patch error is returned so an escalation via
///   this path can name BOTH failures in its cause.
///
/// Tradeoff, accepted: the map is process memory, so a control-plane restart
/// resets the fallback clock — which can only DELAY escalation, never
/// fabricate it. Strictly better than the pre-fix behavior (never escalating
/// at all when the annotation write fails every poll).
///
/// Unbounded-growth cap: on EVERY invocation — annotation path included —
/// entries OTHER than the current key older than 2× [`WS_DRAIN_ESCALATION_MS`]
/// are pruned. Live clocks escalate (and are removed) within 1× the window,
/// so anything past 2× is a stray from a path that never reached success or
/// escalation. Pruning used to run only on a fallback INSERT, but once RBAC
/// heals no insert ever happens again, so a stray seeded during the outage
/// survived for the process lifetime; a cheap map sweep under the same lock
/// closes that. The current key's own seed is NEVER pruned, however old — its
/// clock may legally be past the window at the moment it is read.
pub(crate) fn select_drain_anchor(
    annotation_anchor: Result<i64, String>,
    fallback: &mut std::collections::HashMap<String, i64>,
    key: &str,
    now_ms: i64,
) -> (i64, Option<String>) {
    fallback.retain(|k, t| k == key || now_ms.saturating_sub(*t) <= 2 * WS_DRAIN_ESCALATION_MS);
    match annotation_anchor {
        Ok(first) => (first, None),
        Err(patch_err) => {
            let first = *fallback.entry(key.to_string()).or_insert(now_ms);
            (first, Some(patch_err))
        }
    }
}

/// The cause an escalated [`DriveErr::EvidenceLost`] carries. Everyone who
/// can view the Run reads it, so it holds no text of the Kubernetes API, the
/// Depot or the helper: the caller logs that. A full Depot
/// ([`DEPOT_WARM_FULL_CAUSE`]) keeps its own words, which the chaos checker
/// reads too.
pub(crate) fn evidence_lost_cause(depot_full: Option<bool>) -> &'static str {
    match depot_full {
        Some(true) => DEPOT_WARM_FULL_CAUSE,
        _ => {
            "the step's command succeeded, but the Data Depot did not store its workspace \
             within 5 minutes, so the files the step wrote are lost. Retry the step. If it \
             fails again, an operator finds the error in the server's log"
        }
    }
}

/// What one failed drain says about the Depot's warm tier: `Some(true)` the
/// Depot refused it for space (helper exit 13); `Some(false)` the Depot
/// answered otherwise (a record, or the helper's own exit 10 or 12);
/// `None` nothing is known about the Depot (the exec failed, never started,
/// lost its status, or the helper died of a signal). The last kind is what
/// the kubelet stopping the sidecar at its grace period looks like, and it
/// must not clear a full-Depot mark.
pub(crate) fn depot_full_evidence(record: bool, exec: &DrainExecOutcome) -> Option<bool> {
    match exec {
        DrainExecOutcome::Exit(code)
            if *code == scarab_workspace_client::EXIT_DRAIN_DEPOT_WARM_FULL =>
        {
            Some(true)
        }
        _ if record => Some(false),
        DrainExecOutcome::Exit(10 | 12) => Some(false),
        _ => None,
    }
}

/// The change one drain failure makes to the Pod's
/// [`ANNOTATION_WS_DRAIN_DEPOT_FULL`] mark, as a merge-patch value: set it
/// (`"true"`) when the Depot refused this drain for space and the mark is
/// absent, remove it (`null`) when the Depot answered otherwise and the mark
/// is present, nothing when nothing is known ([`depot_full_evidence`]). The
/// mark then describes the Depot's latest answer, so a Depot that freed
/// space and a sidecar lost later for another reason is not reported as a
/// full Depot, and a sidecar stopped while the Depot stays full is.
pub(crate) fn depot_full_mark(
    annotations: &std::collections::BTreeMap<String, String>,
    depot_full: Option<bool>,
) -> Option<serde_json::Value> {
    match (
        depot_full,
        annotations.contains_key(ANNOTATION_WS_DRAIN_DEPOT_FULL),
    ) {
        (Some(true), false) => Some(serde_json::Value::String("true".into())),
        (Some(false), true) => Some(serde_json::Value::Null),
        _ => None,
    }
}

// `DrainCas` lived here: the control-plane twin of the Depot's drain split
// (writes warm via the client, reads through the tiered pair), which
// `ingest`/`prune_tree`/`content_identity` ran over during a drain. It is
// deleted with the CP-side drain (ADR-0061 s3-drain): the helper does that
// split in-Pod against the Depot directly, and nothing else in this crate
// ever wrote through it.

/// What the control plane could OBSERVE of the `scarab-wsfetch drain` exec —
/// deliberately not a verdict. The verdict is [`classify_drain`]'s, and it is
/// RECORD-FIRST: this outcome only matters when the Depot holds no record.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum DrainExecOutcome {
    /// The exec ran and its status frame carried an exit code (0 = the frame
    /// said `Success`).
    Exit(i32),
    /// The exec ran but its status frame carried no parsable exit code — the
    /// failure message is kept verbatim (it is where the CRI puts
    /// "executable file not found").
    Failure(String),
    /// The exec completed but the status frame was lost — a benign teardown
    /// race (see `exec_with_stdin`), indeterminate on its own.
    StatusLost(String),
    /// The exec never started (container restarting, apiserver blip).
    StartFailed(String),
}

/// `scarab-wsfetch drain`'s exit-code contract (the helper's side of ADR-0061
/// s3-drain). These are HINTS: the record is the truth, and each code is
/// consulted only when there is no record at all.
const WSFETCH_EXIT_OUTPUT_CONTRACT: i32 = 11;

/// What the Attempt's failure says when the Data Depot refused the drain
/// because its warm tier is out of space (git-bug 6daae1d). Before it, the
/// failure read "egress sidecar died", and the `ENOSPC` showed only in the
/// Depot's own log.
pub(crate) const DEPOT_WARM_FULL_CAUSE: &str =
    "the Data Depot's warm tier is out of space (no space left on device); \
     see the Depot's log and `scarab_workspace_warm_*` metrics";

/// What a drain attempt means for the Attempt — pure over
/// `(record, exec outcome)`, so tests construct every interleaving instead of
/// scheduling it. The order of consultation IS the contract: record first,
/// exit code only as a hint when no record exists.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum DrainDecision {
    /// A success record exists (its packs are already durable): patch, release.
    Publish,
    /// Permanent, author-fixable (ADR-0007): a declared `outputs:` path was
    /// not produced. Fails the step as `Config` via the existing
    /// OutputContract path.
    OutputContract(String),
    /// Permanent, operator-fixable: the egress container cannot run the
    /// helper (126/127/not-found), or it "ran" successfully without posting a
    /// record — both the signature of image/control-plane skew (an egress
    /// image predating s3-drain). Fails as `Config` NOW: an old image must
    /// not wedge the step to its budget.
    FatalConfig(String),
    /// Indeterminate or plausibly-weather: re-drive next poll, bounded by the
    /// drain escalation clock (`drain_failure`).
    Transient(String),
    /// The Depot refused the drain: its warm tier is out of space (helper
    /// exit [`scarab_workspace_client::EXIT_DRAIN_DEPOT_WARM_FULL`]). Re-driven
    /// like [`Transient`](Self::Transient) (the Depot's sweep may free space),
    /// with [`DEPOT_WARM_FULL_CAUSE`] as the cause, and recorded on the Pod
    /// so a later lost-snapshot verdict can name it.
    DepotWarmFull,
}

/// RECORD-FIRST classification of a drain attempt (ADR-0061 s3-drain).
///
/// - A record with no error is the drain having HAPPENED, whatever the exec
///   looked like — status frames are torn down with containers, and a lost
///   frame must never override a posted record.
/// - A record with `kind: OutputContract` is the author's contract violation,
///   carrying the helper's detail.
/// - Any other error record (`Ingest`, `RecordPost`) is weather: re-drive.
/// - **No record**: the exit code is the only hint. 11 = OutputContract (the
///   helper decided before it could post); 126/127 or an
///   executable-not-found message = the helper is not in the image (skew,
///   fatal config); **0 = fatal config too** — a current binary always POSTs
///   its record before exiting 0 (exit 12 if the POST fails), so success
///   with no record is the stale-binary signature, not a race; an exec that
///   never started, a lost frame, or any other code (10 transient, 12
///   record-POST-failed, crashes) = transient — the next poll re-drains, and
///   the helper's ingest is idempotent (`/have`-dedup) so a re-drain
///   re-uploads nothing.
pub(crate) fn classify_drain(
    record: Option<&scarab_workspace_client::DrainRecord>,
    exec: &DrainExecOutcome,
) -> DrainDecision {
    if let Some(rec) = record {
        return match &rec.error {
            None => DrainDecision::Publish,
            Some(err) if err.kind == scarab_workspace_client::DrainErrorKind::OutputContract => {
                DrainDecision::OutputContract(err.detail.clone())
            }
            Some(err) => DrainDecision::Transient(format!(
                "drain error record ({:?}): {}",
                err.kind, err.detail
            )),
        };
    }
    match exec {
        DrainExecOutcome::Exit(code) if *code == WSFETCH_EXIT_OUTPUT_CONTRACT => {
            DrainDecision::OutputContract(
                "a declared `outputs:` path was not produced (helper exit 11; \
                 the drain record itself did not survive to carry the detail)"
                    .to_string(),
            )
        }
        DrainExecOutcome::Exit(code)
            if *code == scarab_workspace_client::EXIT_DRAIN_DEPOT_WARM_FULL =>
        {
            DrainDecision::DepotWarmFull
        }
        DrainExecOutcome::Exit(code) if *code == 126 || *code == 127 => {
            DrainDecision::FatalConfig(format!(
                "the egress container cannot execute `scarab-wsfetch drain` \
                 (exit {code}) — probable image/control-plane skew: the \
                 workspace fetcher image predates ADR-0061 s3-drain. Publish \
                 the matching scarab-wsfetch image BEFORE rolling the control \
                 plane."
            ))
        }
        DrainExecOutcome::Failure(msg) if names_missing_executable(msg) => {
            DrainDecision::FatalConfig(
                "the egress container cannot execute `scarab-wsfetch drain` — \
                 probable image/control-plane skew (publish the matching \
                 scarab-wsfetch image BEFORE rolling the control plane)"
                    .to_string(),
            )
        }
        // Success with NO record is fatal config, not weather: a current
        // binary always POSTs its record before exiting 0 (a failed POST is
        // exit 12), and this exec completed before the record GET ran, so
        // 0-without-record is precisely the stale-binary signature — an old
        // wsfetch with no subcommands ignores the `drain` argv, runs fetch,
        // and exits 0 having published nothing. Re-driving it re-runs the
        // same binary forever.
        // The class stays FatalConfig (ticket e140121, amendment 3: the
        // Transient flip's counterexamples cannot occur — the fence-residue
        // sweep needs >24h while the token caps at 24h, and a PG failover
        // losing committed rows co-corrupts far more than drain records — and
        // Transient would hand a REAL stale image 5-minute escalation laps ×
        // the author's `retry:`). What changed is the CAUSE: it now names
        // both hypotheses instead of asserting only one.
        DrainExecOutcome::Exit(0) => DrainDecision::FatalConfig(
            "the drain exec reported success but the Depot holds no drain record. \
             Two known ways here: (1) the stale-binary signature — a wsfetch image \
             lacking the drain subcommand ignores the argv, runs fetch and exits 0 \
             (publish the matching wsfetch image BEFORE rolling the control plane); \
             (2) the drain record row was lost from Postgres after posting (record \
             absence is Postgres-backed and replica-independent, so this takes a \
             restore/failover that lost committed rows — audit the database if the \
             images match). A re-drive would re-run the same binary, so this fails \
             fast either way."
                .to_string(),
        ),
        DrainExecOutcome::Exit(code) => {
            DrainDecision::Transient(format!("drain helper exited {code} with no record posted"))
        }
        DrainExecOutcome::Failure(msg) => DrainDecision::Transient(format!(
            "drain exec reported failure with no record posted: {msg}"
        )),
        DrainExecOutcome::StatusLost(msg) => DrainDecision::Transient(format!(
            "drain exec status lost and no record posted: {msg}"
        )),
        DrainExecOutcome::StartFailed(msg) => {
            DrainDecision::Transient(format!("drain exec failed to start: {msg}"))
        }
    }
}

/// Does an exec failure message say the binary itself is missing? The CRI
/// spells it a few ways; all of them mean "this image has no helper", which
/// is skew, not weather.
fn names_missing_executable(msg: &str) -> bool {
    let msg = msg.to_ascii_lowercase();
    msg.contains("executable file not found")
        || msg.contains("no such file or directory")
        || msg.contains("command not found")
}

/// The `{run, step, attempt}` fence, verbatim off the step container's env —
/// the same strings the workspace token was minted with. The Pod LABELS also
/// carry these, but sanitized (`sanitize_label`), so they must never be used
/// to address the drain record.
///
/// The env is part of the Pod spec, so it is not trusted alone (git-bug
/// 13f0c09): the Pod's name is [`pod_name`] of its fence, set by the executor
/// at create and out of every placement layer's reach, so a fence whose name
/// is not this Pod's name is refused (`None`).
pub(crate) fn pod_fence(pod: &Pod) -> Option<(String, String, String)> {
    let fence = pod_env_fence(pod)?;
    if !named_for_fence(pod, &fence) {
        tracing::warn!(
            pod = ?pod.metadata.name,
            run = %fence.0,
            step = %fence.1,
            attempt = %fence.2,
            "the step container's fence env does not match the Pod's name; refusing it"
        );
        return None;
    }
    Some(fence)
}

/// [`pod_fence`] without its warning, for a reader that sees each Pod many
/// times (the attempt watch reads every event of every step Pod): one Pod
/// with a mismatched fence would warn on each of its events.
pub(crate) fn pod_fence_quiet(pod: &Pod) -> Option<(String, String, String)> {
    let fence = pod_env_fence(pod)?;
    named_for_fence(pod, &fence).then_some(fence)
}

/// Whether `pod` carries the name the executor gives the Pod of `fence`.
fn named_for_fence(pod: &Pod, fence: &(String, String, String)) -> bool {
    let named = pod_name_for(&fence.0, &fence.1, &fence.2);
    pod.metadata.name.as_deref() == Some(named.as_str())
}

/// The fence env on the step container, unchecked; see [`pod_fence`].
fn pod_env_fence(pod: &Pod) -> Option<(String, String, String)> {
    let container = pod
        .spec
        .as_ref()?
        .containers
        .iter()
        .find(|c| c.name == STEP_CONTAINER)?;
    let env = container.env.as_ref()?;
    let get = |key: &str| {
        env.iter()
            .find(|e| e.name == key)
            .and_then(|e| e.value.clone())
    };
    Some((
        get("SCARAB_RUN")?,
        get("SCARAB_STEP")?,
        get("SCARAB_ATTEMPT")?,
    ))
}

impl From<String> for DriveErr {
    fn from(s: String) -> Self {
        DriveErr::Transient(s)
    }
}

impl From<&str> for DriveErr {
    fn from(s: &str) -> Self {
        DriveErr::Transient(s.to_string())
    }
}

/// How long the drain may keep failing transiently before the Attempt is
/// failed as [`DriveErr::EvidenceLost`]: 5 minutes. Chosen to be longer than a
/// Depot helm rollout (a routine deploy must never fail Attempts) and far
/// shorter than a step budget (the default is an hour — the architect's ruling
/// on 4cf03d7 is that a Depot outage fails Attempts PROMPTLY and LEGIBLY,
/// never disguised as a step timeout).
const WS_DRAIN_ESCALATION_MS: i64 = 5 * 60 * 1000;

#[cfg(test)]
mod tests {
    use super::{
        classify_drain, depot_full_evidence, depot_full_mark, drain_failure_verdict,
        evidence_lost_cause, pod_fence, select_drain_anchor, DrainDecision, DrainExecOutcome,
        DrainVerdict, DEPOT_WARM_FULL_CAUSE, WS_DRAIN_ESCALATION_MS,
    };
    use crate::names::{pod_name, ANNOTATION_WS_DRAIN_DEPOT_FULL, STEP_CONTAINER};
    use crate::pod::build_pod;
    use crate::pod::workspace::DEFAULT_STEP_TIMEOUT_SECS;
    use crate::test_support::{busybox, sample_fetch, step_with_attempt};

    // ------------------------------------------------------------------
    // ADR-0064 control-plane half (ticket 4cf03d7): a failed Depot drain is
    // Transient — bounded by TIME — and then EvidenceLost. Pure over
    // (first_failure_ms, now_ms): the interleavings are constructed,
    // never scheduled (this repo's concurrency-test lesson).
    // ------------------------------------------------------------------

    /// A transient failure inside the 5-minute window keeps re-driving — both
    /// on the FIRST failure (no anchor yet: the caller records it) and while
    /// the anchored clock is still young. Kills the inverted-default mutation
    /// (escalating on the first blip would fail an Attempt on every Depot
    /// hiccup and every routine rollout).
    #[test]
    fn a_transient_drain_failure_within_the_window_re_drives() {
        let now = 10 * 60 * 1000;
        assert_eq!(drain_failure_verdict(None, now), DrainVerdict::Transient);
        // Exactly at the bound is still transient ("past 5 minutes", not "at").
        assert_eq!(
            drain_failure_verdict(Some(now - WS_DRAIN_ESCALATION_MS), now),
            DrainVerdict::Transient
        );
        assert_eq!(
            drain_failure_verdict(Some(now - WS_DRAIN_ESCALATION_MS + 1), now),
            DrainVerdict::Transient
        );
    }

    /// Past the window the verdict is EvidenceLost (the caller carries the
    /// LAST cause). Kills the mutation that removes the time bound (a Depot
    /// outage would then grind transiently until the step budget expired —
    /// exactly the illegible timeout 4cf03d7 forbids) and the `<`/`>` flip.
    #[test]
    fn a_transient_drain_failure_past_the_window_is_evidence_lost() {
        let now = 60 * 60 * 1000;
        assert_eq!(
            drain_failure_verdict(Some(now - WS_DRAIN_ESCALATION_MS - 1), now),
            DrainVerdict::EvidenceLost
        );
        // A clock skewed into the future must not underflow into escalation.
        assert_eq!(
            drain_failure_verdict(Some(now + 1_000), now),
            DrainVerdict::Transient
        );
    }

    // ------------------------------------------------------------------
    // Ticket 66c93be: anchor SELECTION. When the durable annotation anchor
    // can be neither read nor written on EVERY poll (revoked patch RBAC, a
    // broken admission webhook), `drain_failure_verdict` must not be starved
    // of an anchor forever — the in-process fallback map supplies one.
    // Pure over (annotation_result, map): the outage is constructed, never
    // scheduled.
    // ------------------------------------------------------------------

    /// (1) The annotation anchor is usable → it is authoritative: used
    /// verbatim, never seeded into or promoted from the fallback map — a
    /// stale in-memory entry must not be trusted over the durable clock, and
    /// a healthy path must not grow the map. The stray PRUNE still runs on
    /// this path (it runs on every invocation): a stray seeded during an RBAC
    /// outage must not survive the process lifetime just because the
    /// annotation path handles every failure after the heal. Kills the
    /// mutation that consults the fallback unconditionally (a pre-RBAC-fix
    /// stale entry would then escalate a healthy drain) and the one that
    /// prunes only on a fallback insert.
    #[test]
    fn a_usable_annotation_anchor_wins_and_is_never_seeded_into_the_fallback_map() {
        let mut map = std::collections::HashMap::new();
        map.insert("pod-a".to_string(), 111_i64);
        let now = 100 * 60 * 1000;
        // A stray from a healed outage, older than 2x the window.
        map.insert(
            "pod-stray-stale".to_string(),
            now - 2 * WS_DRAIN_ESCALATION_MS - 1,
        );
        let (first, anchor_err) = select_drain_anchor(Ok(5_000), &mut map, "pod-a", now);
        assert_eq!(
            first, 5_000,
            "the durable annotation anchor is authoritative"
        );
        assert_eq!(anchor_err, None, "no anchor failure to report");
        assert_eq!(
            map.get("pod-a"),
            Some(&111),
            "the current key's entry is neither promoted nor re-seeded"
        );
        assert!(
            !map.contains_key("pod-stray-stale"),
            "the stray prune runs on the annotation path too — after RBAC heals, \
             no fallback insert ever happens again to trigger it"
        );
    }

    /// (2) Annotation unwritable, map empty → the fallback seeds itself with
    /// `now` and the verdict is Transient (the outage clock STARTS, it does
    /// not fire). Kills the mutation that drops the whole fallback (the
    /// verdict would still be Transient here, but nothing would be seeded —
    /// which is what leaves case (3) Transient forever).
    #[test]
    fn an_unwritable_anchor_seeds_the_fallback_clock_and_stays_transient() {
        let mut map = std::collections::HashMap::new();
        let now = 10 * 60 * 1000;
        let (first, anchor_err) =
            select_drain_anchor(Err("patch denied".into()), &mut map, "pod-a", now);
        assert_eq!(first, now, "first fallback observation anchors at now");
        assert_eq!(anchor_err.as_deref(), Some("patch denied"));
        assert_eq!(map.get("pod-a"), Some(&now), "the clock is now seeded");
        assert_eq!(
            drain_failure_verdict(Some(first), now),
            DrainVerdict::Transient,
            "the first observed failure never escalates"
        );
    }

    /// (3) Annotation unwritable on every poll, fallback entry older than the
    /// window → EvidenceLost, with the anchor write's error returned for the
    /// log. Kills two mutations by name:
    /// - drop the fallback entirely → `first_failure_ms` is None on every
    ///   poll and this case stays Transient forever (the step-budget-timeout
    ///   disguise 4cf03d7 forbids);
    /// - drop insert-if-absent (always overwrite with `now`) → the clock
    ///   restarts on every poll and never ages past the window, so this case
    ///   ALSO never escalates.
    #[test]
    fn a_fallback_clock_past_the_window_escalates() {
        let mut map = std::collections::HashMap::new();
        let seeded = 10 * 60 * 1000_i64;
        map.insert("pod-a".to_string(), seeded);
        let now = seeded + WS_DRAIN_ESCALATION_MS + 1;
        let (first, anchor_err) =
            select_drain_anchor(Err("patch denied".into()), &mut map, "pod-a", now);
        assert_eq!(
            first, seeded,
            "insert-if-absent: the ORIGINAL fallback clock is observed, never restarted"
        );
        assert_eq!(
            drain_failure_verdict(Some(first), now),
            DrainVerdict::EvidenceLost,
            "past the window the fallback clock escalates"
        );
        assert_eq!(anchor_err.as_deref(), Some("patch denied"));
    }

    /// Kills: a full Depot told as any other failed store, or another failure
    /// told in the words the chaos checker reads as a lost node.
    #[test]
    fn lost_evidence_names_a_full_depot_and_is_no_lost_node() {
        assert_eq!(evidence_lost_cause(Some(true)), DEPOT_WARM_FULL_CAUSE);
        for depot_full in [None, Some(false)] {
            let cause = evidence_lost_cause(depot_full);
            assert!(cause.contains("Retry the step"), "{cause}");
            for lost_node in ["workspace snapshot lost", "egress sidecar died"] {
                assert!(!cause.contains(lost_node), "{cause}");
            }
        }
    }

    /// The unbounded-growth cap: a fallback insert prunes OTHER entries older
    /// than 2× the window (strays from paths that reached neither success nor
    /// escalation), but never the current key — its clock may legally be old
    /// at the moment it is being read. Kills the mutation that prunes before
    /// the insert-if-absent read (the current key's old clock would be
    /// dropped and re-seeded, restarting it).
    #[test]
    fn a_fallback_insert_prunes_stale_strays_but_never_the_current_key() {
        let mut map = std::collections::HashMap::new();
        let now = 100 * 60 * 1000_i64;
        let stale = now - 2 * WS_DRAIN_ESCALATION_MS - 1;
        let fresh = now - WS_DRAIN_ESCALATION_MS;
        map.insert("pod-stray-stale".to_string(), stale);
        map.insert("pod-stray-fresh".to_string(), fresh);
        map.insert("pod-a".to_string(), stale);
        let (first, _) = select_drain_anchor(Err("patch denied".into()), &mut map, "pod-a", now);
        assert_eq!(
            first, stale,
            "the current key survives the prune, however old"
        );
        assert!(
            !map.contains_key("pod-stray-stale"),
            "a stray older than 2x the window is pruned"
        );
        assert_eq!(
            map.get("pod-stray-fresh"),
            Some(&fresh),
            "a stray still inside 2x the window is kept"
        );
    }

    // ---- ADR-0061 s3-drain: record-first classification. -------------------

    fn success_record() -> scarab_workspace_client::DrainRecord {
        scarab_workspace_client::DrainRecord {
            root: "aa".repeat(32),
            pruned_root: None,
            identity: Some("bb".repeat(32)),
            files: 3,
            tree_bytes: 10,
            blobs_uploaded: 2,
            bytes_uploaded: 8,
            have_hits: 1,
            ingest_ms: 5,
            prune_ms: 0,
            cache_roots: Default::default(),
            error: None,
        }
    }

    fn error_record(
        kind: scarab_workspace_client::DrainErrorKind,
        detail: &str,
    ) -> scarab_workspace_client::DrainRecord {
        scarab_workspace_client::DrainRecord {
            error: Some(scarab_workspace_client::DrainErrorRecord {
                kind,
                detail: detail.to_string(),
            }),
            ..success_record()
        }
    }

    /// Kills the exit-code-first mutation: a posted success record is the
    /// drain having HAPPENED, and no ugly-looking exec observation — a lost
    /// status frame, a nonzero code, even "executable not found" arriving
    /// late — may override it into a re-drive or a failure.
    #[test]
    fn a_success_record_publishes_whatever_the_exec_looked_like() {
        let rec = success_record();
        for exec in [
            DrainExecOutcome::Exit(0),
            DrainExecOutcome::Exit(12),
            DrainExecOutcome::StatusLost("no status frame".into()),
            DrainExecOutcome::Failure("executable file not found".into()),
            DrainExecOutcome::StartFailed("dial: broken pipe".into()),
        ] {
            assert_eq!(
                classify_drain(Some(&rec), &exec),
                DrainDecision::Publish,
                "record-first: {exec:?} must not override a success record"
            );
        }
    }

    /// Kills mapping the author's contract violation to a retry loop: an
    /// OutputContract record is permanent, and its verdict must carry the
    /// HELPER's detail (which names the missing path), not a CP paraphrase.
    #[test]
    fn an_output_contract_record_is_fatal_with_the_helpers_detail() {
        let rec = error_record(
            scarab_workspace_client::DrainErrorKind::OutputContract,
            "declared output `dist` matched nothing",
        );
        assert_eq!(
            classify_drain(Some(&rec), &DrainExecOutcome::Exit(11)),
            DrainDecision::OutputContract("declared output `dist` matched nothing".to_string())
        );
    }

    /// Kills escalating weather: a non-contract error record (an ingest that
    /// died mid-upload) is retryable — the next poll re-drains and the
    /// helper's `/have` dedup makes the retry cheap.
    #[test]
    fn a_non_contract_error_record_re_drives() {
        let rec = error_record(
            scarab_workspace_client::DrainErrorKind::Ingest,
            "put blob: connection reset",
        );
        assert!(matches!(
            classify_drain(Some(&rec), &DrainExecOutcome::Exit(10)),
            DrainDecision::Transient(_)
        ));
    }

    /// Kills the exit-11 hint falling into the transient catch-all: with no
    /// record, 11 is the helper's OutputContract verdict and re-driving it
    /// wedges an author error against the escalation clock.
    #[test]
    fn no_record_and_exit_11_is_an_output_contract_verdict() {
        assert!(matches!(
            classify_drain(None, &DrainExecOutcome::Exit(11)),
            DrainDecision::OutputContract(_)
        ));
    }

    /// Kills treating every unexplained exit as fatal: 10 (transient), 12
    /// (record POST failed after ingest) and a lost status frame are all "ask
    /// again next poll". Exit 0 is deliberately NOT in this list any more —
    /// see [`no_record_and_exit_0_is_fatal_config_naming_both_hypotheses`].
    #[test]
    fn indeterminate_outcomes_without_a_record_re_drive() {
        for exec in [
            DrainExecOutcome::Exit(10),
            DrainExecOutcome::Exit(12),
            DrainExecOutcome::Exit(1),
            DrainExecOutcome::StatusLost("torn down".into()),
            DrainExecOutcome::Failure("oom-killed".into()),
        ] {
            assert!(
                matches!(classify_drain(None, &exec), DrainDecision::Transient(_)),
                "{exec:?} must re-drive, bounded by the escalation clock"
            );
        }
    }

    /// Flipped from the Transient arm above (it used to claim 0-with-no-record
    /// was "the GET racing the POST" — impossible: the exec completes before
    /// the GET runs, and a current helper POSTs before exiting 0, exit 12 when
    /// the POST fails). An OLD wsfetch has no subcommands: the `drain` argv is
    /// ignored, it runs fetch and exits 0 with NO record, so classifying that
    /// as Transient re-runs the same stale binary to the 5-minute dead-letter.
    ///
    /// The class survived the e140121 audit (amendment 3 overruled the
    /// design's Transient flip: the flip's counterexamples cannot occur, and
    /// Transient would hand a REAL stale image 5-minute escalation laps).
    /// What the audit DID change is the cause: it must name BOTH hypotheses —
    /// the stale-binary signature AND a lost Postgres record row — because
    /// asserting only one misdirects the operator on the rare day it is the
    /// other.
    ///
    /// Mutations killed: reverting the `Exit(0)` arm to the transient
    /// catch-all (disguises image/control-plane skew as weather), and
    /// narrowing the cause back to a single hypothesis.
    #[test]
    fn no_record_and_exit_0_is_fatal_config_naming_both_hypotheses() {
        match classify_drain(None, &DrainExecOutcome::Exit(0)) {
            DrainDecision::FatalConfig(cause) => {
                assert!(
                    cause.contains("stale-binary signature") && cause.contains("drain subcommand"),
                    "the cause must name the stale helper image: {cause}"
                );
                assert!(
                    cause.contains("Postgres") && cause.contains("lost"),
                    "the cause must ALSO name the lost-record-row hypothesis: {cause}"
                );
            }
            other => panic!("0-with-no-record must be fatal config, got {other:?}"),
        }
    }

    /// Kills the old-image wedge: 126/127 (and the CRI's "executable file not
    /// found" spelling of the same fact) mean the egress image has no helper
    /// — image/control-plane skew. Transient here would grind an operator
    /// error against the step budget, the exact disguise 4cf03d7 forbids.
    #[test]
    fn a_missing_helper_binary_is_fatal_config_naming_skew() {
        for exec in [
            DrainExecOutcome::Exit(126),
            DrainExecOutcome::Exit(127),
            DrainExecOutcome::Failure(
                "OCI runtime exec failed: exec: \"scarab-wsfetch\": \
                 executable file not found in $PATH"
                    .into(),
            ),
        ] {
            match classify_drain(None, &exec) {
                DrainDecision::FatalConfig(cause) => assert!(
                    cause.contains("skew") && !cause.contains("OCI runtime"),
                    "the cause must point the operator at the image, in Scarab's words: {cause}"
                ),
                other => panic!("{exec:?} must be fatal config, got {other:?}"),
            }
        }
    }

    /// A drain the Depot refused for lack of space (helper exit 13, no
    /// record) is its own decision, so the Pod can be marked (git-bug 6daae1d).
    #[test]
    fn a_full_depot_without_a_record_is_its_own_decision() {
        assert_eq!(
            classify_drain(
                None,
                &DrainExecOutcome::Exit(scarab_workspace_client::EXIT_DRAIN_DEPOT_WARM_FULL)
            ),
            DrainDecision::DepotWarmFull
        );
    }

    /// The depot-full mark follows the Depot's latest answer: set by a full
    /// Depot, kept while it stays full, removed when the Depot answered
    /// otherwise, and left alone when the sidecar was stopped (an exec
    /// failure or a signal exit says nothing about the Depot).
    #[test]
    fn the_depot_full_mark_follows_the_depots_latest_answer() {
        let full = scarab_workspace_client::EXIT_DRAIN_DEPOT_WARM_FULL;
        assert_eq!(
            depot_full_evidence(false, &DrainExecOutcome::Exit(full)),
            Some(true)
        );
        assert_eq!(
            depot_full_evidence(false, &DrainExecOutcome::Exit(10)),
            Some(false)
        );
        assert_eq!(
            depot_full_evidence(false, &DrainExecOutcome::Exit(12)),
            Some(false)
        );
        assert_eq!(
            depot_full_evidence(true, &DrainExecOutcome::Exit(137)),
            Some(false)
        );
        assert_eq!(
            depot_full_evidence(false, &DrainExecOutcome::Exit(137)),
            None
        );
        assert_eq!(
            depot_full_evidence(
                false,
                &DrainExecOutcome::Failure("container not running".into())
            ),
            None
        );

        let none = std::collections::BTreeMap::new();
        let marked: std::collections::BTreeMap<String, String> = [(
            ANNOTATION_WS_DRAIN_DEPOT_FULL.to_string(),
            "true".to_string(),
        )]
        .into();
        assert_eq!(
            depot_full_mark(&none, Some(true)),
            Some(serde_json::Value::String("true".into()))
        );
        assert_eq!(depot_full_mark(&marked, Some(true)), None, "already marked");
        assert_eq!(
            depot_full_mark(&marked, Some(false)),
            Some(serde_json::Value::Null),
            "the Depot answered otherwise"
        );
        assert_eq!(
            depot_full_mark(&marked, None),
            None,
            "the sidecar was stopped"
        );
        assert_eq!(depot_full_mark(&none, Some(false)), None);
    }

    /// Kills escalating a container that merely was not ready: an exec that
    /// never STARTED proves nothing about the image and must re-drive.
    #[test]
    fn an_exec_that_never_started_re_drives() {
        assert!(matches!(
            classify_drain(
                None,
                &DrainExecOutcome::StartFailed("container not running".into())
            ),
            DrainDecision::Transient(_)
        ));
    }

    /// The fence the record GET uses must be the VERBATIM env strings, not
    /// the sanitized labels — kills swapping `pod_fence` onto labels.
    #[test]
    fn pod_fence_reads_the_step_env_verbatim() {
        let step = step_with_attempt("Run With Spaces", "build", "a1");
        let fetch = sample_fetch();
        let pod = build_pod(
            &pod_name(&step),
            "ns",
            &step,
            &busybox(),
            None,
            DEFAULT_STEP_TIMEOUT_SECS,
            true,
            Some(&fetch),
        );
        assert_eq!(
            pod_fence(&pod),
            Some((
                "Run With Spaces".to_string(),
                "build".to_string(),
                "a1".to_string()
            )),
            "labels sanitize this run id; the fence must not"
        );
    }

    // Attack (git-bug 13f0c09): the step container's env names another
    // Attempt's fence, so the drain would read that Attempt's record. Safe
    // outcome: the fence is refused, because the Pod's name is not the name
    // of the fence its env claims.
    #[test]
    fn pod_fence_refuses_env_that_does_not_match_the_pods_name() {
        let step = step_with_attempt("run-1", "build", "a1");
        let fetch = sample_fetch();
        let built = |name: &str| {
            build_pod(
                name,
                "ns",
                &step,
                &busybox(),
                None,
                DEFAULT_STEP_TIMEOUT_SECS,
                true,
                Some(&fetch),
            )
        };
        // Built under its own name: the fence is read.
        assert!(pod_fence(&built(&pod_name(&step))).is_some());
        // A Pod named for another fence: refused.
        assert_eq!(pod_fence(&built("scarab-x")), None);
        let other = pod_name(&step_with_attempt("run-1", "build", "a2"));
        assert_eq!(pod_fence(&built(&other)), None);
        // The env rewritten to another Attempt's fence: refused.
        let mut pod = built(&pod_name(&step));
        let env = pod
            .spec
            .as_mut()
            .unwrap()
            .containers
            .iter_mut()
            .find(|c| c.name == STEP_CONTAINER)
            .unwrap()
            .env
            .as_mut()
            .unwrap();
        for e in env.iter_mut().filter(|e| e.name == "SCARAB_ATTEMPT") {
            e.value = Some("a2".into());
        }
        assert_eq!(pod_fence(&pod), None);
    }
}
