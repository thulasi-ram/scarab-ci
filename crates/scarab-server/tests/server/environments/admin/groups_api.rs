//! The member groups API and the approver lists that name a group
//! (ADR-0098), through the real router on Postgres with step-up enforced:
//! who reads and who writes, that adding a person always asks for a
//! passkey, what the org's log records, what an Environment may be saved
//! with, and which forge teams an admin may name.

use std::sync::Arc;

use axum::body::{to_bytes, Body};
use axum::http::{Request, StatusCode};
use serde_json::{json, Value};

use crate::common::{fresh_pg, seed_principal, TestDb};
use crate::step_up_harness::*;
use scarab_db_postgres::PostgresDb;
use scarab_forge::{
    ForgeAdapters, ForgeConnection, ForgeConnectionStore, ForgeError, ForgeKind, ForgePort,
};
use scarab_identity::{MemberGroupStore, Role, Scope};
use scarab_project::{
    EnvironmentGovernanceChange, EnvironmentGovernanceStore, EnvironmentProjectEligibility,
    EnvironmentProtectionRules, NewEnvironmentProjectEligibility, OrgEnvironment,
    OrgEnvironmentStore,
};
use scarab_server::forge_teams::ForgeTeams;
use scarab_server::{router, AppState, LogService};
use scarab_testkit::{FakeClock, FakeForge, FakeSecrets, InMemoryObjectStore};
use scarab_webauthn::soft::SoftPasskey;
use tower::ServiceExt;

pub(super) const GITHUB: &str = "https://api.github.com";

/// Every connection is served by the one fake.
struct OneForge(Arc<FakeForge>);

#[async_trait::async_trait]
impl ForgeAdapters for OneForge {
    async fn adapter_for_connection(
        &self,
        _conn: &ForgeConnection,
    ) -> Result<Arc<dyn ForgePort>, ForgeError> {
        Ok(self.0.clone())
    }
}

pub(super) struct World {
    pub(super) h: Harness,
    pub(super) pg: Arc<PostgresDb>,
    /// The forge every connection is on, for its teams.
    pub(super) forge: Arc<FakeForge>,
    pub(super) secrets: Arc<FakeSecrets>,
    /// acme's admin, with a passkey enrolled.
    pub(super) amy: Sess,
    pub(super) key: SoftPasskey,
    _tdb: TestDb,
}

/// acme with `prod`, which every Project may deploy into; amy its Owner,
/// vic a Viewer of the org and rita a Viewer of Project `web` alone; ada
/// and bob Scarab users with no role.
pub(super) async fn world() -> Option<World> {
    let (tdb, pg) = fresh_pg().await?;
    for (i, who) in ["amy", "vic", "rita", "ada", "bob"].iter().enumerate() {
        seed_principal(&pg, "github", &(i + 1).to_string(), who).await;
    }
    pg.put_org_environment(&OrgEnvironment {
        id: scarab_testkit::environment_id_for("acme", "prod"),
        org: "acme".into(),
        name: "prod".into(),
        display_name: None,
        description: String::new(),
        protection: Default::default(),
        eligibility: Default::default(),
        created_at: 0,
        updated_at: 0,
        updated_by: "seed".into(),
    })
    .await
    .unwrap();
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
    let store = pg.clone();
    let forge = Arc::new(FakeForge::new());
    let served = Arc::new(OneForge(forge.clone()));
    let secrets = Arc::new(FakeSecrets::new());
    let app_secrets = secrets.clone();
    let h = harness_on(Backend::Pg(pg.clone()), move |st| {
        let teams = ForgeTeams::new(
            store.clone(),
            store.clone(),
            served,
            vec![("github".into(), GITHUB.into())],
            st.clock.clone(),
        );
        st.with_org_environments(store.clone())
            .with_environment_governance(store.clone())
            .with_environment_maintainers(store.clone())
            .with_identities(store.clone())
            .with_security_events(store.clone())
            .with_member_groups(store.clone())
            .with_chart_items(store.clone())
            .with_policies(store)
            .with_secrets(app_secrets)
            .with_forge_teams(Arc::new(teams))
    });
    h.grant("amy", Scope::Org("acme".into()), Role::Owner).await;
    h.grant("vic", Scope::Org("acme".into()), Role::Viewer)
        .await;
    let web = Scope::Project {
        org: "acme".into(),
        name: "web".into(),
    };
    h.grant("rita", web, Role::Viewer).await;
    let amy = h.browser_session(owner("amy")).await;
    let mut key = passkey();
    h.enroll(&amy, &mut key, "Laptop").await;
    Some(World {
        h,
        pg,
        forge,
        secrets,
        amy,
        key,
        _tdb: tdb,
    })
}

impl World {
    pub(super) async fn amy(
        &self,
        method: &str,
        uri: &str,
        body: Option<Value>,
    ) -> (StatusCode, Value) {
        self.h.cookie(method, uri, body, &self.amy).await
    }

    /// Amy confirms with her passkey, for the operations of a window.
    pub(super) async fn confirms(&mut self) {
        let s = &self.amy;
        self.h.open_window(s, &mut self.key).await;
    }

    /// Create a group in acme and answer its id.
    pub(super) async fn group(&self, name: &str) -> String {
        let (st, b) = self
            .amy(
                "POST",
                "/v1/orgs/acme/groups",
                Some(json!({ "name": name })),
            )
            .await;
        assert_eq!(st, StatusCode::CREATED, "{b}");
        b["id"].as_str().unwrap().to_string()
    }

    /// Put `who` in acme's group `id`, past the API.
    pub(super) async fn has(&self, id: &str, who: &[&str]) {
        let event = scarab_identity::SecurityEvent {
            seq: 0,
            id: format!("added-to-{id}"),
            org: Some("acme".into()),
            at: 1,
            kind: scarab_identity::security_event_kind::MEMBER_GROUP_MEMBER_ADDED.into(),
            subject: "amy".into(),
            caller: "test".into(),
            op: None,
            target: None,
            confirmation_id: None,
            request_id: None,
            passkey_id: None,
            session_hash: None,
            detail: json!({}),
        };
        let who: Vec<String> = who.iter().map(|w| w.to_string()).collect();
        self.pg
            .add_group_members("acme", id, &who, "amy", 1, &event)
            .await
            .unwrap();
    }

    /// `prod`'s baseline names `approvers`.
    async fn prod_names(&self, approvers: &[&str]) {
        self.pg
            .change_environment_governance(
                EnvironmentGovernanceChange::Baseline {
                    org: "acme",
                    environment: "prod",
                    rules: &EnvironmentProtectionRules {
                        approvers: approvers.iter().map(|a| a.to_string()).collect(),
                        ..Default::default()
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
}

/// Anyone who reads the org reads its groups, only an admin changes them,
/// and each change is in the org's log with the group's name. A group an
/// Environment names cannot be deleted; its last member can be removed.
#[tokio::test]
async fn an_admin_keeps_the_groups_and_a_viewer_reads_them() {
    let Some(mut w) = world().await else {
        eprintln!("skipping: SCARAB_TEST_DATABASE_URL unset");
        return;
    };
    let id = w.group("deployers").await;
    let (at, members) = (
        format!("/v1/orgs/acme/groups/{id}"),
        format!("/v1/orgs/acme/groups/{id}/members"),
    );
    let (st, b) = w
        .amy(
            "POST",
            "/v1/orgs/acme/groups",
            Some(json!({ "name": "Deployers" })),
        )
        .await;
    assert_eq!(st, StatusCode::CONFLICT, "{b}");

    // Someone who is no Scarab user: nobody is added, and no passkey is
    // asked for.
    let both = json!({ "members": ["ada", "nobody"] });
    let (st, b) = w.amy("POST", &members, Some(both)).await;
    assert_eq!(st, StatusCode::BAD_REQUEST, "{b}");
    let add = json!({ "members": ["ada"] });
    let mut soft = w.key;
    w.h.open_window(&w.amy, &mut soft).await;
    w.key = soft;
    let (st, b) = w.amy("POST", &members, Some(add.clone())).await;
    assert_eq!(st, StatusCode::OK, "{b}");
    assert_eq!(b["members"][0]["person"]["handle"], "ada", "{b}");

    w.prod_names(&[&id]).await;
    let (st, b) = w.amy("DELETE", &at, None).await;
    assert_eq!(st, StatusCode::CONFLICT, "{b}");
    assert!(b.to_string().contains("prod"), "{b}");

    let vic = w.h.browser_session(scoped("vic")).await;
    let list = "/v1/orgs/acme/groups";
    let (st, b) = w.h.cookie("GET", list, None, &vic).await;
    assert_eq!(st, StatusCode::OK, "{b}");
    assert_eq!(b[0]["name"], "deployers", "{b}");
    assert_eq!(b[0]["used_by"], json!([{ "environment": "prod" }]), "{b}");
    let rita = w.h.browser_session(scoped("rita")).await;
    let (st, _) = w.h.cookie("GET", list, None, &rita).await;
    assert_eq!(st, StatusCode::FORBIDDEN, "a Project's reader");
    let ada = format!("{members}/ada");
    for (method, uri, body) in [
        ("POST", list, Some(json!({ "name": "x" }))),
        ("PUT", at.as_str(), Some(json!({ "name": "x" }))),
        ("DELETE", at.as_str(), None),
        ("POST", members.as_str(), Some(add)),
        ("DELETE", ada.as_str(), None),
    ] {
        let (st, b) = w.h.cookie(method, uri, body, &vic).await;
        assert_eq!(st, StatusCode::FORBIDDEN, "{method} {uri}: {b}");
        assert!(!is_step_up(st, &b), "{method} {uri}: {b}");
    }

    let (st, b) = w
        .amy("PUT", &at, Some(json!({ "name": "release-managers" })))
        .await;
    assert_eq!(
        (st, &b["name"]),
        (StatusCode::OK, &json!("release-managers"))
    );
    let (st, b) = w.amy("DELETE", &ada, None).await;
    assert_eq!(st, StatusCode::NO_CONTENT, "{b}");
    let (st, _) = w.amy("DELETE", &ada, None).await;
    assert_eq!(st, StatusCode::NOT_FOUND, "no longer in it");
    w.prod_names(&["bob"]).await;
    let (st, b) = w.amy("DELETE", &at, None).await;
    assert_eq!(st, StatusCode::NO_CONTENT, "{b}");

    let added = w.h.events("member_group.member_added").await;
    assert_eq!(added[0].detail["members"], json!(["ada"]), "{added:?}");
    assert_eq!(added[0].detail["member_ids"], json!(["ada"]), "{added:?}");
    for (kind, target) in [
        ("member_group.created", "deployers"),
        ("member_group.member_added", "deployers"),
        ("member_group.renamed", "release-managers"),
        ("member_group.member_removed", "release-managers"),
        ("member_group.deleted", "release-managers"),
    ] {
        let events = w.h.events(kind).await;
        assert_eq!(events.len(), 1, "{kind}: {events:?}");
        assert_eq!(events[0].target.as_deref(), Some(target), "{kind}");
        assert_eq!(events[0].subject, "amy", "{kind}");
        assert_eq!(events[0].org.as_deref(), Some("acme"), "{kind}");
        assert_eq!(events[0].detail["group"], json!(id), "{kind}");
    }
}

/// Adding a person asks for a passkey also while no Environment names the
/// group, and says whom it adds to which group.
/// Kills: an exemption for a group nothing names, which another admin may
/// name at that moment.
#[tokio::test]
async fn adding_a_person_always_asks_for_a_passkey() {
    let Some(w) = world().await else {
        eprintln!("skipping: SCARAB_TEST_DATABASE_URL unset");
        return;
    };
    let id = w.group("deployers").await;
    let (st, b) = w
        .amy(
            "POST",
            &format!("/v1/orgs/acme/groups/{id}/members"),
            Some(json!({ "members": ["ada", "bob"] })),
        )
        .await;
    assert_step_up(st, &b, "window");
    let summary = b["summary"].to_string();
    for part in ["ada", "bob", "deployers"] {
        assert!(summary.contains(part), "{summary}");
    }
    let stored = w.pg.groups_by_id("acme", &[id]).await.unwrap();
    assert!(stored[0].members.is_empty(), "nobody is added yet");
}

/// An Environment may name a group of its own org only; another org's is
/// refused in the words a group that does not exist gets. A wait timer
/// needs an approver, and a group is one. Whoever reads the org sees who is
/// in the group; whoever reads one Project sees its name and size.
#[tokio::test]
async fn an_environment_names_a_group_of_its_own_org() {
    let Some(mut w) = world().await else {
        eprintln!("skipping: SCARAB_TEST_DATABASE_URL unset");
        return;
    };
    let id = w.group("deployers").await;
    w.has(&id, &["ada", "bob"]).await;
    let theirs = scarab_identity::MemberGroup {
        id: "~g_000000000000000000000000000000aa".into(),
        org: "globex".into(),
        name: "deployers".into(),
        created_by: "amy".into(),
        created_at: 0,
        members: vec![],
    };
    let created = scarab_identity::SecurityEvent {
        seq: 0,
        id: "created-theirs".into(),
        org: Some("globex".into()),
        at: 0,
        kind: scarab_identity::security_event_kind::MEMBER_GROUP_CREATED.into(),
        subject: "amy".into(),
        caller: "test".into(),
        op: None,
        target: None,
        confirmation_id: None,
        request_id: None,
        passkey_id: None,
        session_hash: None,
        detail: json!({}),
    };
    w.pg.create_group(&theirs, &created).await.unwrap();

    let mut soft = w.key;
    w.h.open_window(&w.amy, &mut soft).await;
    w.key = soft;
    let protection = "/v1/orgs/acme/environments/prod/protection";
    let body = |approver: &str| {
        json!({
            "approvers": [approver], "allowed_refs": [], "wait_timer_s": 60,
            "require_reason": false, "approval_gate": { "required_approvals": 2 },
        })
    };
    let unknown = "~g_000000000000000000000000000000bb";
    for id in [theirs.id.as_str(), unknown] {
        let (st, b) = w.amy("PUT", protection, Some(body(id))).await;
        assert_eq!(st, StatusCode::BAD_REQUEST, "{b}");
        assert!(
            b.to_string()
                .contains(&format!("`{id}` is not a group of `acme`")),
            "{b}"
        );
    }
    let (st, b) = w.amy("PUT", protection, Some(body(&id))).await;
    assert!(st.is_success(), "{st} {b}");

    let one = "/v1/repos/acme/web/environments/prod";
    let vic = w.h.browser_session(scoped("vic")).await;
    let (st, b) = w.h.cookie("GET", one, None, &vic).await;
    assert_eq!(st, StatusCode::OK, "{b}");
    assert_eq!(b["effective"]["approvers"], json!([id]), "{b}");
    let shown = &b["approver_details"][0];
    assert_eq!(shown["kind"], "group", "{b}");
    assert_eq!(shown["name"], "deployers", "{b}");
    assert_eq!(shown["size"], 2, "{b}");
    assert_eq!(shown["people"].as_array().unwrap().len(), 2, "{b}");

    let rita = w.h.browser_session(scoped("rita")).await;
    let (st, b) = w.h.cookie("GET", one, None, &rita).await;
    assert_eq!(st, StatusCode::OK, "{b}");
    let shown = &b["approver_details"][0];
    assert_eq!(shown["name"], "deployers", "{b}");
    assert_eq!(shown["size"], 2, "{b}");
    assert!(shown.get("people").is_none(), "{b}");
    assert!(!b.to_string().contains("\"ada\""), "{b}");
}

/// An admin may name the teams of the account the org's own connection
/// serves, and no others, though the credential reads them. What is refused
/// says why; a team added twice is one, with the members it has now. The
/// org's readers see who is in it and who never signed in; a Project's
/// reader sees neither.
#[tokio::test]
async fn an_admin_names_a_team_of_the_orgs_own_account() {
    let Some(mut w) = world().await else {
        eprintln!("skipping: SCARAB_TEST_DATABASE_URL unset");
        return;
    };
    let connection = |id: &str, org: &str, url: &str, account: Option<u64>| ForgeConnection {
        id: id.into(),
        kind: ForgeKind::GitHub,
        base_url: url.into(),
        credential_ref: "ref".into(),
        org: Some(org.into()),
        installation_id: None,
        account_id: account,
        account_login: Some(org.into()),
    };
    for c in [
        connection("acme-gh", "acme", GITHUB, Some(900)),
        connection("acme-ghes", "acme", "https://ghes.acme.test", Some(5)),
        connection("acme-new", "acme", GITHUB, None),
        connection("globex-gh", "globex", GITHUB, Some(901)),
    ] {
        w.pg.put_connection(&c).await.unwrap();
    }
    // ada signed in with account 4 (`world`); nobody has with account 77.
    w.forge
        .set_team(900, 1, "acme/platform", &[("4", "ada-gh"), ("77", "zed")]);
    w.forge.set_team(901, 2, "globex/ops", &[("5", "bob")]);
    let crowd: Vec<String> = (0..501).map(|n| n.to_string()).collect();
    let crowd: Vec<(&str, &str)> = crowd.iter().map(|n| (n.as_str(), n.as_str())).collect();
    w.forge.set_team(900, 3, "acme/zeveryone", &crowd);

    let (st, b) = w.amy("GET", "/v1/orgs/acme/forge-teams", None).await;
    assert_eq!(st, StatusCode::OK, "{b}");
    assert_eq!(
        b,
        json!([
            { "connection": "acme-gh", "team_id": 1, "name": "acme/platform" },
            { "connection": "acme-gh", "team_id": 3, "name": "acme/zeveryone" },
        ])
    );

    let groups = "/v1/orgs/acme/forge-groups";
    let add = |connection: &str, team: u64| json!({ "connection": connection, "team_id": team });
    for (connection, team, status, says) in [
        ("globex-gh", 2, StatusCode::NOT_FOUND, ""),
        ("no-such", 1, StatusCode::NOT_FOUND, ""),
        ("acme-gh", 2, StatusCode::NOT_FOUND, ""),
        ("acme-ghes", 1, StatusCode::CONFLICT, "nobody signs in"),
        ("acme-new", 1, StatusCode::CONFLICT, "does not know yet"),
        ("acme-gh", 3, StatusCode::CONFLICT, "more than 500 members"),
    ] {
        let (st, b) = w.amy("POST", groups, Some(add(connection, team))).await;
        assert_eq!(st, status, "{connection} {team}: {b}");
        assert!(b.to_string().contains(says), "{connection} {team}: {b}");
    }
    let (_, b) = w.amy("GET", groups, None).await;
    assert_eq!(b, json!([]), "nothing refused was kept");

    let (st, b) = w.amy("POST", groups, Some(add("acme-gh", 1))).await;
    assert_eq!(st, StatusCode::CREATED, "{b}");
    let id = b["id"].as_str().unwrap().to_string();
    assert_eq!(b["name"], "acme/platform", "{b}");
    assert_eq!(b["members"][0]["login"], "ada-gh", "{b}");
    assert_eq!(b["members"][0]["person"]["handle"], "ada", "{b}");
    assert_eq!(b["members"][1], json!({ "login": "zed" }), "{b}");
    let added = w.h.events("forge_group.added").await;
    assert_eq!(added.len(), 1, "{added:?}");
    assert_eq!(added[0].target.as_deref(), Some("acme/platform"));
    assert_eq!(added[0].detail["group"], json!(id));
    assert_eq!(added[0].detail["members"], json!(["ada-gh", "zed"]));

    let mut soft = w.key;
    w.h.open_window(&w.amy, &mut soft).await;
    w.key = soft;
    let protection = json!({
        "approvers": [id], "allowed_refs": [], "wait_timer_s": 0,
        "require_reason": false, "approval_gate": {},
    });
    let (st, b) = w
        .amy(
            "PUT",
            "/v1/orgs/acme/environments/prod/protection",
            Some(protection),
        )
        .await;
    assert!(st.is_success(), "{st} {b}");

    let vic = w.h.browser_session(scoped("vic")).await;
    let (st, b) = w.h.cookie("GET", groups, None, &vic).await;
    assert_eq!(st, StatusCode::OK, "{b}");
    assert_eq!(b[0]["used_by"], json!([{ "environment": "prod" }]), "{b}");
    for (method, uri, body) in [
        ("GET", "/v1/orgs/acme/forge-teams", None),
        ("POST", groups, Some(add("acme-gh", 1))),
    ] {
        let (st, b) = w.h.cookie(method, uri, body, &vic).await;
        assert_eq!(st, StatusCode::FORBIDDEN, "{method}: {b}");
    }
    let one = "/v1/repos/acme/web/environments/prod";
    let (_, b) = w.h.cookie("GET", one, None, &vic).await;
    let shown = &b["approver_details"][0];
    assert_eq!(shown["kind"], "forge_group", "{b}");
    assert_eq!(shown["size"], 1, "{b}");
    assert_eq!(shown["not_signed_in"], json!(["zed"]), "{b}");
    let rita = w.h.browser_session(scoped("rita")).await;
    let (_, b) = w.h.cookie("GET", one, None, &rita).await;
    let shown = &b["approver_details"][0];
    assert_eq!(shown["name"], "acme/platform", "{b}");
    assert!(!b.to_string().contains("\"zed\""), "{b}");
    assert!(shown.get("people").is_none(), "{b}");

    w.forge.set_team(900, 1, "acme/core", &[("5", "bob")]);
    w.h.clock.advance(60_000);
    let (st, b) = w.amy("POST", groups, Some(add("acme-gh", 1))).await;
    assert_eq!(st, StatusCode::OK, "{b}");
    assert_eq!(
        (b["id"].as_str(), &b["name"]),
        (Some(id.as_str()), &json!("acme/core"))
    );
    assert_eq!(b["members"].as_array().unwrap().len(), 1, "{b}");
    assert_eq!(w.h.events("forge_group.added").await.len(), 1);
    assert_eq!(w.h.events("forge_group.members_changed").await.len(), 1);
}

/// With no login, a server has no people to look a name up in, and only the
/// database knows that an id is nobody's.
/// Kills: adding an unknown person to a group as a 500.
#[tokio::test]
async fn a_group_takes_no_unknown_person_on_a_server_without_login() {
    let Some((_tdb, pg)) = fresh_pg().await else {
        return;
    };
    let ada = seed_principal(&pg, "github", "1", "ada").await;
    let logs = LogService::new(Arc::new(InMemoryObjectStore::new()), pg.clone());
    let clock = Arc::new(FakeClock::new(1_000));
    let state = AppState::new(pg.clone(), clock, Arc::new(logs)).with_member_groups(pg);
    let app = router(state);
    let post = |uri: String, body: Value| {
        let request = Request::post(uri)
            .header("content-type", "application/json")
            .body(Body::from(body.to_string()))
            .unwrap();
        let app = app.clone();
        async move {
            let answer = app.oneshot(request).await.unwrap();
            let status = answer.status();
            let bytes = to_bytes(answer.into_body(), usize::MAX).await.unwrap();
            (status, String::from_utf8_lossy(&bytes).into_owned())
        }
    };
    let (status, made) = post("/v1/orgs/acme/groups".into(), json!({ "name": "release" })).await;
    assert_eq!(status, StatusCode::CREATED, "{made}");
    let made: Value = serde_json::from_str(&made).unwrap();
    let members = format!(
        "/v1/orgs/acme/groups/{}/members",
        made["id"].as_str().unwrap()
    );
    let (status, text) = post(members.clone(), json!({ "members": [ada, "nobody"] })).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{text}");
    assert!(text.contains("`nobody` is not a Scarab user"), "{text}");
    let (status, text) = post(members, json!({ "members": [ada] })).await;
    assert_eq!(status, StatusCode::OK, "{text}");
}
