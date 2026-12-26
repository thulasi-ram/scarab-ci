//! The launch intents this replica has claimed: which of them it is driving,
//! which wakes apply to them, and the slots they are driven in.

use crate::scheduler::*;

/// The most launch keys an [`AttemptWakes`] holds between two reconciles.
/// Past it a wake is dropped, and its attempt is polled when its claim
/// lapses, as without wakes.
const ATTEMPT_WAKES_CAP: usize = 4_096;

/// The attempts whose unit changed since the last reconcile (GH 287), as
/// reported by an executor's watch: on k8s, a step Pod whose step container
/// exited, whose phase ended, or that was deleted. Per process, like
/// [`Supervision`]; thread one set into every cycle with
/// [`with_attempt_wakes`](Scheduler::with_attempt_wakes).
///
/// A wake only records the attempt. [`reconcile`](Scheduler::reconcile)
/// reads the set **at its start** and makes this replica's own claims on
/// those attempts' launch intents claimable now, except the ones this
/// replica is driving. Shortening the claim of an intent that is being
/// driven would let another replica start a second drain of a Pod this one
/// is draining (git-bug 068cc0b). So an intent counts as driven from the
/// moment `reconcile` claims it until its [`ClaimedLaunch`] is dropped; a
/// wake for it is kept, and applies after that.
///
/// Losing every wake changes nothing but latency: each claim lapses after
/// its window, as before.
///
/// Work dropped mid-poll (it ran past its limit, or a claim renewal failed)
/// leaves its claim to lapse, and wakes for that attempt are withheld for
/// one claim window, so none frees the claim for another replica while the
/// dropped poll's in-Pod helper may still be running.
#[derive(Clone, Default)]
pub struct AttemptWakes(std::sync::Arc<std::sync::Mutex<WakeState>>);

#[derive(Default)]
struct WakeState {
    keys: std::collections::BTreeSet<String>,
    /// The launch keys this process is driving now.
    driving: std::collections::BTreeSet<String>,
    /// The launch keys whose work was dropped mid-poll, and the clock time
    /// (milliseconds) until which no wake for them is handed out.
    withheld: HashMap<String, i64>,
}

impl AttemptWakes {
    pub fn new() -> Self {
        Self::default()
    }

    /// Record that `attempt` of `step` in `run` changed. Dropped when the
    /// set already holds [`ATTEMPT_WAKES_CAP`] attempts.
    pub fn wake(&self, run: &RunId, step: &StepId, attempt: &AttemptId) {
        let mut state = self.state();
        if state.keys.len() < ATTEMPT_WAKES_CAP {
            state.keys.insert(launch_key(run, step, attempt));
        }
    }

    /// Withhold wakes for `intent` for one claim window of `window_ms`: its
    /// poll was dropped before it finished, and its claim is left to lapse.
    pub(super) async fn withhold(&self, intent: &OutboxMessage, clock: &dyn Clock, window_ms: i64) {
        let until = clock.now().await.0 + window_ms.max(0);
        let key = intent.idempotency_key.clone();
        self.state().withheld.insert(key, until);
    }

    /// The launch keys woken since the last call, removed from the set. One
    /// that is being driven, or withheld at `now_ms`, stays in it.
    pub(super) fn take(&self, now_ms: i64) -> Vec<String> {
        let mut state = self.state();
        state.withheld.retain(|_, until| now_ms < *until);
        let (kept, woken) = std::mem::take(&mut state.keys)
            .into_iter()
            .partition(|k| state.driving.contains(k) || state.withheld.contains_key(k));
        state.keys = kept;
        let woken: std::collections::BTreeSet<String> = woken;
        woken.into_iter().collect()
    }

    /// Mark the claimed intent `msg` as driven by this process until the
    /// returned value is dropped. `None` when it already is: its claim
    /// lapsed while this process was paused, and `reconcile` claimed it again.
    pub(super) fn begin(&self, msg: OutboxMessage) -> Option<ClaimedLaunch> {
        let new = self.state().driving.insert(msg.idempotency_key.clone());
        new.then(|| ClaimedLaunch {
            msg,
            wakes: self.clone(),
        })
    }

    fn state(&self) -> std::sync::MutexGuard<'_, WakeState> {
        self.0.lock().expect("attempt wakes poisoned")
    }
}

/// A launch intent this replica claimed and is about to drive, or is driving
/// ([`Scheduler::drive_launch`]). Only [`Scheduler::reconcile`] makes one, at
/// most one per intent in a process. While it exists no wake shortens the
/// intent's claim (see [`AttemptWakes`]).
pub struct ClaimedLaunch {
    msg: OutboxMessage,
    wakes: AttemptWakes,
}

impl ClaimedLaunch {
    /// Do `work` on the claimed intent, for `limit_ms` at most if set. `None` when
    /// it took longer and was cut off: its claim lapses within one window of
    /// `window_ms`, and the intent is claimed again.
    pub(super) async fn work_within<'l, T, Work>(
        &'l self,
        clock: &dyn Clock,
        limit_ms: Option<u64>,
        window_ms: i64,
        work: impl FnOnce(&'l OutboxMessage) -> Work,
    ) -> Option<T>
    where
        Work: std::future::Future<Output = T>,
    {
        let limit = async {
            match limit_ms {
                Some(ms) => clock.sleep(ms).await,
                None => std::future::pending().await,
            }
        };
        if let First::Left(done) = first_of(work(&self.msg), limit).await {
            return Some(done);
        }
        self.wakes.withhold(&self.msg, clock, window_ms).await;
        let target = launch_target(&self.msg).ok();
        tracing::warn!(
            run = %self.msg.run.0,
            step = target.as_ref().map(|(_, step, _)| step.0.as_str()),
            attempt = target.as_ref().map(|(_, _, attempt)| attempt.0.as_str()),
            limit_secs = limit_ms.map(|ms| ms / 1000),
            "launching or following a step did not finish within its limit; it was cut off and \
             is tried again"
        );
        None
    }
}

impl Drop for ClaimedLaunch {
    fn drop(&mut self) {
        self.wakes.state().driving.remove(&self.msg.idempotency_key);
    }
}

/// Where a driver runs launches apart from its tick (git-bug f234f79). On
/// k8s a finished Step's workspace is saved inside the poll that sees it
/// end, which can take minutes on slow storage. Driven inside the tick, it
/// held up everything the tick does: the replica did not ask for the
/// scheduler lease, and new Steps were neither admitted nor launched.
///
/// Without slots, [`reconcile`](Scheduler::reconcile) drives each launch
/// itself, one after another.
pub trait LaunchSlots: Send + Sync {
    /// How many more launches can start now. `reconcile` claims no more than
    /// this, so an intent never waits, claimed, for a slot.
    fn free(&self) -> u32;

    /// Drive `launch` with [`Scheduler::drive_launch`] without waiting for
    /// it. Called at most [`free`](Self::free) times after each `free`.
    fn start(&self, launch: ClaimedLaunch);
}

/// The Attempt a launch intent launches.
pub(super) fn launch_target(
    msg: &OutboxMessage,
) -> Result<(RunId, StepId, AttemptId), SchedulerError> {
    let intent: LaunchIntent = serde_json::from_value(msg.payload.clone())
        .map_err(|e| SchedulerError::BadPayload(e.to_string()))?;
    Ok((
        RunId(intent.run),
        StepId(intent.step),
        AttemptId(intent.attempt),
    ))
}
