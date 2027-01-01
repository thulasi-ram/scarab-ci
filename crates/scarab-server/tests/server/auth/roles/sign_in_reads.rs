//! What a person who signs in can read before they hold a role (ADR-0111 §1),
//! through the real router: the global role a session carries in each mode,
//! and, where reading needs a role, that no route reads for a person without
//! one.

use std::sync::Arc;

use axum::http::{Method, StatusCode};
use serde_json::{json, Value};
use tower::ServiceExt;

use crate::auth::step_up::routes::concrete;
use crate::step_up_harness::*;
use scarab_engine::stores::*;
use scarab_engine::{RunId, Timestamp};
use scarab_forge::{ForgeConnection, ForgeConnectionStore, ForgeKind, RepoRef};
use scarab_identity::{Principal, ProviderIdentity, Role, Scope};
use scarab_project::EnvironmentProjectEligibility;
use scarab_server::config::SignInReads;
use scarab_server::{route_table, AppState};
use scarab_testkit::{
    InMemoryDb, InMemoryEnvironmentGovernance, InMemoryIdentities, InMemoryLibraries,
    InMemoryMemberGroups, InMemoryOAuth, InMemoryPolicies, InMemorySecurityEvents,
};

/// `who`, as a person the identity store knows; their id is their handle.
fn known(identities: &InMemoryIdentities, who: &str) {
    let account = ProviderIdentity {
        provider: "default".into(),
        external_id: format!("id-{who}"),
        handle: who.into(),
        email: None,
        email_verified: false,
        display_name: None,
    };
    identities.seed(who, &account);
}

fn with_roles(who: &str, roles: &[Role]) -> Principal {
    Principal {
        roles: roles.to_vec(),
        ..scoped(who)
    }
}

/// The global role of a request is decided from the session's stored roles,
/// the owners list as it is now and the setting. Carl is on the list, bob is
/// not.
/// Kills: a Reader of every org where signing in gives none, from a session
/// stored before the setting; a session that gains Owner; a person taken off
/// the list who keeps it; and a read of the accounts on every request of
/// somebody who is no owner.
#[tokio::test]
async fn the_global_role_of_a_session_follows_the_setting() {
    use Role::{Owner, Viewer};
    for (mode, who, stored, now) in [
        (SignInReads::Everyone, "bob", None, None),
        (SignInReads::Everyone, "bob", Some(Viewer), Some("Viewer")),
        (SignInReads::Everyone, "bob", Some(Owner), Some("Viewer")),
        (SignInReads::Everyone, "carl", Some(Viewer), Some("Viewer")),
        (SignInReads::Everyone, "carl", Some(Owner), Some("Owner")),
        (SignInReads::Roles, "bob", None, None),
        (SignInReads::Roles, "bob", Some(Viewer), None),
        (SignInReads::Roles, "bob", Some(Owner), None),
        (SignInReads::Roles, "carl", Some(Viewer), None),
        (SignInReads::Roles, "carl", Some(Owner), Some("Owner")),
    ] {
        let case = format!("{mode:?}: {who} stored as {stored:?}");
        let identities = Arc::new(InMemoryIdentities::new());
        known(&identities, "bob");
        known(&identities, "carl");
        let store = identities.clone();
        let h = harness_with(|st| {
            st.with_identities(store)
                .with_oauth_login(provider_with_owners(&["carl"]))
                .with_sign_in_reads(mode)
        });
        let stored: Vec<Role> = stored.into_iter().collect();
        let s = h.browser_session(with_roles(who, &stored)).await;

        let (st, me) = h.cookie("GET", "/v1/me", None, &s).await;
        assert_eq!(st, StatusCode::OK, "{case}: {me}");
        let now: Vec<&str> = now.into_iter().collect();
        assert_eq!(me["roles"], json!(now), "{case}");
        assert_eq!(me["no_role"], json!(now.is_empty()), "{case}");

        // Only a session stored as an owner's asks the accounts anything.
        identities.fail_reads(true);
        let (st, body) = h.cookie("GET", "/v1/runs", None, &s).await;
        let wanted = if stored == [Owner] {
            StatusCode::SERVICE_UNAVAILABLE
        } else {
            StatusCode::OK
        };
        assert_eq!(st, wanted, "{case}: {body}");
    }
}

/// The repositories and Runs of two orgs: acme has `web` and `payments`,
/// globex has `site`, and each repository has one Run.
async fn two_orgs(registry: &InMemoryDb) {
    for org in ["acme", "globex"] {
        registry
            .put_connection(&ForgeConnection {
                id: format!("gh-{org}"),
                kind: ForgeKind::GitHub,
                base_url: "https://api.github.com".into(),
                credential_ref: "github-app".into(),
                org: Some(org.into()),
                installation_id: None,
                account_id: None,
                account_login: None,
            })
            .await
            .unwrap();
    }
    for (org, name) in [("acme", "web"), ("acme", "payments"), ("globex", "site")] {
        bind(registry, org, name).await;
    }
}

async fn bind(registry: &InMemoryDb, org: &str, name: &str) {
    let repo = RepoRef {
        owner: org.into(),
        name: name.into(),
    };
    registry
        .bind_repo(&format!("gh-{org}"), &repo, org, name)
        .await
        .unwrap();
}

async fn run_of(h: &Harness, id: &str, org: &str, project: &str) {
    let run = RunId(id.into());
    h.db.create_run(&run, 1, 1, Timestamp(T0)).await.unwrap();
    h.db.set_run_tenant(&run, org, project).await.unwrap();
}

/// A server where reading needs a role, with the stores its read routes ask.
fn reading_needs_a_role(registry: Arc<InMemoryDb>, people: &[&str]) -> Harness {
    let identities = Arc::new(InMemoryIdentities::new());
    for who in people {
        known(&identities, who);
    }
    let governance = Arc::new(InMemoryEnvironmentGovernance::new().with_environment(
        "acme",
        "prod",
        EnvironmentProjectEligibility::AllProjects,
    ));
    let groups = Arc::new(InMemoryMemberGroups::new(
        governance.clone(),
        Arc::new(InMemorySecurityEvents::new()),
    ));
    groups.seed("acme", "~g_1", "deployers", &["ada"]);
    harness_with(move |st: AppState| {
        st.with_identities(identities)
            .with_forge_connections(registry)
            .with_environment_governance(governance)
            .with_member_groups(groups)
            .with_policies(Arc::new(InMemoryPolicies::new()))
            .with_libraries(Arc::new(InMemoryLibraries::new()))
            .with_oauth_server(Arc::new(InMemoryOAuth::new()), vec![9u8; 32])
            .with_oauth_login(provider_with_owners(&["carl"]))
            .with_sign_in_reads(SignInReads::Roles)
    })
}

/// What a person with no role may read: nothing of an org, a repository or a
/// Run. Add a route here only when that holds for its answer.
const OF_EVERYONE_SIGNED_IN: [&str; 8] = [
    "/v1/about",
    "/v1/auth/providers",
    "/v1/cloud-identities/trust",
    "/v1/me",
    "/v1/me/connected-apps",
    "/v1/me/security",
    "/v1/me/security/events",
    "/v1/policy-checkpoints",
];

/// An answer with no row in it: an empty list, or a page whose every field is
/// empty but the time it starts at.
fn holds_nothing(v: &Value) -> bool {
    match v {
        Value::Null | Value::Bool(false) => true,
        Value::Bool(true) => false,
        Value::Number(n) => n.as_f64() == Some(0.0),
        Value::String(s) => s.is_empty(),
        Value::Array(rows) => rows.is_empty(),
        Value::Object(fields) => fields
            .iter()
            .all(|(name, v)| name == "since" || holds_nothing(v)),
    }
}

/// Does the read route `path` answer `s` with something in it? A stream counts
/// once it opens: it may never end.
async fn answers(h: &Harness, path: &str, s: &Sess) -> bool {
    let mut uri = concrete(path);
    if path == "/v1/secrets" {
        uri += "?org=acme";
    }
    let request = cookie_req("GET", &uri, None, s);
    let response = h.app.clone().oneshot(request).await.unwrap();
    if !response.status().is_success() {
        return false;
    }
    let kind = response.headers().get("content-type");
    if kind.is_some_and(|k| k.as_bytes().starts_with(b"text/event-stream")) {
        return true;
    }
    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    // Anything but JSON is a file or a log.
    serde_json::from_slice(&body).map_or(!body.is_empty(), |v| !holds_nothing(&v))
}

/// Every read route of the server, asked by bob, who holds no role and whose
/// session was stored as a Reader's. Rita is a Reader of acme.
/// Kills: a route, today's or a later one, that reads for a person without
/// asking for a role.
#[tokio::test]
async fn no_read_route_answers_a_person_without_a_role() {
    let registry = Arc::new(InMemoryDb::new());
    two_orgs(&registry).await;
    let h = reading_needs_a_role(registry, &["bob", "rita"]);
    // The id `concrete` writes for a Run.
    run_of(&h, "x1", "acme", "web").await;
    h.grant("rita", Scope::Org("acme".into()), Role::Viewer)
        .await;
    let bob = h.browser_session(with_roles("bob", &[Role::Viewer])).await;
    let rita = h.browser_session(scoped("rita")).await;

    let mut leaks = Vec::new();
    for r in route_table() {
        let asked = r.method == Method::GET && r.path.starts_with("/v1/");
        if asked && !OF_EVERYONE_SIGNED_IN.contains(&r.path) && answers(&h, r.path, &bob).await {
            leaks.push(r.path);
        }
    }
    assert!(leaks.is_empty(), "these read without a role: {leaks:?}");

    // The same requests do find something for somebody who may read it.
    for path in [
        "/v1/orgs/{org}/repos",
        "/v1/repos",
        "/v1/repos/{org}/{repo}/runs",
        "/v1/runs",
        "/v1/runs/{id}",
    ] {
        assert!(answers(&h, path, &rita).await, "{path} has nothing to hide");
    }
}

/// Rita is a Reader of acme's repository `payments` alone.
/// Kills: a list that shows another repository or org; an answer that tells a
/// Run she may not read from one that does not exist; and a dashboard that asks
/// for her role once for each repository of the install.
#[tokio::test]
async fn a_reader_of_one_repository_sees_that_one_only() {
    let registry = Arc::new(InMemoryDb::new());
    two_orgs(&registry).await;
    let h = reading_needs_a_role(registry.clone(), &["rita"]);
    for (id, org, project) in [
        ("r-web", "acme", "web"),
        ("r-pay", "acme", "payments"),
        ("r-site", "globex", "site"),
    ] {
        run_of(&h, id, org, project).await;
    }
    let payments = Scope::Project {
        org: "acme".into(),
        name: "payments".into(),
    };
    h.grant("rita", payments, Role::Viewer).await;
    let rita = h.browser_session(scoped("rita")).await;
    let get = |uri: &'static str| h.cookie("GET", uri, None, &rita);
    let named = |rows: &Value, key: &str| -> Vec<String> {
        let rows = rows.as_array().unwrap_or_else(|| panic!("{rows}"));
        let name = |r: &Value| r[key].as_str().unwrap().to_string();
        rows.iter().map(name).collect()
    };

    let reads = || h.mem_rbac().role_reads();
    let before = reads();
    let (_, repos) = get("/v1/repos").await;
    let asked = reads() - before;
    assert_eq!(named(&repos, "project"), ["payments"]);
    let (_, runs) = get("/v1/runs").await;
    assert_eq!(named(&runs["runs"], "id"), ["r-pay"]);

    assert_eq!(get("/v1/runs/r-pay").await.0, StatusCode::OK);
    let missing = get("/v1/runs/r-none").await;
    assert_eq!(missing.0, StatusCode::FORBIDDEN);
    for uri in ["/v1/runs/r-web", "/v1/runs/r-site"] {
        assert_eq!(get(uri).await, missing, "{uri}");
    }
    let (st, _) = get("/v1/repos/acme/web/runs").await;
    assert_eq!(st, StatusCode::FORBIDDEN);

    for n in 0..5 {
        bind(&registry, "globex", &format!("more-{n}")).await;
    }
    let before = reads();
    get("/v1/repos").await;
    assert_eq!(reads() - before, asked, "five more repositories");
}
