//! `prunable_log_runs` and `prunable_artifact_runs`: which Runs are due when
//! their retention profiles have different periods.

use super::*;
use scarab_engine::ports::RetentionPeriods;

const DAY: i64 = 24 * 60 * 60 * 1000;

/// A server clock that never decides: the store's own says less.
const AHEAD: Timestamp = Timestamp(i64::MAX);

fn now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64
}

/// Attempt `attempt` publishes `report`.
async fn publish(db: &dyn Db, run: &RunId, attempt: &str) {
    let report = scarab_engine::ArtifactMeta {
        name: "report".into(),
        size: 1,
        content_type: "text/plain".into(),
        object_key: format!("report-of-{attempt}"),
    };
    let (step, attempt) = (StepId("s".into()), AttemptId(attempt.into()));
    db.put_artifacts(run, &step, &attempt, true, &[report], Timestamp(0))
        .await
        .unwrap();
}

/// A Run made just now that names `profile`, with a log and an artifact.
async fn seed(db: &dyn Db, id: &str, profile: Option<&str>, ends: bool) {
    let (run, step, attempt) = (RunId(id.into()), StepId("s".into()), AttemptId("a1".into()));
    db.create_run(&run, 1, 1, Timestamp(now())).await.unwrap();
    let mut ir = serde_json::json!({ "steps": [] });
    if let Some(profile) = profile {
        ir["retention_profile"] = profile.into();
    }
    db.store_run_ir(&run, &ir).await.unwrap();
    scarab_testkit::seed_log_row(db, &run, &step, &attempt, "log", 1).await;
    publish(db, &run, "a1").await;
    db.record_transition(&run, RunStatus::Pending, RunStatus::Running)
        .await
        .unwrap();
    if ends {
        db.record_transition(&run, RunStatus::Running, RunStatus::Succeeded)
            .await
            .unwrap();
    }
}

fn periods(default_ms: i64, short: i64, long: i64) -> RetentionPeriods {
    RetentionPeriods {
        default_ms,
        by_profile: vec![("short".into(), short), ("long".into(), long)],
    }
}

/// The ids of the Runs whose logs are due, which must be those whose artifacts are.
async fn due(db: &dyn Db, now: Timestamp, periods: &RetentionPeriods, limit: u32) -> Vec<String> {
    let mut logs = db.prunable_log_runs(now, periods, limit).await.unwrap();
    let mut artifacts = db
        .prunable_artifact_runs(now, periods, limit)
        .await
        .unwrap();
    logs.sort_by(|a, b| a.0.cmp(&b.0));
    artifacts.sort_by(|a, b| a.0.cmp(&b.0));
    assert_eq!(logs, artifacts);
    logs.into_iter().map(|run| run.0).collect()
}

/// All Runs ended just now, so one is due when its period is 0 and not when it
/// is a day. Those with the long period come first.
/// Kills: one period for every Run; a search that starts at the default period and
/// misses a shorter one, or takes all that are past it and so a longer one; a
/// profile that is no longer in the file, whose Runs are kept for good; a batch chosen
/// before the profile is read, which Runs with a long period fill for good; a Run that
/// has not ended; a server clock that jumped ahead, or that of Postgres.
async fn each_run_is_due_by_its_own_period(db: &dyn Db) {
    seed(db, "long-1", Some("long"), true).await;
    seed(db, "long-2", Some("long"), true).await;
    seed(db, "gone", Some("not-in-the-file"), true).await;
    seed(db, "none", None, true).await;
    seed(db, "short", Some("short"), true).await;
    seed(db, "live", Some("short"), false).await;

    for (periods, runs) in [
        (periods(DAY, 0, DAY), vec!["short"]),
        (periods(DAY, 0, 2 * DAY), vec!["short"]),
        (periods(0, 0, DAY), vec!["gone", "none", "short"]),
        (periods(0, DAY, DAY), vec!["gone", "none"]),
        (
            RetentionPeriods::flat(0),
            vec!["gone", "long-1", "long-2", "none", "short"],
        ),
        (RetentionPeriods::flat(DAY), vec![]),
    ] {
        assert_eq!(due(db, AHEAD, &periods, 100).await, runs, "{periods:?}");
    }
    assert_eq!(due(db, AHEAD, &periods(DAY, 0, DAY), 1).await, ["short"]);
    let behind = Timestamp(now() - DAY);
    assert!(due(db, behind, &RetentionPeriods::flat(0), 100)
        .await
        .is_empty());
}

contract_test!(
    retention_periods_by_profile,
    each_run_is_due_by_its_own_period
);

/// A Rerun reopens a Run just after the sweep listed its artifacts, and publishes one
/// of the same name. The listed one goes and the new one stays, and so does the log,
/// which the sweep had not come to.
/// Kills: a delete of all artifacts that the Run has by then; a delete that trusts
/// the list of due Runs, in either class.
async fn a_reopened_run_keeps_what_was_not_listed(db: &dyn Db) {
    seed(db, "r", Some("short"), true).await;
    let (run, periods) = (RunId("r".into()), periods(DAY, 0, DAY));
    let listed = db.artifacts_due(&run, AHEAD, &periods).await.unwrap();
    let listed = listed.expect("the Run is due");
    assert_eq!(
        (listed.profile.as_deref(), listed.kept_ms),
        (Some("short"), 0)
    );
    assert_eq!(listed.object_keys, ["report-of-a1"]);

    db.record_transition(&run, RunStatus::Succeeded, RunStatus::Running)
        .await
        .unwrap();
    publish(db, &run, "a2").await;
    db.delete_artifacts_of_run(&run, &listed.object_keys)
        .await
        .unwrap();
    let left = db.artifacts_of_run(&run).await.unwrap();
    let left: Vec<&str> = left.iter().map(|a| a.attempt.0.as_str()).collect();
    assert_eq!(left, ["a2"]);

    let again = db.artifacts_due(&run, AHEAD, &periods).await.unwrap();
    assert_eq!(again, None);
    let logs = db.prune_log_run(&run, AHEAD, &periods).await.unwrap();
    assert_eq!(logs, None);
    let (step, attempt) = (StepId("s".into()), AttemptId("a1".into()));
    let log = db.log_chunks(&run, &step, &attempt).await.unwrap();
    assert_eq!(log.len(), 1);
}

contract_test!(
    retention_reopened_run,
    a_reopened_run_keeps_what_was_not_listed
);
