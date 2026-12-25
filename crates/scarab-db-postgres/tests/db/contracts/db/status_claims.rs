//! `RunStore::status_claims` (git-bug 899d10e): the Runs whose status may be
//! the one a commit shows, the last started or rerun first. Each contract
//! runs against both stores.

use super::*;
use scarab_engine::{
    fail_run_creation, DeliveryPipeline, DeliveryRunClaim, EventKind, EventPayload,
    InterventionWrite, OutcomeWrite, RunIntervention, StatusClaim, EVENT_VERSION,
};
use scarab_forge::{ForgeConnection, ForgeConnectionStore, ForgeIdRead, ForgeKind, RepoRef};

const SHA: &str = "abc123";

fn rid(id: &str) -> RunId {
    RunId(id.into())
}

/// What creation writes about `run` once its row is there.
async fn describe(db: &dyn Db, run: &str, project: &str, sha: &str) {
    let run = rid(run);
    db.set_run_tenant(&run, "acme", project).await.unwrap();
    db.set_run_origin(&run, "push", None, None, Some(sha), None, None, None)
        .await
        .unwrap();
    db.set_run_pipeline(&run, "ci").await.unwrap();
}

/// A Run of `acme/<project>` on `sha`, created at `at`.
async fn seed(db: &dyn Db, run: &str, project: &str, sha: &str, at: i64) {
    db.create_run(&rid(run), 1, 1, Timestamp(at)).await.unwrap();
    describe(db, run, project, sha).await;
}

/// The claims on `SHA` as a status message of `run` finds them.
async fn claims(db: &dyn Db, run: &str) -> Vec<(String, i64)> {
    db.status_claims(&rid(run), SHA, None, 10)
        .await
        .unwrap()
        .into_iter()
        .map(|c| (c.run.0, c.at.0))
        .collect()
}

fn listed(claims: &[(&str, i64)]) -> Vec<(String, i64)> {
    claims.iter().map(|(r, at)| (r.to_string(), *at)).collect()
}

async fn intervene(db: &dyn Db, run: &str, at: i64, writes: Vec<InterventionWrite>) {
    let run = rid(run);
    let guard = db.run_guard(&run).await.unwrap().unwrap();
    db.commit_intervention(
        None,
        &RunIntervention {
            run,
            guard,
            at: Timestamp(at),
            writes,
        },
    )
    .await
    .unwrap();
}

/// A Run claims at its creation, and again with a `ClaimStatusName`, whose
/// message is enqueued. A cancel, which is an intervention too, claims
/// nothing. A page goes on after the last claim of the one before, also
/// between two claims of one time.
/// Kills: the newest Run by creation alone; a claim taken for every
/// intervention; the message lost; a page that skips or repeats a Run.
async fn a_run_claims_at_its_creation_and_at_each_claim_written(db: &dyn Db) {
    for (run, sha, at) in [
        ("r1", SHA, 10),
        ("r2", SHA, 20),
        ("r3", SHA, 20),
        ("r4", "other", 30),
    ] {
        seed(db, run, "web", sha, at).await;
    }
    assert_eq!(
        claims(db, "r1").await,
        listed(&[("r3", 20), ("r2", 20), ("r1", 10)])
    );

    let mut found: Vec<StatusClaim> = Vec::new();
    loop {
        let page = db
            .status_claims(&rid("r1"), SHA, found.last(), 1)
            .await
            .unwrap();
        if page.is_empty() {
            break;
        }
        found.extend(page);
    }
    let paged: Vec<&str> = found.iter().map(|c| c.run.0.as_str()).collect();
    assert_eq!(paged, ["r3", "r2", "r1"]);
    assert_eq!(found[0].pipeline.as_deref(), Some("ci"));

    intervene(
        db,
        "r2",
        40,
        vec![InterventionWrite::Run {
            to: RunStatus::Cancelled,
            events: vec![],
            outbox: vec![],
        }],
    )
    .await;
    let message = msg(&rid("r1"), "run_status_changed", "claim-1");
    intervene(
        db,
        "r1",
        50,
        vec![InterventionWrite::ClaimStatusName(message)],
    )
    .await;
    assert_eq!(
        claims(db, "r2").await,
        listed(&[("r1", 50), ("r3", 20), ("r2", 20)])
    );
    assert!(db.outbox_key_pending("claim-1").await.unwrap());
}
contract_test!(
    run_claims_at_its_creation_and_at_each_claim_written,
    a_run_claims_at_its_creation_and_at_each_claim_written
);

/// A Run rerun by a server that did not store the claim counts from its last
/// request in the journal, and a later claim that is stored wins over it.
/// Kills: such a Run back at its creation time after an upgrade.
async fn a_claim_that_was_not_stored_is_read_from_the_journal(db: &dyn Db) {
    seed(db, "r1", "web", SHA, 10).await;
    seed(db, "r2", "web", SHA, 20).await;
    for at in [30, 40] {
        let request = EventPayload::RunRerunRequested {
            target: StepId("build".into()),
            invalidated: vec![StepId("build".into())],
            by: None,
            widened: vec![],
            via: None,
        };
        db.append_event(&EventKind {
            version: EVENT_VERSION,
            run: rid("r1"),
            kind: request,
            at: Timestamp(at),
        })
        .await
        .unwrap();
        intervene(db, "r1", at, vec![]).await;
    }
    assert_eq!(claims(db, "r2").await, listed(&[("r1", 40), ("r2", 20)]));

    let message = msg(&rid("r1"), "run_status_changed", "claim-2");
    intervene(
        db,
        "r1",
        50,
        vec![InterventionWrite::ClaimStatusName(message)],
    )
    .await;
    assert_eq!(claims(db, "r2").await, listed(&[("r1", 50), ("r2", 20)]));
}
contract_test!(
    claim_that_was_not_stored_is_read_from_the_journal,
    a_claim_that_was_not_stored_is_read_from_the_journal
);

/// A Run claims once its creation ended, well or not; one a redelivery
/// replaced claims nothing, not even for its own message.
/// Kills: a half-written Run taking the name; a failed one never having it;
/// the `failure` of a replaced Run on a commit whose new Run passes.
async fn a_run_claims_once_its_creation_ended(db: &dyn Db) {
    let claim = |replaces: Option<RunId>, at: i64| DeliveryRunClaim {
        key: DeliveryPipeline {
            connection_id: "acme-conn".into(),
            delivery_id: "d1".into(),
            pipeline: ".scarab/ci.yaml".into(),
            forge: "github".into(),
        },
        replaces,
        at: Timestamp(at),
        arrived_at: Timestamp(at),
    };
    seed(db, "r1", "web", SHA, 10).await;
    let begun = db
        .begin_delivery_run_creation(&rid("r2"), 1, 1, &claim(None, 20))
        .await
        .unwrap();
    assert_eq!(begun, OutcomeWrite::Written);
    describe(db, "r2", "web", SHA).await;
    assert_eq!(claims(db, "r1").await, listed(&[("r1", 10)]));

    fail_run_creation(db, &rid("r2"), "no room".into(), Timestamp(25))
        .await
        .unwrap();
    assert_eq!(claims(db, "r1").await, listed(&[("r2", 20), ("r1", 10)]));

    let begun = db
        .begin_delivery_run_creation(&rid("r3"), 1, 1, &claim(Some(rid("r2")), 30))
        .await
        .unwrap();
    assert_eq!(begun, OutcomeWrite::Written);
    describe(db, "r3", "web", SHA).await;
    assert_eq!(claims(db, "r2").await, listed(&[("r1", 10)]));
    assert!(db.finish_run_creation(&rid("r3")).await.unwrap());
    assert_eq!(claims(db, "r2").await, listed(&[("r3", 30), ("r1", 10)]));
}
contract_test!(
    run_claims_once_its_creation_ended,
    a_run_claims_once_its_creation_ended
);

/// Two repositories can hold one commit (a fork, a mirror): their Runs do not
/// compete. Runs of one Project do, though the older one was created before
/// the repository's id was recorded; and so do Runs of one repository under
/// two names (it was renamed).
/// Kills: Runs matched by the commit alone; the id required on both sides.
async fn only_runs_of_one_repository_compete<D: Db + ForgeConnectionStore>(db: &D) {
    db.put_connection(&ForgeConnection {
        id: "fj".into(),
        kind: ForgeKind::Forgejo,
        base_url: "https://forgejo.example".into(),
        credential_ref: "fj-token".into(),
        org: Some("acme".into()),
        installation_id: None,
        account_id: None,
        account_login: None,
    })
    .await
    .unwrap();
    seed(db, "no-id", "web", SHA, 10).await;
    for (name, id) in [("web", 7), ("site", 7), ("mirror", 8)] {
        let repo = RepoRef {
            owner: "acme".into(),
            name: name.into(),
        };
        db.upsert_repo_binding("fj", &repo, "acme", name)
            .await
            .unwrap();
        db.record_repo_forge_id("fj", &repo, id, ForgeIdRead::AtStart)
            .await
            .unwrap();
    }
    seed(db, "web", "web", SHA, 20).await;
    seed(db, "renamed", "site", SHA, 30).await;
    seed(db, "mirror", "mirror", SHA, 40).await;

    assert_eq!(
        claims(db, "web").await,
        listed(&[("renamed", 30), ("web", 20), ("no-id", 10)])
    );
    assert_eq!(
        claims(db, "no-id").await,
        listed(&[("web", 20), ("no-id", 10)])
    );
    assert_eq!(claims(db, "mirror").await, listed(&[("mirror", 40)]));
}
contract_test!(
    only_the_runs_of_one_repository_compete,
    only_runs_of_one_repository_compete
);
