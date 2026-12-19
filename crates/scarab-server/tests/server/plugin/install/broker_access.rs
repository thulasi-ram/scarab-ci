//! The broker in front of installed plugins: tokens, the kill switch, held
//! installations, scrubbed 500s, step-up, and the broker journal.

use std::sync::Arc;

use axum::http::StatusCode;
use serde_json::{json, Value};

use scarab_identity::{Binding, BindingOrigin, Principal, RbacStore, Role, Scope};
use scarab_plugin::{InstallationState, PluginStore, RuntimeStatus};
use scarab_server::test_support::ARGOCD_MANIFEST_SOURCE;
use scarab_server::{broker, router, AppState};
use scarab_testkit::{FakeAuthenticator, InMemoryRbac, InMemorySessions};

use crate::plugin::install::{
    apps, argocd, call, call_with_headers, fetch, install, installed, migrated, state, whoami, Apps,
};

#[tokio::test]
async fn a_bad_unmapped_or_foreign_token_is_401_and_healthz_needs_none() {
    let Some((tdb, pg)) = migrated().await else {
        return;
    };
    let apps = apps(pg);
    let token = install(&apps.public, "acme", "argocd").await;
    let id = token.strip_prefix("tok-").unwrap();
    let (status, _) = call(
        &apps.broker,
        "GET",
        "/_scarab/plugin/v1/healthz",
        None,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    for bearer in [
        None,
        Some("garbage".to_string()),
        // A ServiceAccount that maps to no installation (a reinstall's old
        // id, say).
        Some("tok-ffffffffff".to_string()),
        // The right ServiceAccount name, outside the plugin namespace.
        Some(format!("foreign-{id}")),
    ] {
        let (status, _) = whoami(&apps, bearer.as_deref()).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{bearer:?}");
    }
    let (status, me) = whoami(&apps, Some(&token)).await;
    assert_eq!(status, StatusCode::OK, "the real token gets in");
    assert_eq!(me["name"], json!("argocd"));
    tdb.cleanup().await;
}

#[tokio::test]
async fn a_kill_refuses_the_very_next_request_and_enable_restores_it() {
    let Some((tdb, pg)) = migrated().await else {
        return;
    };
    let apps = apps(pg);
    let token = install(&apps.public, "acme", "argocd").await;
    let (status, _) = whoami(&apps, Some(&token)).await;
    assert_eq!(status, StatusCode::OK);

    let (status, killed) = call(
        &apps.public,
        "POST",
        "/v1/orgs/acme/plugins/argocd/kill",
        None,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{killed}");
    assert_eq!(killed["state"], json!("killed"));
    // The token itself is still valid: the refusal is the kill switch's.
    let (status, body) = whoami(&apps, Some(&token)).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");

    let (status, _) = call(
        &apps.public,
        "POST",
        "/v1/orgs/acme/plugins/argocd/enable",
        None,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (status, _) = whoami(&apps, Some(&token)).await;
    assert_eq!(status, StatusCode::OK);
    tdb.cleanup().await;
}

/// git-bug da0af59 (8): an installation the plugin runtime has held (its
/// isolation probe failed, or the runtime refused it) is refused by the
/// broker, though its state is still Enabled; a later Running restores it.
#[tokio::test]
async fn the_broker_refuses_an_installation_the_runtime_held() {
    let Some((tdb, pg)) = migrated().await else {
        return;
    };
    let apps = apps(pg.clone());
    let token = install(&apps.public, "acme", "argocd").await;
    let id = token.strip_prefix("tok-").unwrap().to_string();
    assert_eq!(whoami(&apps, Some(&token)).await.0, StatusCode::OK);

    for held in [RuntimeStatus::ProbeFailed, RuntimeStatus::Error] {
        assert!(pg
            .set_runtime_status(&id, InstallationState::Enabled, 0, held, "held", None)
            .await
            .unwrap());
        let (status, body) = whoami(&apps, Some(&token)).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{held:?}: {body}");
        assert!(
            body.to_string().contains("held by the plugin runtime"),
            "{body}"
        );
    }
    assert!(pg
        .set_runtime_status(
            &id,
            InstallationState::Enabled,
            0,
            RuntimeStatus::Running,
            "",
            Some(1)
        )
        .await
        .unwrap());
    assert_eq!(whoami(&apps, Some(&token)).await.0, StatusCode::OK);
    tdb.cleanup().await;
}

/// git-bug da0af59 (8, red team): a workload that is merely failing (a
/// crash loop, an image pull, a quota refusal) records `error` with the
/// probe that let it run. It was never held, and the broker serves it.
#[tokio::test]
async fn a_failing_workload_is_not_a_held_installation() {
    let Some((tdb, pg)) = migrated().await else {
        return;
    };
    let apps = apps(pg.clone());
    let token = install(&apps.public, "acme", "argocd").await;
    let id = token.strip_prefix("tok-").unwrap().to_string();
    assert!(pg
        .set_runtime_status(
            &id,
            InstallationState::Enabled,
            0,
            RuntimeStatus::Error,
            "CrashLoopBackOff: back-off 40s restarting failed container",
            Some(1),
        )
        .await
        .unwrap());
    let (status, body) = whoami(&apps, Some(&token)).await;
    assert_eq!(
        status,
        StatusCode::OK,
        "a crash-looping Pod was never held: {body}"
    );
    tdb.cleanup().await;
}

/// Red-team F-5: a broker 500 tells the plugin only its request id; the
/// store's own words go to the server log.
#[tokio::test]
async fn a_broker_500_carries_no_internal_detail() {
    let Some((tdb, pg)) = migrated().await else {
        return;
    };
    let apps = apps(pg);
    let token = install(&apps.public, "acme", "argocd").await;
    // Break the store for real: the installation read now fails.
    sqlx::query("ALTER TABLE plugin_installations RENAME COLUMN manifest TO manifest_gone")
        .execute(&tdb.pool)
        .await
        .unwrap();
    let (status, headers, body) = call_with_headers(
        &apps.broker,
        "GET",
        "/_scarab/plugin/v1/whoami",
        Some(&token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{body}");
    let id = headers["x-request-id"].to_str().unwrap();
    assert_eq!(body, format!("internal error; request id {id}"));
    tdb.cleanup().await;
}

/// `state` with step-up ENFORCED (ADR-0073), over in-memory step-up stores.
fn enforced(st: AppState) -> AppState {
    st.with_step_up(scarab_server::step_up::StepUpService::new(
        Arc::new(scarab_testkit::InMemoryPasskeys::new()),
        Arc::new(scarab_testkit::InMemoryChallenges::new()),
        Arc::new(scarab_testkit::InMemoryStepUp::new()),
        Arc::new(scarab_testkit::InMemorySecurityEvents::new()),
        Arc::new(scarab_secrets_postgres::PostgresSecrets::with_keys(
            // The production sealer; a lazy pool never connects.
            sqlx::postgres::PgPoolOptions::new()
                .connect_lazy("postgres://unused@localhost/unused")
                .unwrap(),
            scarab_secrets_postgres::MasterKeySet::new(vec![[7u8; 32]]).unwrap(),
        )),
        scarab_webauthn::RelyingParty::from_public_url("https://ci.example.com", "Scarab").unwrap(),
    ))
}

/// ADR-0073 C5: with step-up ENFORCED the plugin's broker calls are exactly
/// as before — the CredentialBroker is its own listener, a PluginPrincipal
/// never meets the step-up guard — while the very same state's public API
/// does enforce it.
#[tokio::test]
async fn under_enforced_step_up_the_broker_is_unchanged() {
    let Some((tdb, pg)) = migrated().await else {
        return;
    };
    let off = state(pg, true);
    let on = enforced(off.clone());
    assert!(on.step_up.is_enforced());
    // The public API of the enforced state refuses the crown jewel …
    let (status, body) = call(
        &router(on.clone()),
        "POST",
        "/v1/orgs/acme/plugins",
        None,
        Some(argocd("argocd-prod")),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(body["code"], json!("step_up_required"));
    assert_eq!(
        installed(&router(off.clone()), "acme").await,
        Vec::<String>::new(),
        "nothing is installed without the step-up"
    );
    // Reading a manifest to review installs nothing, so it needs no step-up.
    let (status, fetched) = fetch(&router(on.clone()), "acme", ARGOCD_MANIFEST_SOURCE).await;
    assert_eq!(status, StatusCode::OK, "{fetched}");
    // … so the admin side is set up with it off (it is not under test).
    let apps = Apps {
        public: router(off),
        broker: broker::router(on),
    };
    let token = install(&apps.public, "acme", "argocd-prod").await;

    let (status, whoami) = call(
        &apps.broker,
        "GET",
        "/_scarab/plugin/v1/whoami",
        Some(&token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{whoami}");
    assert_eq!(whoami["principal"], json!("plugin:argocd-prod"));
    let (status, healthz) = call(
        &apps.broker,
        "GET",
        "/_scarab/plugin/v1/healthz",
        None,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{healthz}");
    tdb.cleanup().await;
}

/// One journal row of installation `id`, as the broker would write it.
fn journal_row(
    id: &str,
    phase: scarab_plugin::BrokerJournalPhase,
    started_at: i64,
    query: Option<&str>,
    denied_reason: Option<&str>,
) -> scarab_plugin::BrokerJournalEntry {
    scarab_plugin::BrokerJournalEntry {
        request_id: format!("req-{started_at}"),
        phase,
        installation_id: id.into(),
        slot: "argocd".into(),
        connection: Some("default".into()),
        method: "GET".into(),
        path: format!("/api/v1/applications/app-{started_at}"),
        upstream_path: Some(format!("/api/v1/applications/app-{started_at}")),
        query: query.map(str::to_string),
        rule: Some("GET /api/v1/applications/*".into()),
        status: Some(200),
        bytes: None,
        started_at,
        duration_ms: Some(3),
        denied_reason: denied_reason.map(str::to_string),
    }
}

/// An org admin reads an installation's broker journal newest first, a page
/// at a time, narrowed by phase or to denied rows, with query keys but never
/// query values. A member is refused; another org's installation is not
/// found.
#[tokio::test]
async fn an_org_admin_reads_the_broker_journal_newest_first_by_page() {
    use scarab_plugin::BrokerJournalPhase::{End, Head, Refused};
    let Some((tdb, pg)) = migrated().await else {
        return;
    };
    let scoped = |subject: &str| Principal {
        subject: subject.into(),
        handle: String::new(),
        display_name: None,
        roles: vec![],
    };
    let auth = Arc::new(
        FakeAuthenticator::new()
            .with_credential("ada-code", scoped("ada"))
            .with_credential("mel-code", scoped("mel")),
    );
    let rbac = Arc::new(InMemoryRbac::new());
    for (subject, role) in [("ada", Role::Admin), ("mel", Role::Member)] {
        rbac.grant(
            &Binding {
                subject: subject.into(),
                scope: Scope::Org("acme".into()),
                role,
            },
            BindingOrigin::Native,
        )
        .await
        .unwrap();
    }
    let app = router(
        state(pg.clone(), true)
            .with_auth(auth, Arc::new(InMemorySessions::new()))
            .with_rbac(rbac),
    );
    let session = |credential: &'static str| {
        let app = app.clone();
        async move {
            let (_, body) = call(
                &app,
                "POST",
                "/v1/auth/login",
                None,
                Some(json!({ "credential": credential })),
            )
            .await;
            body["session"].as_str().unwrap().to_string()
        }
    };
    let (ada, mel) = (session("ada-code").await, session("mel-code").await);
    let (status, installed) = call(
        &app,
        "POST",
        "/v1/orgs/acme/plugins",
        Some(&ada),
        Some(argocd("argocd")),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{installed}");
    let acme = installed["id"].as_str().unwrap().to_string();
    let open = apps(pg.clone());
    let globex = install(&open.public, "globex", "globex-argo").await;
    let globex = globex.strip_prefix("tok-").unwrap().to_string();

    // Oldest first.
    pg.append_broker_journal(&[
        journal_row(&acme, End, 1, Some("projects=prod"), None),
        journal_row(
            &acme,
            Refused,
            2,
            Some("token=s3cret&projects=prod"),
            Some("query"),
        ),
        journal_row(&globex, End, 2, None, None),
        journal_row(&acme, Head, 3, None, None),
        journal_row(&acme, End, 4, None, Some("cut: killed")),
        journal_row(&acme, Refused, 5, None, Some("no read rule")),
    ])
    .await
    .unwrap();

    let read = |query: &str| {
        let (app, ada) = (app.clone(), ada.clone());
        let uri = format!("/v1/orgs/acme/plugins/argocd/broker-journal{query}");
        async move {
            let (status, body) = call(&app, "GET", &uri, Some(&ada), None).await;
            assert_eq!(status, StatusCode::OK, "{uri}: {body}");
            body
        }
    };
    let started = |page: &Value| -> Vec<i64> {
        page["entries"]
            .as_array()
            .unwrap()
            .iter()
            .map(|e| e["started_at"].as_i64().unwrap())
            .collect()
    };

    let all = read("").await;
    assert_eq!(started(&all), vec![5, 4, 3, 2, 1]);
    assert_eq!(all["next_before"], Value::Null);
    let refused = &all["entries"][3];
    assert_eq!(refused["phase"], json!("refused"));
    assert_eq!(refused["denied_reason"], json!("query"));
    assert_eq!(refused["query_keys"], json!(["token", "projects"]));
    assert!(
        !all.to_string().contains("s3cret"),
        "a query value is never returned: {all}"
    );

    let first = read("?limit=2").await;
    assert_eq!(started(&first), vec![5, 4]);
    let before = first["next_before"].as_i64().expect("an older page");
    let second = read(&format!("?limit=2&before={before}")).await;
    assert_eq!(started(&second), vec![3, 2]);
    let before = second["next_before"].as_i64().expect("an older page");
    let last = read(&format!("?limit=2&before={before}")).await;
    assert_eq!(started(&last), vec![1]);
    assert_eq!(last["next_before"], Value::Null);

    assert_eq!(started(&read("?phase=refused").await), vec![5, 2]);
    assert_eq!(started(&read("?denied=true").await), vec![5, 4, 2]);
    assert_eq!(started(&read("?phase=end&denied=true").await), vec![4]);

    let (status, _) = call(
        &app,
        "GET",
        "/v1/orgs/acme/plugins/argocd/broker-journal?phase=killed",
        Some(&ada),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "an unknown phase");
    let (status, _) = call(
        &app,
        "GET",
        "/v1/orgs/acme/plugins/argocd/broker-journal",
        Some(&mel),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "a member reads the journal");
    let (status, _) = call(
        &app,
        "GET",
        "/v1/orgs/acme/plugins/globex-argo/broker-journal",
        Some(&ada),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "another org's installation");
    tdb.cleanup().await;
}
