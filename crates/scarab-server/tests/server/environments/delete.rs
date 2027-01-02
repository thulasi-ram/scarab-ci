//! Deleting an org Environment over HTTP, with step-up **enforced**
//! (git-bug a144fb1): a plain delete is refused while Projects hold
//! overlays, privilege grants or secrets in it, and the refusal lists them
//! with a count per kind; `?cascade=true` deletes them with it. Only an org
//! admin may delete, after a step-up, and the security log records what
//! went.
//!
//! The Environment store is a *real* Postgres (`migrated_db`; skipped without
//! `SCARAB_TEST_DATABASE_URL`). The secret store is the in-memory
//! `FakeSecrets`.

use scarab_project::EnvironmentGovernanceChange;
use std::sync::Arc;

use axum::http::StatusCode;
use serde_json::json;

use crate::common::migrated_db;
use scarab_db_postgres::PostgresDb;
use scarab_identity::{Role, Scope};
use scarab_project::{
    EnvironmentGovernanceStore, EnvironmentProjectEligibility, EnvironmentProjectOverlay,
    EnvironmentProjectPrivilegeGrant, EnvironmentProtectionRules, ImageGrant,
    NewEnvironmentProjectEligibility, OrgEnvironment, OrgEnvironmentStore,
};
use scarab_secrets::{SecretProvider, SecretScope};
use scarab_testkit::FakeSecrets;

use crate::step_up_harness::*;

const PROD: &str = "/v1/orgs/acme/environments/prod";

fn env_scope(project: &str, environment: &str) -> SecretScope {
    SecretScope::EnvironmentProject {
        org: "acme".into(),
        project: project.into(),
        environment: environment.into(),
    }
}

struct Fixture {
    h: Harness,
    pg: Arc<PostgresDb>,
    secrets: Arc<FakeSecrets>,
    tdb: crate::common::TestDb,
}

/// `prod` in `acme` admitting `web*` and `api`, with an overlay for `web`,
/// a grant for `api`, two secrets of `web` and one of `api` in it; and a
/// `staging` secret and a Project-wide secret a delete of `prod` must keep.
async fn fixture() -> Option<Fixture> {
    let tdb = migrated_db().await?;
    let pg = Arc::new(PostgresDb::with_pool(tdb.pool.clone()));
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
                EnvironmentProjectEligibility::Projects(vec!["api".into(), "web*".into()]),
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
    pg.change_environment_governance(
        EnvironmentGovernanceChange::ProjectOverlay {
            overlay: &EnvironmentProjectOverlay {
                org: "acme".into(),
                environment: "prod".into(),
                project: "web".into(),
                rules: EnvironmentProtectionRules {
                    approvers: vec!["bob".into()],
                    ..Default::default()
                },
            },
            expected: None,
        },
        "seed",
        3,
        None,
    )
    .await
    .unwrap();
    pg.change_environment_governance(
        EnvironmentGovernanceChange::ProjectPrivilegeGrant {
            grant: &EnvironmentProjectPrivilegeGrant {
                org: "acme".into(),
                environment: "prod".into(),
                project: "api".into(),
                privileged_images: vec![ImageGrant {
                    image_digest: format!("sha256:{}", "a".repeat(64)),
                    privileged: true,
                    capabilities: vec![],
                }],
                permit_k8s_overlay: false,
            },
            expected: None,
        },
        "seed",
        4,
        None,
    )
    .await
    .unwrap();
    let secrets = Arc::new(
        FakeSecrets::new()
            .with_secret(&env_scope("web", "prod"), "DB_PASSWORD", b"web-pw")
            .with_secret(&env_scope("web", "prod"), "API_KEY", b"web-key")
            .with_secret(&env_scope("api", "prod"), "DB_PASSWORD", b"api-pw")
            .with_secret(&env_scope("web", "staging"), "DB_PASSWORD", b"stg")
            // The org's own value for prod.
            .with_secret(
                &SecretScope::OrgEnvironment {
                    org: "acme".into(),
                    environment: "prod".into(),
                },
                "DEPLOY_ROLE",
                b"org-role",
            )
            .with_secret(
                &SecretScope::Repo {
                    org: "acme".into(),
                    repo: "web".into(),
                },
                "SHARED",
                b"shared",
            ),
    );
    let (pg_envs, app_secrets) = (pg.clone(), secrets.clone());
    let h = harness_with(move |st| {
        st.with_org_environments(pg_envs.clone())
            .with_environment_governance(pg_envs.clone())
            .with_cloud_identities(pg_envs)
            .with_secrets(app_secrets)
    });
    Some(Fixture {
        h,
        pg,
        secrets,
        tdb,
    })
}

/// Every secret key of `env`, as `project/key`, sorted.
async fn secret_keys(f: &Fixture, env: &str) -> Vec<String> {
    let mut out = Vec::new();
    for (scope, keys) in f.secrets.secret_scopes("acme").await.unwrap() {
        if let SecretScope::EnvironmentProject {
            project,
            environment,
            ..
        } = scope
        {
            if environment == env {
                out.extend(keys.iter().map(|key| format!("{project}/{key}")));
            }
        }
    }
    out.sort();
    out
}

#[tokio::test]
async fn a_plain_delete_lists_what_blocks_it_and_a_cascade_deletes_it_all() {
    let Some(f) = fixture().await else {
        return;
    };
    let h = &f.h;
    h.grant("amy", Scope::Org("acme".into()), Role::Owner).await;
    let s = h.browser_session(owner("amy")).await;
    let mut soft = passkey();
    h.enroll(&s, &mut soft, "Laptop").await;
    let cascade = format!("{PROD}?cascade=true");

    // A step-up first, as for any secret delete: no window, nothing goes.
    let (st, b) = h.cookie("DELETE", &cascade, None, &s).await;
    assert_step_up(st, &b, "window");
    assert_eq!(b["op"], "environment.delete", "{b}");
    assert!(f
        .pg
        .get_org_environment("acme", "prod")
        .await
        .unwrap()
        .is_some());
    h.open_window(&s, &mut soft).await;

    // A misspelt `cascade` is 400 naming it, not a plain delete (flow
    // audit 0.14.0 L47).
    let (st, b) = h
        .cookie("DELETE", &format!("{PROD}?cascde=true"), None, &s)
        .await;
    assert_eq!(st, StatusCode::BAD_REQUEST, "{b}");
    assert!(b.to_string().contains("cascde"), "{b}");
    assert!(f
        .pg
        .get_org_environment("acme", "prod")
        .await
        .unwrap()
        .is_some());

    // Without `cascade`: 409, and the body names every holder by kind.
    let (st, b) = h.cookie("DELETE", PROD, None, &s).await;
    assert_eq!(st, StatusCode::CONFLICT, "{b}");
    assert_eq!(b["code"], "environment_in_use", "{b}");
    assert_eq!(b["overlay_count"], 1, "{b}");
    assert_eq!(b["privilege_grant_count"], 1, "{b}");
    assert_eq!(b["secret_count"], 4, "{b}");
    assert_eq!(b["org_secrets"], json!(["DEPLOY_ROLE"]), "{b}");
    assert_eq!(b["overlays"], json!(["web"]));
    assert_eq!(b["privilege_grants"], json!(["api"]));
    assert_eq!(
        b["secrets"],
        json!([
            { "project": "api", "keys": ["DB_PASSWORD"] },
            { "project": "web", "keys": ["API_KEY", "DB_PASSWORD"] },
        ])
    );
    assert!(f
        .pg
        .get_org_environment("acme", "prod")
        .await
        .unwrap()
        .is_some());
    assert_eq!(secret_keys(&f, "prod").await.len(), 3, "nothing deleted");

    // With it: the Environment, its overlay, grant and secrets go.
    let (st, b) = h.cookie("DELETE", &cascade, None, &s).await;
    assert_eq!(st, StatusCode::NO_CONTENT, "{b}");
    assert!(f
        .pg
        .get_org_environment("acme", "prod")
        .await
        .unwrap()
        .is_none());
    assert_eq!(secret_keys(&f, "prod").await, Vec::<String>::new());
    let org_prod = SecretScope::OrgEnvironment {
        org: "acme".into(),
        environment: "prod".into(),
    };
    assert!(f.secrets.list_scoped(&org_prod).await.unwrap().is_empty());
    // Created again, the name starts with nothing of the old one.
    let (st, b) = h.cookie("PUT", PROD, Some(json!({})), &s).await;
    assert!(st.is_success(), "{st} {b}");
    assert_eq!(
        f.pg.environment_projects("acme", "prod").await.unwrap(),
        vec![]
    );
    // Another Environment's secret and a Project-wide one stay.
    assert_eq!(secret_keys(&f, "staging").await, vec!["web/DB_PASSWORD"]);
    assert!(f
        .secrets
        .get(
            &SecretScope::Repo {
                org: "acme".into(),
                repo: "web".into()
            },
            "SHARED"
        )
        .await
        .is_ok());

    // The security log records what went, by name.
    let completed = h.events("op.completed").await;
    let deleted = completed
        .iter()
        .find(|e| e.op.as_deref() == Some("environment.delete") && e.detail["status"] == 204)
        .unwrap_or_else(|| panic!("no completed delete: {completed:?}"));
    assert_eq!(
        deleted.detail["deleted"],
        json!({
            "cascade": true,
            "overlay_count": 1,
            "privilege_grant_count": 1,
            "secret_count": 4,
            "overlays": ["web"],
            "privilege_grants": ["api"],
            "secrets": [
                { "project": "api", "keys": ["DB_PASSWORD"] },
                { "project": "web", "keys": ["API_KEY", "DB_PASSWORD"] },
            ],
            "org_secrets": ["DEPLOY_ROLE"],
            // The cascade deletes the Environment's cloud identities too;
            // this one has none.
            "cloud_identity_count": 0,
            "cloud_identities": [],
        })
    );
    f.tdb.cleanup().await;
}

/// The admin of a Project holding an overlay cannot delete the Environment,
/// with or without `cascade`, even after a step-up: deleting stays an org
/// admin's. An org member is refused before any step-up is asked.
#[tokio::test]
async fn only_an_org_admin_deletes_with_cascade() {
    let Some(f) = fixture().await else {
        return;
    };
    let h = &f.h;
    h.grant(
        "pat",
        Scope::Project {
            org: "acme".into(),
            name: "web".into(),
        },
        Role::Admin,
    )
    .await;
    h.grant("mo", Scope::Org("acme".into()), Role::Member).await;
    for who in ["pat", "mo"] {
        let s = h.browser_session(scoped(who)).await;
        if who == "pat" {
            // An admin somewhere is asked for a step-up first.
            let mut soft = passkey();
            h.enroll(&s, &mut soft, "Laptop").await;
            h.open_window(&s, &mut soft).await;
        }
        for uri in [PROD.to_string(), format!("{PROD}?cascade=true")] {
            let (st, b) = h.cookie("DELETE", &uri, None, &s).await;
            assert_eq!(st, StatusCode::FORBIDDEN, "{who} {uri}: {b}");
            assert_eq!(b, json!("insufficient role"), "{who} {uri}");
        }
    }
    assert!(f
        .pg
        .get_org_environment("acme", "prod")
        .await
        .unwrap()
        .is_some());
    assert_eq!(secret_keys(&f, "prod").await.len(), 3);
    f.tdb.cleanup().await;
}

/// A create of a name whose earlier Environment left secrets behind is
/// refused (409), whether the org's or a Project's are left: the new
/// Environment would otherwise take them over. Once they are deleted the
/// create goes through. A replace of an existing Environment is not checked.
#[tokio::test]
async fn a_create_over_leftover_secrets_of_the_name_is_refused() {
    let Some(f) = fixture().await else {
        return;
    };
    let h = &f.h;
    h.grant("amy", Scope::Org("acme".into()), Role::Owner).await;
    let s = h.browser_session(owner("amy")).await;
    let qa = "/v1/orgs/acme/environments/qa";
    let org_qa = SecretScope::OrgEnvironment {
        org: "acme".into(),
        environment: "qa".into(),
    };
    let secret = |key: &str| scarab_secrets::Secret {
        key: key.into(),
        value: b"left".to_vec(),
    };

    // The org's value for `qa` is left.
    f.secrets.put(&org_qa, secret("DEPLOY_ROLE")).await.unwrap();
    let (st, b) = h.cookie("PUT", qa, Some(json!({})), &s).await;
    assert_eq!(st, StatusCode::CONFLICT, "{b}");
    assert!(b.to_string().contains("DEPLOY_ROLE"), "{b}");
    f.secrets.delete(&org_qa, "DEPLOY_ROLE").await.unwrap();

    // A Project's value for `qa` is left.
    f.secrets
        .put(&env_scope("web", "qa"), secret("DB_PASSWORD"))
        .await
        .unwrap();
    let (st, b) = h.cookie("PUT", qa, Some(json!({})), &s).await;
    assert_eq!(st, StatusCode::CONFLICT, "{b}");
    assert!(b.to_string().contains("web"), "{b}");
    assert!(f
        .pg
        .get_org_environment("acme", "qa")
        .await
        .unwrap()
        .is_none());
    f.secrets
        .delete(&env_scope("web", "qa"), "DB_PASSWORD")
        .await
        .unwrap();

    // Nothing left: created.
    let (st, b) = h.cookie("PUT", qa, Some(json!({})), &s).await;
    assert!(st.is_success(), "{st} {b}");

    // `prod` exists and holds secrets: a replace of it is not refused.
    let (st, b) = h
        .cookie("PUT", PROD, Some(json!({ "description": "live" })), &s)
        .await;
    assert!(st.is_success(), "{st} {b}");
    f.tdb.cleanup().await;
}

/// A cloud identity at one of an Environment's scopes holds it as a secret
/// does: a plain delete names it, a cascade deletes it, and an identity of
/// another Environment stays.
/// Kills: a delete that leaves an Environment's identities behind, to be
/// served again by an Environment created later under the same name.
#[tokio::test]
async fn a_cloud_identity_holds_its_environment_and_a_cascade_deletes_it() {
    use scarab_cloud_identity::{
        CloudIdentity, CloudIdentityForm, CloudIdentityId, CloudIdentityName, CloudIdentityService,
        CloudIdentityStore,
    };
    let Some(f) = fixture().await else {
        return;
    };
    let identity = |seed: u8, scope: SecretScope| CloudIdentity {
        usable_before_approval: false,
        only_library: None,
        id: CloudIdentityId::from_random_bytes([seed; 24]),
        scope,
        name: CloudIdentityName::parse("deploy").unwrap(),
        service: CloudIdentityService::new(
            CloudIdentityForm::Token,
            Some("sts.example".into()),
            None,
            None,
        )
        .unwrap(),
        created_at: 1,
        updated_at: 1,
        created_by: "seed".into(),
    };
    let org_prod = SecretScope::OrgEnvironment {
        org: "acme".into(),
        environment: "prod".into(),
    };
    for (seed, scope) in [
        (1, org_prod),
        (2, env_scope("web", "prod")),
        (3, env_scope("web", "staging")),
    ] {
        assert!(f
            .pg
            .insert_cloud_identity(&identity(seed, scope))
            .await
            .unwrap());
    }
    let h = &f.h;
    h.grant("amy", Scope::Org("acme".into()), Role::Owner).await;
    let s = h.browser_session(owner("amy")).await;
    let mut soft = passkey();
    h.enroll(&s, &mut soft, "Laptop").await;
    h.open_window(&s, &mut soft).await;

    let (st, b) = h.cookie("DELETE", PROD, None, &s).await;
    assert_eq!(st, StatusCode::CONFLICT, "{b}");
    assert_eq!(b["cloud_identity_count"], 2, "{b}");

    let (st, b) = h
        .cookie("DELETE", &format!("{PROD}?cascade=true"), None, &s)
        .await;
    assert_eq!(st, StatusCode::NO_CONTENT, "{b}");
    let left = f.pg.cloud_identities_of("acme").await.unwrap();
    assert_eq!(left.len(), 1, "{left:?}");
    assert_eq!(left[0].scope, env_scope("web", "staging"));
    f.tdb.cleanup().await;
}

/// A cascade on a name with no Environment is 404 and deletes nothing
/// (flow audit 0.18.0 L13): the secrets left under the name are orphans,
/// listed and deleted one by one.
/// Kills: a cascade that deletes the orphaned secrets and identities, then
/// answers 404 with nothing recorded.
#[tokio::test]
async fn a_cascade_on_a_name_with_no_environment_deletes_nothing() {
    let Some(f) = fixture().await else {
        return;
    };
    let h = &f.h;
    h.grant("amy", Scope::Org("acme".into()), Role::Owner).await;
    let s = h.browser_session(owner("amy")).await;
    let mut soft = passkey();
    h.enroll(&s, &mut soft, "Laptop").await;
    h.open_window(&s, &mut soft).await;

    // The fixture leaves `web`'s `staging` secret with no `staging`
    // Environment.
    let (st, b) = h
        .cookie(
            "DELETE",
            "/v1/orgs/acme/environments/staging?cascade=true",
            None,
            &s,
        )
        .await;
    assert_eq!(st, StatusCode::NOT_FOUND, "{b}");
    assert_eq!(secret_keys(&f, "staging").await, ["web/DB_PASSWORD"]);
    f.tdb.cleanup().await;
}
