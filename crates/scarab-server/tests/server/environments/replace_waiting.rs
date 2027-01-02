//! `replace-waiting` (ADR-0092) over Run creation against *real* Postgres
//! with its own governance store: a governed deploy Run keeps the policy
//! (where `cancel-in-progress` is held as `queue`), its commit point is the
//! Environment approval gate and the Steps that use the Environment's
//! authority, and a newer Run of the group may replace it until the
//! Environment refuses.
//!
//! Skips cleanly when `SCARAB_TEST_DATABASE_URL` is unset.

use scarab_db_postgres::PostgresDb;
use scarab_engine::stores::*;
use scarab_engine::{ConcurrencyPolicy, RunId, StepId};
use scarab_forge::{Event, RepoRef};
use scarab_project::{
    ApprovalGateRules, EnvironmentGovernanceChange, EnvironmentGovernanceStore,
    EnvironmentProjectEligibility, EnvironmentProtectionRules, NewEnvironmentProjectEligibility,
    OrgEnvironment, OrgEnvironmentStore, ReplaceWaitingRuns,
};
use scarab_server::{trigger_run_from_event, AdmissionPorts};
use scarab_testkit::{FakeClock, FakeForge};

use crate::common::migrated_db;

const PIPELINE: &str = "on: { push: {} }\nenvironment: prod\n\
    concurrency: { group: deploy, policy: replace-waiting }\n\
    steps:\n  - { id: plan, image: tofu }\n  \
    - { id: apply, image: tofu, needs: [plan], deploy: true }";

const UNGOVERNED: &str = "on: { push: {}, pull_request: {} }\n\
    concurrency: { group: deploy, policy: replace-waiting }\n\
    steps:\n  - { id: apply, image: tofu, deploy: true }";

fn fork_pull_request() -> Event {
    Event::PullRequest {
        actor: "mallory".into(),
        actor_id: String::new(),
        repo: RepoRef {
            owner: "acme".into(),
            name: "web".into(),
        },
        number: 7,
        head: "sha456".into(),
        title: "a change".into(),
        base: "main".into(),
        head_branch: "feature".into(),
        fork: true,
    }
}

fn push() -> Event {
    Event::Push {
        actor: "octocat".into(),
        actor_id: String::new(),
        repo: RepoRef {
            owner: "acme".into(),
            name: "web".into(),
        },
        r#ref: "refs/heads/main".into(),
        after: "sha123".into(),
        message: "ship it".into(),
        before: String::new(),
        changed_paths: Default::default(),
    }
}

/// `prod` in `acme`, every Project eligible, approver `amy`, newer Runs
/// replacing waiting ones as `replace`.
async fn set_prod(pg: &PostgresDb, replace: ReplaceWaitingRuns, at: i64) {
    pg.change_environment_governance(
        EnvironmentGovernanceChange::Baseline {
            org: "acme",
            environment: "prod",
            rules: &EnvironmentProtectionRules {
                approvers: vec!["amy".into()],
                approval_gate: ApprovalGateRules {
                    replace_waiting_runs: replace,
                    ..Default::default()
                },
                ..Default::default()
            },
            expected: None,
        },
        "seed",
        at,
        None,
    )
    .await
    .unwrap();
}

async fn trigger(pg: &PostgresDb, forge: &FakeForge, clock: &FakeClock) -> RunId {
    clock.advance(1_000);
    trigger_run_from_event(
        forge,
        pg,
        clock,
        AdmissionPorts::governance(Some(pg)),
        &push(),
    )
    .await
    .expect("trigger")
    .pop()
    .expect("one run")
}

#[tokio::test]
async fn a_governed_deploy_run_is_replaceable_until_its_environment_refuses() {
    let Some(tdb) = migrated_db().await else {
        return;
    };
    let pg = PostgresDb::with_pool(tdb.pool.clone());
    pg.migrate().await.unwrap();
    pg.put_org_environment(&OrgEnvironment {
        id: scarab_testkit::environment_id_for("acme", "prod"),
        org: "acme".into(),
        name: "prod".into(),
        display_name: None,
        description: String::new(),
        protection: Default::default(),
        eligibility: Default::default(),
        created_at: 1,
        updated_at: 1,
        updated_by: "seed".into(),
    })
    .await
    .unwrap();
    pg.change_environment_governance(
        EnvironmentGovernanceChange::Eligibility {
            org: "acme",
            environment: "prod",
            eligibility: &NewEnvironmentProjectEligibility::parse(
                EnvironmentProjectEligibility::AllProjects,
            )
            .unwrap(),
            expected: None,
        },
        "seed",
        2,
        None,
    )
    .await
    .unwrap();
    set_prod(&pg, ReplaceWaitingRuns::Allow, 3).await;

    let forge = FakeForge::new().with_file(".scarab/deploy.yaml", PIPELINE);
    let clock = FakeClock::new(1_000);
    let older = trigger(&pg, &forge, &clock).await;
    let newer = trigger(&pg, &forge, &clock).await;

    assert_eq!(
        pg.run_concurrency(&older).await.unwrap().unwrap().1,
        ConcurrencyPolicy::ReplaceWaiting,
        "a governed deploy Run keeps replace-waiting"
    );
    assert_eq!(
        pg.run_commit_points(&older).await.unwrap(),
        Some(vec![
            StepId("environment-approval".into()),
            StepId("apply".into())
        ]),
        "the gate the Environment added and the deploy Step"
    );
    assert_eq!(
        pg.replaceable_by(&newer).await.unwrap(),
        vec![older.clone()]
    );

    // A newer Run in the group that `prod` did not admit replaces nothing
    // of it: here a pipeline with no `environment:`, then a fork pull
    // request, whose `replace-waiting` is held as `queue`.
    let ungoverned = FakeForge::new().with_file(".scarab/deploy.yaml", UNGOVERNED);
    let outsider = trigger(&pg, &ungoverned, &clock).await;
    assert_eq!(
        pg.run_concurrency(&outsider).await.unwrap().unwrap().1,
        ConcurrencyPolicy::ReplaceWaiting
    );
    assert!(
        pg.replaceable_by(&outsider).await.unwrap().is_empty(),
        "a Run with no Environment never replaces one prod governs"
    );
    clock.advance(1_000);
    let fork = trigger_run_from_event(
        &ungoverned,
        &pg,
        &clock,
        AdmissionPorts::governance(Some(&pg)),
        &fork_pull_request(),
    )
    .await
    .expect("trigger")
    .pop()
    .expect("one run");
    assert_eq!(
        pg.run_concurrency(&fork).await.unwrap().unwrap().1,
        ConcurrencyPolicy::Queue,
        "fork code never holds replace-waiting"
    );

    set_prod(&pg, ReplaceWaitingRuns::Refuse, 4).await;
    assert!(
        pg.replaceable_by(&newer).await.unwrap().is_empty(),
        "the Environment refuses it"
    );
    tdb.cleanup().await;
}
