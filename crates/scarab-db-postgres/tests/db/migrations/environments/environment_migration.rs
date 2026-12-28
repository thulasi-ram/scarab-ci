//! Migration 0057's ADR-0071 §10 backfill against a **golden corpus** of
//! legacy per-Project environments and Run history, on real Postgres.
//!
//! The schema is walked one migration at a time (as `stores/schema.rs` does) so the
//! corpus is seeded into the shapes that existed **before** 0057 — legacy
//! JSON exactly as older binaries wrote it, including rows from before
//! `require_reason` and `permit_k8s_overlay` existed — then 0057 runs, then
//! the backfill runs a **second** time. Pinned:
//!
//! - every migrated overlay and grant equals the one [`expected`] writes out
//!   for its legacy row: approvers, allowed refs, wait timer and
//!   `require_reason` carried verbatim, concurrency dropped, and a grant only
//!   where the row carried a whitelist or permitted raw overlays;
//! - every created Environment has the permissive baseline; a pre-existing
//!   c-min Environment keeps its description;
//! - eligibility is definers ∪ run-referencers, and "all projects" for a name
//!   no Project defined (referenced-only, or c-min only);
//! - the second run changes nothing — and the function is gone from the
//!   migrated schema (it is re-created here from the migration's own text);
//! - migration 0088 then drops the legacy rows and the report 0057 wrote,
//!   and leaves what 0057 made from them.

use crate::common::fresh_db;
use scarab_db_postgres::{PostgresDb, MIGRATOR};
use scarab_project::EnvironmentGovernanceChange;
use scarab_project::{
    ApprovalGateRules, EnvironmentGovernanceStore, EnvironmentProjectEligibility,
    EnvironmentProjectOverlay, EnvironmentProjectPrivilegeGrant, EnvironmentProtectionRules,
    ImageGrant, NewEnvironmentProjectEligibility,
};
use sqlx::{PgPool, Row};

/// The legacy corpus: `(org, project, name, protection JSON)`, the JSON in
/// the shapes real rows hold.
fn corpus() -> Vec<(&'static str, &'static str, &'static str, serde_json::Value)> {
    use serde_json::json;
    vec![
        // Pre-ADR-0039/0055/0057: no privileged_images, permit_k8s_overlay or
        // require_reason keys at all; the pre-ADR-0071 secret scope shape.
        (
            "acme",
            "web",
            "prod",
            json!({
                "approvers": ["alice", "bob"],
                "wait_timer": 30,
                "allowed_refs": ["refs/heads/main"],
                "concurrency": 1,
                "secret_scope": { "Environment": { "org": "acme", "repo": "web", "environment": "prod" } },
                "oidc_subject": "scarab:org/acme/repo/web/env/prod"
            }),
        ),
        // A bare `main` (never matched a symbolic ref), require_reason, and a
        // privilege whitelist — merged with `web`'s `prod` above.
        (
            "acme",
            "api",
            "prod",
            json!({
                "approvers": [],
                "wait_timer": 0,
                "allowed_refs": ["main"],
                "concurrency": 3,
                "secret_scope": { "Environment": { "org": "acme", "repo": "api", "environment": "prod" } },
                "oidc_subject": "",
                "privileged_images": [
                    { "image_digest": "sha256:aaaa", "privileged": true, "capabilities": ["NET_ADMIN"] },
                    { "image_digest": "sha256:bbbb" }
                ],
                "require_reason": true
            }),
        ),
        // Empty refs, no approvers, only a raw-overlay permission.
        (
            "acme",
            "web",
            "staging",
            json!({
                "approvers": [],
                "wait_timer": 0,
                "allowed_refs": [],
                "concurrency": 1,
                "secret_scope": { "Org": { "org": "" } },
                "oidc_subject": "",
                "permit_k8s_overlay": true
            }),
        ),
        // Tags only, and an approver listed twice.
        (
            "acme",
            "api",
            "release",
            json!({
                "approvers": ["carol", "carol"],
                "wait_timer": 0,
                "allowed_refs": ["refs/tags/v*", "refs/tags/hotfix-*"],
                "concurrency": 0,
                "secret_scope": { "Org": { "org": "" } },
                "oidc_subject": "",
                "privileged_images": [],
                "permit_k8s_overlay": false,
                "require_reason": false
            }),
        ),
        // The same name in another org is another Environment.
        (
            "globex",
            "shop",
            "prod",
            json!({
                "approvers": ["dave"],
                "wait_timer": 0,
                "allowed_refs": ["refs/heads/*"],
                "concurrency": 1,
                "secret_scope": { "Org": { "org": "" } },
                "oidc_subject": ""
            }),
        ),
    ]
}

/// What 0057 makes of each [`corpus`] row, in corpus order: the Project's
/// overlay and, where the row carried a privilege, its grant.
fn expected() -> Vec<(
    EnvironmentProjectOverlay,
    Option<EnvironmentProjectPrivilegeGrant>,
)> {
    let strings = |xs: &[&str]| xs.iter().map(|s| s.to_string()).collect::<Vec<_>>();
    let overlay = |org: &str,
                   project: &str,
                   environment: &str,
                   approvers: &[&str],
                   allowed_refs: &[&str],
                   wait_timer_s: u32,
                   require_reason: bool| EnvironmentProjectOverlay {
        org: org.into(),
        environment: environment.into(),
        project: project.into(),
        rules: EnvironmentProtectionRules {
            approvers: strings(approvers),
            allowed_refs: strings(allowed_refs),
            wait_timer_s,
            require_reason,
            approval_gate: ApprovalGateRules::default(),
        },
    };
    let grant = |org: &str,
                 project: &str,
                 environment: &str,
                 privileged_images: Vec<ImageGrant>,
                 permit_k8s_overlay: bool| EnvironmentProjectPrivilegeGrant {
        org: org.into(),
        environment: environment.into(),
        project: project.into(),
        privileged_images,
        permit_k8s_overlay,
    };
    vec![
        (
            overlay(
                "acme",
                "web",
                "prod",
                &["alice", "bob"],
                &["refs/heads/main"],
                30,
                false,
            ),
            None,
        ),
        (
            overlay("acme", "api", "prod", &[], &["main"], 0, true),
            Some(grant(
                "acme",
                "api",
                "prod",
                vec![
                    ImageGrant {
                        image_digest: "sha256:aaaa".into(),
                        privileged: true,
                        capabilities: strings(&["NET_ADMIN"]),
                    },
                    ImageGrant {
                        image_digest: "sha256:bbbb".into(),
                        privileged: false,
                        capabilities: Vec::new(),
                    },
                ],
                false,
            )),
        ),
        (
            overlay("acme", "web", "staging", &[], &[], 0, false),
            Some(grant("acme", "web", "staging", Vec::new(), true)),
        ),
        (
            overlay(
                "acme",
                "api",
                "release",
                &["carol", "carol"],
                &["refs/tags/v*", "refs/tags/hotfix-*"],
                0,
                false,
            ),
            None,
        ),
        (
            overlay(
                "globex",
                "shop",
                "prod",
                &["dave"],
                &["refs/heads/*"],
                0,
                false,
            ),
            None,
        ),
    ]
}

/// Run history: `(run id, org, project, environment)` deploy contexts.
const RUNS: &[(&str, &str, &str, &str)] = &[
    // Defined-and-run: adds nothing new.
    ("r-web-prod", "acme", "web", "prod"),
    // Referenced without a definition by a Project that never defined it:
    // must stay admitted after the migration → eligible for `prod`.
    ("r-mobile-prod", "acme", "mobile", "prod"),
    // One definer (`web`) plus a run-referencer: `ops` becomes eligible under
    // the permissive baseline with no overlay, so `web`'s rules do not govern
    // it — the report must say so even though only one Project defined it.
    ("r-ops-staging", "acme", "ops", "staging"),
    // A name no Project defined, only referenced → all projects.
    ("r-docs-preview", "acme", "docs", "preview"),
    ("r-docs-preview-2", "acme", "docs", "preview"),
];

async fn apply_through(pool: &PgPool, last_version: i64) {
    for m in MIGRATOR.iter().filter(|m| m.version <= last_version) {
        sqlx::raw_sql(&m.sql)
            .execute(pool)
            .await
            .unwrap_or_else(|e| panic!("apply migration {}: {e}", m.version));
    }
}

/// Every migration after `version`, in order: what a database migrated
/// through 0057 meets on the next upgrade, and the schema the store code
/// reads (it selects columns later migrations added, such as 0080's
/// `display_name`).
async fn apply_after(pool: &PgPool, version: i64) {
    for m in MIGRATOR.iter().filter(|m| m.version > version) {
        sqlx::raw_sql(&m.sql)
            .execute(pool)
            .await
            .unwrap_or_else(|e| panic!("apply migration {}: {e}", m.version));
    }
}

async fn apply_0057(pool: &PgPool) {
    let m = MIGRATOR
        .iter()
        .find(|m| m.version == 57)
        .expect("migration 0057 exists");
    assert_eq!(m.description, "org environment governance");
    sqlx::raw_sql(&m.sql)
        .execute(pool)
        .await
        .expect("apply 0057");
}

/// The `CREATE FUNCTION adr0071_backfill()` section of migration 0057,
/// verbatim. The migration drops the function after its one call (calling it
/// again later would loosen governance an admin has since tightened), so a
/// test that proves the second run a no-op re-creates it from the migration's
/// own text — never from a copy that could drift.
fn backfill_function_sql() -> &'static str {
    const MIGRATION: &str =
        include_str!("../../../../migrations/0057_org_environment_governance.sql");
    let start = MIGRATION
        .find("CREATE FUNCTION adr0071_backfill()")
        .expect("0057 defines the backfill");
    let end = start
        + MIGRATION[start..]
            .find("\n$$;")
            .expect("the backfill body ends with `$$;`")
        + "\n$$;".len();
    &MIGRATION[start..end]
}

async fn seed_corpus(pool: &PgPool) {
    for (org, project, name, protection) in corpus() {
        sqlx::query(
            "INSERT INTO environments (org, project, name, protection) VALUES ($1, $2, $3, $4)",
        )
        .bind(org)
        .bind(project)
        .bind(name)
        .bind(protection)
        .execute(pool)
        .await
        .unwrap();
    }
    for (id, org, project, environment) in RUNS {
        sqlx::query(
            "INSERT INTO runs (id, status, ir_version, event_schema_version, created_at,
                               updated_at, deploy_org, deploy_project, deploy_environment,
                               deploy_git_ref)
             VALUES ($1, 'succeeded', 1, 1, 0, 0, $2, $3, $4, 'refs/heads/main')",
        )
        .bind(id)
        .bind(org)
        .bind(project)
        .bind(environment)
        .execute(pool)
        .await
        .unwrap();
    }
    // An ordinary CI run: no deploy context, so it names no Environment.
    sqlx::query(
        "INSERT INTO runs (id, status, ir_version, event_schema_version, created_at, updated_at)
         VALUES ('r-ci', 'succeeded', 1, 1, 0, 0)",
    )
    .execute(pool)
    .await
    .unwrap();
    // c-min org Environments that predate 0057: `prod` (also defined per
    // Project) with its own deadline, and `sandbox`, defined nowhere else.
    for (name, deadline_ms, description) in [
        ("prod", 600_000_i64, "the c-min prod"),
        ("sandbox", 120_000, "a c-min sandbox"),
    ] {
        sqlx::query(
            "INSERT INTO org_environments
                 (org, name, description, deployment_deadline_ms, created_at, updated_at,
                  updated_by)
             VALUES ('acme', $1, $3, $2, 5, 5, 'amy')",
        )
        .bind(name)
        .bind(deadline_ms)
        .bind(description)
        .execute(pool)
        .await
        .unwrap();
    }
}

/// Every row the backfill writes, as sorted text — what "the second run is a
/// no-op" compares. Timestamps included: a no-op rewrites none.
async fn governance_snapshot(pool: &PgPool) -> Vec<String> {
    let mut out = Vec::new();
    for (table, order) in [
        ("org_environments", "org, name"),
        (
            "environment_project_eligibility",
            "org, environment, project_pattern",
        ),
        ("environment_project_overlays", "org, environment, project"),
        (
            "environment_project_privilege_grants",
            "org, environment, project",
        ),
    ] {
        let rows = sqlx::query(&format!(
            "SELECT row_to_json(t)::text AS r FROM {table} t ORDER BY {order}"
        ))
        .fetch_all(pool)
        .await
        .unwrap();
        out.extend(
            rows.iter()
                .map(|r| format!("{table}: {}", r.get::<String, _>("r"))),
        );
    }
    out
}

#[tokio::test]
async fn backfill_converts_each_legacy_row_and_is_a_no_op_the_second_time() {
    let Some(tdb) = fresh_db().await else {
        eprintln!("skipping: SCARAB_TEST_DATABASE_URL unset");
        return;
    };
    let pool = tdb.pool.clone();
    apply_through(&pool, 56).await;
    seed_corpus(&pool).await;
    apply_0057(&pool).await;

    let first = governance_snapshot(&pool).await;
    sqlx::raw_sql(backfill_function_sql())
        .execute(&pool)
        .await
        .expect("re-create the backfill the migration dropped");
    sqlx::query("SELECT adr0071_backfill()")
        .execute(&pool)
        .await
        .expect("the backfill runs again");
    assert_eq!(
        governance_snapshot(&pool).await,
        first,
        "a second backfill changes nothing"
    );

    // 0057 renamed the legacy rows and left them as they were, until 0088.
    let legacy_rows: i64 = sqlx::query_scalar("SELECT count(*) FROM legacy_project_environments")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(legacy_rows, corpus().len() as i64);

    // The store below reads today's schema (0079 adds the approval gate
    // settings, 0080 the display name), and 0088 drops the legacy rows, the
    // report and the approval history.
    apply_after(&pool, 57).await;
    for gone in [
        "legacy_project_environments",
        "environment_migration_report",
        "deployments",
    ] {
        let exists: bool = sqlx::query_scalar("SELECT to_regclass($1) IS NOT NULL")
            .bind(gone)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert!(!exists, "0088 drops {gone}");
    }
    let db = PostgresDb::with_pool(pool.clone());
    // Migration 0093 stores approvers as Principal ids (placeholders for
    // these names nobody signed in as); `principals` maps each back to the
    // name the legacy row held (ADR-0080 §6).
    let handles = |ids: Vec<String>| {
        let pool = pool.clone();
        async move {
            let mut out = Vec::with_capacity(ids.len());
            for id in ids {
                out.push(
                    sqlx::query_scalar::<_, String>("SELECT handle FROM principals WHERE id = $1")
                        .bind(&id)
                        .fetch_one(&pool)
                        .await
                        .unwrap_or(id),
                );
            }
            out
        }
    };

    // Every legacy row → exactly its expected overlay and grant.
    assert_eq!(expected().len(), corpus().len());
    for (want_overlay, want_grant) in expected() {
        let (org, project, name) = (
            want_overlay.org.as_str(),
            want_overlay.project.as_str(),
            want_overlay.environment.as_str(),
        );
        let mut g = db
            .deploy_governance(org, project, name)
            .await
            .unwrap()
            .unwrap_or_else(|| panic!("{org}/{name} has an org Environment"));
        if let Some(o) = g.overlay.as_mut() {
            o.rules.approvers = handles(std::mem::take(&mut o.rules.approvers)).await;
        }
        assert!(g.eligible, "{org}/{project} stays eligible for {name}");
        assert_eq!(
            g.overlay.as_ref(),
            Some(&want_overlay),
            "{org}/{project}/{name} overlay"
        );
        assert_eq!(
            g.privilege_grant, want_grant,
            "{org}/{project}/{name} grant"
        );
        assert_eq!(
            g.environment.protection,
            EnvironmentProtectionRules::default(),
            "{org}/{name} baseline is permissive"
        );
    }

    // The old-JSON shapes: absent keys read as off, and a bare `main` /
    // duplicate approver stay verbatim.
    let api_prod = db
        .deploy_governance("acme", "api", "prod")
        .await
        .unwrap()
        .unwrap();
    let overlay = api_prod.overlay.unwrap();
    assert_eq!(overlay.rules.allowed_refs, vec!["main".to_string()]);
    assert!(overlay.rules.require_reason);
    let grant = api_prod.privilege_grant.unwrap();
    assert_eq!(grant.privileged_images.len(), 2);
    assert!(!grant.privileged_images[1].privileged);
    let web_prod = db
        .deploy_governance("acme", "web", "prod")
        .await
        .unwrap()
        .unwrap();
    assert!(!web_prod.overlay.as_ref().unwrap().rules.require_reason);
    assert_eq!(web_prod.overlay.unwrap().rules.wait_timer_s, 30);
    assert_eq!(web_prod.privilege_grant, None, "nothing to carry");
    let carol = db
        .deploy_governance("acme", "api", "release")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        handles(carol.overlay.unwrap().rules.approvers).await,
        vec!["carol".to_string(), "carol".to_string()]
    );

    // A referenced-only Project stays admitted, with no overlay or grant —
    // the permissive rules it deployed under before.
    let mobile = db
        .deploy_governance("acme", "mobile", "prod")
        .await
        .unwrap()
        .unwrap();
    assert!(mobile.eligible);
    assert_eq!(mobile.overlay, None);
    assert_eq!(mobile.privilege_grant, None);

    // Eligibility.
    let eligibility = |org: &'static str, name: &'static str| {
        let db = &db;
        async move {
            db.deploy_governance(org, "nobody", name)
                .await
                .unwrap()
                .unwrap_or_else(|| panic!("{org}/{name} exists"))
                .environment
                .eligibility
        }
    };
    let projects = |ps: &[&str]| {
        EnvironmentProjectEligibility::Projects(ps.iter().map(|p| p.to_string()).collect())
    };
    assert_eq!(
        eligibility("acme", "prod").await,
        projects(&["api", "mobile", "web"]),
        "definers ∪ run-referencers"
    );
    assert_eq!(
        eligibility("acme", "staging").await,
        projects(&["ops", "web"]),
        "the definer ∪ its run-referencer"
    );
    assert_eq!(eligibility("acme", "release").await, projects(&["api"]));
    assert_eq!(eligibility("globex", "prod").await, projects(&["shop"]));
    assert_eq!(
        eligibility("acme", "preview").await,
        EnvironmentProjectEligibility::AllProjects,
        "referenced-only → all projects"
    );
    assert_eq!(
        eligibility("acme", "sandbox").await,
        EnvironmentProjectEligibility::AllProjects,
        "a c-min Environment no Project defined admitted everyone before"
    );
    assert!(db
        .deploy_governance("acme", "nobody", "prod")
        .await
        .unwrap()
        .is_some_and(|g| !g.eligible));

    // A c-min Environment keeps its own fields; a created one is the
    // migration's.
    let environment = |name: &'static str| {
        let db = &db;
        async move {
            db.deploy_governance("acme", "x", name)
                .await
                .unwrap()
                .unwrap()
                .environment
        }
    };
    let prod = environment("prod").await;
    assert_eq!(prod.description, "the c-min prod");
    assert_eq!(
        environment("preview").await.updated_by,
        "migration:adr-0071"
    );

    tdb.cleanup().await;
}

/// The migrated schema is what `PostgresDb::migrate` builds too: a fresh
/// database migrates through 0057 (the backfill finding nothing) and the
/// governance writes refuse an Environment that does not exist.
#[tokio::test]
async fn a_fresh_database_migrates_and_governance_writes_need_an_environment() {
    let Some(tdb) = fresh_db().await else {
        eprintln!("skipping: SCARAB_TEST_DATABASE_URL unset");
        return;
    };
    let db = PostgresDb::with_pool(tdb.pool.clone());
    db.migrate().await.expect("migrations apply");
    // The one-shot backfill is not left callable in the schema.
    let backfill_exists: bool =
        sqlx::query_scalar("SELECT to_regprocedure('adr0071_backfill()') IS NOT NULL")
            .fetch_one(&tdb.pool)
            .await
            .unwrap();
    assert!(!backfill_exists, "0057 drops adr0071_backfill()");
    assert!(db
        .deploy_governance("acme", "web", "prod")
        .await
        .unwrap()
        .is_none());
    let err = db
        .change_environment_governance(
            EnvironmentGovernanceChange::Eligibility {
                org: "acme",
                environment: "prod",
                eligibility: &NewEnvironmentProjectEligibility::parse(
                    EnvironmentProjectEligibility::AllProjects,
                )
                .unwrap(),
                expected: None,
            },
            "amy",
            1,
            None,
        )
        .await
        .unwrap_err();
    assert!(
        matches!(err, scarab_project::OrgEnvironmentError::NotFound { .. }),
        "{err:?}"
    );
    tdb.cleanup().await;
}
