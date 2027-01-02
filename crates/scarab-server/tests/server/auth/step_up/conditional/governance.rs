//! Environment governance writes need a step-up only when they loosen.
//! They run on a *real* Postgres store (`migrated_db`; skipped without
//! `SCARAB_TEST_DATABASE_URL`), including the optimistic check that turns a
//! change committed between the handler's read and its write into a 409.

use scarab_project::EnvironmentGovernanceChange;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use async_trait::async_trait;
use axum::http::StatusCode;
use serde_json::{json, Value};

use crate::common::migrated_db;
use scarab_db_postgres::PostgresDb;
use scarab_project::{
    DeployGovernance, EnvironmentGovernanceStore, EnvironmentProjectEligibility,
    EnvironmentProjectOverlay, EnvironmentProjectPrivilegeGrant, EnvironmentProjectRecord,
    EnvironmentProtectionRules, ImageGrant, NewEnvironmentProjectEligibility, OrgEnvironment,
    OrgEnvironmentError, OrgEnvironmentStore,
};

use crate::step_up_harness::*;

use super::{assert_ok, rules, signed_in_admin, strings};

const PROD: &str = "/v1/orgs/acme/environments/prod";
const DIGEST_A: &str = "sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const DIGEST_B: &str = "sha256:bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

#[track_caller]
fn assert_refused_for(status: StatusCode, body: &Value, op: &str, change: &str) {
    assert_step_up(status, body, "window");
    assert_eq!(body["op"], op, "{body}");
    let changes: Vec<&str> = body["summary"]["changes"]
        .as_array()
        .unwrap_or_else(|| panic!("summary.changes: {body}"))
        .iter()
        .map(|c| c.as_str().unwrap())
        .collect();
    assert!(
        changes.iter().any(|c| c.contains(change)),
        "the human confirms what loosens — want `{change}` in {changes:?}"
    );
}

struct Governed {
    h: Harness,
    pg: Arc<PostgresDb>,
    tdb: crate::common::TestDb,
}

/// The PluginInstallations the sources name: the store refuses a source
/// naming no installation in its Org (c-min F1). Rows, not an install.
async fn install_named(pool: &sqlx::PgPool) {
    for statement in [
        "INSERT INTO plugin_installation_names (org, name, installation_id, installed_at)
         SELECT 'acme', n, substr(md5('acme/' || n), 1, 10), 0
         FROM unnest(ARRAY['argocd', 'argocd-eu']) AS n",
        "INSERT INTO plugin_installations
             (org, name, id, plugin, image, manifest, manifest_sha256, state, approved_by,
              approved_at)
         SELECT org, name, installation_id, 'argocd', 'test@sha256:0', '{}', '0', 'enabled',
                'amy', 0
         FROM plugin_installation_names",
    ] {
        sqlx::query(statement).execute(pool).await.unwrap();
    }
}

/// An enforcing harness over real Postgres governance, with `prod` in
/// `acme` (permissive baseline, every Project eligible). `governance` wraps
/// the store the governance writes go through (the race test's hook).
async fn governed_with(
    governance: impl FnOnce(Arc<PostgresDb>) -> Arc<dyn EnvironmentGovernanceStore>,
) -> Option<Governed> {
    let tdb = migrated_db().await?;
    let pg = Arc::new(PostgresDb::with_pool(tdb.pool.clone()));
    pg.migrate().await.unwrap();
    install_named(&tdb.pool).await;
    pg.put_org_environment(&environment("prod")).await.unwrap();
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
        0,
        None,
    )
    .await
    .unwrap();
    let gov = governance(pg.clone());
    let pg_envs = pg.clone();
    let h = harness_with(move |st| {
        st.with_org_environments(pg_envs)
            .with_environment_governance(gov)
    });
    Some(Governed { h, pg, tdb })
}

async fn governed() -> Option<Governed> {
    governed_with(|pg| pg).await
}

fn environment(name: &str) -> OrgEnvironment {
    OrgEnvironment {
        id: scarab_testkit::environment_id_for("acme", name),
        org: "acme".into(),
        name: name.into(),
        display_name: None,
        description: String::new(),
        protection: Default::default(),
        eligibility: Default::default(),
        created_at: 0,
        updated_at: 0,
        updated_by: "seed".into(),
    }
}

async fn seed_protection(pg: &PostgresDb, r: EnvironmentProtectionRules) {
    pg.change_environment_governance(
        EnvironmentGovernanceChange::Baseline {
            org: "acme",
            environment: "prod",
            rules: &r,
            expected: None,
        },
        "seed",
        0,
        None,
    )
    .await
    .unwrap();
}

async fn stored_protection(pg: &PostgresDb) -> EnvironmentProtectionRules {
    pg.get_org_environment("acme", "prod")
        .await
        .unwrap()
        .unwrap()
        .protection
}

/// The records of baseline writes that Postgres took with them, oldest first.
async fn recorded_baselines(pg: &PostgresDb) -> Vec<scarab_identity::SecurityEvent> {
    let completed = scarab_identity::SecurityEventFilter {
        kinds: vec!["op.completed".into()],
        limit: 100,
        ..Default::default()
    };
    let mut events = scarab_identity::OrgSecurityEventLog::list(pg, &completed)
        .await
        .unwrap();
    events.reverse();
    events
}

/// E1 on the baseline: dropping an approver, widening the refs (to a glob
/// the old list does not cover, or to "any ref") needs a step-up; adding an
/// approver or narrowing the refs does not. Each write leaves one record of
/// what it changed, a refused one and one that changes nothing none.
#[tokio::test]
async fn protection_loosening_needs_a_step_up_and_tightening_does_not() {
    let Some(g) = governed().await else { return };
    let (h, pg) = (&g.h, &g.pg);
    let (s, mut soft) = signed_in_admin(h).await;
    let uri = format!("{PROD}/protection");
    let put = |body: Value| h.cookie("PUT", &uri, Some(body), &s);

    // Remove an approver → 403, and nothing was written.
    seed_protection(pg, rules(&["amy", "bob"], &[])).await;
    let (st, b) = put(json!({ "approvers": ["amy"] })).await;
    assert_refused_for(
        st,
        &b,
        "environment.protection.put",
        "removes approver `bob`",
    );
    assert_eq!(
        stored_protection(pg).await.approvers,
        strings(&["amy", "bob"])
    );

    // Add one → 200 with no confirmation.
    let (st, b) = put(json!({ "approvers": ["amy", "bob", "carol"] })).await;
    assert_ok(st, &b);
    assert_eq!(
        stored_protection(pg).await.approvers,
        strings(&["amy", "bob", "carol"])
    );
    let recorded = recorded_baselines(pg).await;
    assert_eq!(recorded.len(), 1, "the refused write left none");
    assert_eq!(
        recorded[0].op.as_deref(),
        Some("environment.protection.put")
    );
    assert_eq!(recorded[0].org.as_deref(), Some("acme"));
    assert_eq!(recorded[0].confirmation_id, None, "nobody confirmed it");
    let changed = recorded[0].detail["changed"].as_object().unwrap();
    assert_eq!(changed.keys().collect::<Vec<_>>(), ["approvers"]);

    // `main` → `refs/heads/*` widens → 403.
    seed_protection(pg, rules(&[], &["main"])).await;
    let (st, b) = put(json!({ "allowed_refs": ["refs/heads/*"] })).await;
    assert_refused_for(st, &b, "environment.protection.put", "widens allowed refs");

    // Clearing a restricted list allows any ref → 403.
    let (st, b) = put(json!({ "allowed_refs": [] })).await;
    assert_refused_for(st, &b, "environment.protection.put", "allows any ref");
    assert_eq!(stored_protection(pg).await.allowed_refs, strings(&["main"]));

    // `*` → `main` narrows → 200.
    seed_protection(pg, rules(&[], &["*"])).await;
    let (st, b) = put(json!({ "allowed_refs": ["main"] })).await;
    assert_ok(st, &b);
    assert_eq!(stored_protection(pg).await.allowed_refs, strings(&["main"]));

    // Writing exactly what is stored loosens nothing: exempt, 200 (and the
    // guard's "conditional handler never decided" tripwire stays quiet).
    // Nothing is written, so the page does not name someone the log does not.
    let before = pg.get_org_environment("acme", "prod").await.unwrap();
    h.clock.advance(60_000);
    let (st, b) = put(json!({ "allowed_refs": ["main"] })).await;
    assert_ok(st, &b);
    let after = pg.get_org_environment("acme", "prod").await.unwrap();
    assert_eq!(after, before);
    assert_eq!(recorded_baselines(pg).await.len(), 2, "`*` → `main` only");

    // With a window open, the loosening goes through.
    seed_protection(pg, rules(&["amy", "bob"], &["main"])).await;
    h.open_window(&s, &mut soft).await;
    let (st, b) = put(json!({ "approvers": ["amy"] })).await;
    assert_ok(st, &b);
    assert_eq!(stored_protection(pg).await.approvers, strings(&["amy"]));
    assert!(stored_protection(pg).await.allowed_refs.is_empty());
    // The operation's authorisation names the loosening it confirmed.
    let authorised = h.events_of("op.authorised");
    let last = authorised.last().expect("op.authorised recorded");
    assert_eq!(last.op.as_deref(), Some("environment.protection.put"));
    assert!(
        last.detail.to_string().contains("removes approver `bob`"),
        "{}",
        last.detail
    );
    // The change's own record links the same confirmation.
    let recorded = recorded_baselines(pg).await;
    assert_eq!(recorded.len(), 3);
    assert!(recorded[2].confirmation_id.is_some());
    assert_eq!(recorded[2].confirmation_id, last.confirmation_id);

    g.tdb.cleanup().await;
}

/// The Environment approval gate's settings (ADR-0078 §3) on the baseline:
/// fewer required approvals, a longer maximum approval age, and a removed or
/// longer expiry on the added gate each loosen; switching the missing-gate
/// mode between `refuse` and `add` does not (both keep the authority behind
/// an approval). What is stored reads back through `GET …/protection`.
#[tokio::test]
async fn approval_gate_setting_loosenings_need_a_step_up_and_mode_does_not() {
    let Some(g) = governed().await else { return };
    let (h, pg) = (&g.h, &g.pg);
    let (s, mut soft) = signed_in_admin(h).await;
    let uri = format!("{PROD}/protection");
    let put = |body: Value| h.cookie("PUT", &uri, Some(body), &s);
    let strict = || {
        json!({
            "approvers": ["amy", "bob"],
            "approval_gate": {
                "missing_gate_mode": "refuse",
                "added_gate_expiry_s": 600,
                "required_approvals": 2,
                "max_approval_age_s": 3600,
                "replace_waiting_runs": "refuse",
                "self_approval": "refuse",
                "unknown_starter": "two_approvals",
            },
        })
    };
    let with = |k: &str, v: Value| {
        let mut b = strict();
        b["approval_gate"][k] = v;
        b
    };

    // Seeding the strict settings tightens everything: no step-up.
    seed_protection(pg, rules(&["amy", "bob"], &[])).await;
    let (st, b) = put(strict()).await;
    assert_ok(st, &b);
    let (st, b) = h.cookie("GET", &uri, None, &s).await;
    assert_eq!(st, StatusCode::OK, "{b}");
    assert_eq!(
        b["approval_gate"],
        json!({
            "missing_gate_mode": "refuse",
            "added_gate_expiry_s": 600,
            "required_approvals": 2,
            "max_approval_age_s": 3600,
            "replace_waiting_runs": "refuse",
            "self_approval": "refuse",
            "unknown_starter": "two_approvals",
        }),
        "{b}"
    );
    // FIT-7: what GET returns, PUT takes back unchanged (no step-up: it
    // changes nothing).
    let (st, b) = put(b).await;
    assert_ok(st, &b);

    let (st, b) = put(with("required_approvals", json!(1))).await;
    assert_refused_for(
        st,
        &b,
        "environment.protection.put",
        "lowers the approvals an approval gate needs from 2 to 1",
    );
    let (st, b) = put(with("max_approval_age_s", json!(7200))).await;
    assert_refused_for(
        st,
        &b,
        "environment.protection.put",
        "raises the maximum approval age",
    );
    let mut no_expiry = strict();
    no_expiry["approval_gate"]
        .as_object_mut()
        .unwrap()
        .remove("added_gate_expiry_s");
    let (st, b) = put(no_expiry).await;
    assert_refused_for(
        st,
        &b,
        "environment.protection.put",
        "removes the added gate's expiry",
    );
    let (st, b) = put(with("added_gate_expiry_s", json!(1200))).await;
    assert_refused_for(
        st,
        &b,
        "environment.protection.put",
        "lengthens the added gate's expiry",
    );
    let (st, b) = put(with("replace_waiting_runs", json!("allow"))).await;
    assert_refused_for(
        st,
        &b,
        "environment.protection.put",
        "lets a newer Run replace Runs that have not started deploying",
    );
    let (st, b) = put(with("self_approval", json!("allow"))).await;
    assert_refused_for(
        st,
        &b,
        "environment.protection.put",
        "lets the person who started a Run approve it",
    );
    let (st, b) = put(with("unknown_starter", json!("usual_approvals"))).await;
    assert_refused_for(
        st,
        &b,
        "environment.protection.put",
        "no longer needs two approvals when it is not known who started a Run",
    );
    // A body without the setting (a client from before it) keeps it: no
    // loosening, so no step-up, and `refuse` stays.
    let mut omitted = strict();
    for setting in ["replace_waiting_runs", "self_approval"] {
        let gate = omitted["approval_gate"].as_object_mut().unwrap();
        gate.remove(setting);
    }
    let (st, b) = put(omitted).await;
    assert_ok(st, &b);
    assert_eq!(
        stored_protection(pg)
            .await
            .approval_gate
            .replace_waiting_runs,
        scarab_project::ReplaceWaitingRuns::Refuse
    );
    assert_eq!(
        stored_protection(pg).await.approval_gate.self_approval,
        scarab_project::SelfApproval::Refuse
    );
    assert_eq!(
        stored_protection(pg).await.approval_gate.max_approval_age_s,
        3600,
        "nothing refused was written"
    );

    // `refuse` → `add` is not a loosening.
    let (st, b) = put(with("missing_gate_mode", json!("add"))).await;
    assert_ok(st, &b);
    assert_eq!(
        stored_protection(pg).await.approval_gate.missing_gate,
        scarab_project::MissingGateMode::Add
    );

    // A count above the approvers, or of 0, is refused outright.
    for n in [0, 3] {
        let (st, b) = put(with("required_approvals", json!(n))).await;
        assert_eq!(st, StatusCode::BAD_REQUEST, "{n}: {b}");
    }

    // With a window open, a loosening goes through.
    h.open_window(&s, &mut soft).await;
    let (st, b) = put(with("required_approvals", json!(1))).await;
    assert_ok(st, &b);
    assert_eq!(
        stored_protection(pg).await.approval_gate.required_approvals,
        Some(1)
    );

    g.tdb.cleanup().await;
}

/// cd43bf3: where only some of the approvers must approve, an added
/// approver is one more principal who can make up the count, so adding one
/// needs a step-up. That holds for the combined change too: `[amy]` with
/// every approver required, to `[amy, eve]` with 1 required, keeps the count
/// at 1 and lets `eve` release alone. Where every approver must approve,
/// adding one tightens.
#[tokio::test]
async fn adding_an_approver_where_a_count_is_set_needs_a_step_up() {
    let Some(g) = governed().await else { return };
    let (h, pg) = (&g.h, &g.pg);
    let (s, _soft) = signed_in_admin(h).await;
    let uri = format!("{PROD}/protection");
    let put = |body: Value| h.cookie("PUT", &uri, Some(body), &s);

    seed_protection(pg, rules(&["amy"], &[])).await;
    let (st, b) =
        put(json!({ "approvers": ["amy", "eve"], "approval_gate": { "required_approvals": 1 } }))
            .await;
    assert_refused_for(st, &b, "environment.protection.put", "adds approver `eve`");
    assert_eq!(
        stored_protection(pg).await.approvers,
        vec!["amy".to_string()]
    );

    let mut counted = rules(&["amy", "bob"], &[]);
    counted.approval_gate.required_approvals = Some(1);
    seed_protection(pg, counted).await;
    let (st, b) = put(
        json!({ "approvers": ["amy", "bob", "eve"], "approval_gate": { "required_approvals": 1 } }),
    )
    .await;
    assert_refused_for(st, &b, "environment.protection.put", "adds approver `eve`");

    // Every approver required: adding one tightens.
    seed_protection(pg, rules(&["amy"], &[])).await;
    let (st, b) = put(json!({ "approvers": ["amy", "eve"] })).await;
    assert_ok(st, &b);

    g.tdb.cleanup().await;
}

/// A wait timer is a minimum wait on the Environment approval gate
/// (ADR-0078 §4), so the API refuses one where no approver would ever be
/// asked: on a baseline with no approvers, and on an overlay whose
/// baseline and own approvers are both empty. A timer that was stored
/// before stays readable.
#[tokio::test]
async fn a_wait_timer_needs_approvers() {
    let Some(g) = governed().await else { return };
    let (h, pg) = (&g.h, &g.pg);
    let (s, _soft) = signed_in_admin(h).await;
    let uri = format!("{PROD}/protection");

    let (st, b) = h
        .cookie("PUT", &uri, Some(json!({ "wait_timer_s": 60 })), &s)
        .await;
    assert_eq!(st, StatusCode::BAD_REQUEST, "{b}");
    assert!(
        b.to_string().contains("a wait timer needs approvers"),
        "{b}"
    );
    let (st, b) = h
        .cookie(
            "PUT",
            &uri,
            Some(json!({ "wait_timer_s": 60, "approvers": ["amy"] })),
            &s,
        )
        .await;
    assert_ok(st, &b);

    // An overlay: refused while neither layer has an approver.
    seed_protection(pg, rules(&[], &[])).await;
    let overlay = format!("{PROD}/projects/web/overlay");
    let (st, b) = h
        .cookie("PUT", &overlay, Some(json!({ "wait_timer_s": 60 })), &s)
        .await;
    assert_eq!(st, StatusCode::BAD_REQUEST, "{b}");
    let (st, b) = h
        .cookie(
            "PUT",
            &overlay,
            Some(json!({ "wait_timer_s": 60, "approvers": ["amy"] })),
            &s,
        )
        .await;
    assert_eq!(st, StatusCode::OK, "{b}");

    // Stored before the check: read back as stored.
    let mut legacy = rules(&[], &[]);
    legacy.wait_timer_s = 30;
    seed_protection(pg, legacy).await;
    let (st, b) = h.cookie("GET", &uri, None, &s).await;
    assert_eq!(st, StatusCode::OK, "{b}");
    assert_eq!(b["wait_timer_s"], 30, "{b}");

    g.tdb.cleanup().await;
}

/// E2: from "every project" to a list tightens; to "every project", or a
/// pattern the old list does not cover, loosens.
#[tokio::test]
async fn eligibility_widening_needs_a_step_up() {
    let Some(g) = governed().await else { return };
    let (h, pg) = (&g.h, &g.pg);
    let (s, mut soft) = signed_in_admin(h).await;
    let uri = format!("{PROD}/eligibility");
    let put = |body: Value| h.cookie("PUT", &uri, Some(body), &s);
    let stored = || async move {
        pg.get_org_environment("acme", "prod")
            .await
            .unwrap()
            .unwrap()
            .eligibility
    };

    // All → list: 200.
    let (st, b) = put(json!({ "all_projects": false, "projects": ["web"] })).await;
    assert_ok(st, &b);

    // List → All: 403.
    let (st, b) = put(json!({ "all_projects": true })).await;
    assert_refused_for(
        st,
        &b,
        "environment.eligibility.put",
        "admits every project",
    );

    // A pattern added: 403.
    let (st, b) = put(json!({ "all_projects": false, "projects": ["web", "api-*"] })).await;
    assert_refused_for(
        st,
        &b,
        "environment.eligibility.put",
        "admits projects matching `api-*`",
    );
    assert_eq!(
        stored().await,
        EnvironmentProjectEligibility::Projects(strings(&["web"]))
    );

    // A pattern removed: 200.
    let (st, b) = put(json!({ "all_projects": false, "projects": [] })).await;
    assert_ok(st, &b);

    // With a window open, widening goes through.
    h.open_window(&s, &mut soft).await;
    let (st, b) = put(json!({ "all_projects": true })).await;
    assert_ok(st, &b);
    assert_eq!(stored().await, EnvironmentProjectEligibility::AllProjects);

    g.tdb.cleanup().await;
}

/// The whole-Environment PUT writes a name and a description: no longer
/// governed (its E3 rule went with deployment sources, ADR-0074), and a body
/// naming a field ADR-0074 removed is a 400, not a silent no-op. Saving it
/// again as it is writes and records nothing.
#[tokio::test]
async fn an_environment_put_needs_no_step_up_and_refuses_removed_fields() {
    let Some(g) = governed().await else { return };
    let (h, pg) = (&g.h, &g.pg);
    let (s, _soft) = signed_in_admin(h).await;
    let (st, b) = h
        .cookie(
            "PUT",
            PROD,
            Some(json!({ "description": "production" })),
            &s,
        )
        .await;
    assert_ok(st, &b);
    assert_eq!(
        pg.get_org_environment("acme", "prod")
            .await
            .unwrap()
            .unwrap()
            .description,
        "production"
    );
    let saved = pg.get_org_environment("acme", "prod").await.unwrap();
    h.clock.advance(60_000);
    let same = json!({ "description": "production", "display_name": " " });
    let (st, b) = h.cookie("PUT", PROD, Some(same), &s).await;
    assert_ok(st, &b);
    let after = pg.get_org_environment("acme", "prod").await.unwrap();
    assert_eq!(after, saved);
    for removed in [
        json!({ "deployment_sources": [] }),
        json!({ "deployment_deadline_ms": 60_000 }),
    ] {
        let (st, b) = h.cookie("PUT", PROD, Some(removed.clone()), &s).await;
        assert!(st.is_client_error(), "{removed}: {st} {b}");
    }
    let completed = h.events_of("op.completed");
    assert_eq!(completed.len(), 1, "{completed:?}");
    assert_eq!(completed[0].op.as_deref(), Some("environment.put"));
    assert_eq!(completed[0].target.as_deref(), Some("acme/prod"));
    g.tdb.cleanup().await;
}

async fn seed_grant(pg: &PostgresDb, images: Vec<ImageGrant>) {
    pg.change_environment_governance(
        EnvironmentGovernanceChange::ProjectPrivilegeGrant {
            grant: &EnvironmentProjectPrivilegeGrant {
                org: "acme".into(),
                environment: "prod".into(),
                project: "web".into(),
                privileged_images: images,
                permit_k8s_overlay: false,
            },
            expected: None,
        },
        "seed",
        0,
        None,
    )
    .await
    .unwrap();
}

fn image(digest: &str, privileged: bool) -> ImageGrant {
    ImageGrant {
        image_digest: digest.into(),
        privileged,
        capabilities: Vec::new(),
    }
}

/// E4: a new digest, `privileged` switched on, or the raw overlay permitted
/// widens a Project's privileges; dropping a digest narrows them.
#[tokio::test]
async fn privilege_grant_widening_needs_a_step_up() {
    let Some(g) = governed().await else { return };
    let (h, pg) = (&g.h, &g.pg);
    let (s, mut soft) = signed_in_admin(h).await;
    let uri = format!("{PROD}/projects/web/privilege-grant");
    let put = |body: Value| h.cookie("PUT", &uri, Some(body), &s);
    let entry = |digest: &str, privileged: bool| json!({ "image_digest": digest, "privileged": privileged });

    // A first grant with nothing in it widens nothing: 200.
    let (st, b) = put(json!({ "privileged_images": [] })).await;
    assert_ok(st, &b);

    // A new digest → 403.
    let (st, b) = put(json!({ "privileged_images": [entry(DIGEST_A, false)] })).await;
    assert_refused_for(
        st,
        &b,
        "environment.privilege_grant.put",
        &format!("grants image `{DIGEST_A}`"),
    );

    // Drop a digest → 200.
    seed_grant(pg, vec![image(DIGEST_A, false), image(DIGEST_B, false)]).await;
    let (st, b) = put(json!({ "privileged_images": [entry(DIGEST_A, false)] })).await;
    assert_ok(st, &b);

    // privileged false → true → 403.
    let (st, b) = put(json!({ "privileged_images": [entry(DIGEST_A, true)] })).await;
    assert_refused_for(st, &b, "environment.privilege_grant.put", "run privileged");
    // The raw overlay permitted → 403.
    let (st, b) = put(json!({
        "privileged_images": [entry(DIGEST_A, false)],
        "permit_k8s_overlay": true
    }))
    .await;
    assert_refused_for(st, &b, "environment.privilege_grant.put", "k8s_overlay");
    let stored = pg
        .deploy_governance("acme", "web", "prod")
        .await
        .unwrap()
        .unwrap()
        .privilege_grant
        .unwrap();
    assert_eq!(stored.privileged_images, vec![image(DIGEST_A, false)]);
    assert!(!stored.permit_k8s_overlay);

    // With a window open, the widening goes through.
    h.open_window(&s, &mut soft).await;
    let (st, b) = put(json!({ "privileged_images": [entry(DIGEST_A, true)] })).await;
    assert_ok(st, &b);

    g.tdb.cleanup().await;
}

/// A Project's overlay: deleting it falls back to the (looser) baseline and
/// is always a crown jewel; removing an overlay approver or its gate
/// deadline loosens; adding an approver tightens.
#[tokio::test]
async fn overlay_loosening_and_delete_need_a_step_up() {
    let Some(g) = governed().await else { return };
    let (h, pg) = (&g.h, &g.pg);
    let (s, mut soft) = signed_in_admin(h).await;
    let uri = format!("{PROD}/projects/web/overlay");
    pg.change_environment_governance(
        EnvironmentGovernanceChange::ProjectOverlay {
            overlay: &EnvironmentProjectOverlay {
                org: "acme".into(),
                environment: "prod".into(),
                project: "web".into(),
                rules: rules(&["amy", "bob"], &[]),
            },
            expected: None,
        },
        "seed",
        0,
        None,
    )
    .await
    .unwrap();
    let overlay = || async move {
        pg.deploy_governance("acme", "web", "prod")
            .await
            .unwrap()
            .unwrap()
            .overlay
    };

    // Delete → 403.
    let (st, b) = h.cookie("DELETE", &uri, None, &s).await;
    assert_step_up(st, &b, "window");
    assert_eq!(b["op"], "environment.overlay.delete");

    // Remove an overlay approver → 403.
    let (st, b) = h
        .cookie("PUT", &uri, Some(json!({ "approvers": ["amy"] })), &s)
        .await;
    assert_refused_for(st, &b, "environment.overlay.put", "removes approver `bob`");
    assert!(overlay()
        .await
        .is_some_and(|o| o.rules.approvers.len() == 2));

    // Add an approver → 200.
    let (st, b) = h
        .cookie(
            "PUT",
            &uri,
            Some(json!({ "approvers": ["amy", "bob", "carol"] })),
            &s,
        )
        .await;
    assert_ok(st, &b);
    assert_eq!(overlay().await.unwrap().rules.approvers.len(), 3);

    // With a window open, the loosening and the delete go through.
    h.open_window(&s, &mut soft).await;
    let (st, b) = h
        .cookie("PUT", &uri, Some(json!({ "approvers": ["amy"] })), &s)
        .await;
    assert_ok(st, &b);
    let (st, b) = h.cookie("DELETE", &uri, None, &s).await;
    assert_eq!(st, StatusCode::NO_CONTENT, "{b}");
    assert!(overlay().await.is_none());

    g.tdb.cleanup().await;
}

// ---------------------------------------------------------------------------
// The race: a change committed between the handler's read and its write
// ---------------------------------------------------------------------------

/// Postgres governance whose reads — what a conditional write judges its
/// loosenings against — let another admin commit a change right after
/// them, once, when armed. Constructs the interleaving rather than
/// scheduling it.
///
/// With `lensed`, `deploy_governance` also answers `None` for a Project the
/// Environment does not make eligible — a store that filters its
/// per-Project read by eligibility (git-bug 0485f41).
struct RacingGovernance {
    inner: Arc<PostgresDb>,
    armed: AtomicBool,
    concurrent: EnvironmentProtectionRules,
    lensed: bool,
}

impl RacingGovernance {
    async fn race(&self, org: &str, environment: &str) -> Result<(), OrgEnvironmentError> {
        if self.armed.swap(false, Ordering::SeqCst) {
            self.inner
                .change_environment_governance(
                    EnvironmentGovernanceChange::Baseline {
                        org,
                        environment,
                        rules: &self.concurrent,
                        expected: None,
                    },
                    "carol",
                    1,
                    None,
                )
                .await?;
        }
        Ok(())
    }
}

#[async_trait]
impl EnvironmentGovernanceStore for RacingGovernance {
    async fn org_environment(
        &self,
        org: &str,
        environment: &str,
    ) -> Result<Option<OrgEnvironment>, OrgEnvironmentError> {
        let read = self.inner.org_environment(org, environment).await?;
        self.race(org, environment).await?;
        Ok(read)
    }
    async fn deploy_governance(
        &self,
        org: &str,
        project: &str,
        environment: &str,
    ) -> Result<Option<DeployGovernance>, OrgEnvironmentError> {
        let read = self
            .inner
            .deploy_governance(org, project, environment)
            .await?
            .filter(|g| !self.lensed || g.eligible);
        self.race(org, environment).await?;
        Ok(read)
    }
    async fn project_environment_governance(
        &self,
        org: &str,
        project: &str,
    ) -> Result<Vec<DeployGovernance>, OrgEnvironmentError> {
        self.inner
            .project_environment_governance(org, project)
            .await
    }
    async fn claim_environment_name(
        &self,
        org: &str,
        name: &str,
    ) -> Result<Option<scarab_project::EnvironmentNameClaim>, OrgEnvironmentError> {
        self.inner.claim_environment_name(org, name).await
    }
    async fn delete_environment_cascade(
        &self,
        org: &str,
        environment: &str,
    ) -> Result<Option<scarab_project::EnvironmentCascadeDeletion>, OrgEnvironmentError> {
        self.inner
            .delete_environment_cascade(org, environment)
            .await
    }
    async fn duplicate_environment(
        &self,
        org: &str,
        from: &str,
        to: &scarab_project::NewOrgEnvironmentName,
        id: &scarab_project::EnvironmentId,
        display_name: Option<&scarab_project::OrgEnvironmentDisplayName>,
        updated_by: &str,
        updated_at: i64,
    ) -> Result<OrgEnvironment, OrgEnvironmentError> {
        self.inner
            .duplicate_environment(org, from, to, id, display_name, updated_by, updated_at)
            .await
    }
    async fn change_environment_governance(
        &self,
        change: EnvironmentGovernanceChange<'_>,
        updated_by: &str,
        updated_at: i64,
        record: Option<&scarab_identity::ChangeRecord>,
    ) -> Result<Option<OrgEnvironment>, OrgEnvironmentError> {
        self.inner
            .change_environment_governance(change, updated_by, updated_at, record)
            .await
    }
    async fn delete_environment_project_overlay(
        &self,
        org: &str,
        environment: &str,
        project: &str,
    ) -> Result<bool, OrgEnvironmentError> {
        self.inner
            .delete_environment_project_overlay(org, environment, project)
            .await
    }
    async fn delete_environment_project_privilege_grant(
        &self,
        org: &str,
        environment: &str,
        project: &str,
        record: Option<&scarab_identity::ChangeRecord>,
    ) -> Result<bool, OrgEnvironmentError> {
        self.inner
            .delete_environment_project_privilege_grant(org, environment, project, record)
            .await
    }
    async fn environment_projects(
        &self,
        org: &str,
        environment: &str,
    ) -> Result<Vec<EnvironmentProjectRecord>, OrgEnvironmentError> {
        self.inner.environment_projects(org, environment).await
    }
}

/// The write was judged a tightening against what the handler read, but
/// another admin added an approver before it landed: writing it now would
/// drop that approver with no step-up. The store refuses it (409) and keeps
/// the concurrent change.
#[tokio::test]
async fn a_change_committed_between_read_and_write_is_a_409() {
    let racing: Arc<std::sync::OnceLock<Arc<RacingGovernance>>> = Default::default();
    let hook = racing.clone();
    let Some(g) = governed_with(move |pg| {
        let r = Arc::new(RacingGovernance {
            inner: pg,
            armed: AtomicBool::new(false),
            concurrent: rules(&["amy", "bob"], &[]),
            lensed: false,
        });
        hook.set(r.clone()).ok().unwrap();
        r
    })
    .await
    else {
        return;
    };
    let (h, pg) = (&g.h, &g.pg);
    let (s, _soft) = signed_in_admin(h).await;
    seed_protection(pg, rules(&["amy"], &[])).await;
    racing.get().unwrap().armed.store(true, Ordering::SeqCst);

    // Against the read ([amy]) this only adds carol: a tightening, exempt.
    let (st, b) = h
        .cookie(
            "PUT",
            &format!("{PROD}/protection"),
            Some(json!({ "approvers": ["amy", "carol"] })),
            &s,
        )
        .await;
    assert_eq!(st, StatusCode::CONFLICT, "{b}");
    assert!(
        b.to_string().contains("changed concurrently"),
        "the 409 says to reload: {b}"
    );
    assert!(
        !racing.get().unwrap().armed.load(Ordering::SeqCst),
        "the interleaving happened"
    );
    assert_eq!(
        stored_protection(pg).await.approvers,
        strings(&["amy", "bob"]),
        "the concurrent change stands; bob was not silently dropped"
    );

    g.tdb.cleanup().await;
}

/// git-bug 0485f41: the read a governance write judges against is the
/// Environment itself, not some Project's view of it. A store whose
/// per-Project read filters by eligibility — a legal refinement — must not
/// turn every protection and eligibility write on a list-eligible
/// Environment into a 404.
#[tokio::test]
async fn governance_writes_read_the_environment_without_a_project_lens() {
    let Some(g) = governed_with(|pg| {
        Arc::new(RacingGovernance {
            inner: pg,
            armed: AtomicBool::new(false),
            concurrent: rules(&[], &[]),
            lensed: true,
        })
    })
    .await
    else {
        return;
    };
    let (h, pg) = (&g.h, &g.pg);
    let (s, _soft) = signed_in_admin(h).await;
    pg.change_environment_governance(
        EnvironmentGovernanceChange::Eligibility {
            org: "acme",
            environment: "prod",
            eligibility: &NewEnvironmentProjectEligibility::parse(
                EnvironmentProjectEligibility::Projects(strings(&["web"])),
            )
            .unwrap(),
            expected: None,
        },
        "seed",
        0,
        None,
    )
    .await
    .unwrap();

    // Both tightenings: exempt, so the only way to fail is the read.
    let (st, b) = h
        .cookie(
            "PUT",
            &format!("{PROD}/protection"),
            Some(json!({ "approvers": ["amy"] })),
            &s,
        )
        .await;
    assert_ok(st, &b);
    let (st, b) = h
        .cookie(
            "PUT",
            &format!("{PROD}/eligibility"),
            Some(json!({ "all_projects": false, "projects": [] })),
            &s,
        )
        .await;
    assert_ok(st, &b);
    assert_eq!(stored_protection(pg).await.approvers, strings(&["amy"]));

    g.tdb.cleanup().await;
}
