//! The invariant checker (ADR-0077 §2), for the invariants ranks 1 to 4
//! exercise.
//!
//! [`gather()`] reads the recorded state: Postgres (`runs`, `step_runs`,
//! `attempts`, `events`, the Depot tables), the bucket (HEAD and ranged GET
//! of every pack member a green Attempt's snapshot reaches), the kube API
//! (what still runs after quiesce) and the watcher's `pods.jsonl`.
//! [`evaluate()`] is a pure function of those facts. The checker never takes
//! the API's or a step's word for success: a green Attempt passes I4 only when
//! its bytes read back from the bucket and hash to their addresses.
//!
//! | id   | invariant (ADR-0077 §2) |
//! |------|-------------------------|
//! | I1a  | at most one Pod UID per Attempt |
//! | I1b  | Attempt N+1's step container starts after Attempt N's ended, or after N was journalled finished or superseded or N's Pod was gone (only the journal counts for an N whose step container was never seen); an overlap after that is allowed until N's container has run the Pod's `terminationGracePeriodSeconds` + 30 s past its Pod's removal, and fails past it |
//! | I1c  | no double execution: per Step at most one succeeded Attempt, one `AttemptStarted` and one `AttemptFinished` per journalled Attempt (with an `attempts` row or not), and a Succeeded Step's evidence Attempt is that one |
//! | T1   | exactly one terminal `RunTransitioned` per Run, matching `runs.status` |
//! | I5   | folding each Run's journal (its last `RunTransitioned`, and per Step its last `StepTransitioned` or `StepSkipped`) gives `runs.status` and `step_runs.status` |
//! | I3   | every scenario Run terminal within the quiesce bound, and none left with `creating = TRUE` |
//! | I4   | every green Attempt's output snapshot closure, and every Run-level file root (`run_file_inputs`), is in committed packs whose ranges read back and hash to their addresses; a member in another fence's pack needs a `depot_fence_borrows` edge |
//! | I8   | after quiesce no Pod of a scenario Run is still pending or running, and no per-Pod Secret outlives its Pod |
//! | I10  | no `committed = FALSE` pack row older than the linger for a fence whose drain has a record; every committed pack's object exists at its recorded size. The fences are every Attempt's and every Run-level file's |
//! | L1   | rank 4: a takeover of the scheduler lease increments `leases.term`, and the term never goes back (only where the column exists) |
//! | L2   | rank 4: a peer takes the stopped leader's lease over within the TTL + 30 s, wherever the stop landed (inside a fenced write too: the fence's stall bound releases the lease row) |
//! | P1   | rank 3 (`crate::partition`): after Postgres was cut off, no server or Depot container has restarted, no server has answered `/livez` with 503 during the cut, every server is ready and the scheduler lease renewed within 60 s of the cut's end, and no Depot Pod went unready |
//! | W1   | the workload's own outcome: every scenario Run that ended, ended `succeeded`, and every green Attempt has an output snapshot |
//! | N1   | `pause-node` (a freeze shorter than the Pod's grace): no Attempt of a scenario Run finished with a lost-node verdict ("workspace snapshot lost", "egress sidecar died"); the node was paused, not lost. A snapshot lost to a full Data Depot warm tier fails too, named as such. Any other failed Attempt is a warning |
//! | D1   | `two-replicas` (git-bug 068cc0b): no two different server replicas ran a drain of the same scenario Pod over overlapping time. Each drain's interval comes from the replica's `ws-timing` line with `leg: drain` (end = the line's timestamp, start = end − `total_ms`). A re-drive by another replica after the first drain ended is allowed |
//! | LG1-3 | `kill-tailer` (git-bug dbb1d7c): a step's log stays whole or marked, its rows contiguous, and its secret in no stored object nor the API's log; see `crate::probes::logs` |
//! | B1   | no Step's blob read fell outside what its workspace token covers, on any Depot replica: `enforce` would refuse it (`crate::probes::depot_authz`, ticket 52ef3aa). Counted = the Depot processes whose counters were read; at zero, or when one ended that no fault stopped, the scenario is INCONCLUSIVE. The session's `depot-authz-control` proves that each replica counts |
//! | C1   | the Cache probe (`crate::probes::cache::c1`, git-bug 12e2f6b): when the seed Run succeeded and no fault hit the Cache's home replica, every restore of the probe Run is a hit from that home. Otherwise not exercised, with the reason as an info finding; it has no minimum |
//!
//! W1 is not one of ADR-0077 §2's invariants. As written there, I3 accepts a
//! dead-lettered Run and I4 passes a green Attempt whose snapshot is NULL, so
//! a Depot outage that dead-letters Runs (git-bug e140121) or a lost
//! workspace would pass them. The workload (`scenario::Workload`) is built so
//! that every Run succeeds and every step writes to `/workspace`: a consumer
//! that finds a missing or corrupt file fails its `sha256sum -c`.
//!
//! Outside the invariants, a scenario is INCONCLUSIVE, not PASS, when its
//! fault did not exercise what it names ([`exercised`]): no fault fired, the
//! fault landed outside its window, the trigger condition no longer held
//! when it fired, a server signal did not take effect, or it hit a replica
//! other than the one the scenario names. `two-replicas` is INCONCLUSIVE
//! when one replica drove every step. It is also INCONCLUSIVE when an
//! invariant looked at fewer things than the workload must produce
//! ([`minimums`]). A FAIL finding still makes the verdict FAIL.
//!
//! I5 folds the transition events in the checker. `scarab-engine` exports no
//! fold, and the checker does not link the engine it checks. A mismatch
//! between two non-terminal statuses (`pending` against `ready`) is reported
//! as a warning: the checker does not assume every non-terminal step is
//! journalled, and after quiesce every row should be terminal.
//!
//! I1b compares consecutive Attempts of one Step. None of the workloads here
//! is built to cause a retry (a Depot fault or a server kill is meant to be
//! absorbed), so I1b often has no pair: it is reported as not exercised and
//! has no minimum.

mod evaluate;
mod facts;
mod gather;
mod verdict;

pub(crate) use evaluate::past_linger;
pub use evaluate::{
    drain_spans, evaluate, exercised, lost_node_verdicts, minimums, second_drain_drivers,
    DrainSpan, DEFAULT_GRACE_SECS, DRAIN_RECORD_POST_FAILED, I1B_SLACK_SECS, LINGER_BOUND_MS,
    LOST_NODE_CAUSES,
};
pub use facts::Facts;
pub use gather::{gather, Sources};
pub(crate) use gather::{labelled, uncommitted_recorded_packs};
pub use verdict::{Outcome, SnapshotSummary, Verdict};
