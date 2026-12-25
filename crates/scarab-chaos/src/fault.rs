//! A fault as it was fired (ADR-0077 §3): what triggered it, where it
//! landed, and what the nemesis observed around it. Recorded in the
//! scenario file and read by the probes and the checker.

use serde::{Deserialize, Serialize};

/// The trigger as the nemesis saw it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Trigger {
    pub run: String,
    pub step: String,
    pub attempt: Option<String>,
    pub pod: String,
    pub pod_uid: String,
    /// The condition that held (human-readable).
    pub condition: String,
    pub observed_at_ms: i64,
}

/// Where the fault landed, worked out after the run from the Pod record.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Landing {
    /// `mid-drain` / `mid-feed` when the fault fired inside the window, else
    /// `before-window` or `after-window`.
    pub class: String,
    pub window_start_ms: Option<i64>,
    /// `None`: the window never closed on the target Pod (the drain record or
    /// the fetcher's exit was never seen there).
    pub window_end_ms: Option<i64>,
}

/// A signal sent to a server process from the kind node's PID namespace.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct NodeSignal {
    /// `KILL` or `STOP` (a `STOP` is always followed by a `CONT`).
    pub signal: String,
    pub node: String,
    /// The `scarab-server` container's id (no `containerd://` prefix).
    pub container_id: String,
    /// The process's PID in the node's PID namespace (`crictl inspect`).
    pub pid: i64,
    /// Whether the signal took effect: for `KILL`, the kubelet restarted the
    /// container in the same Pod after a termination by signal 9 (exit
    /// 137); for `STOP`, `/proc/<pid>/status` said `T` (stopped).
    pub delivered: bool,
    /// What showed it (the termination record, or the `State:` line).
    pub evidence: String,
}

/// `pause-node`: the node container paused and unpaused from the host.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct NodePause {
    /// The kind node container (`SCARAB_CHAOS_NODE`).
    pub node: String,
    /// The target Pod's `terminationGracePeriodSeconds` the pause was
    /// planned from (the Kubernetes default when the record had none).
    #[serde(default)]
    pub grace_secs: u64,
    /// The freeze had to last longer than this ([`pause_floor_secs`](crate::scenario::pause_floor_secs)).
    #[serde(default)]
    pub floor_secs: u64,
    /// How long the pause was planned for ([`pause_secs`](crate::scenario::pause_secs)).
    pub planned_secs: u64,
    /// `docker inspect` said `State.Paused = true` after the pause.
    pub paused: bool,
    /// `docker inspect` said `State.Paused = false` after the unpause.
    pub unpaused: bool,
    /// What went wrong, if anything (a failed inspect, an early unpause on a
    /// signal).
    pub error: Option<String>,
}

/// Rank 2: the producer's launch claim, from `outbox`, and whether its owner
/// kept writing after the kill.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ClaimObservation {
    /// `outbox.claimed_by` of the launch intent when the kill fired (only a
    /// claim that had not lapsed and an intent not yet dispatched).
    pub owner: Option<String>,
    pub claimed_until: Option<i64>,
    /// The latest `claimed_until` or lease `expires_at` the owner had
    /// written, 5 s after the kill (writes in flight at the kill have landed
    /// by then) and 20 s after it. Equal: the owner stopped writing, so it
    /// was the process killed. Grown: it is still alive.
    pub owner_written_until_5s: Option<i64>,
    pub owner_written_until_20s: Option<i64>,
}

/// Rank 4: the `leases` row `resource = 'scheduler'` around the stop. `term`
/// is read only when the column exists (ADR-0077 Amendment, grill, item 2).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct LeaseObservation {
    pub owner_before: String,
    pub expires_before: i64,
    pub term_before: Option<i64>,
    /// The first different owner seen while the old one was stopped.
    pub owner_after: Option<String>,
    pub term_after: Option<i64>,
    pub takeover_at_ms: Option<i64>,
    /// The row 10 s after the resume: the resumed process must not hold it.
    pub owner_after_resume: Option<String>,
    pub term_after_resume: Option<i64>,
    /// Replicas stopped and resumed first because the lease kept being
    /// renewed while they were stopped (they were not the leader).
    pub probes: Vec<String>,
}

/// Rank 3: Postgres cut off through toxiproxy (`crate::partition`).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct PgCut {
    /// The proxy that was cut: the servers' or the Depot's.
    pub proxy: String,
    pub planned_secs: u64,
    /// A query over a connection opened before the cut got an answer during
    /// it.
    pub answered_during_cut: bool,
    /// The scheduler lease's `expires_at` 2 s into the cut and at its end.
    pub lease_early: Option<i64>,
    pub lease_late: Option<i64>,
    /// How long after the cut every server was ready and the lease renewed;
    /// `None` when it took longer than
    /// [`RECOVERY_SECS`](crate::partition::RECOVERY_SECS).
    pub recovered_ms: Option<i64>,
    /// The servers whose container restarted or whose Pod was gone after it.
    pub restarted_servers: Vec<String>,
    /// The servers that answered `/livez` with 503 during the cut, each with
    /// its first such answer. The kubelet restarts a server that goes on
    /// failing: after 45 s with the chart's defaults, 120 s in chaos mode.
    #[serde(default)]
    pub livez_failed: Vec<String>,
}

/// One fault, as fired.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Fault {
    /// `delete-pod`: a Pod delete with `gracePeriodSeconds: 0`. `kill-server`:
    /// SIGKILL from the kind node. `stop-leader`: SIGSTOP, then SIGCONT, from
    /// the kind node. `pause-node`: `docker pause`, then `docker unpause`, of
    /// the kind node container. `cut-postgres`: every byte through one
    /// toxiproxy proxy dropped, then its connections closed.
    pub action: String,
    pub pod: String,
    pub pod_uid: Option<String>,
    pub grace_seconds: i64,
    pub trigger: Option<Trigger>,
    /// Whether the trigger condition still held when the fault fired.
    pub condition_held_at_fire: bool,
    /// Depot pack rows already staged for the target fence when it fired
    /// (`depot_packs`): a drain that has sealed a pack has started.
    pub fence_pack_rows_at_fire: Option<i64>,
    pub fired_at_ms: i64,
    pub landing: Option<Landing>,
    /// Ranks 2 and 4: the signal as sent and whether it took effect.
    #[serde(default)]
    pub signal: Option<NodeSignal>,
    /// Ranks 2 and 4: how the victim was chosen (`owner-names-pod`,
    /// `owner-in-pod-log`, `seed`, `lease-renewal`).
    #[serde(default)]
    pub target_basis: Option<String>,
    /// Ranks 2 and 4: what the victim turned out to be. Rank 2:
    /// `claim-holder`, `peer` or `unknown`. Rank 4: `leader`,
    /// `leader-no-takeover` or `not-leader`; `restarted-while-stopped` when
    /// the kubelet restarted it before the SIGCONT.
    #[serde(default)]
    pub victim_role: Option<String>,
    /// Rank 4: when the SIGCONT was sent. `pause-node`: when the unpause
    /// returned. `cut-postgres`: when the proxy passed everything again.
    #[serde(default)]
    pub resumed_at_ms: Option<i64>,
    #[serde(default)]
    pub claim: Option<ClaimObservation>,
    #[serde(default)]
    pub lease: Option<LeaseObservation>,
    /// `pause-node`: the pause as done. Its end is `resumed_at_ms`.
    #[serde(default)]
    pub pause: Option<NodePause>,
    /// `kill-tailer`: the tail lease of the target stream when it fired, and
    /// whether its owner kept writing after.
    #[serde(default)]
    pub tail: Option<TailObservation>,
    /// `pg-servers` and `pg-depot`: the cut as done. Its end is
    /// `resumed_at_ms`.
    #[serde(default)]
    pub pg_cut: Option<PgCut>,
}

impl Fault {
    /// Whether this fault stopped the Depot Pod `pod` (`uid`).
    pub fn stops_depot(&self, pod: &str, uid: &str) -> bool {
        match self.action.as_str() {
            "delete-pod" => match &self.pod_uid {
                Some(victim) => victim == uid,
                None => self.pod == pod,
            },
            "scale-depot-to-zero" => true,
            _ => false,
        }
    }
}

/// `kill-tailer`: the target stream's tail lease as read just before the
/// kill, and the owner's writes after it (as [`ClaimObservation`]'s).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct TailObservation {
    /// `tail2:<run>:<step>:<attempt>`.
    pub resource: String,
    /// `leases.owner` of that row just before the signal.
    pub owner: Option<String>,
    pub term: Option<i64>,
    /// `output` rows of the target stream already stored when it fired.
    pub output_rows_at_fire: Option<i64>,
    /// The latest lease expiry or claim the owner had written, 5 s and 20 s
    /// after the kill. Equal: the owner stopped writing, so it was the
    /// process killed.
    pub owner_written_until_5s: Option<i64>,
    pub owner_written_until_20s: Option<i64>,
}
