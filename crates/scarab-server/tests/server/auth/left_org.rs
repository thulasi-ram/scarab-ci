//! Someone the forge says has left an org loses what they held there (flow
//! audit 0.14.0 M9): the role bindings a forge import seeded, their place on
//! the org's Environment approver lists, and their API tokens scoped to the
//! org. Bindings an admin granted stay, and each removal is an event in the
//! org's security log naming the person.
//!
//! Real router, real Postgres (identities, role bindings, governance,
//! tokens, the security log, the membership rows, the lease), and the
//! background listing on a host with two GitHub org connections. GitHub is
//! the stub of [`super::org_members`] over real HTTP, the one true external.
//!
//! Before the fix the listing dropped the person's membership row and
//! nothing else: their imported binding still let them approve a gate, and
//! their token still worked.

use std::sync::Arc;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use tower::ServiceExt;

use super::org_members::{
    app_pem, forge, github_orgs, oauth_config, sign_in, Forge, FORGEJO_TOKEN,
};
use crate::common::{approve_body, fresh_pg, seed_principal};
use crate::step_up_harness::{owner, provider_with_owners};
use scarab_db_postgres::PostgresDb;
use scarab_engine::ports::ExecState;
use scarab_engine::stores::*;
use scarab_engine::{
    gate_approvers, Db, DeployContext, RunId, Scheduler, StepId, StepSpec, StepStatus, Timestamp,
};
use scarab_forge::ForgeConnectionStore;
use scarab_identity::{
    ApiTokenStore, Binding, BindingOrigin, IdentityStore, OrgSecurityEventLog, Principal,
    PrincipalToken, RbacStore, Role, Scope, SecurityEventFilter,
};
use scarab_project::{
    EnvironmentGovernanceChange, EnvironmentGovernanceStore, EnvironmentMaintainer,
    EnvironmentMaintainerStore,
};
use scarab_server::forge::router::RegistryForge;
use scarab_server::oauth::{
    LeftOrg, ListingPass, OAuthAuthenticator, OrgMemberListing, PersonAccess,
};
use scarab_server::{router, AppState, LogService};
use scarab_testkit::{
    FakeAuthenticator, FakeClock, FakeExecutor, FakeSecrets, InMemoryObjectStore, InMemorySessions,
    SeedRoles,
};

/// Ada's and Bob's GitHub account ids.
const ADA: u64 = 11;
const BOB: u64 = 12;

fn principal(subject: &str) -> Principal {
    Principal {
        subject: subject.into(),
        handle: subject.into(),
        display_name: None,
        roles: vec![],
    }
}

struct World {
    _tdb: crate::common::TestDb,
    pg: Arc<PostgresDb>,
    forge: Forge,
    app: axum::Router,
    listing: OrgMemberListing,
}

impl World {
    async fn pass(&self) -> ListingPass {
        // Later than any row's time.
        self.listing.pass(|| 10_000_000).await
    }

    /// GitHub lists `ids` as acme's members.
    fn acme_lists(&self, ids: Vec<u64>) {
        self.forge.lists("acme", vec![Ok(ids)]);
    }

    /// The live bindings of `subject` in acme, with their origin.
    async fn bindings_of(&self, subject: &str) -> Vec<(Binding, BindingOrigin)> {
        let mut out: Vec<_> = self
            .pg
            .bindings("acme")
            .await
            .unwrap()
            .into_iter()
            .filter(|(b, _)| b.subject == subject)
            .collect();
        out.sort_by_key(|(b, _)| format!("{:?}", b.scope));
        out
    }

    async fn baseline_approvers(&self) -> Vec<String> {
        self.pg
            .org_environment("acme", "prod")
            .await
            .unwrap()
            .unwrap()
            .protection
            .approvers
    }

    /// The kinds and targets of the events about `subject` in acme's log,
    /// oldest first, each checked to come from the membership check.
    async fn events_about(&self, subject: &str) -> Vec<(String, String)> {
        let mut events = OrgSecurityEventLog::list(
            self.pg.as_ref(),
            &SecurityEventFilter {
                org: Some("acme".into()),
                subject: Some(subject.into()),
                limit: 100,
                ..Default::default()
            },
        )
        .await
        .unwrap();
        events.reverse();
        events
            .into_iter()
            .filter(|e| e.kind.starts_with("left_org."))
            .map(|e| {
                assert_eq!(e.caller, "server:forge_membership", "{e:?}");
                assert_eq!(e.org.as_deref(), Some("acme"), "{e:?}");
                (e.kind, e.target.unwrap_or_default())
            })
            .collect()
    }
}

/// Two GitHub orgs on the stub forge, both stored in Postgres; Ada and Bob pinned to their GitHub
/// accounts; the router with role bindings in Postgres; Environment `prod`
/// of acme, eligible for `web`, with baseline approvers `baseline` and an
/// overlay for `web` with approvers `overlay`.
async fn world(baseline: &[&str], overlay: &[&str]) -> Option<World> {
    let (tdb, pg) = fresh_pg().await?;
    let f = forge().await;
    for c in github_orgs(&f, 2) {
        pg.put_connection(&c).await.unwrap();
    }
    seed_principal(&pg, "default", &ADA.to_string(), "ada").await;
    seed_principal(&pg, "default", &BOB.to_string(), "bob").await;
    seed_prod(&pg, baseline, overlay).await;

    let adapters = Arc::new(RegistryForge::new(
        pg.clone(),
        Arc::new(FakeSecrets::new()),
        Some("4323648".into()),
        Some(app_pem()),
    ));
    let left = Arc::new(LeftOrg::new(pg.clone()));
    let listing = OrgMemberListing::new(
        pg.clone(),
        adapters,
        pg.clone(),
        pg.clone(),
        vec![("default".to_string(), f.base.clone())],
        "replica-a".into(),
    )
    .with_left_org(left);
    let db: Arc<dyn Db> = pg.clone();
    let logs = Arc::new(LogService::new(
        Arc::new(InMemoryObjectStore::new()),
        pg.clone(),
    ));
    let auth = Arc::new(
        FakeAuthenticator::new()
            .with_credential("ada-code", principal("ada"))
            .with_credential("bob-code", principal("bob"))
            .with_credential("root-code", owner("root")),
    );
    let app = router(
        AppState::new(db, Arc::new(FakeClock::new(1_000)), logs)
            .with_auth(auth, Arc::new(InMemorySessions::new()))
            .with_rbac(pg.clone())
            .with_identities(pg.clone())
            .with_org_environments(pg.clone())
            .with_environment_governance(pg.clone())
            .with_forge_connections(pg.clone())
            .with_oauth_login(provider_with_owners(&["root", "ada@example.com"]))
            .with_person_access(Arc::new(PersonAccess::new(pg.clone()))),
    );
    Some(World {
        _tdb: tdb,
        pg,
        forge: f,
        app,
        listing,
    })
}

/// Environment `prod` of acme, eligible for `web`, with baseline approvers
/// `baseline` and an overlay for `web` with approvers `overlay`.
async fn seed_prod(pg: &PostgresDb, baseline: &[&str], overlay: &[&str]) {
    let strings = |xs: &[&str]| xs.iter().map(|s| s.to_string()).collect::<Vec<_>>();
    crate::common::governance::seed_project_overlay(
        pg,
        "acme",
        "web",
        "prod",
        scarab_project::EnvironmentProtectionRules {
            approvers: strings(overlay),
            ..Default::default()
        },
    )
    .await;
    let env = pg.org_environment("acme", "prod").await.unwrap().unwrap();
    let mut rules = env.protection.clone();
    rules.approvers = strings(baseline);
    rules.approval_gate.required_approvals = Some(1);
    pg.change_environment_governance(
        EnvironmentGovernanceChange::Baseline {
            org: "acme",
            environment: "prod",
            rules: &rules,
            expected: None,
        },
        "test",
        0,
        None,
    )
    .await
    .unwrap();
}

/// Since when nothing could tell who is in acme's forge account.
async fn unchecked_since(pg: &PostgresDb) -> Option<i64> {
    pg.given_roles("acme").await.unwrap().unchecked_since
}

async fn login(app: &axum::Router, credential: &str) -> String {
    let req = Request::post("/v1/auth/login")
        .header("content-type", "application/json")
        .body(Body::from(
            serde_json::json!({ "credential": credential }).to_string(),
        ))
        .unwrap();
    let resp = app.clone().oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    serde_json::from_slice::<serde_json::Value>(&bytes).unwrap()["session"]
        .as_str()
        .unwrap()
        .to_string()
}

/// A Run of acme/web: `a` → manual `gate`, with the gate's wait open.
async fn waiting_run(pg: &PostgresDb, id: &str) -> RunId {
    let run = RunId(id.into());
    let (a, g) = (StepId("a".into()), StepId("gate".into()));
    let spec: StepSpec = serde_json::from_value(serde_json::json!({
        "image": "busybox", "command": ["true"], "env": [],
    }))
    .unwrap();
    pg.create_run(&run, 1, 1, Timestamp(0)).await.unwrap();
    pg.set_run_tenant(&run, "acme", "web").await.unwrap();
    pg.create_step_run(&run, &a, Some(&spec), &[], Timestamp(0))
        .await
        .unwrap();
    pg.create_step_run(&run, &g, None, std::slice::from_ref(&a), Timestamp(0))
        .await
        .unwrap();
    pg.set_step_gate(&run, &g, "manual", None).await.unwrap();
    let (clock, exec) = (FakeClock::new(1_000), FakeExecutor::new());
    exec.script_outcome(ExecState::Succeeded);
    let sched = Scheduler::new(pg, &clock, &exec, "sched");
    sched.tick(&run).await.unwrap();
    sched.tick(&run).await.unwrap();
    run
}

/// [`waiting_run`], its gate an approval of a deploy into `prod`.
async fn deploy_waiting_on_prod(pg: &PostgresDb, id: &str) -> RunId {
    let run = waiting_run(pg, id).await;
    let ctx = DeployContext {
        org: "acme".into(),
        project: "web".into(),
        environment: "prod".into(),
        git_ref: "refs/heads/main".into(),
        locked_out: false,
        environment_id: None,
    };
    pg.set_run_deploy_context(&run, &ctx).await.unwrap();
    run
}

/// `session` approves the gate of `run`.
async fn approve(w: &World, session: &str, run: &RunId) -> (StatusCode, String) {
    let body = approve_body(w.pg.as_ref(), run, "gate").await;
    let req = Request::post(format!("/v1/runs/{}/gates/gate/approve", run.0))
        .header("content-type", "application/json")
        .header("authorization", format!("Bearer {session}"))
        .body(Body::from(body.to_string()))
        .unwrap();
    let resp = w.app.clone().oneshot(req).await.unwrap();
    let status = resp.status();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    (status, String::from_utf8_lossy(&bytes).into_owned())
}

async fn gate_status(pg: &PostgresDb, run: &RunId) -> StepStatus {
    pg.steps_of_run(run)
        .await
        .unwrap()
        .into_iter()
        .find(|s| s.step.0 == "gate")
        .unwrap()
        .status
}

/// An API token of `owner` scoped to acme.
async fn token(pg: &PostgresDb, id: &str, owner: &str) {
    pg.put(
        &PrincipalToken {
            id: id.into(),
            name: format!("{owner}'s CI"),
            owner_subject: owner.into(),
            scope: Scope::Org("acme".into()),
            role: Role::Member,
            expires_at: i64::MAX,
            created_by: owner.into(),
            created_at: 0,
            last_used_at: None,
            use_count: 0,
            revoked_at: None,
            kind: Default::default(),
            operations: None,
            audience: None,
            oauth_client: None,
        },
        &format!("hash-{id}"),
    )
    .await
    .unwrap();
}

/// Ada, a member of acme with an imported Member binding on `web` and one
/// an admin granted on `docs`, approves a gate on `web`. Then GitHub's
/// listing leaves her out: she can no longer approve (the gate stays
/// waiting, her approval unrecorded), her imported binding is gone and the
/// granted one stays, she is off the baseline and the overlay approver
/// lists, and her token is revoked, each in acme's log. Bob, still listed,
/// keeps everything. An empty listing and a partial one before that take
/// nothing away.
/// Kills: a listing that drops the membership row and leaves the roles; one
/// that fails and does not say since when, or says so after a full one.
#[tokio::test]
async fn someone_who_left_the_org_can_no_longer_approve_and_keeps_granted_roles() {
    let Some(w) = world(&["ada", "bob"], &["ada"]).await else {
        eprintln!("skipping: SCARAB_TEST_DATABASE_URL unset");
        return;
    };
    let web = Scope::Project {
        org: "acme".into(),
        name: "web".into(),
    };
    let docs = Scope::Project {
        org: "acme".into(),
        name: "docs".into(),
    };
    w.pg.import_seeds(&web, "default", &[("ada".into(), Role::Member)], false)
        .await
        .unwrap();
    let granted = |subject: &str, scope: &Scope| Binding {
        subject: subject.into(),
        scope: scope.clone(),
        role: Role::Member,
    };
    w.pg.grant(&granted("ada", &docs), BindingOrigin::Native)
        .await
        .unwrap();
    w.pg.grant(&granted("bob", &web), BindingOrigin::Native)
        .await
        .unwrap();
    token(&w.pg, "t-ada", "ada").await;
    token(&w.pg, "t-bob", "bob").await;
    w.acme_lists(vec![ADA, BOB]);
    let pass = w.pass().await;
    assert_eq!((pass.listed, pass.failed), (2, 0), "{pass:?}");

    // Before she leaves, her approval releases a gate.
    let ada = login(&w.app, "ada-code").await;
    let before = waiting_run(&w.pg, "r-before").await;
    let (status, body) = approve(&w, &ada, &before).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    assert_eq!(gate_status(&w.pg, &before).await, StepStatus::Succeeded);

    // An empty listing is a broken answer: nothing is taken away.
    w.acme_lists(vec![]);
    let pass = w.pass().await;
    assert_eq!((pass.listed, pass.failed), (1, 1), "{pass:?}");
    assert_eq!(w.bindings_of("ada").await.len(), 2);
    assert_eq!(unchecked_since(&w.pg).await, Some(10_000_000));
    w.pg.note_members_checked("acme", None).await.unwrap();

    // So is one that stops half way: the page with her may be the lost one.
    let lost = Err(StatusCode::INTERNAL_SERVER_ERROR);
    w.forge.lists("acme", vec![Ok(vec![BOB]), lost]);
    let pass = w.pass().await;
    assert_eq!((pass.listed, pass.failed), (1, 1), "{pass:?}");
    assert_eq!(w.bindings_of("ada").await.len(), 2);
    assert_eq!(unchecked_since(&w.pg).await, Some(10_000_000));

    w.acme_lists(vec![BOB]);
    let pass = w.pass().await;
    assert_eq!((pass.listed, pass.failed), (2, 0), "{pass:?}");
    assert_eq!(unchecked_since(&w.pg).await, None);

    let after = waiting_run(&w.pg, "r-after").await;
    let (status, body) = approve(&w, &ada, &after).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(gate_status(&w.pg, &after).await, StepStatus::Pending);
    let events = w.pg.events(&after).await.unwrap();
    assert!(gate_approvers(&events, &StepId("gate".into())).is_empty());

    assert_eq!(
        w.bindings_of("ada").await,
        vec![(granted("ada", &docs), BindingOrigin::Native)],
        "the imported binding goes, the granted one stays"
    );
    assert_eq!(
        w.bindings_of("bob").await,
        vec![(granted("bob", &web), BindingOrigin::Native)]
    );
    assert_eq!(w.baseline_approvers().await, vec!["bob".to_string()]);
    let overlay =
        w.pg.deploy_governance("acme", "web", "prod")
            .await
            .unwrap()
            .unwrap()
            .overlay
            .unwrap();
    assert!(overlay.rules.approvers.is_empty(), "{overlay:?}");
    assert!(w
        .pg
        .by_id("t-ada")
        .await
        .unwrap()
        .unwrap()
        .revoked_at
        .is_some());
    assert!(w
        .pg
        .by_id("t-bob")
        .await
        .unwrap()
        .unwrap()
        .revoked_at
        .is_none());
    let rows: Vec<String> =
        w.pg.forge_org_memberships("acme")
            .await
            .unwrap()
            .into_iter()
            .map(|r| r.principal)
            .collect();
    assert_eq!(rows, vec!["bob".to_string()]);

    let mut events = w.events_about("ada").await;
    events.sort();
    assert_eq!(
        events,
        vec![
            ("left_org.approver_removed".to_string(), "prod".to_string()),
            ("left_org.approver_removed".to_string(), "prod".to_string()),
            (
                "left_org.binding_removed".to_string(),
                "acme/web".to_string()
            ),
            ("left_org.token_revoked".to_string(), "t-ada".to_string()),
        ]
    );
    assert!(w.events_about("bob").await.is_empty());

    // Another pass finds nothing more to take away.
    assert_eq!(w.pass().await.failed, 0);
    assert_eq!(w.events_about("ada").await.len(), 4);
}

/// Ada is the only baseline approver of `prod` and leaves: she stays on
/// the list, since an Environment with no approvers lets anyone with write
/// approve, and acme's log says she was kept.
/// Kills: offboarding that turns an Environment's approval into a plain one.
#[tokio::test]
async fn the_only_approver_who_left_stays_on_the_list() {
    let Some(w) = world(&["ada"], &[]).await else {
        eprintln!("skipping: SCARAB_TEST_DATABASE_URL unset");
        return;
    };
    w.acme_lists(vec![ADA, BOB]);
    assert_eq!(w.pass().await.failed, 0);
    w.acme_lists(vec![BOB]);
    assert_eq!(w.pass().await.failed, 0);

    assert_eq!(w.baseline_approvers().await, vec!["ada".to_string()]);
    assert_eq!(
        w.events_about("ada").await,
        vec![("left_org.approver_kept".to_string(), "prod".to_string())]
    );
}

/// `prod`'s baseline asks for `n` approvals.
async fn require_approvals(pg: &PostgresDb, n: u32) {
    let env = pg.org_environment("acme", "prod").await.unwrap().unwrap();
    let mut rules = env.protection.clone();
    rules.approval_gate.required_approvals = Some(n);
    pg.change_environment_governance(
        EnvironmentGovernanceChange::Baseline {
            org: "acme",
            environment: "prod",
            rules: &rules,
            expected: None,
        },
        "test",
        0,
        None,
    )
    .await
    .unwrap();
}

/// `prod` asks for 2 approvals of Ada and Bob, and Ada leaves: she stays
/// on the list, since without her one approval would release `prod`, and
/// acme's log says she was kept and why. With a third approver she is
/// removed, and two approvals are still asked of the two left.
/// Kills: offboarding that lowers an n-of-m rule below n (2-of-[ada, bob]
/// becoming bob alone), storing a baseline the API refuses.
#[tokio::test]
async fn an_approver_who_left_stays_while_removing_them_lowers_the_required_count() {
    let Some(w) = world(&["ada", "bob"], &[]).await else {
        eprintln!("skipping: SCARAB_TEST_DATABASE_URL unset");
        return;
    };
    require_approvals(&w.pg, 2).await;
    w.acme_lists(vec![ADA, BOB]);
    assert_eq!(w.pass().await.failed, 0);
    w.acme_lists(vec![BOB]);
    assert_eq!(w.pass().await.failed, 0);

    assert_eq!(
        w.baseline_approvers().await,
        vec!["ada".to_string(), "bob".to_string()]
    );
    let kept: Vec<_> = OrgSecurityEventLog::list(
        w.pg.as_ref(),
        &SecurityEventFilter {
            org: Some("acme".into()),
            subject: Some("ada".into()),
            limit: 100,
            ..Default::default()
        },
    )
    .await
    .unwrap()
    .into_iter()
    .filter(|e| e.kind.starts_with("left_org.approver"))
    .collect();
    assert_eq!(kept.len(), 1, "{kept:?}");
    assert_eq!(kept[0].kind, "left_org.approver_kept");
    assert_eq!(kept[0].detail["list"], "baseline", "{kept:?}");
    assert_eq!(
        kept[0].detail["reason"], "below_required_approvals",
        "{kept:?}"
    );
    assert_eq!(kept[0].detail["required_approvals"], 2, "{kept:?}");

    // A third approver: removing Ada leaves two, as many as are required.
    let Some(w) = world(&["ada", "bob", "cy"], &[]).await else {
        return;
    };
    require_approvals(&w.pg, 2).await;
    w.acme_lists(vec![ADA, BOB]);
    assert_eq!(w.pass().await.failed, 0);
    w.acme_lists(vec![BOB]);
    assert_eq!(w.pass().await.failed, 0);
    let env = w.pg.org_environment("acme", "prod").await.unwrap().unwrap();
    assert_eq!(
        env.protection.approvers,
        vec!["bob".to_string(), "cy".to_string()]
    );
    assert_eq!(env.protection.approval_gate.required_approvals, Some(2));
    assert_eq!(
        w.events_about("ada").await,
        vec![("left_org.approver_removed".to_string(), "prod".to_string())]
    );
}

/// Ada is an approver of `prod` by name and the only member of the group
/// beside her, and two approvals are required. She leaves: she is out of
/// the group though that empties it, and off the list though one entry is
/// left, since the group may supply both people. She maintained `prod` too,
/// and does not any more, though her own role on the org stays. Another
/// org's group is not touched.
/// Kills: a group that keeps its last member, and a leaver kept on a list
/// for a count the group can meet.
#[tokio::test]
async fn someone_who_left_is_out_of_the_orgs_groups_also_as_the_last_member() {
    use scarab_identity::{MemberGroup, MemberGroupStore, SecurityEvent};
    let group_event = |org: &str| SecurityEvent {
        seq: 0,
        id: format!("created-{org}"),
        org: Some(org.into()),
        at: 0,
        kind: scarab_identity::security_event_kind::MEMBER_GROUP_CREATED.into(),
        subject: "bob".into(),
        caller: "test".into(),
        op: None,
        target: None,
        confirmation_id: None,
        request_id: None,
        passkey_id: None,
        session_hash: None,
        detail: serde_json::json!({}),
    };
    let (ours, theirs) = (
        "~g_00000000000000000000000000000001",
        "~g_00000000000000000000000000000002",
    );
    let Some(w) = world(&["ada", ours], &[]).await else {
        eprintln!("skipping: SCARAB_TEST_DATABASE_URL unset");
        return;
    };
    require_approvals(&w.pg, 2).await;
    for (org, id) in [("acme", ours), ("globex", theirs)] {
        let group = MemberGroup {
            id: id.into(),
            org: org.into(),
            name: "deployers".into(),
            created_by: "bob".into(),
            created_at: 0,
            members: vec![],
        };
        let created = group_event(org);
        w.pg.create_group(&group, &created).await.unwrap();
        let added = scarab_identity::SecurityEvent {
            id: format!("added-{id}"),
            kind: scarab_identity::security_event_kind::MEMBER_GROUP_MEMBER_ADDED.into(),
            ..created
        };
        w.pg.add_group_members(org, id, &["ada".into()], "bob", 0, &added)
            .await
            .unwrap();
    }
    // She also maintains `prod`, with a role on the org an admin gave her,
    // which stays.
    let viewer = Binding {
        subject: "ada".into(),
        scope: Scope::Org("acme".into()),
        role: Role::Viewer,
    };
    w.pg.grant(&viewer, BindingOrigin::Native).await.unwrap();
    let maintainer = EnvironmentMaintainer {
        principal: "ada".into(),
        granted_by: "bob".into(),
        granted_at: 0,
    };
    let granted = SecurityEvent {
        id: "maintainer-ada".into(),
        kind: scarab_identity::security_event_kind::ENVIRONMENT_MAINTAINER_GRANTED.into(),
        ..group_event("acme")
    };
    w.pg.grant_maintainer("acme", "prod", &maintainer, &granted)
        .await
        .unwrap();
    w.acme_lists(vec![ADA, BOB]);
    assert_eq!(w.pass().await.failed, 0);
    assert!(w.pg.maintains("acme", "prod", "ada").await.unwrap());
    w.acme_lists(vec![BOB]);
    assert_eq!(w.pass().await.failed, 0);

    let rows: i64 = sqlx::query_scalar("SELECT count(*) FROM environment_maintainers")
        .fetch_one(w.pg.pool_for_tests())
        .await
        .unwrap();
    assert_eq!(rows, 0, "the grant is gone, not only idle");
    let members = |org: &'static str, id: &'static str| {
        let pg = w.pg.clone();
        async move {
            pg.groups_by_id(org, &[id.to_string()]).await.unwrap()[0]
                .members
                .len()
        }
    };
    assert_eq!(members("acme", ours).await, 0);
    assert_eq!(members("globex", theirs).await, 1);
    assert_eq!(w.baseline_approvers().await, vec![ours.to_string()]);
    let mut events = w.events_about("ada").await;
    events.sort();
    assert_eq!(
        events,
        vec![
            ("left_org.approver_removed".to_string(), "prod".to_string()),
            (
                "left_org.environment_maintainer_removed".to_string(),
                "prod".to_string()
            ),
            (
                "left_org.group_member_removed".to_string(),
                "deployers".to_string()
            ),
        ]
    );
}

/// On a host with one GitHub org, each sign-in asks GitHub about it. Ada
/// signs in as a member of acme, holding an imported Member binding on
/// `web`, one an admin granted on `docs`, and a token. At her next sign-in
/// GitHub says 404: the imported binding and the token go, the granted
/// binding stays, and acme's log says a sign-in found it.
/// Kills: a sign-in that drops the membership row and leaves the roles.
#[tokio::test]
async fn a_404_at_the_next_sign_in_takes_away_what_the_import_gave() {
    let Some((_tdb, pg)) = fresh_pg().await else {
        eprintln!("skipping: SCARAB_TEST_DATABASE_URL unset");
        return;
    };
    let f = forge().await;
    for c in github_orgs(&f, 1) {
        pg.put_connection(&c).await.unwrap();
    }
    seed_principal(&pg, "default", &ADA.to_string(), "ada").await;
    let adapters = Arc::new(RegistryForge::new(
        pg.clone(),
        Arc::new(FakeSecrets::new()),
        Some("4323648".into()),
        Some(app_pem()),
    ));
    let left = Arc::new(LeftOrg::new(pg.clone()));
    let login = Arc::new(
        OAuthAuthenticator::new(oauth_config(&f))
            .with_identities(pg.clone())
            .with_forge_org_memberships(pg.clone(), adapters)
            .with_left_org(left),
    );
    let logs = Arc::new(LogService::new(
        Arc::new(InMemoryObjectStore::new()),
        pg.clone(),
    ));
    let db: Arc<dyn Db> = pg.clone();
    let app = router(
        AppState::new(db, Arc::new(FakeClock::new(1_000)), logs)
            .with_auth(login.clone(), Arc::new(InMemorySessions::new()))
            .with_oauth_login(login)
            .with_rbac(pg.clone())
            .with_identities(pg.clone())
            .with_forge_connections(pg.clone()),
    );
    let web = Scope::Project {
        org: "acme".into(),
        name: "web".into(),
    };
    let docs = Binding {
        subject: "ada".into(),
        scope: Scope::Project {
            org: "acme".into(),
            name: "docs".into(),
        },
        role: Role::Member,
    };
    pg.import_seeds(&web, "default", &[("ada".into(), Role::Member)], false)
        .await
        .unwrap();
    pg.grant(&docs, BindingOrigin::Native).await.unwrap();
    token(&pg, "t-ada", "ada").await;
    let ada = serde_json::json!({ "id": ADA, "login": "ada" });

    f.says("acme", "ada", StatusCode::NO_CONTENT);
    f.signs_in(ada.clone());
    assert_eq!(sign_in(&app).await.1, "ada");
    let held = |pg: Arc<PostgresDb>| async move {
        let mut b: Vec<_> = pg
            .bindings("acme")
            .await
            .unwrap()
            .into_iter()
            .filter(|(b, _)| b.subject == "ada")
            .collect();
        b.sort_by_key(|(b, _)| format!("{:?}", b.scope));
        b
    };
    assert_eq!(held(pg.clone()).await.len(), 2, "a member keeps both");
    assert!(pg
        .by_id("t-ada")
        .await
        .unwrap()
        .unwrap()
        .revoked_at
        .is_none());

    f.says("acme", "ada", StatusCode::NOT_FOUND);
    f.signs_in(ada);
    sign_in(&app).await;

    assert_eq!(
        held(pg.clone()).await,
        vec![(docs, BindingOrigin::Native)],
        "the imported binding goes, the granted one stays"
    );
    assert!(pg
        .by_id("t-ada")
        .await
        .unwrap()
        .unwrap()
        .revoked_at
        .is_some());
    let mut events: Vec<_> = OrgSecurityEventLog::list(
        pg.as_ref(),
        &SecurityEventFilter {
            org: Some("acme".into()),
            subject: Some("ada".into()),
            limit: 100,
            ..Default::default()
        },
    )
    .await
    .unwrap()
    .into_iter()
    .filter(|e| e.kind.starts_with("left_org."))
    .map(|e| {
        assert_eq!(e.detail["found_by"], "sign_in", "{e:?}");
        (e.kind, e.target.unwrap_or_default())
    })
    .collect();
    events.sort();
    assert_eq!(
        events,
        vec![
            (
                "left_org.binding_removed".to_string(),
                "acme/web".to_string()
            ),
            ("left_org.token_revoked".to_string(), "t-ada".to_string()),
        ]
    );
}

/// The router over `pg` with sign-in through the stub forge `f`, its
/// membership check and offboarding wired, the forge connections'
/// credentials in `secrets`, in GitHub App mode or not (`app_mode`).
fn signin_router(
    pg: &Arc<PostgresDb>,
    f: &Forge,
    secrets: FakeSecrets,
    app_mode: bool,
) -> axum::Router {
    let adapters = Arc::new(if app_mode {
        RegistryForge::new(
            pg.clone(),
            Arc::new(secrets),
            Some("4323648".into()),
            Some(app_pem()),
        )
    } else {
        RegistryForge::new(pg.clone(), Arc::new(secrets), None, None)
    });
    let left = Arc::new(LeftOrg::new(pg.clone()));
    let login = Arc::new(
        OAuthAuthenticator::new(oauth_config(f))
            .with_identities(pg.clone())
            .with_forge_org_memberships(pg.clone(), adapters)
            .with_left_org(left),
    );
    let logs = Arc::new(LogService::new(
        Arc::new(InMemoryObjectStore::new()),
        pg.clone(),
    ));
    let db: Arc<dyn Db> = pg.clone();
    router(
        AppState::new(db, Arc::new(FakeClock::new(1_000)), logs)
            .with_auth(login.clone(), Arc::new(InMemorySessions::new()))
            .with_oauth_login(login)
            .with_rbac(pg.clone())
            .with_identities(pg.clone())
            .with_org_environments(pg.clone())
            .with_environment_governance(pg.clone())
            .with_forge_connections(pg.clone()),
    )
}

/// Org acme on the stub forge, with sign-in through the stub and
/// offboarding. Ada, pinned to her forge account, holds an imported Member
/// binding on `web` and a token scoped to acme, and is a baseline approver
/// of `prod` with Bob.
struct SignInWorld {
    _tdb: crate::common::TestDb,
    pg: Arc<PostgresDb>,
    forge: Forge,
    app: axum::Router,
}

impl SignInWorld {
    /// acme as a Forgejo org, served by a connection stored as one created
    /// before this release is: no account id. With `readable`, its
    /// credential is in the secret store, so the server can ask the forge
    /// about acme with it; without, the forge cannot be read for the
    /// connection. `web`'s forge id was read while an admin acted.
    async fn new(readable: bool) -> Option<Self> {
        Self::with_web_id_read(readable, scarab_forge::ForgeIdRead::ByAdmin).await
    }

    /// As [`new`](Self::new), with `web`'s forge id recorded as read for
    /// `read`.
    async fn with_web_id_read(readable: bool, read: scarab_forge::ForgeIdRead) -> Option<Self> {
        let (tdb, pg) = fresh_pg().await?;
        let f = forge().await;
        pg.put_connection(&scarab_forge::ForgeConnection {
            id: "forgejo-acme".into(),
            kind: scarab_forge::ForgeKind::Forgejo,
            base_url: f.base.clone(),
            credential_ref: "forgejo-acme".into(),
            org: Some("acme".into()),
            installation_id: None,
            account_id: None,
            account_login: None,
        })
        .await
        .unwrap();
        seed_principal(&pg, "default", &ADA.to_string(), "ada").await;
        seed_prod(&pg, &["ada", "bob"], &[]).await;
        // `web`, enabled through the connection with its forge id recorded:
        // org 500 owns it, which ties acme's account to org 500.
        let web_repo = scarab_forge::RepoRef {
            owner: "acme".into(),
            name: "web".into(),
        };
        pg.bind_repo("forgejo-acme", &web_repo, "acme", "web")
            .await
            .unwrap();
        pg.record_repo_forge_id("forgejo-acme", &web_repo, 77, read)
            .await
            .unwrap();
        f.forgejo_repo("acme/web", 77, 500);
        let secrets = if readable {
            FakeSecrets::new().with_secret(
                &scarab_secrets::SecretScope::Org {
                    org: scarab_server::FORGE_CREDENTIALS_ORG.into(),
                },
                "forgejo-acme",
                FORGEJO_TOKEN.as_bytes(),
            )
        } else {
            FakeSecrets::new()
        };
        let app = signin_router(&pg, &f, secrets, false);
        let web = Scope::Project {
            org: "acme".into(),
            name: "web".into(),
        };
        pg.import_seeds(&web, "default", &[("ada".into(), Role::Member)], false)
            .await
            .unwrap();
        token(&pg, "t-ada", "ada").await;
        Some(Self {
            _tdb: tdb,
            pg,
            forge: f,
            app,
        })
    }

    /// Ada signs in; Forgejo lists her orgs as `orgs`.
    async fn ada_signs_in(&self, orgs: serde_json::Value) {
        self.forge.forgejo_lists(orgs);
        self.forge
            .signs_in(serde_json::json!({ "id": ADA, "login": "ada" }));
        assert_eq!(sign_in(&self.app).await.1, "ada");
    }

    /// Whether Ada still holds what Forgejo gave her in acme: her imported
    /// binding, her token, her place on `prod`'s approvers, and her
    /// membership row.
    async fn ada_holds(&self) -> (bool, bool, bool, bool) {
        let binding = self
            .pg
            .bindings("acme")
            .await
            .unwrap()
            .iter()
            .any(|(b, _)| b.subject == "ada");
        let token = self
            .pg
            .by_id("t-ada")
            .await
            .unwrap()
            .unwrap()
            .revoked_at
            .is_none();
        let approver = self
            .pg
            .org_environment("acme", "prod")
            .await
            .unwrap()
            .unwrap()
            .protection
            .approvers
            .contains(&"ada".to_string());
        let row = self
            .pg
            .forge_org_memberships("acme")
            .await
            .unwrap()
            .iter()
            .any(|r| r.principal == "ada");
        (binding, token, approver, row)
    }
}

/// Acme, Forgejo org 500, is renamed `acme-labs` on the forge after Ada
/// signed in as its member. Forgejo now lists her org under its new name,
/// and answers acme's old name with a redirect to it. At her next sign-in
/// she keeps her imported binding, her token, her place on the approver
/// list and her membership row.
/// Kills: matching a Forgejo org to its connection by login, which reads
/// the rename as Ada leaving and offboards her.
#[tokio::test]
async fn a_forgejo_org_renamed_on_the_forge_takes_nothing_away() {
    let Some(w) = SignInWorld::new(true).await else {
        eprintln!("skipping: SCARAB_TEST_DATABASE_URL unset");
        return;
    };
    w.forge.forgejo_org("acme", 500, "acme");
    w.ada_signs_in(serde_json::json!([{ "id": 500, "name": "acme" }]))
        .await;
    assert_eq!(w.ada_holds().await, (true, true, true, true));

    w.forge.forgejo_org("acme", 500, "acme-labs");
    w.forge.forgejo_org("acme-labs", 500, "acme-labs");
    w.ada_signs_in(serde_json::json!([{ "id": 500, "name": "acme-labs" }]))
        .await;
    assert_eq!(
        w.ada_holds().await,
        (true, true, true, true),
        "binding, token, approver place, membership row"
    );
}

/// The same rename, on a connection the server cannot read the forge with
/// (its credential is missing), so it never learns acme's id. A login that
/// Forgejo no longer lists is not an answer that Ada left: she keeps
/// everything, and her row stays for the next sign-in to settle.
/// Kills: a login miss counted as leaving when the org's id is not known; and
/// a sign-in that could not say it leaves acme looking checked, or one that
/// could not have said so clears it.
#[tokio::test]
async fn a_forgejo_login_miss_without_the_orgs_id_takes_nothing_away() {
    let Some(w) = SignInWorld::new(false).await else {
        eprintln!("skipping: SCARAB_TEST_DATABASE_URL unset");
        return;
    };
    w.ada_signs_in(serde_json::json!([{ "id": 500, "name": "acme" }]))
        .await;
    assert_eq!(w.ada_holds().await, (true, true, true, true));

    w.ada_signs_in(serde_json::json!([{ "id": 500, "name": "acme-labs" }]))
        .await;
    assert_eq!(w.ada_holds().await, (true, true, true, true));
    assert!(unchecked_since(&w.pg).await.is_some());
    w.ada_signs_in(serde_json::json!([{ "id": 500, "name": "acme" }]))
        .await;
    assert!(unchecked_since(&w.pg).await.is_some());
}

/// Ada leaves acme, Forgejo org 500, and acme's name is then taken by a new
/// org, 900, that she is in. Forgejo lists her in an org named `acme`, but
/// not in org 500: she left the org the connection serves. Her imported
/// binding and her token go, she is off the approver list, and her row
/// goes.
/// Kills: a fix that keeps everyone whose orgs include the connection's
/// login, so someone who left keeps what the import gave them.
#[tokio::test]
async fn someone_who_left_a_forgejo_org_is_offboarded_though_its_name_is_listed() {
    let Some(w) = SignInWorld::new(true).await else {
        eprintln!("skipping: SCARAB_TEST_DATABASE_URL unset");
        return;
    };
    w.forge.forgejo_org("acme", 500, "acme");
    w.pg.note_members_checked("acme", Some(5)).await.unwrap();
    for _ in 0..2 {
        w.ada_signs_in(serde_json::json!([{ "id": 500, "name": "acme" }]))
            .await;
    }
    assert_eq!(w.ada_holds().await, (true, true, true, true));
    assert_eq!(unchecked_since(&w.pg).await, None, "her org has its id");

    w.forge.forgejo_org("acme", 900, "acme");
    w.ada_signs_in(serde_json::json!([{ "id": 900, "name": "acme" }]))
        .await;
    assert_eq!(w.ada_holds().await, (false, false, false, false));
}

/// Whether acme's members are checked is about its connection and the forge, not
/// about who signs in: Ada's refused token says nothing, and neither does her
/// own account, which needs no call.
/// Kills: one person's bad token that puts a warning on every org of the host,
/// or moves "since"; and a warning that goes without an answer from the forge.
#[tokio::test]
async fn one_persons_sign_in_does_not_say_that_nobody_checks_an_org() {
    let Some(w) = SignInWorld::new(true).await else {
        eprintln!("skipping: SCARAB_TEST_DATABASE_URL unset");
        return;
    };
    let orgs = || serde_json::json!([{ "id": 500, "name": "acme" }]);
    w.forge.forgejo_org("acme", 500, "acme");
    w.ada_signs_in(orgs()).await;
    w.ada_signs_in(serde_json::json!(403)).await;
    assert_eq!(unchecked_since(&w.pg).await, None, "her token");

    w.ada_signs_in(serde_json::json!(502)).await;
    assert!(unchecked_since(&w.pg).await.is_some(), "the forge");
    w.ada_signs_in(orgs()).await;
    assert_eq!(unchecked_since(&w.pg).await, None);

    w.pg.note_members_checked("acme", Some(5)).await.unwrap();
    w.ada_signs_in(serde_json::json!(403)).await;
    w.ada_signs_in(serde_json::json!(502)).await;
    assert_eq!(unchecked_since(&w.pg).await, Some(5), "the first in a row");

    w.pg.set_connection_account("forgejo-acme", Some(ADA), "ada")
        .await
        .unwrap();
    w.ada_signs_in(orgs()).await;
    assert_eq!(unchecked_since(&w.pg).await, Some(5), "no call was made");
}

/// Before the connection recorded acme's id, acme (org 500) was renamed
/// `acme-inc` and someone made a new org `acme` (900). A read of acme by
/// name now finds org 900, which owns no repository enabled through the
/// connection (`web` is org 500's), so its id is not recorded: Ada, a
/// member of org 500, keeps her binding, her token and her place on the
/// approver list (her membership is not known, so no row is written), and
/// the connection still has no account id. Before, the first sign-in recorded org 900 for good, and
/// every member of the real org was offboarded at their next sign-in
/// (pre-release verification 0.14.0 N4).
#[tokio::test]
async fn an_org_name_taken_by_another_org_is_not_recorded_as_the_connections_account() {
    let Some(w) = SignInWorld::new(true).await else {
        eprintln!("skipping: SCARAB_TEST_DATABASE_URL unset");
        return;
    };
    w.forge.forgejo_org("acme", 900, "acme");
    w.forge.forgejo_org("acme-inc", 500, "acme-inc");
    w.ada_signs_in(serde_json::json!([{ "id": 500, "name": "acme-inc" }]))
        .await;
    assert_eq!(
        w.ada_holds().await,
        (true, true, true, false),
        "binding, token, approver place kept; no membership row"
    );
    let conn = w.pg.get_connection("forgejo-acme").await.unwrap().unwrap();
    assert_eq!(conn.account_id, None);
}

/// The same takeover, where org 900 also made a repository `acme/web`
/// (id 77) before the server read `web`'s id, and the first 0.14 start read
/// it with nobody acting (the hook move of a repository enabled before
/// ids were recorded). Org 900 owns a bound repository whose recorded id
/// the forge confirms, but that id was not read where an admin acted, so
/// it proves nothing: org 900 is not recorded as the connection's account
/// and Ada keeps what she holds. Before, the sign-in recorded org 900
/// (pre-release verification 0.14.0 F2).
/// Kills: a proof that trusts an id the server's start read by name.
#[tokio::test]
async fn a_repository_id_read_at_the_start_does_not_prove_the_account() {
    let Some(w) = SignInWorld::with_web_id_read(true, scarab_forge::ForgeIdRead::AtStart).await
    else {
        eprintln!("skipping: SCARAB_TEST_DATABASE_URL unset");
        return;
    };
    w.forge.forgejo_org("acme", 900, "acme");
    w.forge.forgejo_repo("acme/web", 77, 900);
    w.forge.forgejo_org("acme-inc", 500, "acme-inc");
    w.ada_signs_in(serde_json::json!([{ "id": 500, "name": "acme-inc" }]))
        .await;
    let conn = w.pg.get_connection("forgejo-acme").await.unwrap().unwrap();
    assert_eq!(conn.account_id, None);
    assert_eq!(
        w.ada_holds().await,
        (true, true, true, false),
        "binding, token, approver place kept; no membership row"
    );
}

impl SignInWorld {
    /// `n` more repositories bound through the connection, `acme/a00` on,
    /// sorting before `web`, each with a forge id an admin read. The forge
    /// no longer has the even ones (deleted) and has the odd ones under
    /// another id (created again): none confirms acme's account.
    async fn bind_stale(&self, n: usize) {
        for i in 0..n {
            let repo = scarab_forge::RepoRef {
                owner: "acme".into(),
                name: format!("a{i:02}"),
            };
            self.pg
                .bind_repo("forgejo-acme", &repo, "acme", &repo.name)
                .await
                .unwrap();
            self.pg
                .record_repo_forge_id(
                    "forgejo-acme",
                    &repo,
                    1_000 + i as u64,
                    scarab_forge::ForgeIdRead::ByAdmin,
                )
                .await
                .unwrap();
            if i % 2 == 1 {
                self.forge
                    .forgejo_repo(&format!("acme/{}", repo.name), 9_000 + i as u64, 500);
            }
        }
    }

    /// The connection's recorded account id.
    async fn account_id(&self) -> Option<u64> {
        self.pg
            .get_connection("forgejo-acme")
            .await
            .unwrap()
            .unwrap()
            .account_id
    }

    /// How many repositories the forge was asked about.
    fn repo_reads(&self) -> usize {
        self.forge
            .repo_reads
            .load(std::sync::atomic::Ordering::SeqCst)
    }
}

/// Six repositories bound through the connection, read before `web`, are
/// deleted or created again on the forge. The proof reads past them to
/// `web`, which org 500 owns, and records acme's id at Ada's sign-in.
/// Before, it read only the first five, and the id was never recorded, so
/// nobody was offboarded through the connection (git-bug b8000e9).
#[tokio::test]
async fn a_connections_account_is_recorded_past_stale_repositories() {
    let Some(w) = SignInWorld::new(true).await else {
        eprintln!("skipping: SCARAB_TEST_DATABASE_URL unset");
        return;
    };
    w.bind_stale(6).await;
    w.forge.forgejo_org("acme", 500, "acme");
    w.ada_signs_in(serde_json::json!([{ "id": 500, "name": "acme" }]))
        .await;
    assert_eq!(w.account_id().await, Some(500));
}

/// Thirty stale repositories sort before `web`: the proof reads past them
/// and records acme's id at the first sign-in. Kills: a bound on the walk
/// that is smaller than the stale ones the forge can leave (git-bug
/// b8000e9).
#[tokio::test]
async fn the_account_proof_reads_past_thirty_stale_repositories() {
    let Some(w) = SignInWorld::new(true).await else {
        eprintln!("skipping: SCARAB_TEST_DATABASE_URL unset");
        return;
    };
    w.bind_stale(30).await;
    w.forge.forgejo_org("acme", 500, "acme");
    w.ada_signs_in(serde_json::json!([{ "id": 500, "name": "acme" }]))
        .await;
    assert_eq!(w.account_id().await, Some(500));
    let reachable =
        w.pg.admin_read_repo_ids("forgejo-acme", 100)
            .await
            .unwrap()
            .len();
    assert_eq!(
        reachable, 31,
        "a 404 during the proof marks nothing unreachable"
    );
}

/// Sixty stale repositories sort before `web`: the proof stops at its
/// bound of 50 reads and records nothing. Repositories the forge answers
/// 404 for keep a NULL `unreachable_since` (that mark also stops their
/// webhooks and Runs, and a sign-in does not own it), and a second sign-in
/// within the negative-cache window makes no forge read at all. Kills: an unbounded
/// walk, and a sign-in that repeats the reads of one that just failed.
#[tokio::test]
async fn an_unproven_account_is_not_read_again_within_the_window() {
    let Some(w) = SignInWorld::new(true).await else {
        eprintln!("skipping: SCARAB_TEST_DATABASE_URL unset");
        return;
    };
    w.bind_stale(60).await;
    w.forge.forgejo_org("acme", 500, "acme");
    w.ada_signs_in(serde_json::json!([{ "id": 500, "name": "acme" }]))
        .await;
    assert_eq!(w.account_id().await, None);
    let first = w.repo_reads();
    assert!(first <= 50, "{first} reads");
    let marked =
        w.pg.admin_read_repo_ids("forgejo-acme", 100)
            .await
            .unwrap()
            .len();
    assert_eq!(
        marked, 61,
        "a 404 during the proof marks nothing unreachable"
    );

    w.ada_signs_in(serde_json::json!([{ "id": 500, "name": "acme" }]))
        .await;
    assert_eq!(w.repo_reads(), first, "no forge read within the window");
}

/// A repository the connection no longer reaches is not read for the
/// proof: with `web` marked unreachable nothing is asked and nothing is
/// recorded.
#[tokio::test]
async fn the_account_proof_skips_unreachable_repositories() {
    let Some(w) = SignInWorld::new(true).await else {
        eprintln!("skipping: SCARAB_TEST_DATABASE_URL unset");
        return;
    };
    let web = scarab_forge::RepoRef {
        owner: "acme".into(),
        name: "web".into(),
    };
    w.pg.mark_repo_unreachable("forgejo-acme", &web, 1)
        .await
        .unwrap();
    w.forge.forgejo_org("acme", 500, "acme");
    w.ada_signs_in(serde_json::json!([{ "id": 500, "name": "acme" }]))
        .await;
    assert_eq!(w.account_id().await, None);
    assert_eq!(w.repo_reads(), 0);
}

/// Forgejo puts fewer orgs on a page than Scarab asks for (its
/// `MAX_RESPONSE_ITEMS` set to 1), and Ada's second org is acme. A short
/// page is not the end of the list: she keeps everything. Then she is in
/// eleven orgs and acme is not on the first ten pages Scarab reads: a list
/// cut off there is no answer, and nothing is taken away either.
/// Kills: a short page, or the page ceiling, taken as the whole list.
#[tokio::test]
async fn a_forgejo_org_list_cut_short_takes_nothing_away() {
    let Some(w) = SignInWorld::new(true).await else {
        eprintln!("skipping: SCARAB_TEST_DATABASE_URL unset");
        return;
    };
    w.forge.forgejo_org("acme", 500, "acme");
    w.ada_signs_in(serde_json::json!([{ "id": 500, "name": "acme" }]))
        .await;
    assert_eq!(w.ada_holds().await, (true, true, true, true));

    w.forge.forgejo_pages_of(1);
    w.ada_signs_in(serde_json::json!([
        { "id": 9, "name": "other" },
        { "id": 500, "name": "acme" },
    ]))
    .await;
    assert_eq!(w.ada_holds().await, (true, true, true, true), "page 2");

    let mut orgs: Vec<_> = (0..10)
        .map(|i| serde_json::json!({ "id": 10 + i, "name": format!("other{i}") }))
        .collect();
    orgs.push(serde_json::json!({ "id": 500, "name": "acme" }));
    w.ada_signs_in(serde_json::Value::Array(orgs)).await;
    assert_eq!(w.ada_holds().await, (true, true, true, true), "page 11");
}

/// GitHub org acme (account 500, one App installation) is renamed
/// `acme-inc` after Ada signed in as its member, and no installation
/// delivery has said so: the connection still names `acme`, which GitHub
/// now answers 404 for. At her next sign-in Ada keeps her imported binding,
/// her token, her place on the approver list and her membership row. Then
/// she leaves acme-inc: her next sign-in takes them away.
/// Kills: asking GitHub about the org by the login stored at the last
/// delivery, and a 404 for a renamed org read as the member leaving.
#[tokio::test]
async fn a_github_org_renamed_on_the_forge_takes_nothing_away() {
    let Some((tdb, pg)) = fresh_pg().await else {
        eprintln!("skipping: SCARAB_TEST_DATABASE_URL unset");
        return;
    };
    let f = forge().await;
    for c in github_orgs(&f, 1) {
        pg.put_connection(&c).await.unwrap();
    }
    seed_principal(&pg, "default", &ADA.to_string(), "ada").await;
    seed_prod(&pg, &["ada", "bob"], &[]).await;
    let app = signin_router(&pg, &f, FakeSecrets::new(), true);
    let web = Scope::Project {
        org: "acme".into(),
        name: "web".into(),
    };
    pg.import_seeds(&web, "default", &[("ada".into(), Role::Member)], false)
        .await
        .unwrap();
    token(&pg, "t-ada", "ada").await;
    let w = SignInWorld {
        _tdb: tdb,
        pg,
        forge: f,
        app,
    };
    let ada_signs_in = || async {
        w.forge
            .signs_in(serde_json::json!({ "id": ADA, "login": "ada" }));
        assert_eq!(sign_in(&w.app).await.1, "ada");
    };

    w.forge.says("acme", "ada", StatusCode::NO_CONTENT);
    ada_signs_in().await;
    assert_eq!(w.ada_holds().await, (true, true, true, true));

    w.forge.github_renames("acme", "acme-inc");
    ada_signs_in().await;
    assert_eq!(
        w.ada_holds().await,
        (true, true, true, true),
        "binding, token, approver place, membership row"
    );

    w.forge.says("acme-inc", "ada", StatusCode::NOT_FOUND);
    ada_signs_in().await;
    assert_eq!(w.ada_holds().await, (false, false, false, false));
}

/// The security log refuses every write while GitHub's listing first
/// leaves Ada out: nothing is taken away, and her membership row stays.
/// When the log works again, the next listing takes away her imported
/// binding, her approver places and her token, each with its event
/// (pre-release review 0.14.0 B-8).
/// Kills: a removal committed apart from its event, which leaves the
/// removal with no record and nothing for a later pass to log.
#[tokio::test]
async fn a_removal_whose_event_cannot_be_recorded_is_not_made() {
    let Some(w) = world(&["ada", "bob"], &["ada"]).await else {
        eprintln!("skipping: SCARAB_TEST_DATABASE_URL unset");
        return;
    };
    let web = Scope::Project {
        org: "acme".into(),
        name: "web".into(),
    };
    w.pg.import_seeds(&web, "default", &[("ada".into(), Role::Member)], false)
        .await
        .unwrap();
    token(&w.pg, "t-ada", "ada").await;
    w.acme_lists(vec![ADA, BOB]);
    assert_eq!(w.pass().await.failed, 0);

    let pool = w.pg.pool_for_tests();
    sqlx::raw_sql(
        "CREATE FUNCTION refuse_event() RETURNS trigger LANGUAGE plpgsql AS
             $$ BEGIN RAISE EXCEPTION 'the security log is down'; END $$;
         CREATE TRIGGER refuse_event BEFORE INSERT ON org_security_events
             FOR EACH ROW EXECUTE FUNCTION refuse_event();",
    )
    .execute(pool)
    .await
    .unwrap();
    w.acme_lists(vec![BOB]);
    w.pass().await;
    assert_eq!(w.bindings_of("ada").await.len(), 1, "the binding stays");
    assert_eq!(
        w.baseline_approvers().await,
        vec!["ada".to_string(), "bob".to_string()]
    );
    assert!(w
        .pg
        .by_id("t-ada")
        .await
        .unwrap()
        .unwrap()
        .revoked_at
        .is_none());
    let rows: Vec<String> =
        w.pg.forge_org_memberships("acme")
            .await
            .unwrap()
            .into_iter()
            .map(|r| r.principal)
            .collect();
    assert!(rows.contains(&"ada".to_string()), "{rows:?}");

    sqlx::raw_sql("DROP TRIGGER refuse_event ON org_security_events")
        .execute(pool)
        .await
        .unwrap();
    w.acme_lists(vec![BOB]);
    assert_eq!(w.pass().await.failed, 0);
    assert!(w.bindings_of("ada").await.is_empty());
    assert_eq!(w.baseline_approvers().await, vec!["bob".to_string()]);
    let mut events = w.events_about("ada").await;
    events.sort();
    assert_eq!(
        events,
        vec![
            ("left_org.approver_removed".to_string(), "prod".to_string()),
            ("left_org.approver_removed".to_string(), "prod".to_string()),
            (
                "left_org.binding_removed".to_string(),
                "acme/web".to_string()
            ),
            ("left_org.token_revoked".to_string(), "t-ada".to_string()),
        ]
    );
}

/// Ada signed in to acme while GitHub was still listing its members, from
/// pages read before she joined: her row is newer than the listing's start, so
/// she keeps what she has. The next listing that leaves her out takes it.
/// Kills: a listing that takes away what somebody was given while it ran.
#[tokio::test]
async fn a_sign_in_during_the_listing_is_kept_until_the_next_one() {
    let Some(w) = world(&["ada", "bob"], &[]).await else {
        eprintln!("skipping: SCARAB_TEST_DATABASE_URL unset");
        return;
    };
    token(&w.pg, "t-ada", "ada").await;
    w.acme_lists(vec![ADA, BOB]);
    assert_eq!(w.pass().await.failed, 0);
    sqlx::query("UPDATE forge_org_memberships SET seen_at = 10000001 WHERE principal_id = 'ada'")
        .execute(w.pg.pool_for_tests())
        .await
        .unwrap();

    w.acme_lists(vec![BOB]);
    assert_eq!(w.pass().await.failed, 0);
    assert_eq!(w.baseline_approvers().await, ["ada", "bob"]);
    assert_eq!(w.events_about("ada").await, []);

    assert_eq!(w.listing.pass(|| 20_000_000).await.failed, 0);
    assert_eq!(w.baseline_approvers().await, ["bob"]);
}

/// GitHub's pages shifted while they were read, and ada fell between two of
/// them. Asked about by name, GitHub says that she is a member, then fails,
/// then limits the calls, and at last says that she is not one.
/// Kills: a listing that is enough by itself to take away what somebody has;
/// and a failed check taken for a "no".
#[tokio::test]
async fn someone_the_listing_left_out_is_asked_about_before_anything_is_taken() {
    let Some(w) = world(&["ada", "bob"], &[]).await else {
        eprintln!("skipping: SCARAB_TEST_DATABASE_URL unset");
        return;
    };
    token(&w.pg, "t-ada", "ada").await;
    w.acme_lists(vec![ADA, BOB]);
    assert_eq!(w.pass().await.failed, 0);

    w.acme_lists(vec![BOB]);
    for says in [
        StatusCode::NO_CONTENT,
        StatusCode::INTERNAL_SERVER_ERROR,
        StatusCode::TOO_MANY_REQUESTS,
    ] {
        w.forge.says("acme", "ada", says);
        w.pass().await;
        assert_eq!(w.baseline_approvers().await, ["ada", "bob"], "{says}");
        assert_eq!(w.events_about("ada").await, [], "{says}");
    }
    w.forge.says("acme", "ada", StatusCode::NOT_FOUND);
    w.pass().await;
    assert_eq!(w.baseline_approvers().await, ["bob"]);
}

/// Ada renamed her account, and somebody else has her old login. The listing
/// leaves her out, first by a page that shifted and then because she left.
/// Kills: a member who loses everything under a login that is no longer hers;
/// and a leaver who keeps everything because a member took hers.
#[tokio::test]
async fn someone_who_renamed_their_account_is_asked_about_under_the_new_login() {
    let Some(w) = world(&["ada", "bob"], &[]).await else {
        eprintln!("skipping: SCARAB_TEST_DATABASE_URL unset");
        return;
    };
    w.acme_lists(vec![ADA, BOB]);
    assert_eq!(w.pass().await.failed, 0);
    w.acme_lists(vec![BOB]);
    w.forge.has_login(ADA, "ada-new");
    w.forge.says("acme", "ada-new", StatusCode::NO_CONTENT);
    w.pass().await;
    assert_eq!(w.baseline_approvers().await, ["ada", "bob"]);

    w.forge.says("acme", "ada-new", StatusCode::NOT_FOUND);
    w.forge.says("acme", "ada", StatusCode::NO_CONTENT);
    w.pass().await;
    assert_eq!(w.baseline_approvers().await, ["bob"]);
}

/// Ada and bob leave acme at once, and a pass asks about one person.
/// Kills: a pass that asks GitHub about each of them, however many, and uses up
/// the calls that Runs need; and one that forgets those it did not ask about.
#[tokio::test]
async fn a_pass_asks_about_so_many_leavers_and_the_next_one_goes_on() {
    let Some(mut w) = world(&[], &[]).await else {
        eprintln!("skipping: SCARAB_TEST_DATABASE_URL unset");
        return;
    };
    w.listing = w.listing.with_leaver_checks(1);
    let pg = w.pg.clone();
    let left = || async {
        sqlx::query_scalar::<_, i64>(
            "SELECT count(*) FROM forge_org_memberships WHERE org = 'acme'",
        )
        .fetch_one(pg.pool_for_tests())
        .await
        .unwrap()
    };
    w.acme_lists(vec![ADA, BOB]);
    w.pass().await;
    assert_eq!(left().await, 2);
    // Somebody who never signed in here is left.
    w.acme_lists(vec![99]);
    w.pass().await;
    assert_eq!(left().await, 1);
    w.pass().await;
    assert_eq!(left().await, 0);
}

/// `prod` asks for 2 approvals of ada and bob. One gate has both. On the
/// other ada has approved when an owner removes her access. She is still on the
/// list, since acme's clean-up failed, and bob's approval does not open the
/// gate.
/// The owners list names an address, as an entry no approval can be checked
/// against, so whoever is on the approver list passes the rule on roles. Her
/// account on the login provider then gets that address, which is not her
/// signing in.
/// Kills: an approval that counts for somebody who has no access, by her place
/// on the list or by the rule on owners; and a removal that closes what was
/// already approved.
#[tokio::test]
async fn an_approval_given_before_the_removal_does_not_open_a_gate_after_it() {
    let Some(w) = world(&["ada", "bob"], &[]).await else {
        eprintln!("skipping: SCARAB_TEST_DATABASE_URL unset");
        return;
    };
    seed_principal(&w.pg, "default", "1", "root").await;
    require_approvals(&w.pg, 2).await;
    for who in ["ada", "bob"] {
        let binding = Binding {
            subject: who.into(),
            scope: Scope::Org("acme".into()),
            role: Role::Member,
        };
        w.pg.grant(&binding, BindingOrigin::Native).await.unwrap();
    }
    let ada = login(&w.app, "ada-code").await;
    let bob = login(&w.app, "bob-code").await;
    let open = deploy_waiting_on_prod(&w.pg, "r-open").await;
    let waits = deploy_waiting_on_prod(&w.pg, "r-waits").await;
    for (run, who) in [(&open, &ada), (&open, &bob), (&waits, &ada)] {
        let (status, body) = approve(&w, who, run).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    }
    assert_eq!(gate_status(&w.pg, &open).await, StepStatus::Succeeded);

    // The clean-up of acme fails, so nothing but the removal speaks against
    // her approval.
    sqlx::raw_sql(
        "CREATE FUNCTION refuse_event() RETURNS trigger LANGUAGE plpgsql AS
             $$ BEGIN RAISE EXCEPTION 'down'; END $$;
         CREATE TRIGGER refuse_event BEFORE INSERT ON org_security_events FOR EACH ROW
             WHEN (NEW.kind LIKE 'left_org.approver%') EXECUTE FUNCTION refuse_event();",
    )
    .execute(w.pg.pool_for_tests())
    .await
    .unwrap();
    let root = login(&w.app, "root-code").await;
    let removal = Request::delete("/v1/principals/ada/access")
        .header("authorization", format!("Bearer {root}"))
        .body(Body::empty())
        .unwrap();
    let resp = w.app.clone().oneshot(removal).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(w.baseline_approvers().await, ["ada", "bob"]);
    sqlx::query(
        "UPDATE principal_identities SET email = 'ada@example.com', email_verified = TRUE
          WHERE principal_id = 'ada'",
    )
    .execute(w.pg.pool_for_tests())
    .await
    .unwrap();

    let (status, body) = approve(&w, &bob, &waits).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    let answer: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(answer["released"], false, "{body}");
    assert_eq!(answer["approvals"], serde_json::json!(["bob"]), "{body}");
    assert_eq!(gate_status(&w.pg, &waits).await, StepStatus::Pending);
    assert_eq!(gate_status(&w.pg, &open).await, StepStatus::Succeeded);
}
