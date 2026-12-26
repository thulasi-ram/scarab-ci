//! `RunStore::status_claims` (git-bug 899d10e): the Runs whose status may be
//! the one a commit shows, the last started or rerun first. Each contract
//! runs against both stores.

use super::*;
use scarab_engine::{
    fail_run_creation, DeliveryPipeline, DeliveryRunClaim, InterventionWrite, OutcomeWrite,
    ProjectCommit, RunIntervention, StatusClaim, REFUSAL_STATUS,
};
use scarab_forge::{ForgeConnection, ForgeConnectionStore, ForgeIdRead, ForgeKind, RepoRef};

const SHA: &str = "abc123";

/// The commit a refused Run was for. A Run's own repository is that of its row.
const WEB: ProjectCommit<'_> = ProjectCommit {
    org: "acme",
    project: "web",
    sha: SHA,
};

fn rid(id: &str) -> RunId {
    RunId(id.into())
}

/// What creation writes about `run` once its row is there.
async fn describe(db: &dyn Db, run: &str, repo: &str, sha: &str) {
    let run = rid(run);
    let (org, project) = repo.split_once('/').unwrap();
    db.set_run_tenant(&run, org, project).await.unwrap();
    db.set_run_origin(&run, "push", None, None, Some(sha), None, None, None)
        .await
        .unwrap();
    db.set_run_pipeline(&run, "ci").await.unwrap();
}

/// A Run of `repo` on `sha`, created at `at`.
async fn seed(db: &dyn Db, run: &str, repo: &str, sha: &str, at: i64) {
    db.create_run(&rid(run), 1, 1, Timestamp(at)).await.unwrap();
    describe(db, run, repo, sha).await;
}

/// The claims on `SHA` as a status message of `run` finds them.
async fn claims(db: &dyn Db, run: &str) -> Vec<(String, i64)> {
    db.status_claims(&rid(run), WEB, None, 10)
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
        seed(db, run, "acme/web", sha, at).await;
    }
    assert_eq!(
        claims(db, "r1").await,
        listed(&[("r3", 20), ("r2", 20), ("r1", 10)])
    );

    let mut found: Vec<StatusClaim> = Vec::new();
    loop {
        let page = db
            .status_claims(&rid("r1"), WEB, found.last(), 1)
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
    seed(db, "r1", "acme/web", SHA, 10).await;
    let begun = db
        .begin_delivery_run_creation(&rid("r2"), 1, 1, &claim(None, 20))
        .await
        .unwrap();
    assert_eq!(begun, OutcomeWrite::Written);
    describe(db, "r2", "acme/web", SHA).await;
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
    describe(db, "r3", "acme/web", SHA).await;
    assert_eq!(claims(db, "r2").await, listed(&[("r1", 10)]));
    assert!(db.finish_run_creation(&rid("r3")).await.unwrap());
    assert_eq!(claims(db, "r2").await, listed(&[("r3", 30), ("r1", 10)]));
}
contract_test!(
    run_claims_once_its_creation_ended,
    a_run_claims_once_its_creation_ended
);

/// Two repositories can hold one commit (a fork, a mirror): their Runs do not
/// compete, also when they are on two forges that gave them one id. Runs of
/// one Project do, though the older one was created before the repository's id
/// was recorded; and so do Runs of one repository under two names in its org
/// (it was renamed).
/// Kills: Runs matched by the commit alone; the id required on both sides; the
/// id trusted across forges.
async fn only_runs_of_one_repository_compete<D: Db + ForgeConnectionStore>(db: &D) {
    seed(db, "no-id", "acme/web", SHA, 10).await;
    for (org, repos) in [
        ("acme", vec![("web", 7), ("site", 7), ("mirror", 8)]),
        ("other", vec![("web", 7)]),
    ] {
        db.put_connection(&ForgeConnection {
            id: org.into(),
            kind: ForgeKind::Forgejo,
            base_url: format!("https://{org}.example"),
            credential_ref: format!("{org}-token"),
            org: Some(org.into()),
            installation_id: None,
            account_id: None,
            account_login: None,
        })
        .await
        .unwrap();
        for (name, id) in repos {
            let repo = RepoRef {
                owner: org.into(),
                name: name.into(),
            };
            db.upsert_repo_binding(org, &repo, org, name).await.unwrap();
            db.record_repo_forge_id(org, &repo, id, ForgeIdRead::AtStart)
                .await
                .unwrap();
        }
    }
    seed(db, "web", "acme/web", SHA, 20).await;
    seed(db, "renamed", "acme/site", SHA, 30).await;
    seed(db, "mirror", "acme/mirror", SHA, 40).await;
    seed(db, "elsewhere", "other/web", SHA, 50).await;

    assert_eq!(
        claims(db, "web").await,
        listed(&[("renamed", 30), ("web", 20), ("no-id", 10)])
    );
    assert_eq!(
        claims(db, "no-id").await,
        listed(&[("web", 20), ("no-id", 10)])
    );
    assert_eq!(claims(db, "mirror").await, listed(&[("mirror", 40)]));
    assert_eq!(claims(db, "elsewhere").await, listed(&[("elsewhere", 50)]));
    // A refused Run has no row: the Runs of the repository it was for.
    assert_eq!(
        claims(db, "refused").await,
        listed(&[("renamed", 30), ("web", 20), ("no-id", 10)])
    );
    // And its message is found under each name of that repository.
    let mut refusal = msg(&rid("refused"), REFUSAL_STATUS, "refused");
    refusal.payload = serde_json::json!({
        "repo": { "owner": "acme", "name": "site" }, "sha": SHA, "context": "scarab/ci",
    });
    db.enqueue_outbox(&refusal).await.unwrap();
    for (org, project, found) in [
        ("acme", "site", 1),
        ("acme", "web", 1),
        ("acme", "mirror", 0),
        ("acme", "unbound", 0),
        ("other", "web", 0),
    ] {
        let commit = ProjectCommit {
            org,
            project,
            sha: SHA,
        };
        let refusals = db.newest_refusal_statuses(commit, "scarab/ci").await;
        assert_eq!(refusals.unwrap().len(), found, "{org}/{project}");
    }
}
contract_test!(
    only_the_runs_of_one_repository_compete,
    only_runs_of_one_repository_compete
);

/// A refusal is found by its commit and status name after it was posted too,
/// the newest of the repository's own code and the newest of a fork's. One an
/// older server wrote does not say whose code it is, and counts as own code.
/// Kills: a refusal lost once its message is dispatched; an older one found; a
/// fork's that hides the own-code one; one of another repository, commit, name
/// or kind.
async fn the_newest_refusal_of_each_code_is_found(db: &dyn Db) {
    let refuse = |key: &'static str, at: i64, fork: Option<bool>, change: (&str, &str)| {
        let mut payload = serde_json::json!({
            "repo": { "owner": "acme", "name": "web" },
            "sha": SHA,
            "context": "scarab/ci",
        });
        if let Some(fork) = fork {
            payload["fork"] = fork.into();
        }
        if !change.0.is_empty() {
            *payload.pointer_mut(change.0).unwrap() = change.1.into();
        }
        OutboxMessage {
            payload,
            at: Timestamp(at),
            ..msg(&rid(key), REFUSAL_STATUS, key)
        }
    };
    let found = || async {
        let mut found: Vec<String> = db
            .newest_refusal_statuses(WEB, "scarab/ci")
            .await
            .unwrap()
            .into_iter()
            .map(|m| m.idempotency_key)
            .collect();
        found.sort();
        found
    };
    for other in [
        refuse("org", 90, Some(false), ("/repo/owner", "other")),
        refuse("project", 90, Some(false), ("/repo/name", "site")),
        refuse("commit", 90, Some(false), ("/sha", "def456")),
        refuse("name", 90, Some(false), ("/context", "scarab/ci (tag)")),
        OutboxMessage {
            kind: "run_status_changed".into(),
            ..refuse("kind", 90, Some(false), ("", ""))
        },
    ] {
        db.enqueue_outbox(&other).await.unwrap();
    }
    assert!(found().await.is_empty());

    for refusal in [
        refuse("fork-new", 40, Some(true), ("", "")),
        refuse("own-new", 30, None, ("", "")),
        refuse("own-old", 20, Some(false), ("", "")),
        refuse("fork-old", 10, Some(true), ("", "")),
    ] {
        db.enqueue_outbox(&refusal).await.unwrap();
    }
    assert_eq!(found().await, ["fork-new", "own-new"]);
    let claimed = db
        .claim_outbox("drainer", Some(REFUSAL_STATUS), 100, 60_000)
        .await
        .unwrap();
    for m in &claimed {
        db.mark_dispatched(m.id).await.unwrap();
    }
    assert_eq!(found().await, ["fork-new", "own-new"]);
}
contract_test!(
    newest_refusal_of_each_code,
    the_newest_refusal_of_each_code_is_found
);
