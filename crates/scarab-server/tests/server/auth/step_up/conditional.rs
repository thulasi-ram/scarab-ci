//! ADR-0073 §3: the conditional crown jewels. An Environment governance
//! write needs a step-up only when it **loosens** — the handler compares the
//! stored state with the request, asks when something widens and lets a
//! tightening through — and a gate approval needs one only when the run's
//! Environment has approvers (or, fail-closed, cannot be resolved). Every
//! branch is asserted both ways here, with step-up **enforced**.
//!
//! The governance writes run on a *real* Postgres store (`fresh_db`; skipped
//! without `SCARAB_TEST_DATABASE_URL`), including the optimistic check that
//! turns a change committed between the handler's read and its write into a
//! 409. The gate tests are hermetic (in-memory governance and Db), like
//! `environments/admission.rs`.

use scarab_project::EnvironmentGovernanceChange;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use async_trait::async_trait;
use axum::http::StatusCode;
use serde_json::{json, Value};

use crate::common::fresh_db;
use scarab_db_postgres::PostgresDb;
use scarab_engine::ports::ExecState;
use scarab_engine::stores::*;
use scarab_engine::{Clock, RunId, RunStatus, Scheduler, StepId, StepStatus};
use scarab_forge::RepoRef;
use scarab_identity::{ApiToken, ApiTokenStore, Role, Scope};
use scarab_project::{
    DeployGovernance, EnvironmentGovernanceStore, EnvironmentProjectEligibility,
    EnvironmentProjectOverlay, EnvironmentProjectPrivilegeGrant, EnvironmentProjectRecord,
    EnvironmentProtectionRules, ImageGrant, NewEnvironmentProjectEligibility, OrgEnvironment,
    OrgEnvironmentError, OrgEnvironmentStore,
};
use scarab_server::{dispatch_run, DispatchKind};
use scarab_testkit::{FakeExecutor, FakeForge, InMemoryEnvironmentGovernance};
use scarab_webauthn::soft::SoftPasskey;

use crate::step_up_harness::*;

const PROD: &str = "/v1/orgs/acme/environments/prod";
const DIGEST_A: &str = "sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const DIGEST_B: &str = "sha256:bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

fn strings(xs: &[&str]) -> Vec<String> {
    xs.iter().map(|s| s.to_string()).collect()
}

/// An org admin signed in from a browser with a passkey enrolled, and no
/// window open: every loosening below is refused until one is.
async fn signed_in_admin(h: &Harness) -> (Sess, SoftPasskey) {
    h.grant("amy", Scope::Org("acme".into()), Role::Owner).await;
    let s = h.browser_session(owner("amy")).await;
    let mut soft = passkey();
    h.enroll(&s, &mut soft, "Laptop").await;
    (s, soft)
}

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

#[track_caller]
fn assert_ok(status: StatusCode, body: &Value) {
    assert_eq!(status, StatusCode::OK, "{body}");
}

// ---------------------------------------------------------------------------
// Postgres-backed governance
// ---------------------------------------------------------------------------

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
    let tdb = fresh_db().await?;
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

fn rules(approvers: &[&str], allowed_refs: &[&str]) -> EnvironmentProtectionRules {
    EnvironmentProtectionRules {
        approvers: strings(approvers),
        allowed_refs: strings(allowed_refs),
        ..Default::default()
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

/// E1 on the baseline: dropping an approver, widening the refs (to a glob
/// the old list does not cover, or to "any ref") needs a step-up; adding an
/// approver or narrowing the refs does not.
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
    let (st, b) = put(json!({ "allowed_refs": ["main"] })).await;
    assert_ok(st, &b);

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
/// naming a field ADR-0074 removed is a 400, not a silent no-op.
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
    for removed in [
        json!({ "deployment_sources": [] }),
        json!({ "deployment_deadline_ms": 60_000 }),
    ] {
        let (st, b) = h.cookie("PUT", PROD, Some(removed.clone()), &s).await;
        assert!(st.is_client_error(), "{removed}: {st} {b}");
    }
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
        display_name: Option<&scarab_project::OrgEnvironmentDisplayName>,
        updated_by: &str,
        updated_at: i64,
    ) -> Result<OrgEnvironment, OrgEnvironmentError> {
        self.inner
            .duplicate_environment(org, from, to, display_name, updated_by, updated_at)
            .await
    }
    async fn change_environment_governance(
        &self,
        change: EnvironmentGovernanceChange<'_>,
        updated_by: &str,
        updated_at: i64,
    ) -> Result<Option<OrgEnvironment>, OrgEnvironmentError> {
        self.inner
            .change_environment_governance(change, updated_by, updated_at)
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
    ) -> Result<bool, OrgEnvironmentError> {
        self.inner
            .delete_environment_project_privilege_grant(org, environment, project)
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

// ---------------------------------------------------------------------------
// Gate approval (hermetic)
// ---------------------------------------------------------------------------

/// A deploy into `prod` with an approval gate (its `ship` uses prod's
/// authority, ADR-0078 §1), and a plain pipeline with one.
const DEPLOY_YAML: &str = r#"
on:
  manual: {}
environment: prod
steps:
  - { id: build, image: busybox, command: ["true"] }
  - { id: approve, gate: manual, needs: [build] }
  - { id: ship, image: busybox, command: ["true"], deploy: true, needs: [approve] }
"#;

/// A "QA signs off" gate in `prod` that guards nothing of prod's: a plain
/// gate (ADR-0078 §1).
const QA_YAML: &str = r#"
on:
  manual: {}
environment: prod
steps:
  - { id: build, image: busybox, command: ["true"] }
  - { id: approve, gate: manual, needs: [build] }
  - { id: smoke, image: busybox, command: ["true"], needs: [approve] }
"#;

const PLAIN_YAML: &str = r#"
on:
  manual: {}
steps:
  - { id: build, image: busybox, command: ["true"] }
  - { id: approve, gate: manual, needs: [build] }
  - { id: ship, image: busybox, command: ["true"], needs: [approve] }
"#;

fn forge() -> FakeForge {
    FakeForge::new()
        .with_file(".scarab/deploy.yaml", DEPLOY_YAML)
        .with_file(".scarab/plain.yaml", PLAIN_YAML)
        .with_file(".scarab/qa.yaml", QA_YAML)
        .with_commit(
            "refs/heads/main",
            "1234567890abcdef1234567890abcdef12345678",
        )
}

fn prod_governance() -> Arc<InMemoryEnvironmentGovernance> {
    Arc::new(InMemoryEnvironmentGovernance::new().with_environment(
        "acme",
        "prod",
        EnvironmentProjectEligibility::AllProjects,
    ))
}

fn gated(governance: Arc<InMemoryEnvironmentGovernance>) -> Harness {
    harness_with(move |st| st.with_environment_governance(governance))
}

/// Dispatch `pipeline` and drive it to its approval gate.
async fn at_gate(h: &Harness, governance: &InMemoryEnvironmentGovernance, pipeline: &str) -> RunId {
    let run = dispatch_run(
        &forge(),
        h.db.as_ref(),
        h.clock.as_ref(),
        scarab_server::AdmissionPorts::governance(Some(governance)),
        "bob".into(),
        RepoRef {
            owner: "acme".into(),
            name: "web".into(),
        },
        "refs/heads/main".into(),
        pipeline.into(),
        std::collections::BTreeMap::new(),
        DispatchKind::Manual,
        None,
    )
    .await
    .expect("admitted");
    let exec = FakeExecutor::new();
    for _ in 0..4 {
        exec.script_outcome(ExecState::Succeeded);
    }
    let sched = Scheduler::new(
        h.db.as_ref(),
        h.clock.as_ref() as &dyn Clock,
        &exec,
        "sched",
    );
    for _ in 0..6 {
        sched.tick(&run).await.unwrap();
        if h.db.run_status(&run).await.unwrap() == Some(RunStatus::Suspended) {
            break;
        }
    }
    assert_eq!(
        h.db.run_status(&run).await.unwrap(),
        Some(RunStatus::Suspended)
    );
    run
}

fn approve_uri(run: &RunId) -> String {
    format!("/v1/runs/{}/gates/approve/approve", run.0)
}

/// The body that approves the `approve` gate's open wait.
async fn approve_body(h: &Harness, run: &RunId) -> Value {
    crate::common::approve_body(h.db.as_ref(), run, "approve").await
}

async fn approvals(h: &Harness, run: &RunId) -> Vec<String> {
    scarab_engine::gate_approvers(&h.db.events(run).await.unwrap(), &StepId("approve".into()))
}

async fn gate_status(h: &Harness, run: &RunId) -> StepStatus {
    h.db.steps_of_run(run)
        .await
        .unwrap()
        .into_iter()
        .find(|s| s.step == StepId("approve".into()))
        .unwrap()
        .status
}

async fn require_approvers(governance: &InMemoryEnvironmentGovernance, approvers: &[&str]) {
    governance
        .change_environment_governance(
            EnvironmentGovernanceChange::Baseline {
                org: "acme",
                environment: "prod",
                rules: &rules(approvers, &[]),
                expected: None,
            },
            "seed",
            0,
        )
        .await
        .unwrap();
}

/// An approval on a gate of an Environment with approvers is a crown jewel:
/// refused — and NOT recorded — until a window is open; then it releases.
#[tokio::test]
async fn approving_a_gate_of_an_environment_with_approvers_needs_a_step_up() {
    let governance = prod_governance();
    let h = gated(governance.clone());
    let (s, mut soft) = signed_in_admin(&h).await;
    let run = at_gate(&h, &governance, "deploy").await;
    require_approvers(&governance, &["amy"]).await;

    let (st, b) = h
        .cookie(
            "POST",
            &approve_uri(&run),
            Some(approve_body(&h, &run).await),
            &s,
        )
        .await;
    assert_step_up(st, &b, "window");
    assert_eq!(b["op"], "gate.approve");
    assert!(
        approvals(&h, &run).await.is_empty(),
        "a refused approval is never recorded"
    );

    h.open_window(&s, &mut soft).await;
    let (st, b) = h
        .cookie(
            "POST",
            &approve_uri(&run),
            Some(approve_body(&h, &run).await),
            &s,
        )
        .await;
    assert_eq!(st, StatusCode::ACCEPTED, "{b}");
    assert_eq!(b["released"], true, "{b}");
    assert_eq!(approvals(&h, &run).await, strings(&["amy"]));
}

/// Flow audit B4 (062187a): on an Environment approval gate, someone who is
/// not one of the Environment's approvers is refused with the reason,
/// before any passkey is asked of them, and nothing is recorded. The
/// refusal does not name the approvers: approving takes Write on the
/// repository, and reading the Environment's approvers takes Read on the
/// org, which a Project role or a repository's API token does not give. The
/// approvals the 202 lists are only the ones that count: an approval a
/// non-approver left on the wait (recorded by an older server) is not one.
#[tokio::test]
async fn a_non_approver_is_refused_before_a_step_up_and_not_counted() {
    let governance = prod_governance();
    let h = gated(governance.clone());
    let (s, mut soft) = signed_in_admin(&h).await;
    let run = at_gate(&h, &governance, "deploy").await;
    require_approvers(&governance, &["carol", "dan"]).await;

    let refused = |st: StatusCode, b: &Value| {
        assert_eq!(st, StatusCode::FORBIDDEN, "{b}");
        assert_eq!(b["code"], "not_an_approver", "{b}");
        assert_eq!(
            b["message"], "`amy` is not an approver of `prod`, so their approval would not count",
            "{b}"
        );
    };
    let (st, b) = h
        .cookie(
            "POST",
            &approve_uri(&run),
            Some(approve_body(&h, &run).await),
            &s,
        )
        .await;
    refused(st, &b);
    assert!(approvals(&h, &run).await.is_empty());
    assert!(
        h.events_of("step_up.refused").is_empty(),
        "no passkey is asked of someone whose approval cannot count"
    );
    // Nor once a window is open.
    h.open_window(&s, &mut soft).await;
    let (st, b) = h
        .cookie(
            "POST",
            &approve_uri(&run),
            Some(approve_body(&h, &run).await),
            &s,
        )
        .await;
    refused(st, &b);
    assert!(approvals(&h, &run).await.is_empty());

    // An approval amy left before this check existed stays in the journal
    // and counts for nothing: carol's 202 lists carol's alone.
    scarab_engine::record_gate_approval(
        h.db.as_ref(),
        h.clock.as_ref(),
        &run,
        &StepId("approve".into()),
        "amy",
        None,
        None,
    )
    .await
    .unwrap();
    h.grant("carol", Scope::Org("acme".into()), Role::Owner)
        .await;
    let carol = h.browser_session(owner("carol")).await;
    let mut carols = passkey();
    h.enroll(&carol, &mut carols, "Laptop").await;
    h.open_window(&carol, &mut carols).await;
    let (st, b) = h
        .cookie(
            "POST",
            &approve_uri(&run),
            Some(approve_body(&h, &run).await),
            &carol,
        )
        .await;
    assert_eq!(st, StatusCode::ACCEPTED, "{b}");
    assert_eq!(b["released"], false, "{b}");
    assert_eq!(b["approvals"], json!(["carol"]), "{b}");
}

/// A plain gate in a governed Run, and a plain gate in a Run no Environment
/// governs, take the approval of anyone with write on the repository: an
/// Environment's approvers are not asked there.
#[tokio::test]
async fn a_plain_gate_takes_a_non_approvers_approval() {
    let governance = prod_governance();
    let h = gated(governance.clone());
    let (s, _soft) = signed_in_admin(&h).await;
    require_approvers(&governance, &["carol"]).await;
    for pipeline in ["qa", "plain"] {
        let run = at_gate(&h, &governance, pipeline).await;
        let (st, b) = h
            .cookie(
                "POST",
                &approve_uri(&run),
                Some(approve_body(&h, &run).await),
                &s,
            )
            .await;
        assert_eq!(st, StatusCode::ACCEPTED, "{pipeline}: {b}");
        assert_eq!(b["released"], true, "{pipeline}: {b}");
    }
}

/// An Environment with no approvers, or a plain gate: no step-up, even for
/// a caller with no passkey at all.
#[tokio::test]
async fn approving_a_gate_without_approvers_or_environment_is_exempt() {
    let governance = prod_governance();
    let h = gated(governance.clone());
    h.grant("amy", Scope::Org("acme".into()), Role::Owner).await;
    let s = h.browser_session(owner("amy")).await;

    let deploy = at_gate(&h, &governance, "deploy").await;
    let (st, b) = h
        .cookie(
            "POST",
            &approve_uri(&deploy),
            Some(approve_body(&h, &deploy).await),
            &s,
        )
        .await;
    assert_eq!(st, StatusCode::ACCEPTED, "{b}");
    assert_eq!(gate_status(&h, &deploy).await, StepStatus::Succeeded);

    let plain = at_gate(&h, &governance, "plain").await;
    let (st, b) = h
        .cookie(
            "POST",
            &approve_uri(&plain),
            Some(approve_body(&h, &plain).await),
            &s,
        )
        .await;
    assert_eq!(st, StatusCode::ACCEPTED, "{b}");
    assert_eq!(gate_status(&h, &plain).await, StepStatus::Succeeded);

    assert!(h.events_of("step_up.refused").is_empty());
}

/// ADR-0078 §1: in an Environment with approvers, a `manual` gate with no
/// Step after it that uses the Environment's authority is a plain gate. Its
/// approval needs no step-up and releases it at once.
#[tokio::test]
async fn approving_a_plain_gate_in_a_governed_run_is_exempt() {
    let governance = prod_governance();
    let h = gated(governance.clone());
    let (s, _soft) = signed_in_admin(&h).await;
    require_approvers(&governance, &["carol"]).await;
    let run = at_gate(&h, &governance, "qa").await;

    let (st, b) = h
        .cookie(
            "POST",
            &approve_uri(&run),
            Some(approve_body(&h, &run).await),
            &s,
        )
        .await;
    assert_eq!(st, StatusCode::ACCEPTED, "{b}");
    assert_eq!(b["released"], true, "{b}");
    assert_eq!(gate_status(&h, &run).await, StepStatus::Succeeded);
    assert!(h.events_of("step_up.refused").is_empty());
}

/// A deploy whose Environment is gone cannot be judged: fail-closed, a
/// step-up — the approval would count if the Environment came back. With
/// one, the approval is recorded and the gate holds (409), as before.
#[tokio::test]
async fn approving_a_gate_of_a_deleted_environment_needs_a_step_up() {
    let governance = prod_governance();
    let h = gated(governance.clone());
    let (s, mut soft) = signed_in_admin(&h).await;
    let run = at_gate(&h, &governance, "deploy").await;
    governance.remove_environment("acme", "prod");

    let (st, b) = h
        .cookie(
            "POST",
            &approve_uri(&run),
            Some(approve_body(&h, &run).await),
            &s,
        )
        .await;
    assert_step_up(st, &b, "window");
    assert!(approvals(&h, &run).await.is_empty());

    h.open_window(&s, &mut soft).await;
    let (st, b) = h
        .cookie(
            "POST",
            &approve_uri(&run),
            Some(approve_body(&h, &run).await),
            &s,
        )
        .await;
    assert_eq!(st, StatusCode::CONFLICT, "{b}");
    assert_eq!(approvals(&h, &run).await, strings(&["amy"]));
    assert_ne!(gate_status(&h, &run).await, StepStatus::Succeeded);
}

/// The tightening operations never ask: reject and cancel (on a gate whose
/// Environment has approvers), plugin uninstall and kill, token revoke.
#[tokio::test]
async fn exempt_operations_never_need_a_step_up() {
    let governance = prod_governance();
    let h = gated(governance.clone());
    let (s, _soft) = signed_in_admin(&h).await;
    let rejected = at_gate(&h, &governance, "deploy").await;
    let cancelled = at_gate(&h, &governance, "deploy").await;
    require_approvers(&governance, &["amy"]).await;

    let (st, b) = h
        .cookie(
            "POST",
            &format!("/v1/runs/{}/gates/approve/reject", rejected.0),
            Some(
                crate::common::reject_body(h.db.as_ref(), &rejected, "approve", "not today").await,
            ),
            &s,
        )
        .await;
    assert_eq!(st, StatusCode::ACCEPTED, "{b}");

    let (st, b) = h
        .cookie(
            "POST",
            &format!("/v1/runs/{}/cancel", cancelled.0),
            None,
            &s,
        )
        .await;
    assert_eq!(st, StatusCode::ACCEPTED, "{b}");

    let now = h.now().await;
    h.tokens
        .put(
            &ApiToken {
                id: "tok-1".into(),
                name: "ci".into(),
                owner_subject: "amy".into(),
                scope: Scope::Org("acme".into()),
                role: Role::Member,
                expires_at: now + 86_400_000,
                created_by: "amy".into(),
                created_at: now,
                last_used_at: None,
                use_count: 0,
                revoked_at: None,
                kind: scarab_identity::PrincipalTokenKind::Issued,
                operations: None,
                audience: None,
                oauth_client: None,
            },
            "hash-1",
        )
        .await
        .unwrap();
    let (st, b) = h
        .cookie("DELETE", "/v1/orgs/acme/tokens/tok-1", None, &s)
        .await;
    assert_eq!(st, StatusCode::NO_CONTENT, "{b}");

    for (method, uri) in [
        ("DELETE", "/v1/orgs/acme/plugins/argocd"),
        ("POST", "/v1/orgs/acme/plugins/argocd/kill"),
    ] {
        let (st, b) = h.cookie(method, uri, None, &s).await;
        assert!(!is_step_up(st, &b), "{method} {uri}: {st} {b}");
    }

    assert!(h.events_of("step_up.refused").is_empty());
}

// ---------------------------------------------------------------------------
// Plugin storage (ADR-0074 §7)
// ---------------------------------------------------------------------------

fn plugin_installation() -> scarab_plugin::PluginInstallation {
    scarab_plugin::PluginInstallation {
        id: "0000000001".into(),
        org: "acme".into(),
        name: "argocd".into(),
        plugin: "argocd".into(),
        image: format!("ghcr.io/acme/argocd@sha256:{}", "a".repeat(64)),
        manifest: scarab_plugin::PluginManifest {
            plugin: "argocd".into(),
            image: None,
            capabilities: vec![scarab_plugin::PluginCapability::UseConnection],
            connections: vec![scarab_plugin::ConnectionSlot {
                name: "argocd".into(),
                auth_schemes: vec!["bearer".into()],
                read_rules: vec![scarab_plugin::RequestRule {
                    method: "GET".into(),
                    path: "/api/version".into(),
                    query: vec![],
                }],
            }],
            config_keys: vec![],
            gates: Default::default(),
            extensions: Vec::new(),
            ui: Vec::new(),
            links: Default::default(),
        },
        manifest_sha256: "0".repeat(64),
        source: None,
        source_connection: None,
        config: Default::default(),
        state: scarab_plugin::InstallationState::Enabled,
        state_version: 0,
        runtime_status: scarab_plugin::RuntimeStatus::Pending,
        runtime_message: String::new(),
        probe_passed_at: None,
        approved_by: "amy".into(),
        approved_at: 0,
        killed_by: None,
        killed_at: None,
        storage: None,
    }
}

/// An enforcing harness on Postgres with [`plugin_installation`] installed
/// (no storage), and amy signed in from a browser with a passkey.
struct StorageWorld {
    tdb: crate::common::TestDb,
    pg: Arc<PostgresDb>,
    h: Harness,
    s: Sess,
    soft: SoftPasskey,
}

const STORAGE: &str = "/v1/orgs/acme/plugins/argocd/storage";

impl StorageWorld {
    async fn new() -> Option<Self> {
        let tdb = fresh_db().await?;
        let pg = Arc::new(PostgresDb::with_pool(tdb.pool.clone()));
        pg.migrate().await.unwrap();
        use scarab_plugin::PluginStore;
        pg.install(&plugin_installation()).await.unwrap();
        let plugins = pg.clone();
        let h = harness_with(move |st| {
            st.with_plugins(
                plugins,
                scarab_server::plugin::policy::PluginPolicy {
                    enabled: true,
                    namespace: "scarab-plugins".into(),
                    dev_allow_tag: false,
                    trusted_publishers: Vec::new(),
                },
            )
        });
        let (s, soft) = signed_in_admin(&h).await;
        Some(Self {
            tdb,
            pg,
            h,
            s,
            soft,
        })
    }

    async fn put(&self, body: Value) -> (StatusCode, Value) {
        self.h.cookie("PUT", STORAGE, Some(body), &self.s).await
    }

    /// The PUT of `body` is refused with the always-ask step-up answer whose
    /// change is `change`, an open window does not stand for it, and nothing
    /// is stored; then confirmed with amy's passkey and sent again: 200.
    async fn put_confirmed(&mut self, body: Value, change: &str) {
        let before = self.stored().await;
        let (st, b) = self.put(body.clone()).await;
        assert_step_up(st, &b, "action");
        assert_eq!(b["op"], "plugin.storage.put", "{b}");
        assert_eq!(b["summary"]["changes"], json!([change]), "{b}");
        self.h.open_window(&self.s, &mut self.soft).await;
        let (st, b) = self.put(body.clone()).await;
        assert_step_up(st, &b, "action");
        assert_eq!(
            self.stored().await,
            before,
            "a refused change stores nothing"
        );
        let (st, conf) = self
            .h
            .answer(&self.s, &mut self.soft, &b["challenge"])
            .await;
        assert_eq!(st, StatusCode::OK, "{conf}");
        let (st, b) = self.put(body).await;
        assert_ok(st, &b);
    }

    async fn stored(&self) -> Option<(String, String)> {
        use scarab_plugin::PluginStore;
        self.pg
            .installation("acme", "argocd")
            .await
            .unwrap()
            .unwrap()
            .storage
            .map(|s| (s.claim, s.mount_path))
    }
}

fn at(claim: &str, path: &str) -> Option<(String, String)> {
    Some((claim.to_string(), path.to_string()))
}

/// Setting storage on an installation that never had any, saving the same
/// storage again, and removing it need no step-up. Any other claim or mount
/// path needs one of its own (action): an open window does not stand for
/// it, and the human confirms the move. A removal keeps the last storage, so
/// setting another after it is a move too; setting the last one again is
/// not.
#[tokio::test]
async fn moving_plugin_storage_needs_a_passkey_each_time_even_after_a_removal() {
    let Some(mut w) = StorageWorld::new().await else {
        return;
    };

    // Never had storage: no passkey; the same body again is unchanged.
    for _ in 0..2 {
        let (st, b) = w.put(json!({ "claim": "state-a" })).await;
        assert_ok(st, &b);
    }
    assert_eq!(w.stored().await, at("state-a", "/data"));

    // Another claim, or only another mount path: a passkey each time.
    w.put_confirmed(
        json!({ "claim": "state-b" }),
        "storage moves from claim `state-a` at `/data` to claim `state-b` at `/data`",
    )
    .await;
    assert_eq!(w.stored().await, at("state-b", "/data"));
    w.put_confirmed(
        json!({ "claim": "state-b", "mount_path": "/srv" }),
        "storage moves from claim `state-b` at `/data` to claim `state-b` at `/srv`",
    )
    .await;
    assert_eq!(w.stored().await, at("state-b", "/srv"));

    // Removed: no passkey. Added back as it was: no passkey.
    let (st, b) = w.h.cookie("DELETE", STORAGE, None, &w.s).await;
    assert_ok(st, &b);
    assert_eq!(w.stored().await, None);
    let (st, b) = w
        .put(json!({ "claim": "state-b", "mount_path": "/srv/" }))
        .await;
    assert_ok(st, &b);
    assert_eq!(w.stored().await, at("state-b", "/srv"));

    // Removed, then added to another claim, or the same claim at another
    // path: a move like any other.
    let (st, b) = w.h.cookie("DELETE", STORAGE, None, &w.s).await;
    assert_ok(st, &b);
    w.put_confirmed(
        json!({ "claim": "state-c", "mount_path": "/srv" }),
        "storage moves from claim `state-b` at `/srv` (removed) to claim `state-c` at `/srv`",
    )
    .await;
    assert_eq!(w.stored().await, at("state-c", "/srv"));
    let (st, b) = w.h.cookie("DELETE", STORAGE, None, &w.s).await;
    assert_ok(st, &b);
    w.put_confirmed(
        json!({ "claim": "state-c" }),
        "storage moves from claim `state-c` at `/srv` (removed) to claim `state-c` at `/data`",
    )
    .await;
    assert_eq!(w.stored().await, at("state-c", "/data"));
    w.tdb.cleanup().await;
}

/// Storage set and removed by someone else between the server's check and
/// its write is answered 409 and nothing is saved. The PUT reads the
/// installation as never having had storage (no passkey), then waits for the
/// installation's lock, which the test holds while it leaves a last storage
/// behind the API's back, as a set and a removal would.
#[tokio::test]
async fn a_storage_set_that_loses_a_race_is_409_and_saves_nothing() {
    let Some(w) = StorageWorld::new().await else {
        return;
    };
    let mut holder = w.tdb.pool.begin().await.unwrap();
    sqlx::query("SELECT 1 FROM plugin_installations WHERE id = '0000000001' FOR UPDATE")
        .execute(&mut *holder)
        .await
        .unwrap();
    let put = w.put(json!({ "claim": "mine" }));
    let race = async {
        // Until the PUT waits for the lock: it has read the storage by then.
        loop {
            let waiting: i64 = sqlx::query_scalar(
                "SELECT count(*) FROM pg_stat_activity
                  WHERE datname = current_database() AND wait_event_type = 'Lock'",
            )
            .fetch_one(&w.tdb.pool)
            .await
            .unwrap();
            if waiting > 0 {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        sqlx::query(
            "INSERT INTO plugin_last_storages (installation_id, claim, mount_path)
             VALUES ('0000000001', 'theirs', '/data')",
        )
        .execute(&mut *holder)
        .await
        .unwrap();
        holder.commit().await.unwrap();
    };
    let ((st, b), ()) = tokio::join!(put, race);
    assert_eq!(st, StatusCode::CONFLICT, "{b}");
    assert!(b.to_string().contains("nothing was saved"), "{b}");
    assert_eq!(w.stored().await, None);
    w.tdb.cleanup().await;
}

// ---------------------------------------------------------------------------
// Plugin upgrade (ADR-0072 §10)
// ---------------------------------------------------------------------------

/// The Argo CD manifest at `commit` (40 hex) of this repository.
fn argocd_at(commit: char) -> String {
    format!(
        "github.com/thulasi-ram/scarab-ci//crates/scarab-plugin-argocd/manifest.json@{}",
        commit.to_string().repeat(40)
    )
}

fn argocd_manifest_with(edit: impl FnOnce(&mut Value)) -> String {
    let mut m: Value = serde_json::from_str(scarab_server::test_support::ARGOCD_MANIFEST).unwrap();
    edit(&mut m);
    m.to_string()
}

/// The Argo CD installation at digest `a`, and a harness that reads the
/// installed manifest at commit `e`, a narrower one (the version rule
/// removed) at `c` and a wider one (a read rule added) at `d`.
struct Upgrades {
    tdb: crate::common::TestDb,
    pg: Arc<PostgresDb>,
    h: Harness,
    s: Sess,
    soft: SoftPasskey,
    installed: scarab_plugin::PluginInstallation,
    narrower: String,
    wider: String,
}

const ARGOCD_REPO: &str = "ghcr.io/thulasi-ram/scarab-plugin-argocd";

fn digest(c: char) -> String {
    format!("{ARGOCD_REPO}@sha256:{}", c.to_string().repeat(64))
}

async fn upgrades() -> Option<Upgrades> {
    use scarab_plugin::PluginStore;
    use scarab_server::test_support::{manifest_sha256, StaticFetcher, ARGOCD_MANIFEST};

    let tdb = fresh_db().await?;
    let pg = Arc::new(PostgresDb::with_pool(tdb.pool.clone()));
    pg.migrate().await.unwrap();
    let mut installed = plugin_installation();
    installed.manifest = serde_json::from_str(ARGOCD_MANIFEST).unwrap();
    installed.manifest_sha256 = manifest_sha256(ARGOCD_MANIFEST);
    installed.image = digest('a');
    pg.install(&installed).await.unwrap();
    let narrower = argocd_manifest_with(|m| {
        m["connections"][0]["read_rules"]
            .as_array_mut()
            .unwrap()
            .retain(|r| r["path"] != "/api/version")
    });
    let wider = argocd_manifest_with(|m| {
        m["connections"][0]["read_rules"]
            .as_array_mut()
            .unwrap()
            .push(json!({ "method": "GET", "path": "/api/v1/account" }))
    });
    let fetcher = Arc::new(StaticFetcher::new());
    fetcher.serve(&argocd_at('e'), ARGOCD_MANIFEST);
    fetcher.serve(&argocd_at('c'), &narrower);
    fetcher.serve(&argocd_at('d'), &wider);
    let (plugins, f) = (pg.clone(), fetcher.clone());
    let h = harness_with(move |st| {
        st.with_plugins(
            plugins,
            scarab_server::plugin::policy::PluginPolicy {
                enabled: true,
                namespace: "scarab-plugins".into(),
                dev_allow_tag: false,
                trusted_publishers: Vec::new(),
            },
        )
        .with_library_fetcher(f)
    });
    let (s, soft) = signed_in_admin(&h).await;
    Some(Upgrades {
        tdb,
        pg,
        h,
        s,
        soft,
        installed,
        narrower,
        wider,
    })
}

impl Upgrades {
    const URI: &'static str = "/v1/orgs/acme/plugins/argocd/upgrade";

    /// The upgrade body for the manifest read at `commit` (`manifest`, the
    /// file), compared against the installed manifest, with `image`.
    fn body(&self, commit: char, manifest: &str, image: String) -> Value {
        use scarab_server::test_support::manifest_sha256;
        json!({
            "image": image,
            "source": argocd_at(commit),
            "manifest_sha256": manifest_sha256(manifest),
            "expected_current_sha256": self.installed.manifest_sha256,
        })
    }

    async fn stored(&self) -> scarab_plugin::PluginInstallation {
        use scarab_plugin::PluginStore;
        self.pg
            .installation("acme", "argocd")
            .await
            .unwrap()
            .unwrap()
    }
}

/// A narrower manifest on the installed image digest asks for nothing it
/// narrows, only for the source it records (flow audit B14): the
/// installation has none recorded, so the step-up names that alone.
/// Confirmed, it goes through and the replaced version records the
/// confirmation.
#[tokio::test]
async fn a_narrower_manifest_on_the_same_image_digest_asks_only_for_its_source() {
    use scarab_plugin::PluginStore;
    let Some(mut u) = upgrades().await else {
        return;
    };
    let body = u.body('c', &u.narrower, digest('a'));
    let (st, b) =
        u.h.cookie("POST", Upgrades::URI, Some(body.clone()), &u.s)
            .await;
    assert_step_up(st, &b, "action");
    assert_eq!(
        b["summary"]["changes"],
        json!([
            format!("manifest_source = {}", argocd_at('c')),
            "was manifest_source = (none recorded)",
        ]),
        "{b}"
    );
    assert_eq!(
        u.stored().await.manifest_sha256,
        u.installed.manifest_sha256
    );
    let (st, conf) = u.h.answer(&u.s, &mut u.soft, &b["challenge"]).await;
    assert_eq!(st, StatusCode::OK, "{conf}");
    let (st, b) = u.h.cookie("POST", Upgrades::URI, Some(body), &u.s).await;
    assert_ok(st, &b);
    let now = u.stored().await;
    assert_eq!(
        now.manifest_sha256,
        scarab_server::test_support::manifest_sha256(&u.narrower)
    );
    assert_eq!(now.image, digest('a'));
    let history = u.pg.installation_versions(&u.installed.id).await.unwrap();
    assert_eq!(history.len(), 1);
    assert!(history[0].step_up_ref.is_some(), "{history:?}");
    u.tdb.cleanup().await;
}

/// A new image digest is new code (ADR-0072 §10): it asks for a step-up
/// every time, with the same manifest or a narrower one, and the human
/// confirms the new image. The server decides from the stored installation;
/// a client's claim is no part of the request. A refused upgrade writes
/// nothing; once confirmed, it goes through and the replaced version records
/// the confirmation.
#[tokio::test]
async fn a_new_image_digest_needs_a_step_up_whatever_the_manifest() {
    use scarab_plugin::PluginStore;
    use scarab_server::test_support::ARGOCD_MANIFEST;
    let Some(mut u) = upgrades().await else {
        return;
    };
    let new_code = format!(
        "runs new code: image `{}` instead of `{}`",
        digest('b'),
        digest('a')
    );
    for (what, body) in [
        ("same manifest", u.body('e', ARGOCD_MANIFEST, digest('b'))),
        ("narrower manifest", u.body('c', &u.narrower, digest('b'))),
    ] {
        let (st, b) = u.h.cookie("POST", Upgrades::URI, Some(body), &u.s).await;
        assert_step_up(st, &b, "action");
        assert_eq!(b["op"], "plugin.upgrade", "{what}: {b}");
        let changes = b["summary"]["changes"].to_string();
        assert!(changes.contains(&new_code), "{what}: {changes}");
        assert_eq!(u.stored().await.image, digest('a'), "{what}");
    }

    // A client's claim that it needs none is no part of the request.
    let mut claimed = u.body('c', &u.narrower, digest('b'));
    claimed["needs_step_up"] = json!(false);
    let (st, b) = u.h.cookie("POST", Upgrades::URI, Some(claimed), &u.s).await;
    assert!(st.is_client_error(), "{st} {b}");
    assert_eq!(u.stored().await.image, digest('a'));

    // An image of another repository: the Argo CD manifest names its
    // repository, so the move is refused outright, before any step-up (the
    // next test moves a plugin whose manifest names none).
    let moved = u.body(
        'c',
        &u.narrower,
        format!("ghcr.io/thulasi-ram/other@sha256:{}", "c".repeat(64)),
    );
    let (st, b) = u.h.cookie("POST", Upgrades::URI, Some(moved), &u.s).await;
    assert_eq!(st, StatusCode::BAD_REQUEST, "{b}");

    // Confirmed, the new digest with the narrower manifest goes through.
    let body = u.body('c', &u.narrower, digest('b'));
    let (st, b) =
        u.h.cookie("POST", Upgrades::URI, Some(body.clone()), &u.s)
            .await;
    assert_step_up(st, &b, "action");
    let (st, conf) = u.h.answer(&u.s, &mut u.soft, &b["challenge"]).await;
    assert_eq!(st, StatusCode::OK, "{conf}");
    let (st, b) = u.h.cookie("POST", Upgrades::URI, Some(body), &u.s).await;
    assert_ok(st, &b);
    assert_eq!(u.stored().await.image, digest('b'));
    let history = u.pg.installation_versions(&u.installed.id).await.unwrap();
    assert_eq!(history.len(), 1);
    assert!(history[0].step_up_ref.is_some(), "{history:?}");
    u.tdb.cleanup().await;
}

/// A wider manifest asks for a step-up even on the installed image digest,
/// and the human confirms what it adds.
#[tokio::test]
async fn a_wider_manifest_on_the_same_image_digest_needs_a_step_up() {
    let Some(u) = upgrades().await else { return };
    let (st, b) =
        u.h.cookie(
            "POST",
            Upgrades::URI,
            Some(u.body('d', &u.wider, digest('a'))),
            &u.s,
        )
        .await;
    assert_step_up(st, &b, "action");
    let changes = b["summary"]["changes"].to_string();
    assert!(
        changes.contains("adds read rule `argocd: GET /api/v1/account`"),
        "{changes}"
    );
    assert!(!changes.contains("runs new code"), "{changes}");
    assert_eq!(
        u.stored().await.manifest_sha256,
        u.installed.manifest_sha256
    );
    u.tdb.cleanup().await;
}

/// A manifest that names no image: the same manifest under an image of
/// another repository is new code from elsewhere, so it asks for a step-up.
#[tokio::test]
async fn moving_a_plugin_to_another_image_repository_needs_a_step_up() {
    use scarab_plugin::PluginStore;
    use scarab_server::test_support::StaticFetcher;

    let Some(tdb) = fresh_db().await else { return };
    let pg = Arc::new(PostgresDb::with_pool(tdb.pool.clone()));
    pg.migrate().await.unwrap();
    let installed = plugin_installation();
    pg.install(&installed).await.unwrap();
    let source = format!("github.com/acme/argocd//manifest.json@{}", "1".repeat(40));
    let file = serde_json::to_string(&installed.manifest).unwrap();
    let fetcher = Arc::new(StaticFetcher::new());
    fetcher.serve(&source, &file);
    let (plugins, f) = (pg.clone(), fetcher.clone());
    let h = harness_with(move |st| {
        st.with_plugins(
            plugins,
            scarab_server::plugin::policy::PluginPolicy {
                enabled: true,
                namespace: "scarab-plugins".into(),
                dev_allow_tag: false,
                trusted_publishers: Vec::new(),
            },
        )
        .with_library_fetcher(f)
    });
    let (s, mut soft) = signed_in_admin(&h).await;
    let sha = scarab_server::plugin::admin::manifest_sha256(&installed.manifest);
    // The fixture's stored hash is a placeholder: compare against it.
    let body = |image: String| {
        json!({
            "image": image,
            "source": source,
            "manifest_sha256": sha,
            "expected_current_sha256": installed.manifest_sha256,
        })
    };
    let (st, b) = h
        .cookie(
            "POST",
            "/v1/orgs/acme/plugins/argocd/upgrade-fetch",
            Some(json!({ "source": source, "image": format!("ghcr.io/elsewhere/argocd@sha256:{}", "c".repeat(64)) })),
            &s,
        )
        .await;
    assert_ok(st, &b);
    assert_eq!(b["needs_step_up"], json!(true), "{b}");
    // The fixture records no source, so the source it moves to is named
    // beside the image (flow audit 0.14.0 L34).
    assert_eq!(
        b["step_up_reasons"],
        json!([
            "moves the image from `ghcr.io/acme/argocd` to `ghcr.io/elsewhere/argocd`",
            format!("manifest_source = {source}"),
            "was manifest_source = (none recorded)",
        ])
    );
    let (st, b) = h
        .cookie(
            "POST",
            "/v1/orgs/acme/plugins/argocd/upgrade",
            Some(body(format!(
                "ghcr.io/elsewhere/argocd@sha256:{}",
                "c".repeat(64)
            ))),
            &s,
        )
        .await;
    assert_step_up(st, &b, "action");
    assert!(
        b["summary"]["changes"]
            .to_string()
            .contains("moves the image"),
        "{b}"
    );
    assert_eq!(
        pg.installation("acme", "argocd")
            .await
            .unwrap()
            .unwrap()
            .image,
        installed.image
    );
    // The installed image with the same manifest asks only for the source
    // it records, which an installation from before sources were recorded
    // lacks (flow audit B14).
    let (st, b) = h
        .cookie(
            "POST",
            "/v1/orgs/acme/plugins/argocd/upgrade",
            Some(body(installed.image.clone())),
            &s,
        )
        .await;
    assert_step_up(st, &b, "action");
    assert_eq!(
        b["summary"]["changes"],
        json!([
            format!("manifest_source = {source}"),
            "was manifest_source = (none recorded)",
        ]),
        "{b}"
    );
    let (st, conf) = h.answer(&s, &mut soft, &b["challenge"]).await;
    assert_eq!(st, StatusCode::OK, "{conf}");
    let (st, b) = h
        .cookie(
            "POST",
            "/v1/orgs/acme/plugins/argocd/upgrade",
            Some(body(installed.image.clone())),
            &s,
        )
        .await;
    assert_ok(st, &b);
    assert_eq!(b["source"], json!(source));
    tdb.cleanup().await;
}
