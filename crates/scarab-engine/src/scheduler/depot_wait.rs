//! A Step waiting for the Data Depot to come back (GH 298).
//!
//! When a Step's inputs cannot be fetched because the Data Depot (the
//! workspace service) is unreachable or failing for the whole of the
//! fetcher's retry window, the executor reports
//! [`FailureClass::DepotUnavailable`](crate::ports::FailureClass::DepotUnavailable).
//! The Step's process never ran, and the cause is one service that is
//! expected back: a workspace Pod rescheduling to another node takes minutes
//! while its volume detaches and attaches. So such a failure does not use up
//! one of the Step's attempts. The Step goes back to `Pending` with a
//! **not-before** time, and admission does not promote it before then. The
//! delay starts at 15 s and doubles to 5 min. Once the Step has waited for
//! the server's limit (`SCARAB_DEPOT_OUTAGE_WAIT_SECS`, default 30 min) since
//! its first such failure, the next one fails it. An attempt that finishes
//! without being deferred ends the wait: a later outage starts a new one,
//! with its own limit and a delay of 15 s again.
//!
//! The not-before time is journalled as a [`StepRetryDeferred`] record, in
//! the same commit as the `Running → Pending` transition, so it survives a
//! restart. A record is an [`EventPayload::Raw`] entry, as a
//! [`StepWithheld`](crate::StepWithheld) is: the events table is decoded
//! strictly, so a server built before a new variant could not read any
//! event of a Run that carries one. It reads a Raw entry, and ignores it.
//!
//! Everything here is a pure function of the event log and the times the
//! scheduler passes in.

use crate::{AttemptId, EventKind, EventPayload, StepId, Timestamp};

/// The `event` of the [`EventPayload::Raw`] entry a [`StepRetryDeferred`] is.
pub const STEP_RETRY_DEFERRED: &str = "StepRetryDeferred";

/// How long a Step may wait for the Data Depot, from its first failure on
/// it, before the next one fails it: 30 minutes. A server setting
/// (`SCARAB_DEPOT_OUTAGE_WAIT_SECS`); `0` turns the wait off, and a Depot
/// failure then uses up an attempt like any never-started infra failure.
pub const DEFAULT_DEPOT_OUTAGE_WAIT_MS: i64 = 30 * 60 * 1000;

/// The delay before the first relaunch.
const FIRST_DELAY_MS: i64 = 15_000;

/// The longest delay between two relaunches.
const MAX_DELAY_MS: i64 = 5 * 60 * 1000;

/// That attempt `attempt` of `step` failed because the Data Depot was
/// unavailable, and the Step is not launched again before `not_before`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StepRetryDeferred {
    pub step: StepId,
    pub attempt: AttemptId,
    pub not_before: Timestamp,
}

impl StepRetryDeferred {
    /// The event-log entry that records it.
    pub fn payload(&self) -> EventPayload {
        EventPayload::Raw(serde_json::json!({
            "event": STEP_RETRY_DEFERRED,
            "step": self.step.0,
            "attempt": self.attempt.0,
            "not_before": self.not_before.0,
        }))
    }

    /// The record `payload` is, or `None` for any other entry.
    fn from_payload(payload: &EventPayload) -> Option<Self> {
        let EventPayload::Raw(v) = payload else {
            return None;
        };
        if v["event"] != STEP_RETRY_DEFERRED {
            return None;
        }
        Some(Self {
            step: StepId(v["step"].as_str()?.to_string()),
            attempt: AttemptId(v["attempt"].as_str()?.to_string()),
            not_before: Timestamp(v["not_before"].as_i64()?),
        })
    }
}

/// What to do with one more failure on an unavailable Data Depot.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DepotRetry {
    /// Put the Step back to `Pending`, launched again from `not_before`.
    Defer { not_before: Timestamp },
    /// The Step has waited `waited_ms` since its first such failure, which
    /// is the limit or more: fail it.
    GiveUp { waited_ms: i64 },
}

/// One Step's wait for the Data Depot, read from its Run's event log.
///
/// A wait is one unbroken run of deferred attempts. It ends, and the next
/// Depot failure starts a new one, when an attempt of the Step finishes
/// without being deferred (it got past the fetch, or failed for another
/// reason), or at a Rerun or a Retry that names the Step.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DepotWait {
    /// When the first failure of the current wait was recorded.
    since: Option<Timestamp>,
    /// How many failures the current wait has had.
    deferrals: u32,
    /// The not-before time of the latest failure, until an attempt of the
    /// Step starts after it.
    not_before: Option<Timestamp>,
    /// How many of the current Take's attempts were deferred. A Take ends
    /// only at a Rerun, as the attempt budget counts it (a Retry does not
    /// reset the budget).
    deferred_in_take: u32,
}

impl DepotWait {
    /// Fold `events` (a Run's log, in order) for `step`.
    pub fn of_step(events: &[EventKind], step: &StepId) -> Self {
        // The attempts that were deferred. Their `AttemptFinished` lands in
        // the commit of their deferral, just before it.
        let deferred: Vec<AttemptId> = events
            .iter()
            .filter_map(|e| StepRetryDeferred::from_payload(&e.kind))
            .filter(|d| &d.step == step)
            .map(|d| d.attempt)
            .collect();
        let mut wait = Self::default();
        for e in events {
            match &e.kind {
                EventPayload::RunRerunRequested { invalidated, .. }
                    if invalidated.contains(step) =>
                {
                    wait = Self::default();
                }
                EventPayload::StepRetryRequested { invalidated, .. }
                    if invalidated.contains(step) =>
                {
                    wait = Self {
                        deferred_in_take: wait.deferred_in_take,
                        ..Self::default()
                    };
                }
                EventPayload::AttemptStarted { step: s, .. } if s == step => {
                    wait.not_before = None;
                }
                EventPayload::AttemptFinished {
                    step: s, attempt, ..
                } if s == step && !deferred.contains(attempt) => {
                    wait.since = None;
                    wait.deferrals = 0;
                }
                other => {
                    if let Some(d) =
                        StepRetryDeferred::from_payload(other).filter(|d| &d.step == step)
                    {
                        wait.since.get_or_insert(e.at);
                        wait.deferrals += 1;
                        wait.deferred_in_take += 1;
                        wait.not_before = Some(d.not_before);
                    }
                }
            }
        }
        wait
    }

    /// When the Step may be launched again: `Some` while its latest attempt
    /// was deferred and no attempt has started since.
    pub fn not_before(&self) -> Option<Timestamp> {
        self.not_before
    }

    /// Whether the Step must not be launched at `now`.
    pub fn holds_at(&self, now: Timestamp) -> bool {
        self.not_before.is_some_and(|t| now < t)
    }

    /// How many attempts of the current Take were deferred: they are not
    /// counted against the Step's attempt budget.
    pub fn deferred_in_take(&self) -> u32 {
        self.deferred_in_take
    }

    /// What to do with one more failure on an unavailable Data Depot at
    /// `now`, when a Step may wait `wait_ms` from its first such failure.
    pub fn next(&self, now: Timestamp, wait_ms: i64) -> DepotRetry {
        let waited_ms = self.since.map_or(0, |since| now.0.saturating_sub(since.0));
        if waited_ms >= wait_ms {
            return DepotRetry::GiveUp { waited_ms };
        }
        DepotRetry::Defer {
            not_before: Timestamp(now.0.saturating_add(delay_ms(self.deferrals))),
        }
    }
}

/// The delay before the relaunch that follows `deferrals` earlier failures
/// of the same wait: 15 s, doubled each time, at most 5 min.
fn delay_ms(deferrals: u32) -> i64 {
    FIRST_DELAY_MS
        .saturating_mul(1_i64 << deferrals.min(16))
        .min(MAX_DELAY_MS)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{RunId, EVENT_VERSION};

    fn at(ms: i64, kind: EventPayload) -> EventKind {
        EventKind {
            version: EVENT_VERSION,
            run: RunId("r".into()),
            kind,
            at: Timestamp(ms),
        }
    }

    fn s() -> StepId {
        StepId("build".into())
    }

    fn started(ms: i64, n: u32) -> EventKind {
        at(
            ms,
            EventPayload::AttemptStarted {
                step: s(),
                attempt: AttemptId(format!("a{n}")),
            },
        )
    }

    fn deferred(ms: i64, n: u32, not_before: i64) -> EventKind {
        at(
            ms,
            StepRetryDeferred {
                step: s(),
                attempt: AttemptId(format!("a{n}")),
                not_before: Timestamp(not_before),
            }
            .payload(),
        )
    }

    #[test]
    fn the_delay_starts_at_15s_doubles_and_stops_at_5_minutes() {
        let delays: Vec<i64> = (0..8).map(delay_ms).collect();
        assert_eq!(
            delays,
            [15_i64, 30, 60, 120, 240, 300, 300, 300].map(|s| s * 1000)
        );
        assert_eq!(delay_ms(u32::MAX), MAX_DELAY_MS);
    }

    #[test]
    fn the_record_round_trips_and_other_raw_entries_are_not_it() {
        let d = StepRetryDeferred {
            step: s(),
            attempt: AttemptId("a2".into()),
            not_before: Timestamp(42),
        };
        assert_eq!(StepRetryDeferred::from_payload(&d.payload()), Some(d));
        let other = EventPayload::Raw(serde_json::json!({ "event": "StepWithheld" }));
        assert_eq!(StepRetryDeferred::from_payload(&other), None);
    }

    #[test]
    fn a_first_failure_is_deferred_15s() {
        let wait = DepotWait::of_step(&[started(0, 1)], &s());
        assert_eq!(
            wait.next(Timestamp(1_000), DEFAULT_DEPOT_OUTAGE_WAIT_MS),
            DepotRetry::Defer {
                not_before: Timestamp(16_000)
            }
        );
    }

    #[test]
    fn a_deferred_step_is_held_until_its_not_before_and_freed_by_a_launch() {
        let log = [started(0, 1), deferred(1_000, 1, 16_000)];
        let wait = DepotWait::of_step(&log, &s());
        assert!(wait.holds_at(Timestamp(15_999)));
        assert!(!wait.holds_at(Timestamp(16_000)));
        assert_eq!(wait.deferred_in_take(), 1);

        let log = [log[0].clone(), log[1].clone(), started(16_000, 2)];
        let wait = DepotWait::of_step(&log, &s());
        assert_eq!(wait.not_before(), None);
        assert_eq!(wait.deferred_in_take(), 1, "the deferral still counts");
    }

    #[test]
    fn later_failures_wait_longer_and_the_limit_gives_up() {
        let log = [
            started(0, 1),
            deferred(60_000, 1, 75_000),
            started(75_000, 2),
            deferred(135_000, 2, 165_000),
            started(165_000, 3),
        ];
        let wait = DepotWait::of_step(&log, &s());
        // The third failure of the wait: 60 s.
        assert_eq!(
            wait.next(Timestamp(200_000), DEFAULT_DEPOT_OUTAGE_WAIT_MS),
            DepotRetry::Defer {
                not_before: Timestamp(260_000)
            }
        );
        // The limit counts from the first failure (60 s), not the first launch.
        let limit = 30 * 60 * 1000;
        assert!(matches!(
            wait.next(Timestamp(60_000 + limit - 1), limit),
            DepotRetry::Defer { .. }
        ));
        assert_eq!(
            wait.next(Timestamp(60_000 + limit), limit),
            DepotRetry::GiveUp { waited_ms: limit }
        );
    }

    #[test]
    fn a_rerun_starts_a_new_wait_and_a_new_take() {
        let log = [
            started(0, 1),
            deferred(1_000, 1, 16_000),
            at(
                2_000,
                EventPayload::RunRerunRequested {
                    target: s(),
                    invalidated: vec![s()],
                    by: None,
                    widened: Vec::new(),
                    via: None,
                },
            ),
        ];
        let wait = DepotWait::of_step(&log, &s());
        assert_eq!(wait, DepotWait::default());
    }

    #[test]
    fn a_retry_starts_a_new_wait_in_the_same_take() {
        let log = [
            started(0, 1),
            deferred(1_000, 1, 16_000),
            at(
                2_000,
                EventPayload::StepRetryRequested {
                    target: s(),
                    invalidated: vec![s()],
                    by: None,
                    widened: Vec::new(),
                    via: None,
                },
            ),
        ];
        let wait = DepotWait::of_step(&log, &s());
        assert_eq!(wait.not_before(), None);
        assert_eq!(wait.deferred_in_take(), 1);
        assert_eq!(
            wait.next(Timestamp(3_000), DEFAULT_DEPOT_OUTAGE_WAIT_MS),
            DepotRetry::Defer {
                not_before: Timestamp(18_000)
            }
        );
    }

    fn finished(ms: i64, n: u32) -> EventKind {
        at(
            ms,
            EventPayload::AttemptFinished {
                step: s(),
                attempt: AttemptId(format!("a{n}")),
                failure: Some(crate::FailureKind::Infra {
                    never_started: true,
                }),
                cause: None,
                exit_code: None,
                allowed_failure: false,
            },
        )
    }

    #[test]
    fn a_deferred_attempt_continues_the_wait() {
        let log = [
            started(0, 1),
            finished(60_000, 1),
            deferred(60_000, 1, 75_000),
            started(75_000, 2),
            finished(135_000, 2),
            deferred(135_000, 2, 165_000),
            started(165_000, 3),
        ];
        let wait = DepotWait::of_step(&log, &s());
        assert_eq!(
            wait.next(Timestamp(200_000), DEFAULT_DEPOT_OUTAGE_WAIT_MS),
            DepotRetry::Defer {
                not_before: Timestamp(260_000)
            },
            "the third failure of one wait: 60 s"
        );
    }

    /// A blip defers a1; a2 gets past the fetch, runs 40 min and fails; the
    /// author's `retry:` launches a3, which meets a new outage. That outage
    /// is a new wait: it starts at 15 s with the whole limit, and is not
    /// failed for the time since a1's blip.
    #[test]
    fn an_attempt_finished_without_a_deferral_ends_the_wait() {
        let min = 60_000;
        let log = [
            started(0, 1),
            finished(1_000, 1),
            deferred(1_000, 1, 16_000),
            started(16_000, 2),
            finished(16_000 + 40 * min, 2),
            started(16_000 + 40 * min, 3),
        ];
        let wait = DepotWait::of_step(&log, &s());
        let now = Timestamp(41 * min);
        assert_eq!(
            wait.next(now, DEFAULT_DEPOT_OUTAGE_WAIT_MS),
            DepotRetry::Defer {
                not_before: Timestamp(now.0 + 15_000)
            }
        );
        assert_eq!(wait.deferred_in_take(), 1, "a1 still used no attempt");
    }

    #[test]
    fn another_steps_deferral_is_not_this_ones() {
        let other = at(
            1_000,
            StepRetryDeferred {
                step: StepId("test".into()),
                attempt: AttemptId("a1".into()),
                not_before: Timestamp(16_000),
            }
            .payload(),
        );
        assert_eq!(DepotWait::of_step(&[other], &s()), DepotWait::default());
    }
}
