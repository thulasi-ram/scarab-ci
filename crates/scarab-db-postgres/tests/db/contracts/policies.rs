//! `PolicyStore` parity contract (ADR-0075 §9, §11): one suite, run against
//! the in-memory fake (`scarab_testkit::InMemoryPolicies`, always) and the
//! Postgres adapter (a throwaway database per test, skipping cleanly when
//! `SCARAB_TEST_DATABASE_URL` is unset — see `common`). The style of
//! `contracts/db/`.

use crate::common::migrated_db;
use scarab_db_postgres::PostgresDb;
use scarab_policy::decision::{PolicyOutcome, PolicyResult};
use scarab_policy::evaluate::{evaluate, MatchContext};
use scarab_policy::ir::{compile, Level};
use scarab_policy::policy::{Checkpoint, Mode, Policy};
use scarab_policy::run_create::{self, TriggerKind};
use scarab_policy::store::{
    DecisionCursor, DecisionFilter, DecisionRecord, NewPolicy, PolicyChange, PolicyDecisionCounts,
    PolicyScope, PolicyStore, PolicyStoreError,
};
use scarab_testkit::InMemoryPolicies;
use serde_json::json;

macro_rules! contract_test {
    ($name:ident, $contract:ident) => {
        mod $name {
            use super::*;

            #[tokio::test]
            async fn in_memory() {
                $contract(&InMemoryPolicies::new()).await;
            }

            #[tokio::test]
            async fn postgres() {
                let Some(tdb) = migrated_db().await else {
                    eprintln!("skipping: SCARAB_TEST_DATABASE_URL unset");
                    return;
                };
                let db = PostgresDb::with_pool(tdb.pool.clone());
                db.migrate().await.unwrap();
                $contract(&db).await;
                tdb.cleanup().await;
            }
        }
    };
}

contract_test!(versions_and_optimistic_concurrency, versions_and_occ);
contract_test!(names_are_unique_among_live_policies, unique_names);
contract_test!(effective_is_org_then_project, effective_policies);
contract_test!(decisions_round_trip_and_page, decisions);
contract_test!(names_order_bytewise_in_both_stores, bytewise_name_order);
contract_test!(decision_log_filters_and_counts, filters_and_counts);
contract_test!(yaml_sources_are_kept_per_version, yaml_sources);
contract_test!(
    names_are_unique_across_spellings_of_a_project,
    names_across_spellings
);

/// A server from before migration 0120 updates a Policy's body and leaves
/// its stored YAML: that YAML no longer describes the Policy and is not
/// read back.
#[tokio::test]
async fn a_source_left_stale_by_an_older_server_is_not_read_back() {
    let Some(tdb) = migrated_db().await else {
        eprintln!("skipping: SCARAB_TEST_DATABASE_URL unset");
        return;
    };
    let db = PostgresDb::with_pool(tdb.pool.clone());
    db.migrate().await.unwrap();
    let v1 = body("libs", "run.create", "pipeline.deploy");
    let mut first = new("p1", org("acme"), v1);
    first.source = Some("# why\nname: libs\n".into());
    db.create(&first).await.unwrap();
    // What an older server's update writes: body and hash, not the source.
    let v2 = body("libs", "run.create", "!pipeline.deploy");
    sqlx::query("UPDATE policies SET body = $2, content_hash = $3, version = 2 WHERE id = $1")
        .bind("p1")
        .bind(serde_json::to_value(&v2).unwrap())
        .bind(v2.content_hash())
        .execute(&tdb.pool)
        .await
        .unwrap();
    let got = db.get("p1").await.unwrap().unwrap();
    assert_eq!((got.body, got.source), (v2, None));
    tdb.cleanup().await;
}

fn body(name: &str, checkpoint: &str, when: &str) -> Policy {
    Policy::from_json(json!({
        "name": name,
        "checkpoint": checkpoint,
        "rules": [{ "when": when, "effect": "deny", "message": format!("{name} denies") }]
    }))
    .unwrap()
}

fn org(o: &str) -> PolicyScope {
    PolicyScope::Org { org: o.into() }
}

fn project(o: &str, p: &str) -> PolicyScope {
    PolicyScope::Project {
        org: o.into(),
        project: p.into(),
    }
}

fn new(id: &str, scope: PolicyScope, body: Policy) -> NewPolicy {
    NewPolicy {
        id: id.into(),
        scope,
        body,
        author: "user:amy".into(),
        reason: "first".into(),
        at: 1_000,
        source: None,
        step_up_ref: None,
    }
}

fn change(at: i64, step_up: Option<&str>) -> PolicyChange {
    PolicyChange {
        author: "user:bob".into(),
        reason: format!("change at {at}"),
        step_up_ref: step_up.map(str::to_string),
        at,
    }
}

async fn versions_and_occ(s: &dyn PolicyStore) {
    let v1 = body("libs", "run.create", "pipeline.deploy");
    let created = s.create(&new("p1", org("acme"), v1.clone())).await.unwrap();
    assert_eq!(created.version, 1);
    assert_eq!(created.content_hash, v1.content_hash());
    assert_eq!((created.created_at, created.updated_at), (1_000, 1_000));
    assert!(!created.deleted);
    assert_eq!(s.get("p1").await.unwrap(), Some(created.clone()));

    let v2 = body("libs", "run.create", "!pipeline.deploy");
    let updated = s
        .update("p1", 1, &v2, None, &change(2_000, None))
        .await
        .unwrap();
    assert_eq!(updated.version, 2);
    assert_eq!(updated.body, v2);
    assert_eq!(updated.created_at, 1_000);
    assert_eq!(updated.updated_at, 2_000);

    // A writer that read version 1 lost the race.
    assert_eq!(
        s.update("p1", 1, &v1, None, &change(3_000, None)).await,
        Err(PolicyStoreError::Conflict)
    );
    assert_eq!(
        s.delete("p1", 1, &change(3_000, None)).await,
        Err(PolicyStoreError::Conflict)
    );
    assert_eq!(s.get("p1").await.unwrap().unwrap().version, 2);

    let deleted = s
        .delete("p1", 2, &change(4_000, Some("stepup-1")))
        .await
        .unwrap();
    assert!(deleted.deleted);
    assert_eq!(deleted.version, 3);
    assert_eq!(deleted.body, v2, "a delete keeps the last body");
    assert_eq!(s.get("p1").await.unwrap(), Some(deleted));
    assert!(s.list(&org("acme")).await.unwrap().is_empty());
    assert_eq!(
        s.update("p1", 3, &v1, None, &change(5_000, None)).await,
        Err(PolicyStoreError::NotFound)
    );
    assert_eq!(
        s.update("nope", 1, &v1, None, &change(5_000, None)).await,
        Err(PolicyStoreError::NotFound)
    );
    assert_eq!(s.get("nope").await.unwrap(), None);

    let history = s.versions("p1").await.unwrap();
    let summary: Vec<_> = history
        .iter()
        .map(|v| {
            (
                v.version,
                v.author.as_str(),
                v.deleted,
                v.step_up_ref.as_deref(),
                v.at,
            )
        })
        .collect();
    assert_eq!(
        summary,
        [
            (1, "user:amy", false, None, 1_000),
            (2, "user:bob", false, None, 2_000),
            (3, "user:bob", true, Some("stepup-1"), 4_000),
        ]
    );
    assert_eq!(history[0].body, v1);
    assert_eq!(history[0].reason, "first");
    assert_eq!(s.version("p1", 2).await.unwrap().unwrap().body, v2);
    assert_eq!(s.version("p1", 9).await.unwrap(), None);
    assert!(s.versions("nope").await.unwrap().is_empty());
}

async fn yaml_sources(s: &dyn PolicyStore) {
    let v1 = body("libs", "run.create", "pipeline.deploy");
    let yaml1 = "# who may deploy\nname: libs\n";
    let mut first = new("p1", org("acme"), v1.clone());
    first.source = Some(yaml1.into());
    first.step_up_ref = Some("su-0".into());
    let created = s.create(&first).await.unwrap();
    assert_eq!(created.source.as_deref(), Some(yaml1));
    assert_eq!(s.get("p1").await.unwrap(), Some(created));
    assert_eq!(
        s.list(&org("acme")).await.unwrap()[0].source.as_deref(),
        Some(yaml1)
    );

    // A comment-only change: same body, other source.
    let yaml2 = "# who may deploy, and why\nname: libs\n";
    let updated = s
        .update("p1", 1, &v1, Some(yaml2), &change(2_000, None))
        .await
        .unwrap();
    assert_eq!(updated.source.as_deref(), Some(yaml2));
    // A JSON save stores none.
    let v3 = body("libs", "run.create", "!pipeline.deploy");
    let updated = s
        .update("p1", 2, &v3, None, &change(3_000, None))
        .await
        .unwrap();
    assert_eq!(updated.source, None);
    let updated = s
        .update("p1", 3, &v1, Some(yaml1), &change(4_000, None))
        .await
        .unwrap();
    assert_eq!(updated.source.as_deref(), Some(yaml1));
    // A delete keeps the last source, as it keeps the last body.
    let deleted = s.delete("p1", 4, &change(5_000, None)).await.unwrap();
    assert_eq!(deleted.source.as_deref(), Some(yaml1));

    let history: Vec<_> = s
        .versions("p1")
        .await
        .unwrap()
        .into_iter()
        .map(|v| (v.version, v.source, v.step_up_ref))
        .collect();
    assert_eq!(
        history,
        [
            (1, Some(yaml1.to_string()), Some("su-0".to_string())),
            (2, Some(yaml2.to_string()), None),
            (3, None, None),
            (4, Some(yaml1.to_string()), None),
            (5, Some(yaml1.to_string()), None),
        ]
    );
    assert_eq!(
        s.version("p1", 2).await.unwrap().unwrap().source.as_deref(),
        Some(yaml2)
    );
}

async fn unique_names(s: &dyn PolicyStore) {
    let a = body("a", "run.create", "true");
    s.create(&new("p1", org("acme"), a.clone())).await.unwrap();
    assert_eq!(
        s.create(&new("p2", org("acme"), a.clone())).await,
        Err(PolicyStoreError::NameTaken("a".into()))
    );
    // Another scope, another org: the same name is free.
    s.create(&new("p3", project("acme", "api"), a.clone()))
        .await
        .unwrap();
    s.create(&new("p4", org("other"), a.clone())).await.unwrap();
    assert_eq!(
        s.create(&new("p5", project("acme", "api"), a.clone()))
            .await,
        Err(PolicyStoreError::NameTaken("a".into()))
    );

    // Renaming onto a live name is refused; the Policy is unchanged.
    let b = body("b", "run.create", "true");
    s.create(&new("p6", org("acme"), b.clone())).await.unwrap();
    assert_eq!(
        s.update("p6", 1, &a, None, &change(2_000, None)).await,
        Err(PolicyStoreError::NameTaken("a".into()))
    );
    assert_eq!(s.get("p6").await.unwrap().unwrap().body, b);

    // A deleted Policy's name can be used again.
    s.delete("p1", 1, &change(3_000, None)).await.unwrap();
    s.create(&new("p7", org("acme"), a.clone())).await.unwrap();
    let names: Vec<_> = s
        .list(&org("acme"))
        .await
        .unwrap()
        .into_iter()
        .map(|p| (p.id, p.name))
        .collect();
    assert_eq!(
        names,
        [("p7".into(), "a".into()), ("p6".into(), "b".into())]
    );
}

/// A Project's Policies are read by its name ignoring ASCII case (flow
/// audit B16), so one Project holds one set of names whatever spelling a
/// Policy was stored under: `a` at `web-api` refuses `a` at `Web-API`, by
/// create and by rename. An edit that keeps the name is not refused by a
/// row stored under another spelling before this check (two such rows
/// can exist from before).
/// Kills: the exact `(org, project, name)` unique index alone.
async fn names_across_spellings(s: &dyn PolicyStore) {
    let a = body("a", "run.create", "true");
    s.create(&new("p1", project("acme", "web-api"), a.clone()))
        .await
        .unwrap();
    assert_eq!(
        s.create(&new("p2", project("acme", "Web-API"), a.clone()))
            .await,
        Err(PolicyStoreError::NameTaken("a".into()))
    );
    let b = body("b", "run.create", "true");
    s.create(&new("p3", project("acme", "WEB-api"), b.clone()))
        .await
        .unwrap();
    assert_eq!(
        s.update("p3", 1, &a, None, &change(2_000, None)).await,
        Err(PolicyStoreError::NameTaken("a".into()))
    );
    // Keeping its own name, an edit passes.
    let mut a2 = a.clone();
    a2.mode = Mode::Audit;
    s.update("p1", 1, &a2, None, &change(3_000, None))
        .await
        .unwrap();
}

/// Both stores order names by their bytes, not by a database collation
/// (under en_US, `a-x` sorts before `B-x` and `-` is ignored): the order of
/// a decision's results and deny messages is the same in both.
async fn bytewise_name_order(s: &dyn PolicyStore) {
    for (id, name) in [
        ("p1", "a-x"),
        ("p2", "B-x"),
        ("p3", "ab"),
        ("p4", "a_x"),
        ("p5", "a.x"),
    ] {
        s.create(&new(id, org("acme"), body(name, "run.create", "true")))
            .await
            .unwrap();
    }
    let names = |v: Vec<scarab_policy::store::StoredPolicy>| -> Vec<String> {
        v.into_iter().map(|p| p.name).collect()
    };
    let bytewise = ["B-x", "a-x", "a.x", "a_x", "ab"];
    assert_eq!(
        names(
            s.effective("acme", None, Checkpoint::RunCreate)
                .await
                .unwrap()
        ),
        bytewise
    );
    assert_eq!(names(s.list(&org("acme")).await.unwrap()), bytewise);
}

async fn effective_policies(s: &dyn PolicyStore) {
    s.create(&new("o-z", org("acme"), body("z", "run.create", "true")))
        .await
        .unwrap();
    s.create(&new("o-a", org("acme"), body("a", "run.create", "true")))
        .await
        .unwrap();
    s.create(&new("o-step", org("acme"), body("s", "step.admit", "true")))
        .await
        .unwrap();
    s.create(&new(
        "p-api",
        project("acme", "api"),
        body("b", "run.create", "true"),
    ))
    .await
    .unwrap();
    s.create(&new(
        "p-web",
        project("acme", "web"),
        body("c", "run.create", "true"),
    ))
    .await
    .unwrap();
    s.create(&new("other", org("other"), body("d", "run.create", "true")))
        .await
        .unwrap();
    s.create(&new("gone", org("acme"), body("e", "run.create", "true")))
        .await
        .unwrap();
    s.delete("gone", 1, &change(2_000, None)).await.unwrap();

    let ids = |v: Vec<scarab_policy::store::StoredPolicy>| -> Vec<String> {
        v.into_iter().map(|p| p.id).collect()
    };
    assert_eq!(
        ids(s
            .effective("acme", Some("api"), Checkpoint::RunCreate)
            .await
            .unwrap()),
        ["o-a", "o-z", "p-api"]
    );
    // The Project is matched ignoring ASCII case (flow audit B16): a Run of
    // `API` is held to the Policies written for `api`.
    assert_eq!(
        ids(s
            .effective("acme", Some("API"), Checkpoint::RunCreate)
            .await
            .unwrap()),
        ["o-a", "o-z", "p-api"]
    );
    assert_eq!(
        ids(s
            .effective("acme", None, Checkpoint::RunCreate)
            .await
            .unwrap()),
        ["o-a", "o-z"]
    );
    assert_eq!(
        ids(s
            .effective("acme", Some("api"), Checkpoint::StepAdmit)
            .await
            .unwrap()),
        ["o-step"]
    );
    assert_eq!(
        ids(s.list(&project("acme", "web")).await.unwrap()),
        ["p-web"]
    );
    assert_eq!(
        ids(s.list(&project("acme", "WEB")).await.unwrap()),
        ["p-web"],
        "listed for any spelling of the Project, as `effective` reads it"
    );
    // Every live Policy of the org at any level: the Org's by name, then each
    // Project's (what an Environment duplicate checks).
    assert_eq!(
        ids(s.list_in_org("acme").await.unwrap()),
        ["o-a", "o-step", "o-z", "p-api", "p-web"]
    );
    assert_eq!(ids(s.list_in_org("other").await.unwrap()), ["other"]);
}

fn record(id: &str, run: Option<&str>, at: i64, deny: bool) -> DecisionRecord {
    let p = body("libs", "run.create", "pipeline.deploy");
    let ir = compile(&p, Level::Org).unwrap().with_identity("p1", 1);
    let input = json!({
        "org": { "name": "acme" }, "project": { "name": "api" },
        "trigger": { "kind": "push", "fork": false },
        "pipeline": { "name": "ci", "deploy": deny },
        "steps": [], "gates": [], "time": "2026-10-29T10:00:00Z"
    });
    let ctx = MatchContext {
        project: "api".into(),
        environment: None,
        trigger_kind: TriggerKind::Push,
    };
    let decision = evaluate(
        Checkpoint::RunCreate,
        run_create::SCHEMA_VERSION,
        &input,
        &ctx,
        &[ir],
    );
    assert_eq!(decision.is_denied(), deny);
    DecisionRecord {
        id: id.into(),
        org: "acme".into(),
        project: Some("api".into()),
        run_id: run.map(str::to_string),
        step_id: None,
        attempt: None,
        decision,
        at,
    }
}

async fn decisions(s: &dyn PolicyStore) {
    let allowed = record("d1", Some("run-1"), 1_000, false);
    let refused = record("d2", None, 2_000, true);
    let later = record("d3", Some("run-1"), 3_000, false);
    let same_ms = record("d4", Some("run-2"), 3_000, false);
    for r in [&allowed, &refused, &later, &same_ms] {
        assert_eq!(s.record_decision(r).await.unwrap(), r.id);
    }
    assert_eq!(
        s.record_decision(&allowed).await,
        Err(PolicyStoreError::Conflict),
        "an id is recorded once"
    );

    assert_eq!(
        s.decisions_for_run("run-1").await.unwrap(),
        [allowed.clone(), later.clone()]
    );
    assert!(s.decisions_for_run("run-9").await.unwrap().is_empty());
    assert_eq!(s.decision("d2").await.unwrap(), Some(refused.clone()));
    assert_eq!(s.decision("d9").await.unwrap(), None);

    // The org log: newest first, ties by id, paged by cursor.
    let page = s.org_decisions("acme", 0, None).await.unwrap();
    assert_eq!(
        page,
        [
            same_ms.clone(),
            later.clone(),
            refused.clone(),
            allowed.clone()
        ]
    );
    assert_eq!(page[2].decision.messages(), ["libs denies"]);
    let first = s.org_decisions("acme", 2, None).await.unwrap();
    assert_eq!(first, [same_ms.clone(), later.clone()]);
    let cursor = DecisionCursor {
        at: first[1].at,
        id: first[1].id.clone(),
    };
    assert_eq!(
        s.org_decisions("acme", 2, Some(&cursor)).await.unwrap(),
        [refused, allowed]
    );
    assert!(s.org_decisions("other", 0, None).await.unwrap().is_empty());

    // step.admit: one decision per Attempt.
    let admit = |id: &str, attempt: u32| {
        let mut r = record(id, Some("run-1"), 4_000, false);
        r.decision.checkpoint = Checkpoint::StepAdmit;
        r.step_id = Some("deploy".into());
        r.attempt = Some(attempt);
        r
    };
    s.record_decision(&admit("a1", 1)).await.unwrap();
    s.record_decision(&admit("a2", 2)).await.unwrap();
    assert_eq!(
        s.record_decision(&admit("a3", 1)).await,
        Err(PolicyStoreError::Conflict)
    );
    let run1 = s.decisions_for_run("run-1").await.unwrap();
    assert_eq!(run1.len(), 4);
    assert_eq!(run1[2], admit("a1", 1));
}

/// An audit-mode Policy `p2`'s result.
fn audit_result(outcome: PolicyOutcome) -> PolicyResult {
    PolicyResult {
        policy_id: "p2".into(),
        version: 1,
        name: "watch".into(),
        level: Level::Org,
        mode: Mode::Audit,
        outcome,
        before_approval: None,
    }
}

fn counts(policy_id: &str, matched: u64, denied: u64, would_deny: u64) -> PolicyDecisionCounts {
    PolicyDecisionCounts {
        policy_id: policy_id.into(),
        matched,
        denied,
        would_deny,
    }
}

/// The decision log's filters (checkpoint, a Policy's result, a time) and
/// the per-Policy counts read the same decisions in both stores, and the
/// counts call a failed rule a deny when enforced and a would-deny in audit.
async fn filters_and_counts(s: &dyn PolicyStore) {
    // p1 (enforced) passes `a` and `d` and denies `b`; at `c`, a step.admit
    // decision, p1 does not match and p2 (audit) fails; at `d` p2 would deny.
    let a = record("f1", Some("run-1"), 1_000, false);
    let b = record("f2", None, 2_000, true);
    let mut c = record("f3", Some("run-2"), 3_000, false);
    c.decision.checkpoint = Checkpoint::StepAdmit;
    c.step_id = Some("deploy".into());
    c.attempt = Some(1);
    c.decision.results[0].outcome = PolicyOutcome::NotMatched;
    c.decision.results.push(audit_result(PolicyOutcome::Error {
        message: "boom".into(),
    }));
    let mut d = record("f4", Some("run-3"), 4_000, false);
    d.decision
        .results
        .push(audit_result(PolicyOutcome::WouldDeny {
            messages: vec!["watch".into()],
        }));
    let mut elsewhere = record("g1", None, 4_500, true);
    elsewhere.org = "other".into();
    for r in [&a, &b, &c, &d, &elsewhere] {
        s.record_decision(r).await.unwrap();
    }

    let read = |f: DecisionFilter, limit: usize, before: Option<DecisionCursor>| async move {
        s.filtered_org_decisions("acme", limit, before.as_ref(), &f)
            .await
            .unwrap()
            .into_iter()
            .map(|d| d.id)
            .collect::<Vec<_>>()
    };
    assert_eq!(
        read(DecisionFilter::default(), 0, None).await,
        ["f4", "f3", "f2", "f1"]
    );
    let at = |c: Checkpoint| DecisionFilter {
        checkpoint: Some(c),
        ..DecisionFilter::default()
    };
    assert_eq!(read(at(Checkpoint::StepAdmit), 0, None).await, ["f3"]);
    assert_eq!(
        read(at(Checkpoint::RunCreate), 0, None).await,
        ["f4", "f2", "f1"]
    );
    assert!(read(at(Checkpoint::GateResolve), 0, None).await.is_empty());
    // A result for the Policy, matched or not.
    let of = |id: &str| DecisionFilter {
        policy_id: Some(id.into()),
        ..DecisionFilter::default()
    };
    assert_eq!(read(of("p2"), 0, None).await, ["f4", "f3"]);
    assert_eq!(read(of("p1"), 0, None).await, ["f4", "f3", "f2", "f1"]);
    assert!(read(of("p9"), 0, None).await.is_empty());
    let since = DecisionFilter {
        since: Some(2_000),
        ..DecisionFilter::default()
    };
    assert_eq!(read(since, 0, None).await, ["f4", "f3", "f2"]);
    let both = DecisionFilter {
        checkpoint: Some(Checkpoint::RunCreate),
        since: Some(2_000),
        ..DecisionFilter::default()
    };
    assert_eq!(read(both.clone(), 0, None).await, ["f4", "f2"]);
    // A page holds `limit` of the selected decisions, and the cursor goes on.
    assert_eq!(read(both.clone(), 1, None).await, ["f4"]);
    let after_f4 = DecisionCursor {
        at: 4_000,
        id: "f4".into(),
    };
    assert_eq!(read(both, 1, Some(after_f4)).await, ["f2"]);
    // Another org's decision is never read.
    assert!(s
        .filtered_org_decisions("other", 0, None, &of("p2"))
        .await
        .unwrap()
        .is_empty());

    assert_eq!(
        s.org_decision_counts("acme", 0).await.unwrap(),
        [counts("p1", 3, 1, 0), counts("p2", 2, 0, 2)]
    );
    assert_eq!(
        s.org_decision_counts("acme", 3_000).await.unwrap(),
        [counts("p1", 1, 0, 0), counts("p2", 2, 0, 2)]
    );
    assert!(s
        .org_decision_counts("acme", 5_000)
        .await
        .unwrap()
        .is_empty());
    assert_eq!(
        s.org_decision_counts("other", 0).await.unwrap(),
        [counts("p1", 1, 1, 0)]
    );
}
