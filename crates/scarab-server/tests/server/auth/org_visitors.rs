//! An org's signed-in people with no role (`GET /v1/orgs/{org}/visitors`):
//! a person signed in through the browser who opens the org's repositories,
//! a repository's Runs or a Run is recorded for that org, and its admins see
//! them while they hold no role there and the forge does not list them as
//! members.
//!
//! Sign-in goes through the stub forge of [`super::org_members`] over real
//! HTTP; the stores are the in-memory fakes, read directly where the test is
//! about what was recorded.

use std::sync::Arc;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use tower::ServiceExt;

use super::org_members::{
    app_pem, forge, get_json, github_connection, oauth_config, sign_in, Forge, Session, ACME,
    GLOBEX,
};
use scarab_engine::stores::*;
use scarab_engine::{RunId, Timestamp};
use scarab_forge::ForgeConnectionStore;
use scarab_identity::{Binding, BindingOrigin, IdentityStore, Role, Scope};
use scarab_server::forge::router::RegistryForge;
use scarab_server::oauth::OAuthAuthenticator;
use scarab_server::{router, AppState, LogService};
use scarab_testkit::{
    FakeClock, FakeSecrets, InMemoryApiTokens, InMemoryDb, InMemoryIdentities, InMemoryObjectStore,
    InMemoryRbac, InMemorySessions, SeedRoles,
};

/// The server with orgs acme and globex as GitHub App installations on the
/// stub forge, and the stores a test reads.
struct World {
    f: Forge,
    app: axum::Router,
    db: Arc<InMemoryDb>,
    identities: Arc<InMemoryIdentities>,
    rbac: Arc<InMemoryRbac>,
    clock: Arc<FakeClock>,
}

async fn world() -> World {
    world_with(|st| st).await
}

/// [`world`], with what `extra` sets on the server.
async fn world_with(extra: impl FnOnce(AppState) -> AppState) -> World {
    let f = forge().await;
    let db = Arc::new(InMemoryDb::new());
    for c in [
        github_connection(&f, "acme", ACME),
        github_connection(&f, "globex", GLOBEX),
    ] {
        db.put_connection(&c).await.unwrap();
    }
    let adapters = Arc::new(RegistryForge::new(
        db.clone(),
        Arc::new(FakeSecrets::new()),
        Some("4323648".into()),
        Some(app_pem()),
    ));
    let identities = Arc::new(InMemoryIdentities::new());
    let rbac = Arc::new(InMemoryRbac::new());
    let clock = Arc::new(FakeClock::new(1_000));
    let login = Arc::new(
        OAuthAuthenticator::new(oauth_config(&f))
            .with_identities(identities.clone())
            .with_forge_org_memberships(db.clone(), adapters),
    );
    let logs = Arc::new(LogService::new(
        Arc::new(InMemoryObjectStore::new()),
        db.clone(),
    ));
    let app = router(extra(
        AppState::new(db.clone(), clock.clone(), logs)
            .with_public_url("https://scarab.example.com")
            .with_auth(login.clone(), Arc::new(InMemorySessions::new()))
            .with_oauth_login(login)
            .with_rbac(rbac.clone())
            .with_identities(identities.clone())
            .with_forge_connections(db.clone())
            .with_api_tokens(Arc::new(InMemoryApiTokens::new())),
    ));
    World {
        f,
        app,
        db,
        identities,
        rbac,
        clock,
    }
}

impl World {
    /// A browser sign-in as `login` (GitHub account `id`); the session and
    /// the Principal's id. `boss` is a configured owner.
    async fn signs_in(&self, id: u64, login: &str) -> (Session, String) {
        self.f
            .signs_in(serde_json::json!({ "id": id, "login": login }));
        sign_in(&self.app).await
    }

    /// GET `uri` with the session's cookie; the status.
    async fn opens(&self, session: &Session, uri: &str) -> StatusCode {
        self.app
            .clone()
            .oneshot(
                Request::get(uri)
                    .header("cookie", format!("scarab_session={}", session.cookie))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap()
            .status()
    }

    /// The ids on `org`'s list, as `boss` reads it.
    async fn visitor_ids(&self, boss: &Session, org: &str) -> Vec<String> {
        get_json(&self.app, boss, &format!("/v1/orgs/{org}/visitors"))
            .await
            .as_array()
            .unwrap()
            .iter()
            .map(|r| r["id"].as_str().unwrap().to_string())
            .collect()
    }

    async fn grant(&self, subject: &str, scope: Scope, role: Role) {
        self.rbac
            .grant(
                &Binding {
                    subject: subject.into(),
                    scope,
                    role,
                },
                BindingOrigin::Native,
            )
            .await
            .unwrap();
    }

    /// Who the store recorded opening `org`, by id.
    async fn recorded(&self, org: &str) -> Vec<String> {
        self.identities
            .org_visits(org, i64::MIN)
            .await
            .unwrap()
            .into_iter()
            .map(|v| v.principal)
            .collect()
    }
}

/// Ada holds no role anywhere and opens acme's repositories: acme's admin
/// sees her, with when; globex's list stays empty. The configured owner
/// opened acme too and is not listed.
/// Kills: a list that is not keyed by org; a recorder that lists an owner.
#[tokio::test]
async fn a_role_less_person_who_opens_an_org_is_listed_for_that_org_only() {
    let w = world().await;
    let (boss, _) = w.signs_in(1, "boss").await;
    let (ada_session, ada) = w.signs_in(11, "ada").await;

    w.opens(&ada_session, "/v1/orgs/acme/repos").await;
    w.opens(&boss, "/v1/orgs/acme/repos").await;

    let list = get_json(&w.app, &boss, "/v1/orgs/acme/visitors").await;
    let rows = list.as_array().unwrap();
    assert_eq!(rows.len(), 1, "{list}");
    assert_eq!(rows[0]["id"], ada.as_str());
    assert_eq!(rows[0]["handle"], "ada");
    assert_eq!(rows[0]["first_seen_at"], 1_000);
    assert_eq!(rows[0]["last_seen_at"], 1_000);
    assert!(w.visitor_ids(&boss, "globex").await.is_empty());
}

/// Ada calls with an API token: nothing is recorded. The same read with her
/// browser session is. Kills: a recorder that ignores how the caller
/// authenticated.
#[tokio::test]
async fn an_api_token_records_nothing() {
    let w = world().await;
    let (ada_session, ada) = w.signs_in(11, "ada").await;
    // A token is minted only in an org where she holds a role.
    w.grant(&ada, Scope::Org("acme".into()), Role::Viewer).await;
    let resp = w
        .app
        .clone()
        .oneshot(
            Request::post("/v1/me/tokens")
                .header("cookie", format!("scarab_session={}", ada_session.cookie))
                .header("x-csrf-token", &ada_session.csrf)
                .header("content-type", "application/json")
                .body(Body::from(
                    serde_json::json!({
                        "org": "acme", "name": "ci", "role": "viewer", "expires_in_days": 7, "used_by": "me"
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::CREATED);
    let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let token = serde_json::from_slice::<serde_json::Value>(&body).unwrap()["token"]
        .as_str()
        .unwrap()
        .to_string();

    let resp = w
        .app
        .clone()
        .oneshot(
            Request::get("/v1/repos/acme/widgets/runs")
                .header("authorization", format!("Bearer {token}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert!(w.recorded("acme").await.is_empty());

    assert_eq!(
        w.opens(&ada_session, "/v1/repos/acme/widgets/runs").await,
        StatusCode::OK
    );
    assert_eq!(w.recorded("acme").await, vec![ada]);
}

/// A role in one of acme's repositories takes Ada off acme's list.
/// Kills: a filter that reads org roles only.
#[tokio::test]
async fn a_grant_takes_the_person_off_the_list() {
    let w = world().await;
    let (boss, _) = w.signs_in(1, "boss").await;
    let (ada_session, ada) = w.signs_in(11, "ada").await;
    w.opens(&ada_session, "/v1/repos/acme/widgets/runs").await;
    assert_eq!(w.visitor_ids(&boss, "acme").await, vec![ada.clone()]);

    w.grant(
        &ada,
        Scope::Project {
            org: "acme".into(),
            name: "widgets".into(),
        },
        Role::Viewer,
    )
    .await;
    assert!(w.visitor_ids(&boss, "acme").await.is_empty());
}

/// GitHub lists Ada as a member of acme when she signs in: her visit is
/// recorded and she is on the Members list, not this one.
/// Kills: a list that repeats the forge's members.
#[tokio::test]
async fn a_forge_listed_member_is_not_listed() {
    let w = world().await;
    let (boss, _) = w.signs_in(1, "boss").await;
    w.f.says("acme", "ada", StatusCode::NO_CONTENT);
    let (ada_session, ada) = w.signs_in(11, "ada").await;
    w.opens(&ada_session, "/v1/repos/acme/widgets/runs").await;

    assert_eq!(w.recorded("acme").await, vec![ada]);
    assert!(w.visitor_ids(&boss, "acme").await.is_empty());
}

/// An org the server does not know, read twice, answers as before and
/// records nothing; acme spelled in another case records nothing either.
/// Kills: a recorder that stores any name a URL carries; a throttle that
/// fails a request it skips.
#[tokio::test]
async fn an_org_the_server_does_not_know_records_nothing() {
    let w = world().await;
    let (ada_session, _) = w.signs_in(11, "ada").await;
    for _ in 0..2 {
        assert_eq!(
            w.opens(&ada_session, "/v1/repos/initech/widgets/runs")
                .await,
            StatusCode::OK
        );
    }
    w.opens(&ada_session, "/v1/repos/ACME/widgets/runs").await;

    assert!(w.recorded("initech").await.is_empty());
    assert!(w.recorded("ACME").await.is_empty());
    assert!(w.recorded("acme").await.is_empty());
}

/// On a server where reading needs a role, Ada opens acme and one of its
/// repositories and is refused: acme's admin sees her and can give her one.
/// Kills: a visit recorded only when it was let in, which leaves the list
/// empty where it is needed most.
#[tokio::test]
async fn a_person_who_is_refused_is_listed() {
    use scarab_server::config::SignInReads;
    let w = world_with(|st| st.with_sign_in_reads(SignInReads::Roles)).await;
    let (boss, _) = w.signs_in(1, "boss").await;
    let (ada_session, ada) = w.signs_in(11, "ada").await;
    for org in ["acme", "initech"] {
        let uri = format!("/v1/repos/{org}/widgets/runs");
        assert_eq!(w.opens(&ada_session, &uri).await, StatusCode::FORBIDDEN);
    }
    assert_eq!(w.visitor_ids(&boss, "acme").await, vec![ada]);
    assert!(w.recorded("initech").await.is_empty(), "no org of ours");
}

/// Only an org admin reads the list: a role-less person and a Member get 403.
#[tokio::test]
async fn a_non_admin_is_refused() {
    let w = world().await;
    let (ada_session, _) = w.signs_in(11, "ada").await;
    let (bob_session, bob) = w.signs_in(12, "bob").await;
    w.grant(&bob, Scope::Org("acme".into()), Role::Member).await;

    for session in [&ada_session, &bob_session] {
        assert_eq!(
            w.opens(session, "/v1/orgs/acme/visitors").await,
            StatusCode::FORBIDDEN
        );
    }
}

/// Opening a Run of one of acme's repositories records a visit to acme.
#[tokio::test]
async fn opening_a_run_records_a_visit() {
    let w = world().await;
    let (boss, _) = w.signs_in(1, "boss").await;
    let (ada_session, ada) = w.signs_in(11, "ada").await;
    let run = RunId("r-acme".into());
    w.db.create_run(&run, 1, 1, Timestamp(0)).await.unwrap();
    w.db.set_run_tenant(&run, "acme", "widgets").await.unwrap();

    w.opens(&ada_session, "/v1/runs/r-acme").await;
    assert_eq!(w.visitor_ids(&boss, "acme").await, vec![ada]);
}

/// Each replica records a person and org at most once every 15 minutes: a
/// second read 5 minutes later leaves the time as it was, a read 16 minutes
/// after the first moves it. Kills: a throttle that writes on every read
/// (the Run page polls every second), or one that never writes again.
#[tokio::test]
async fn a_visit_is_recorded_again_only_after_15_minutes() {
    const MIN: i64 = 60 * 1000;
    let w = world().await;
    let (boss, _) = w.signs_in(1, "boss").await;
    let (ada_session, _) = w.signs_in(11, "ada").await;
    let last_seen = || async {
        get_json(&w.app, &boss, "/v1/orgs/acme/visitors").await[0]["last_seen_at"]
            .as_i64()
            .unwrap()
    };

    w.opens(&ada_session, "/v1/repos/acme/widgets/runs").await;
    w.clock.advance(5 * MIN);
    w.opens(&ada_session, "/v1/repos/acme/widgets/runs").await;
    assert_eq!(last_seen().await, 1_000);

    w.clock.advance(11 * MIN);
    w.opens(&ada_session, "/v1/repos/acme/widgets/runs").await;
    assert_eq!(last_seen().await, 1_000 + 16 * MIN);
}

/// The list is read under the org's own spelling whatever case the URL
/// uses, as a role binding is, and each row carries the person's linked
/// sign-in accounts. Kills: a lookup by the URL's spelling, which finds
/// nothing for `ACME`.
#[tokio::test]
async fn the_list_matches_the_org_ignoring_case_and_names_linked_accounts() {
    let w = world().await;
    let (boss, _) = w.signs_in(1, "boss").await;
    let (ada_session, ada) = w.signs_in(11, "ada").await;
    w.opens(&ada_session, "/v1/repos/acme/widgets/runs").await;

    let list = get_json(&w.app, &boss, "/v1/orgs/ACME/visitors").await;
    assert_eq!(list[0]["id"], ada.as_str(), "{list}");
    assert_eq!(
        list[0]["identities"],
        serde_json::json!([{ "provider": "default", "handle": "ada" }])
    );
}

/// An org added after the replica read the org list is recorded once the
/// replica's copy is a minute old: Ada opens initech before it exists,
/// again right after it is added (nothing yet), and a minute later.
/// Kills: a copy of the org list that is never read again; a turn held for
/// an org the server did not know, which would skip the later visit.
#[tokio::test]
async fn an_org_added_later_is_recorded_after_a_minute() {
    let w = world().await;
    let (ada_session, ada) = w.signs_in(11, "ada").await;
    w.opens(&ada_session, "/v1/repos/initech/widgets/runs")
        .await;

    w.db.record_org("initech").await.unwrap();
    w.opens(&ada_session, "/v1/repos/initech/widgets/runs")
        .await;
    assert!(w.recorded("initech").await.is_empty());

    w.clock.advance(60 * 1000);
    w.opens(&ada_session, "/v1/repos/initech/widgets/runs")
        .await;
    assert_eq!(w.recorded("initech").await, vec![ada]);
}

/// A seeded Principal `github:<login>` (its id is its handle), named
/// `display`.
fn seed_github(w: &World, external_id: &str, login: &str, display: &str) -> String {
    w.identities.seed(
        &format!("github:{login}"),
        &scarab_identity::ProviderIdentity {
            provider: "github".into(),
            external_id: external_id.into(),
            handle: login.into(),
            email: None,
            email_verified: false,
            display_name: Some(display.into()),
        },
    )
}

/// The Grant role search (git-bug 31a1c80) reads only the people acme
/// knows: Alice holds a repository role there, the forge listed Bob as a
/// member, Carol opened it. Erin only opened globex: a prefix does not find
/// her from acme, and her exact handle does, by id and handle alone.
/// Kills: a search over every Principal on the server; one that drops
/// repository roles, forge members or visitors from the set; an exact
/// match that shows an outsider's name and accounts; a prefix treated as
/// exact.
#[tokio::test]
async fn the_grant_role_search_finds_only_the_people_the_org_knows() {
    let w = world().await;
    let (boss, _) = w.signs_in(1, "boss").await;
    let alice = seed_github(&w, "101", "alice", "Alice A");
    let bob = seed_github(&w, "102", "bob", "Bob B");
    let carol = seed_github(&w, "103", "carol", "Carol C");
    let erin = seed_github(&w, "105", "erin", "Erin E");
    w.grant(
        &alice,
        Scope::Project {
            org: "acme".into(),
            name: "web".into(),
        },
        Role::Member,
    )
    .await;
    w.identities
        .replace_forge_org_memberships(&bob, "github", &["acme".to_string()], &[], 1_000)
        .await
        .unwrap();
    w.identities
        .record_org_visit("acme", &carol, 1_000)
        .await
        .unwrap();
    w.identities
        .record_org_visit("globex", &erin, 1_000)
        .await
        .unwrap();

    let found = get_json(&w.app, &boss, "/v1/orgs/acme/principals?q=github:").await;
    let ids: Vec<&str> = found
        .as_array()
        .unwrap()
        .iter()
        .map(|p| p["id"].as_str().unwrap())
        .collect();
    assert_eq!(
        ids,
        [alice.as_str(), bob.as_str(), carol.as_str()],
        "{found}"
    );
    assert_eq!(found[0]["display_name"], "Alice A");
    assert_eq!(
        found[0]["identities"],
        serde_json::json!([{ "provider": "github", "handle": "alice" }])
    );

    let found = get_json(&w.app, &boss, "/v1/orgs/acme/principals?q=github:erin").await;
    assert_eq!(
        found,
        serde_json::json!([{
            "id": erin, "handle": "github:erin", "display_name": null,
            "claimed": true, "identities": [],
        }])
    );
    let found = get_json(&w.app, &boss, "/v1/orgs/acme/principals?q=github:eri").await;
    assert_eq!(found, serde_json::json!([]));
    // From globex, where she opened it, the prefix finds her with her name.
    let found = get_json(&w.app, &boss, "/v1/orgs/globex/principals?q=github:eri").await;
    assert_eq!(found[0]["display_name"], "Erin E", "{found}");
}
