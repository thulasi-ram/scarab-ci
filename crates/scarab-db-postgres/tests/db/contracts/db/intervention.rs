//! `RunStore::commit_intervention` and the Run guard (git-bug 05a9dc5,
//! 9e01721): a Rerun's writes land whole or not at all, and a writer that
//! read the Run before an intervention loses. Each contract runs against
//! both stores.

use super::*;
use scarab_engine::{
    AttemptStamp, EventKind, EventPayload, InterventionWrite, RearmKind, RerunError,
    RunIntervention, ServiceStatus, StepChange, CANCEL_SERVICES, EVENT_VERSION,
};

fn sid(s: &str) -> StepId {
    StepId(s.into())
}

fn ev(run: &RunId, kind: EventPayload) -> EventKind {
    EventKind {
        version: EVENT_VERSION,
        run: run.clone(),
        kind,
        at: Timestamp(5),
    }
}

/// A settled Run: `a` Failed on `a1`, `b` Succeeded, `c` Running on `a1`,
/// take 1 of the service `db` Ready, `a`'s input signature `sig-a`.
async fn seed_settled(db: &dyn Db, run: &RunId) {
    db.create_run(run, 1, 1, Timestamp(0)).await.unwrap();
    for s in ["a", "b", "c"] {
        db.create_step_run(run, &sid(s), None, &[], Timestamp(0))
            .await
            .unwrap();
    }
    for (s, to) in [
        ("a", StepStatus::Failed),
        ("b", StepStatus::Succeeded),
        ("c", StepStatus::Running),
    ] {
        db.record_step_transition(run, &sid(s), StepStatus::Pending, to)
            .await
            .unwrap();
    }
    db.record_attempt(run, &sid("a"), &attempt("a1", 1))
        .await
        .unwrap();
    db.record_attempt(run, &sid("c"), &attempt("a1", 1))
        .await
        .unwrap();
    db.set_step_input(run, &sid("a"), Some("sig-a"))
        .await
        .unwrap();
    db.create_run_service(None, run, 1, "db", Timestamp(0))
        .await
        .unwrap();
    db.set_run_service(None, run, 1, "db", ServiceStatus::Ready, Some("h1"))
        .await
        .unwrap();
    db.record_transition(run, RunStatus::Pending, RunStatus::Running)
        .await
        .unwrap();
    db.record_transition(run, RunStatus::Running, RunStatus::Failed)
        .await
        .unwrap();
}

fn rearm(run: &RunId, step: &str, from: StepStatus, frontier: Option<&str>) -> InterventionWrite {
    InterventionWrite::Step(StepChange {
        step: sid(step),
        from,
        to: StepStatus::Pending,
        frontier: frontier.map(|a| AttemptId(a.into())),
        stamp: None,
        events: vec![ev(
            run,
            EventPayload::StepTransitioned {
                step: sid(step),
                from,
                to: StepStatus::Pending,
            },
        )],
        outbox: Vec::new(),
    })
}

/// A Rerun of `a` and `b` that also supersedes `c`, whose last write names
/// `c` in `c_from`.
fn rerun(run: &RunId, guard: RunGuard, c_from: StepStatus) -> RunIntervention {
    let superseded = AttemptStamp::Outcome(AttemptOutcome::Superseded);
    RunIntervention {
        run: run.clone(),
        guard,
        at: Timestamp(5),
        writes: vec![
            InterventionWrite::Journal(ev(
                run,
                EventPayload::RunRerunRequested {
                    target: sid("a"),
                    invalidated: vec![sid("a"), sid("b"), sid("c")],
                    by: None,
                    widened: Vec::new(),
                    via: None,
                },
            )),
            InterventionWrite::Run {
                to: RunStatus::Running,
                events: vec![ev(
                    run,
                    EventPayload::RunTransitioned {
                        from: RunStatus::Failed,
                        to: RunStatus::Running,
                    },
                )],
                outbox: vec![msg(run, "run_status_changed", "status:g1")],
            },
            rearm(run, "a", StepStatus::Failed, Some("a1")),
            rearm(run, "b", StepStatus::Succeeded, None),
            InterventionWrite::ClearInput(sid("a")),
            InterventionWrite::BirthService {
                take: 2,
                name: "db".into(),
            },
            InterventionWrite::Step(StepChange {
                stamp: Some((AttemptId("a1".into()), superseded)),
                ..match rearm(run, "c", c_from, Some("a1")) {
                    InterventionWrite::Step(c) => c,
                    _ => unreachable!(),
                }
            }),
        ],
    }
}

async fn guard_of(db: &dyn Db, run: &RunId) -> RunGuard {
    db.run_guard(run).await.unwrap().expect("the run exists")
}

async fn status_of(db: &dyn Db, run: &RunId, step: &str) -> StepStatus {
    db.steps_of_run(run)
        .await
        .unwrap()
        .into_iter()
        .find(|s| s.step == sid(step))
        .unwrap()
        .status
}

/// A miss on the LAST write (the Step `c` is not where the plan read it)
/// rolls back every earlier write: the request, the reopen, the re-arms,
/// the cleared input and the service birth. The same intervention against
/// the Step's real status then lands whole and counts once. This is also
/// the crash of 9e01721, a Rerun that stops after some of its writes: none
/// of them lands, so no gate waits again with an earlier Take's services
/// running behind it.
async fn an_intervention_lands_whole_or_not_at_all(db: &dyn Db) {
    let run = RunId("iv-run".into());
    seed_settled(db, &run).await;
    let guard = guard_of(db, &run).await;
    assert_eq!(
        guard,
        RunGuard {
            status: RunStatus::Failed,
            generation: 0,
            rearm_seq: 0,
        }
    );
    let events = db.events(&run).await.unwrap().len();

    assert!(matches!(
        db.commit_intervention(None, &rerun(&run, guard, StepStatus::Ready))
            .await,
        Err(DbError::Conflict)
    ));
    assert_eq!(guard_of(db, &run).await, guard, "nothing of it landed");
    assert_eq!(db.events(&run).await.unwrap().len(), events);
    assert_eq!(status_of(db, &run, "a").await, StepStatus::Failed);
    assert_eq!(status_of(db, &run, "b").await, StepStatus::Succeeded);
    assert_eq!(
        db.step_input(&run, &sid("a")).await.unwrap().as_deref(),
        Some("sig-a")
    );
    assert_eq!(db.run_services(&run).await.unwrap().len(), 1);

    db.commit_intervention(None, &rerun(&run, guard, StepStatus::Running))
        .await
        .unwrap();
    assert_eq!(
        guard_of(db, &run).await,
        RunGuard {
            status: RunStatus::Running,
            generation: 1,
            rearm_seq: 1,
        }
    );
    for s in ["a", "b", "c"] {
        assert_eq!(status_of(db, &run, s).await, StepStatus::Pending, "{s}");
    }
    assert_eq!(db.step_input(&run, &sid("a")).await.unwrap(), None);
    let c = db.attempts_of_step(&run, &sid("c")).await.unwrap();
    assert_eq!(c[0].outcome, AttemptOutcome::Superseded);
    let born: Vec<(i64, ServiceStatus)> = db
        .run_services(&run)
        .await
        .unwrap()
        .into_iter()
        .map(|s| (s.take, s.status))
        .collect();
    assert_eq!(
        born,
        vec![(1, ServiceStatus::Ready), (2, ServiceStatus::Starting)]
    );
    let journal: Vec<&'static str> = db.events(&run).await.unwrap()[events..]
        .iter()
        .map(|e| match e.kind {
            EventPayload::RunRerunRequested { .. } => "rerun",
            EventPayload::RunTransitioned { .. } => "run",
            EventPayload::StepTransitioned { .. } => "step",
            _ => "other",
        })
        .collect();
    assert_eq!(journal, vec!["rerun", "run", "step", "step", "step"]);
}

contract_test!(
    intervention_lands_whole_or_not_at_all,
    an_intervention_lands_whole_or_not_at_all
);

/// A writer that read the Run before an intervention loses, though the
/// status and generation it read still match: a settle CAS against the old
/// count, and a second intervention planned on it. A service birth that
/// exists already, a wait that is no longer open and a frontier that moved
/// each miss too.
async fn a_stale_guard_or_a_missed_precondition_conflicts(db: &dyn Db) {
    let run = RunId("iv-stale".into());
    seed_settled(db, &run).await;
    db.record_transition(&run, RunStatus::Failed, RunStatus::Running)
        .await
        .unwrap();
    let read = guard_of(db, &run).await;
    let only_journal = |guard| RunIntervention {
        run: run.clone(),
        guard,
        at: Timestamp(5),
        writes: vec![InterventionWrite::Journal(ev(
            &run,
            EventPayload::RunCancelRequested {
                by: None,
                via: None,
            },
        ))],
    };
    db.commit_intervention(None, &only_journal(read))
        .await
        .unwrap();
    let now = guard_of(db, &run).await;
    assert_eq!((now.status, now.generation), (read.status, read.generation));
    assert_eq!(now.rearm_seq, read.rearm_seq + 1);

    assert!(matches!(
        db.commit_run_transition(None, &run, &read, RunStatus::Failed, &[], &[])
            .await,
        Err(DbError::Conflict)
    ));
    assert!(matches!(
        db.commit_intervention(None, &only_journal(read)).await,
        Err(DbError::Conflict)
    ));
    assert_eq!(db.run_status(&run).await.unwrap(), Some(RunStatus::Running));

    let with = |write: InterventionWrite| RunIntervention {
        run: run.clone(),
        guard: now,
        at: Timestamp(5),
        writes: vec![write],
    };
    let misses = [
        InterventionWrite::BirthService {
            take: 1,
            name: "db".into(),
        },
        InterventionWrite::CloseWait {
            step: sid("b"),
            attempt: AttemptId("a1".into()),
            outcome: AttemptOutcome::Superseded,
            event: None,
        },
        rearm(&run, "c", StepStatus::Running, Some("a2")),
        rearm(&run, "c", StepStatus::Running, None),
    ];
    for write in misses {
        assert!(
            matches!(
                db.commit_intervention(None, &with(write.clone())).await,
                Err(DbError::Conflict)
            ),
            "{write:?}"
        );
    }
    assert_eq!(guard_of(db, &run).await, now);
    db.commit_run_transition(None, &run, &now, RunStatus::Failed, &[], &[])
        .await
        .unwrap();
}

contract_test!(
    stale_guard_or_missed_precondition_conflicts,
    a_stale_guard_or_a_missed_precondition_conflicts
);

/// A request for `step` in a Run read at one of the counts `read`.
fn ask<'a>(
    run: &'a RunId,
    step: &'a StepId,
    kind: RearmKind,
    read: &'a [u64],
) -> scarab_engine::RearmRequest<'a> {
    scarab_engine::RearmRequest {
        run,
        step,
        kind,
        unchanged_since: Some(read),
        by: None,
        via: None,
        by_app: false,
    }
}

/// A Retry, a Rerun and a cancel each raise the intervention count by one,
/// the count the accepted request answers and the one read with the Steps,
/// and a request that names a count from before is refused (git-bug
/// 1fc77ae).
async fn each_request_counts_once_and_an_old_count_is_refused(db: &dyn Db) {
    let run = RunId("iv-count".into());
    seed_settled(db, &run).await;
    let clock = scarab_testkit::FakeClock::new(1_000);
    let a = sid("a");
    for (read, kind) in [(0, RearmKind::Retry), (1, RearmKind::Rerun)] {
        let done = scarab_engine::rearm(db, &clock, None, ask(&run, &a, kind, &[read]))
            .await
            .unwrap();
        assert_eq!(done.rearm_seq, read + 1, "{kind:?}");
        assert_eq!(guard_of(db, &run).await.rearm_seq, read + 1, "{kind:?}");
        let (with_steps, _) = db.steps_with_rearm_seq(&run).await.unwrap();
        assert_eq!(with_steps, read + 1, "{kind:?}");
    }
    assert!(
        scarab_engine::cancel_run_request(db, &clock, &run, None, None)
            .await
            .unwrap()
    );
    assert_eq!(guard_of(db, &run).await.rearm_seq, 3);
    let old = scarab_engine::rearm(db, &clock, None, ask(&run, &a, RearmKind::Rerun, &[2])).await;
    assert!(matches!(old, Err(RerunError::ChangedSinceRead)), "{old:?}");
    assert_eq!(guard_of(db, &run).await.rearm_seq, 3);
}

contract_test!(
    requests_count_once_and_old_counts_are_refused,
    each_request_counts_once_and_an_old_count_is_refused
);

/// A Run's move into a terminal status marks its services `TornDown` in the
/// same commit, and a launch or readiness verdict that lands after it does
/// not bring a row back (its handle is still recorded, for the teardown).
async fn a_terminal_transition_retires_the_services(db: &dyn Db) {
    let run = RunId("iv-retire".into());
    seed_settled(db, &run).await;
    db.record_transition(&run, RunStatus::Failed, RunStatus::Running)
        .await
        .unwrap();
    db.create_run_service(None, &run, 1, "cache", Timestamp(0))
        .await
        .unwrap();
    let guard = guard_of(db, &run).await;
    db.commit_run_transition(None, &run, &guard, RunStatus::Succeeded, &[], &[])
        .await
        .unwrap();
    db.set_run_service(None, &run, 1, "cache", ServiceStatus::Ready, Some("h2"))
        .await
        .unwrap();
    let rows: Vec<(String, ServiceStatus, Option<String>)> = db
        .run_services(&run)
        .await
        .unwrap()
        .into_iter()
        .map(|s| (s.name, s.status, s.handle))
        .collect();
    assert_eq!(
        rows,
        vec![
            ("cache".into(), ServiceStatus::TornDown, Some("h2".into())),
            ("db".into(), ServiceStatus::TornDown, Some("h1".into())),
        ]
    );
}

contract_test!(
    terminal_transition_retires_services,
    a_terminal_transition_retires_the_services
);

/// A launched unit's handle is recorded whatever its row says. While the
/// row is not terminal the write says so; once the Run's terminal commit
/// marked it `TornDown` (or the service `Failed`), the same write enqueues
/// the unit's teardown, so the drain owns its retries.
/// Kills: the handle of a launch that landed after the Run ended written
/// onto the torn-down row after the ending's teardown had passed it, with
/// nothing left to tear the unit down (git-bug 7f46a1a), and a refused
/// write whose only teardown was one untried inline call.
async fn a_handle_lands_only_before_the_run_ends(db: &dyn Db) {
    let run = RunId("iv-handle".into());
    let teardown = |name: &str| OutboxMessage {
        id: OutboxId(0),
        run: run.clone(),
        kind: CANCEL_SERVICES.to_string(),
        payload: serde_json::json!({ "services": true, "take": 1, "name": name }),
        idempotency_key: format!("iv-handle:{name}"),
        at: Timestamp(5),
    };
    seed_settled(db, &run).await;
    db.record_transition(&run, RunStatus::Failed, RunStatus::Running)
        .await
        .unwrap();
    for name in ["early", "failed", "late"] {
        db.create_run_service(None, &run, 1, name, Timestamp(0))
            .await
            .unwrap();
    }
    db.set_run_service(None, &run, 1, "failed", ServiceStatus::Failed, None)
        .await
        .unwrap();
    assert!(!db
        .record_service_handle(None, &run, 1, "failed", "h-failed", &teardown("failed"))
        .await
        .unwrap());
    assert!(db
        .record_service_handle(None, &run, 1, "early", "h-early", &teardown("early"))
        .await
        .unwrap());
    let guard = guard_of(db, &run).await;
    db.commit_run_transition(None, &run, &guard, RunStatus::Cancelled, &[], &[])
        .await
        .unwrap();
    assert!(!db
        .record_service_handle(None, &run, 1, "late", "h-late", &teardown("late"))
        .await
        .unwrap());
    let rows: Vec<(String, ServiceStatus, Option<String>)> = db
        .run_services(&run)
        .await
        .unwrap()
        .into_iter()
        .filter(|s| s.name != "db")
        .map(|s| (s.name, s.status, s.handle))
        .collect();
    assert_eq!(
        rows,
        vec![
            (
                "early".into(),
                ServiceStatus::TornDown,
                Some("h-early".into())
            ),
            (
                "failed".into(),
                ServiceStatus::Failed,
                Some("h-failed".into())
            ),
            (
                "late".into(),
                ServiceStatus::TornDown,
                Some("h-late".into())
            ),
        ]
    );
    let mut owed: Vec<String> = db
        .claim_outbox("peek", Some(CANCEL_SERVICES), 100, 0)
        .await
        .unwrap()
        .into_iter()
        .filter(|m| m.run == run)
        .filter_map(|m| m.payload["name"].as_str().map(str::to_string))
        .collect();
    owed.sort();
    assert_eq!(owed, ["failed", "late"]);
}

contract_test!(
    handle_lands_only_before_the_run_ends,
    a_handle_lands_only_before_the_run_ends
);

/// The commit that moves a Run into a terminal status gives a services
/// teardown intent that names no Take (a dead-letter that could not read
/// the Run's services) the newest Take of the Run's services in that same
/// commit, and leaves one that names its Take as it is.
/// Kills: a drain that worked the Take out later from the Run's
/// intervention count, which a Retry also changes, and left the ended
/// Take's units running (git-bug 9e01721).
async fn an_ending_names_the_newest_take_its_teardown_stops(db: &dyn Db) {
    let run = RunId("iv-ending-take".into());
    db.create_run(&run, 1, 1, Timestamp(0)).await.unwrap();
    db.record_transition(&run, RunStatus::Pending, RunStatus::Running)
        .await
        .unwrap();
    for take in [1, 2] {
        db.create_run_service(None, &run, take, "db", Timestamp(0))
            .await
            .unwrap();
    }
    let intent = |key: &str, payload: serde_json::Value| OutboxMessage {
        id: OutboxId(0),
        run: run.clone(),
        kind: CANCEL_SERVICES.to_string(),
        payload,
        idempotency_key: format!("iv-ending-take:{key}"),
        at: Timestamp(5),
    };
    let guard = guard_of(db, &run).await;
    db.commit_intervention(
        None,
        &RunIntervention {
            run: run.clone(),
            guard,
            at: Timestamp(5),
            writes: vec![InterventionWrite::Run {
                to: RunStatus::DeadLettered,
                events: vec![],
                outbox: vec![
                    intent(
                        "unread",
                        serde_json::json!({ "services": true, "ended_rearm_seq": 1 }),
                    ),
                    intent(
                        "named",
                        serde_json::json!({ "services": true, "through_take": 1 }),
                    ),
                ],
            }],
        },
    )
    .await
    .unwrap();
    let mut through: Vec<(String, Option<i64>)> = db
        .claim_outbox("peek", Some(CANCEL_SERVICES), 100, 0)
        .await
        .unwrap()
        .into_iter()
        .filter(|m| m.run == run)
        .map(|m| (m.idempotency_key, m.payload["through_take"].as_i64()))
        .collect();
    through.sort();
    assert_eq!(
        through,
        [
            ("iv-ending-take:named".to_string(), Some(1)),
            ("iv-ending-take:unread".to_string(), Some(2)),
        ]
    );
}

contract_test!(
    ending_names_the_newest_take_its_teardown_stops,
    an_ending_names_the_newest_take_its_teardown_stops
);
