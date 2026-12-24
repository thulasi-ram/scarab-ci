//! What expiry tells the engine about the snapshot it deletes: the Step's root
//! is gone, so a Rerun runs its producer again.

use scarab_db_postgres::PostgresDb;
use scarab_engine::stores::*;
use scarab_engine::{plan_rerun, AttemptId, RunId, StepId, Timestamp};

use crate::depot::workspaced::tests::expiry::{expire_now, expiry_drain, expiry_ttls, seed_run};
use crate::depot::workspaced::tests::DepotHarness;
use crate::exec::retention::CasSnapshots;

fn step(id: &str) -> StepId {
    StepId(id.into())
}

/// A Run `build → test` that ended an hour ago. The Attempt `a1` of `build`
/// made a drain, whose root is answered here, and `test` one of its own,
/// without a drain record.
async fn old_run(h: &DepotHarness, db: &PostgresDb, id: &str, identity: Option<&str>) -> String {
    let run = RunId(id.into());
    db.create_run(&run, 1, 1, Timestamp(0)).await.expect("run");
    for (name, needs) in [("build", vec![]), ("test", vec![step("build")])] {
        db.create_step_run(&run, &step(name), None, &needs, Timestamp(0))
            .await
            .expect("step");
    }
    let fence = expiry_drain(h, id, id).await;
    let root: String =
        sqlx::query_scalar("SELECT record->>'root' FROM depot_drain_records WHERE fence_key = $1")
            .bind(&fence)
            .fetch_one(&h.state.db)
            .await
            .expect("the drain's root");
    evidence(h, db, &run, "build", "a1", &root, identity).await;
    evidence(h, db, &run, "test", "a1", &root, identity).await;
    seed_run(&h.state.db, id, "succeeded", 3600, false).await;
    root
}

/// The Attempt made `root`, and its Step's evidence is now that.
async fn evidence(
    h: &DepotHarness,
    db: &PostgresDb,
    run: &RunId,
    name: &str,
    attempt: &str,
    root: &str,
    identity: Option<&str>,
) {
    sqlx::query(
        "INSERT INTO attempts (run_id, step_id, attempt_id, started_at) VALUES ($1, $2, $3, 0)",
    )
    .bind(&run.0)
    .bind(name)
    .bind(attempt)
    .execute(&h.state.db)
    .await
    .expect("attempt");
    db.set_step_output(run, &step(name), &AttemptId(attempt.into()), root, identity)
        .await
        .expect("the output");
}

/// The Attempt whose packs expire loses its root, and so does its Step while
/// its evidence is still that Attempt's. The identity stays, which is how the
/// engine knows that there was a workspace. Another Step with the same root
/// and a later Attempt keep theirs: their packs did not go.
///
/// Mutations killed: no mark; every row with the same root; a Step whose
/// evidence is a later Attempt's.
#[tokio::test]
async fn expiry_marks_the_steps_snapshot_gone() {
    let Some(h) = DepotHarness::start().await else {
        return;
    };
    let db = PostgresDb::with_pool(h.state.db.clone());
    let root = old_run(&h, &db, "once", Some("id")).await;
    old_run(&h, &db, "again", Some("id")).await;
    let (once, again) = (RunId("once".into()), RunId("again".into()));
    evidence(&h, &db, &again, "build", "a2", "later", Some("id-2")).await;

    assert_eq!(expire_now(&h.state.db, &expiry_ttls()).await, 2);
    let of_step = |run: RunId, name: &'static str| {
        let db = &db;
        async move { db.step_output(&run, &step(name)).await.expect("read") }
    };
    let of_attempt = |run: RunId, attempt: &'static str| {
        let db = &db;
        async move {
            db.attempt_output(&run, &step("build"), &AttemptId(attempt.into()))
                .await
                .expect("read")
        }
    };
    assert_eq!(of_step(once.clone(), "build").await, None);
    assert_eq!(of_attempt(once.clone(), "a1").await, None);
    let identity = db.step_output_identity(&once, &step("build")).await;
    assert_eq!(identity.expect("read").as_deref(), Some("id"));
    assert_eq!(of_step(once, "test").await, Some(root));

    assert_eq!(of_attempt(again.clone(), "a1").await, None);
    assert_eq!(of_attempt(again.clone(), "a2").await, Some("later".into()));
    assert_eq!(of_step(again, "build").await, Some("later".into()));
}

/// A later Attempt that made no output moves the Step's evidence to itself with
/// its results, and the Step still shows the first Attempt's root. That root
/// goes with the first Attempt's packs. A Step whose later Attempt made the same
/// root keeps it: that Attempt's packs are there.
///
/// Mutations killed: the Step is matched by its evidence (the first Step keeps a
/// root that is gone); by the root alone (the second loses one that is not).
#[tokio::test]
async fn the_steps_root_goes_with_the_attempt_that_made_it() {
    let Some(h) = DepotHarness::start().await else {
        return;
    };
    let db = PostgresDb::with_pool(h.state.db.clone());
    let build = step("build");
    old_run(&h, &db, "results", Some("id")).await;
    let results = RunId("results".into());
    sqlx::query(
        "INSERT INTO attempts (run_id, step_id, attempt_id, started_at) \
         VALUES ('results', 'build', 'a2', 0)",
    )
    .execute(&h.state.db)
    .await
    .expect("a second attempt");
    db.set_step_results(
        &results,
        &build,
        &AttemptId("a2".into()),
        &Default::default(),
    )
    .await
    .expect("its results");
    let root = old_run(&h, &db, "same", Some("id")).await;
    let same = RunId("same".into());
    evidence(&h, &db, &same, "build", "a2", &root, Some("id")).await;

    assert_eq!(expire_now(&h.state.db, &expiry_ttls()).await, 2);
    assert_eq!(db.step_output(&results, &build).await.expect("read"), None);
    let kept = db.step_output(&same, &build).await.expect("read");
    assert_eq!(kept, Some(root));
}

/// A row from before identities keeps its root. Without a root and without an
/// identity it would read as "made no workspace", and a Step that needs it
/// would start on an empty directory.
///
/// Mutation killed: the mark without its condition on the identity.
#[tokio::test]
async fn a_step_without_an_identity_keeps_its_root() {
    let Some(h) = DepotHarness::start().await else {
        return;
    };
    let db = PostgresDb::with_pool(h.state.db.clone());
    let root = old_run(&h, &db, "old", None).await;
    assert_eq!(expire_now(&h.state.db, &expiry_ttls()).await, 1);
    let run = RunId("old".into());
    let left = db.step_output(&run, &step("build")).await.expect("read");
    assert_eq!(left, Some(root.clone()));
    let left = db
        .attempt_output(&run, &step("build"), &AttemptId("a1".into()))
        .await
        .expect("read");
    assert_eq!(left, Some(root));
}

/// After expiry the root's tree is still in the warm tier, so the check on the
/// store says it is there. The Rerun of `test` runs `build` again all the same,
/// and does not fail on the files that are gone.
///
/// Mutation killed: no mark (the plan has `test` alone, and the Step fails at
/// its fetch at every Rerun).
#[tokio::test]
async fn a_rerun_after_expiry_widens_while_the_root_is_still_warm() {
    let Some(h) = DepotHarness::start().await else {
        return;
    };
    let db = PostgresDb::with_pool(h.state.db.clone());
    let root = old_run(&h, &db, "rerun", Some("id")).await;
    let run = RunId("rerun".into());
    let oracle = CasSnapshots(h.state.cas.clone());
    let target = step("test");

    let before = plan_rerun(&db, Some(&oracle), &run, &target)
        .await
        .expect("a plan");
    assert_eq!(before.invalidated, [step("test")]);

    assert_eq!(expire_now(&h.state.db, &expiry_ttls()).await, 1);
    assert!(
        scarab_engine::WorkspaceSnapshots::snapshot_present(&oracle, &root).await,
        "the root is still warm"
    );
    let after = plan_rerun(&db, Some(&oracle), &run, &target)
        .await
        .expect("a plan");
    assert_eq!(after.widened, [step("build")]);
    assert_eq!(after.expired.len(), 1, "{:?}", after.expired);
}
