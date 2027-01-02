//! What a person who signs in can read before they hold a role (ADR-0111 §1),
//! through the real router: the global role a session carries in each mode,
//! and, where reading needs a role, that no route reads for a person without
//! one.

use std::sync::Arc;

use axum::http::{Method, StatusCode};
use serde_json::{json, Value};
use tower::ServiceExt;

use crate::auth::step_up::routes::concrete;
use crate::common::reject_body;
use crate::step_up_harness::*;
use scarab_engine::stores::*;
use scarab_engine::{Clock, RunId, RunStatus, Scheduler, Timestamp};
use scarab_forge::{ForgeConnection, ForgeConnectionStore, ForgeKind, RepoRef};
use scarab_identity::{
    ApiTokenStore, Principal, PrincipalToken, PrincipalTokenKind, ProviderIdentity, Role, Scope,
};
use scarab_project::EnvironmentProjectEligibility;
use scarab_server::config::SignInReads;
use scarab_server::step_up::Recorded;
use scarab_server::{dispatch_run, route_table, AdmissionPorts, AppState, DispatchKind};
use scarab_testkit::{
    FakeExecutor, FakeForge, InMemoryDb, InMemoryEnvironmentGovernance, InMemoryIdentities,
    InMemoryLibraries, InMemoryMemberGroups, InMemoryOAuth, InMemoryPolicies,
    InMemorySecurityEvents,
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

/// A server set up as an operator who names no setting has it, where reading
/// needs a role, with the stores its read routes ask.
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
    })
}

/// Reads that name no org, repository or Run: what a person with no role gets
/// is their own account, or is the same for everybody. Add a route here only
/// when that holds for its answer.
const OF_EVERYONE_SIGNED_IN: [&str; 13] = [
    "/v1/about",
    "/v1/auth/callback",
    "/v1/auth/login",
    "/v1/auth/providers",
    "/v1/auth/sign-in-page",
    "/v1/cloud-identities/trust",
    "/v1/me",
    "/v1/me/connected-apps",
    "/v1/me/identities/merges/{id}",
    "/v1/me/security",
    "/v1/me/security/events",
    "/v1/policy-checkpoints",
    "/v1/step-up/requests/{id}",
];

/// Lists across orgs: 200 for anyone signed in, holding what the caller may
/// read. The test puts something of acme in each.
const ACROSS_ORGS: [&str; 5] = [
    "/v1/gates/failed",
    "/v1/gates/waiting",
    "/v1/me/tokens",
    "/v1/repos",
    "/v1/runs",
];

/// A plugin's own reads, by a credential that is no person's: its service
/// account token, and the session of the frame it shows.
const OF_A_PLUGIN: [&str; 2] = [
    "/v1/orgs/{org}/gates",
    "/v1/plugin-frames/{installation_id}/{*path}",
];

/// The reads made by POST, each with a body its handler takes: what they
/// answer holds something of the org or the repository they name.
fn reads_by_post() -> Vec<(&'static str, Value)> {
    vec![
        ("/v1/orgs/{org}/policies/check", json!({ "policy": {} })),
        (
            "/v1/orgs/{org}/policies/import/plan",
            json!({ "yaml": "name: x" }),
        ),
        ("/v1/orgs/{org}/policy-test", json!({ "policy": {} })),
        (
            "/v1/orgs/{org}/policy-test",
            json!({ "pipeline": {
                "yaml": "steps: []", "project": "web", "trigger": { "kind": "manual" },
            }}),
        ),
        ("/v1/orgs/{org}/policy-test/replay", json!({ "policy": {} })),
        ("/v1/orgs/{org}/secrets/match", json!({ "text": "x" })),
        ("/v1/orgs/{org}/libraries/fetch", json!({ "source": "x" })),
        ("/v1/orgs/{org}/plugin-fetch", json!({ "source": "x" })),
        ("/v1/orgs/{org}/plugins/{name}/upgrade-fetch", json!({})),
        (
            "/v1/orgs/{org}/diagnoses/moves",
            json!({ "owner": "acme", "name": "web", "to_connection_id": "c" }),
        ),
        (
            "/v1/orgs/{org}/diagnoses/bulk-moves",
            json!({ "from_connection_id": "a", "to_connection_id": "b" }),
        ),
    ]
}

/// The other routes that are no GET and leave no record: none of them reads an
/// org, a repository or a Run for the person who asks. A mint of a plugin
/// frame (`/v1/runs/{id}/plugin-frames`) answers a person who cannot read the
/// Run as if there were none (`plugin/frame.rs`).
const NO_READ_AND_NO_RECORD: [&str; 15] = [
    "/oauth/token",
    "/v1/me/passkeys/registration/options",
    "/v1/me/step-up/options",
    "/v1/oauth/authorization-requests",
    "/v1/orgs/{org}/plugin-installations/{id}/endpoints/{*endpoint_path}",
    "/v1/plugin-frames/{installation_id}/{*path}",
    "/v1/plugins/{org}/{label}",
    "/v1/repos/{org}/{repo}/environments/{name}",
    "/v1/repos/{org}/{repo}/uploads",
    "/v1/runs/{id}/plugin-frames",
    "/v1/runs/{id}/steps/{step}/results",
    "/v1/step-up/requests/{id}/options",
    "/webhooks/forgejo",
    "/webhooks/forgejo/{connection}",
    "/webhooks/github",
];

/// The request that gets past everything a handler checks before the role: a
/// query it needs is there.
fn read_uri(path: &str) -> String {
    let query = match path {
        "/v1/orgs/{org}/policy-decisions/counts" => "?since=0",
        "/v1/orgs/{org}/principals" => "?q=a",
        "/v1/runs/{id}/steps/{step}/workspace/file" => "?path=a",
        "/v1/secrets" => "?org=acme",
        _ => "",
    };
    concrete(path) + query
}

/// The status `s` gets for a request, and whether it asks for a passkey, which
/// is a 403 too and no refusal. Any other body is left: a stream may never end.
async fn answer(h: &Harness, method: &str, path: &str, body: Option<Value>, s: &Sess) -> String {
    let request = cookie_req(method, &read_uri(path), body, s);
    let response = h.app.clone().oneshot(request).await.unwrap();
    let status = response.status();
    if status == StatusCode::FORBIDDEN {
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        if is_step_up(status, &serde_json::from_slice(&body).unwrap_or_default()) {
            return format!("{status}, asking for a passkey");
        }
    }
    status.as_str().to_string()
}

/// A Run of acme/web that waits on its gate `approve`.
async fn at_gate(h: &Harness) -> RunId {
    let forge = FakeForge::new()
        .with_file(
            ".scarab/ci.yaml",
            "on:\n  manual: {}\nsteps:\n  - { id: approve, gate: manual }\n  \
             - { id: ship, image: busybox, command: [\"true\"], needs: [approve] }\n",
        )
        .with_commit(
            "refs/heads/main",
            "1234567890abcdef1234567890abcdef12345678",
        );
    let run = dispatch_run(
        &forge,
        h.db.as_ref(),
        h.clock.as_ref(),
        AdmissionPorts::governance(None),
        "ada".into(),
        RepoRef {
            owner: "acme".into(),
            name: "web".into(),
        },
        "refs/heads/main".into(),
        "ci".into(),
        Default::default(),
        DispatchKind::Manual,
        None,
    )
    .await
    .expect("admitted");
    let exec = FakeExecutor::new();
    let sched = Scheduler::new(
        h.db.as_ref(),
        h.clock.as_ref() as &dyn Clock,
        &exec,
        "sched",
    );
    for _ in 0..3 {
        sched.tick(&run).await.unwrap();
    }
    let now = h.db.run_status(&run).await.unwrap();
    assert_eq!(now, Some(RunStatus::Suspended));
    run
}

/// Every read route of the server, asked by bob, who holds no role and whose
/// session was stored as a Reader's. Ada is an Admin of acme, and each list
/// across orgs has something of acme for her. What names an org, a repository
/// or a Run answers 403 and nothing else, so an empty answer, a store that is
/// missing (404, 501) and a request the handler cannot read (400) all fail.
/// Kills: a route, today's or a later one, that reads for a person without
/// asking for a role; and a list that shows a row without asking for one.
#[tokio::test]
async fn no_read_route_answers_a_person_without_a_role() {
    let registry = Arc::new(InMemoryDb::new());
    two_orgs(&registry).await;
    let h = reading_needs_a_role(registry, &["ada", "bob"]);
    // The id `concrete` writes for a Run.
    run_of(&h, "x1", "acme", "web").await;
    h.grant("ada", Scope::Org("acme".into()), Role::Admin).await;
    let bob = h.browser_session(with_roles("bob", &[Role::Viewer])).await;
    let ada = h.browser_session(scoped("ada")).await;
    at_gate(&h).await;
    let rejected = at_gate(&h).await;
    let reason = reject_body(h.db.as_ref(), &rejected, "approve", "not today").await;
    let uri = format!("/v1/runs/{}/gates/approve/reject", rejected.0);
    let (st, b) = h.cookie("POST", &uri, Some(reason), &ada).await;
    assert_eq!(st, StatusCode::ACCEPTED, "{b}");
    let token = PrincipalToken {
        id: "tok".into(),
        name: "ci".into(),
        owner_subject: "ada".into(),
        scope: Scope::Org("acme".into()),
        role: Role::Admin,
        expires_at: T0 + 24 * 60 * 60 * 1000,
        created_by: "ada".into(),
        created_at: T0,
        last_used_at: None,
        use_count: 0,
        revoked_at: None,
        kind: PrincipalTokenKind::Issued,
        operations: None,
        audience: None,
        oauth_client: None,
    };
    let hash = token.stored_hash("scarab_pat_ada");
    h.tokens.put(&token, &hash).await.unwrap();

    let mut answered = Vec::new();
    for r in route_table() {
        if r.method != Method::GET || !r.path.starts_with("/v1/") {
            continue;
        }
        if OF_EVERYONE_SIGNED_IN.contains(&r.path) || ACROSS_ORGS.contains(&r.path) {
            continue;
        }
        let st = answer(&h, "GET", r.path, None, &bob).await;
        let refused = if OF_A_PLUGIN.contains(&r.path) {
            st.starts_with('4')
        } else {
            st == "403"
        };
        if !refused {
            answered.push(format!("GET {}: {st}", r.path));
        }
    }
    for (path, body) in reads_by_post() {
        let st = answer(&h, "POST", path, Some(body.clone()), &bob).await;
        if st != "403" {
            answered.push(format!("POST {path} with {body}: {st}"));
        }
    }
    assert!(
        answered.is_empty(),
        "a person without a role gets something else than 403: {answered:#?}"
    );

    for path in ACROSS_ORGS {
        for (who, s, listed) in [("ada", &ada, true), ("bob", &bob, false)] {
            let (st, list) = h.cookie("GET", path, None, s).await;
            assert_eq!(st, StatusCode::OK, "{path} for {who}: {list}");
            let names_acme = list.to_string().contains("\"acme\"");
            assert_eq!(names_acme, listed, "{path} for {who}: {list}");
        }
    }
    // The routes that only refused are there, and answer somebody with a role.
    for path in [
        "/v1/orgs/{org}/policies",
        "/v1/orgs/{org}/repos",
        "/v1/repos/{org}/{repo}/runs",
        "/v1/runs/{id}",
        "/v1/runs/{id}/logs",
        "/v1/secrets",
    ] {
        let st = answer(&h, "GET", path, None, &ada).await;
        assert_eq!(st, "200", "{path} for ada");
    }
}

/// The table says of each operation who records it, and one that changes
/// nothing says nobody does. A read made by POST is among those.
/// Kills: a later read by POST that the test above never asks.
#[test]
fn every_route_without_a_record_is_a_known_read_or_none() {
    let reads = reads_by_post();
    let unknown: Vec<&str> = route_table()
        .iter()
        .filter(|r| r.method != Method::GET && matches!(r.op.recorded, Recorded::No(_)))
        .map(|r| r.path)
        .filter(|path| {
            !reads.iter().any(|(read, _)| read == path) && !NO_READ_AND_NO_RECORD.contains(path)
        })
        .collect();
    assert!(
        unknown.is_empty(),
        "add each to `reads_by_post`, with a body, if it reads: {unknown:?}"
    );
}

/// Rita is a Reader of acme's repository `payments` alone.
/// Kills: a list that shows another repository or org; an answer that tells a
/// Run she may not read from one that does not exist; and a dashboard that asks
/// for her role once for each repository it shows.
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
    let asked_for_repos = reads() - before;
    assert_eq!(named(&repos, "project"), ["payments"]);
    let before = reads();
    let (_, runs) = get("/v1/runs").await;
    let asked_for_runs = reads() - before;
    assert_eq!(named(&runs["runs"], "id"), ["r-pay"]);

    assert_eq!(get("/v1/runs/r-pay").await.0, StatusCode::OK);
    let missing = get("/v1/runs/r-none").await;
    assert_eq!(missing.0, StatusCode::FORBIDDEN);
    for uri in ["/v1/runs/r-web", "/v1/runs/r-site"] {
        assert_eq!(get(uri).await, missing, "{uri}");
    }
    let (st, _) = get("/v1/repos/acme/web/runs").await;
    assert_eq!(st, StatusCode::FORBIDDEN);

    // Five more repositories of an org she reads, each with a Run on the page.
    h.grant("rita", Scope::Org("globex".into()), Role::Viewer)
        .await;
    for n in 0..5 {
        let name = format!("more-{n}");
        bind(&registry, "globex", &name).await;
        run_of(&h, &format!("r-{name}"), "globex", &name).await;
    }
    let before = reads();
    let (_, repos) = get("/v1/repos").await;
    assert_eq!(reads() - before, asked_for_repos, "{repos}");
    assert_eq!(named(&repos, "project").len(), 7);
    let before = reads();
    let (_, runs) = get("/v1/runs").await;
    assert_eq!(reads() - before, asked_for_runs, "{runs}");
    assert_eq!(named(&runs["runs"], "id").len(), 7);
}
