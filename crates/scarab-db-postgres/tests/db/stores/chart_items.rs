//! The Environments and Policies the Helm chart owns (ADR-0101, migration
//! 0162) against real Postgres. What the values do to a database is pure and
//! tested in `scarab-org-settings`; here is what only the store does: all or
//! nothing, refusing everyone else, and which act binds an approver.

use crate::common::{migrated_db, TestDb};
use scarab_db_postgres::{ApproverList, ChartApplied, ChartApply, ChartApplyError, PostgresDb};
use scarab_identity::{
    ApproverKind, Binding, BindingOrigin, FoldedPasskey, ForgeGroup, ForgeGroupStore,
    IdentityStore, MemberGroup, MemberGroupError, MemberGroupStore, NamedApproverEntry,
    Placeholder, ProviderIdentity, Role, Scope, SecurityEvent,
};
use scarab_org_settings::{
    ChartItemError, ChartItemStore, Comparison, OrgSettings, MAX_POLICIES_PER_SCOPE,
};
use scarab_policy::policy::Policy;
use scarab_policy::store::{
    NewPolicy, PolicyChange, PolicyScope, PolicyStore, PolicyStoreError, StoredPolicy,
};
use scarab_project::{
    EnvironmentGovernanceChange, EnvironmentGovernanceStore, EnvironmentId, EnvironmentMaintainer,
    EnvironmentMaintainerStore, EnvironmentProjectEligibility, EnvironmentProjectOverlay,
    EnvironmentProjectPrivilegeGrant, EnvironmentProtectionRules, MaintainerGrant,
    NewEnvironmentProjectEligibility, NewOrgEnvironmentName, OrgEnvironment, OrgEnvironmentError,
    OrgEnvironmentStore,
};
use scarab_testkit::SeedRoles;
use sqlx::Row;

const RULES: &str = "checkpoint: run.create, rules: [{when: 'false', effect: deny, message: no}]";

async fn migrated() -> Option<(TestDb, PostgresDb)> {
    let tdb = migrated_db().await?;
    let db = PostgresDb::with_pool(tdb.pool.clone());
    db.migrate().await.unwrap();
    Some((tdb, db))
}

/// The values for org `acme`: `environments` and `policies` as YAML flow
/// lists.
fn acme(environments: &str, policies: &str) -> String {
    format!("{{org: acme, environments: [{environments}], policies: [{policies}]}}")
}

fn values(orgs: &[String]) -> OrgSettings {
    OrgSettings::parse(&format!("org_settings: [{}]", orgs.join(", "))).unwrap()
}

/// `production` of `acme` with `approvers`, and `more` keys.
fn production(approvers: &str, more: &str) -> String {
    format!(
        "{{name: production, approvers: [{approvers}], \
         protection: {{allowed_refs: [refs/heads/main]}} {more}}}"
    )
}

async fn apply(
    db: &PostgresDb,
    values: &OrgSettings,
    pod: &str,
    now_ms: i64,
) -> Result<ChartApplied, ChartApplyError> {
    let apply = ChartApply {
        now_ms,
        chart_version: "0.28.0",
        pod: Some(pod),
        new_environment_id: &|| EnvironmentId::from_random_bytes([7; 24]),
    };
    db.apply_chart_items(values, &apply).await
}

async fn written(db: &PostgresDb, values: &OrgSettings, now_ms: i64) -> Comparison {
    match apply(db, values, "server-1", now_ms).await.unwrap() {
        ChartApplied::Written(c) => *c,
        ChartApplied::AnotherPodIsLater => panic!("not written"),
    }
}

async fn approvers(db: &PostgresDb) -> Vec<String> {
    let env = db.get_org_environment("acme", "production").await.unwrap();
    env.unwrap().protection.approvers
}

fn ui_environment(name: &str) -> OrgEnvironment {
    OrgEnvironment {
        id: EnvironmentId::from_random_bytes([1; 24]),
        org: "acme".into(),
        name: name.into(),
        display_name: None,
        description: String::new(),
        protection: Default::default(),
        eligibility: Default::default(),
        created_at: 1,
        updated_at: 1,
        updated_by: "amy".into(),
    }
}

fn event(kind: &str, subject: &str, at: i64) -> SecurityEvent {
    SecurityEvent {
        seq: 0,
        id: format!("{kind}-{subject}-{at}"),
        org: Some("acme".into()),
        at,
        kind: kind.into(),
        subject: subject.into(),
        caller: "test".into(),
        op: None,
        target: None,
        confirmation_id: None,
        request_id: None,
        passkey_id: None,
        session_hash: None,
        detail: serde_json::json!({}),
    }
}

fn identity(account: &str, login: &str) -> ProviderIdentity {
    ProviderIdentity {
        provider: "github".into(),
        external_id: account.into(),
        handle: login.into(),
        email: None,
        email_verified: false,
        display_name: None,
    }
}

/// `login` signs in with the forge account `account`.
async fn sign_in(db: &PostgresDb, account: &str, login: &str) -> String {
    let handle = format!("github:{login}");
    let person = db
        .sign_in(&identity(account, login), &handle, Placeholder::Never, 1)
        .await;
    person.unwrap().id
}

/// `person` gets a role in `org`.
async fn join(db: &PostgresDb, person: &str, org: &str) {
    role(db, person, Scope::Org(org.into())).await;
}

async fn role(db: &PostgresDb, person: &str, scope: Scope) {
    let binding = Binding {
        subject: person.into(),
        scope,
        role: Role::Viewer,
    };
    db.grant(&binding, BindingOrigin::Native).await.unwrap();
}

async fn events(tdb: &TestDb) -> Vec<(String, String)> {
    sqlx::query("SELECT kind, target FROM org_security_events ORDER BY seq")
        .fetch_all(&tdb.pool)
        .await
        .unwrap()
        .iter()
        .map(|r| {
            (
                r.get("kind"),
                r.get::<Option<_>, _>("target").unwrap_or_default(),
            )
        })
        .collect()
}

/// The chart takes `production` over with its settings as they were: nobody
/// maintains it any more, a grant and a maintainer's change are refused, and
/// no grant comes back when the chart lets it go, nor one an older server
/// left when it took the Environment over.
/// Kills: a take-over that ends the grants only where it writes a rule, and
/// a release that wakes a grant.
#[tokio::test]
async fn a_chart_environment_has_no_maintainers() {
    let Some((tdb, db)) = migrated().await else {
        return;
    };
    db.put_org_environment(&ui_environment("production"))
        .await
        .unwrap();
    let bob = sign_in(&db, "2", "bob").await;
    join(&db, &bob, "acme").await;
    let maintainer = EnvironmentMaintainer {
        principal: bob.clone(),
        granted_by: "amy".into(),
        granted_at: 5,
    };
    let granted = event("test.granted", "amy", 5);
    let first = db
        .grant_maintainer("acme", "production", &maintainer, &granted)
        .await;
    assert_eq!(first.unwrap(), MaintainerGrant::Granted);

    let same = "{name: production, approvers: [], protection: {allowed_refs: []}, take_over: true}";
    written(&db, &values(&[acme(same, "")]), 10).await;
    assert!(!db.maintains("acme", "production", &bob).await.unwrap());
    let ended = ("environment_maintainer.revoked".into(), "production".into());
    assert!(events(&tdb).await.contains(&ended));
    let again = event("test.granted", "amy", 11);
    let refused = db
        .grant_maintainer("acme", "production", &maintainer, &again)
        .await;
    assert!(matches!(refused, Err(OrgEnvironmentError::OwnedByChart(_))));
    let rules = EnvironmentProtectionRules::default();
    let change = event("test.changed", &bob, 12);
    let refused = db
        .change_baseline_as_maintainer("acme", "production", &bob, &rules, &rules, 12, &change)
        .await;
    assert!(matches!(refused, Err(OrgEnvironmentError::OwnedByChart(_))));

    sqlx::query(
        "INSERT INTO environment_maintainers (environment_id, principal_id, granted_by, granted_at)
         SELECT id, $1, 'amy', 13 FROM org_environments WHERE name = 'production'",
    )
    .bind(&bob)
    .execute(&tdb.pool)
    .await
    .unwrap();
    written(&db, &OrgSettings::default(), 20).await;
    assert!(!db.maintains("acme", "production", &bob).await.unwrap());
    let all = events(&tdb).await;
    assert_eq!(all.iter().filter(|e| **e == ended).count(), 2, "{all:?}");
    tdb.cleanup().await;
}

/// One clash, in one org, leaves the other org's items unwritten too; a
/// take-over then keeps the Environment's id, and a second replica and a
/// restart change nothing.
#[tokio::test]
async fn a_clash_writes_nothing_and_a_second_replica_changes_nothing() {
    let Some((tdb, db)) = migrated().await else {
        return;
    };
    let ui = ui_environment("production");
    db.put_org_environment(&ui).await.unwrap();
    let globex = "{org: globex, environments: [{name: staging, approvers: [], \
                  protection: {allowed_refs: []}}]}"
        .to_string();
    let policy = format!("{{name: no-prod, {RULES}}}");

    let clash = values(&[globex.clone(), acme(&production("", ""), &policy)]);
    let Err(ChartApplyError::Refused(c)) = apply(&db, &clash, "server-1", 10).await else {
        panic!("a clash refuses");
    };
    assert_eq!(c.refused.len(), 1, "{:?}", c.refused);
    assert_eq!(
        db.get_org_environment("globex", "staging").await.unwrap(),
        None
    );
    assert_eq!(
        db.get_org_environment("acme", "production").await.unwrap(),
        Some(ui.clone())
    );
    let at_acme = PolicyScope::Org { org: "acme".into() };
    assert_eq!(db.list(&at_acme).await.unwrap(), vec![]);
    assert_eq!(events(&tdb).await, vec![]);

    let good = values(&[globex, acme(&production("", ", take_over: true"), &policy)]);
    written(&db, &good, 20).await;
    let taken = db
        .get_org_environment("acme", "production")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(taken.id, ui.id, "cloud trust rules name the id");
    assert_eq!(taken.protection.allowed_refs, ["refs/heads/main"]);
    let of = |kind: &str, target: &str| (format!("chart_item.{kind}"), target.to_string());
    let all = [
        of("applied", "staging"),
        of("applied", "no-prod"),
        of("taken_over", "production"),
    ];
    assert_eq!(events(&tdb).await, all);

    for pod in ["server-2", "server-1"] {
        apply(&db, &good, pod, 30).await.unwrap();
    }
    let again = db.get_org_environment("acme", "production").await.unwrap();
    assert_eq!(again, Some(taken), "not even its stamps");
    assert_eq!(db.list(&at_acme).await.unwrap()[0].version, 1);
    assert_eq!(events(&tdb).await, all);
    tdb.cleanup().await;
}

/// A container that restarts in an old Pod still has the old values: it does
/// not write them over a newer Pod's.
#[tokio::test]
async fn an_old_pod_does_not_undo_a_newer_ones_apply() {
    let Some((tdb, db)) = migrated().await else {
        return;
    };
    let old = values(&[acme(&production("", ", description: old"), "")]);
    let new = values(&[acme(&production("", ", description: new"), "")]);
    apply(&db, &old, "old", 10).await.unwrap();
    apply(&db, &new, "new", 20).await.unwrap();
    let restarted = apply(&db, &old, "old", 30).await.unwrap();
    assert!(matches!(restarted, ChartApplied::AnotherPodIsLater));
    let env = db.get_org_environment("acme", "production").await.unwrap();
    assert_eq!(env.unwrap().description, "new");
    // A rollback of the chart is a new Pod, and it does.
    apply(&db, &old, "rolled-back", 40).await.unwrap();
    let env = db.get_org_environment("acme", "production").await.unwrap();
    assert_eq!(env.unwrap().description, "old");
    tdb.cleanup().await;
}

/// Every store write that could change a chart item is refused and changes
/// nothing; a Project's overlay and a copy are the UI's; an item taken out
/// of the values is the UI's again, as it was.
#[tokio::test]
async fn every_write_of_a_chart_item_is_refused_until_it_is_released() {
    let Some((tdb, db)) = migrated().await else {
        return;
    };
    let policy = format!("{{name: no-prod, {RULES}}}");
    let grant = ", eligibility: {all_projects: true}, \
                 privileges: [{project: web, permit_k8s_overlay: true}]";
    written(&db, &values(&[acme(&production("", grant), &policy)]), 10).await;
    let env = db
        .get_org_environment("acme", "production")
        .await
        .unwrap()
        .unwrap();
    let scope = PolicyScope::Org { org: "acme".into() };
    let chart_policy = db.list(&scope).await.unwrap().remove(0);

    environment_writes(&db, |what, result| {
        assert_eq!(
            result,
            Err(OrgEnvironmentError::OwnedByChart("production".into())),
            "{what}"
        );
    })
    .await;
    policy_writes(&db, &chart_policy, |what, result| {
        assert_eq!(
            result.map(|_| ()),
            Err(PolicyStoreError::OwnedByChart("no-prod".into())),
            "{what}"
        );
    })
    .await;
    let grants = db.environment_projects("acme", "production").await.unwrap();
    assert!(grants[0].privilege_grant.is_some(), "{grants:?}");
    assert_eq!(
        db.get_org_environment("acme", "production").await.unwrap(),
        Some(env.clone())
    );
    assert_eq!(db.list(&scope).await.unwrap(), vec![chart_policy.clone()]);

    let overlay = EnvironmentProjectOverlay {
        org: "acme".into(),
        environment: "production".into(),
        project: "web".into(),
        rules: EnvironmentProtectionRules {
            require_reason: true,
            ..Default::default()
        },
    };
    let tighten = EnvironmentGovernanceChange::ProjectOverlay {
        overlay: &overlay,
        expected: Some(None),
    };
    db.change_environment_governance(tighten, "amy", 20, None)
        .await
        .unwrap();
    let copy = NewOrgEnvironmentName::parse("copy").unwrap();
    let id = EnvironmentId::from_random_bytes([2; 24]);
    db.duplicate_environment("acme", "production", &copy, &id, None, "amy", 20)
        .await
        .unwrap();
    assert!(db
        .delete_environment_cascade("acme", "copy")
        .await
        .unwrap()
        .is_some());

    let released = written(&db, &OrgSettings::default(), 30).await;
    assert_eq!(released.released.len(), 2);
    assert_eq!(
        db.get_org_environment("acme", "production").await.unwrap(),
        Some(env)
    );
    environment_writes(&db, |what, result| {
        let owned = matches!(result, Err(OrgEnvironmentError::OwnedByChart(_)));
        assert!(!owned, "{what}: {result:?}");
    })
    .await;
    policy_writes(&db, &chart_policy, |what, result| {
        let owned = matches!(result, Err(PolicyStoreError::OwnedByChart(_)));
        assert!(!owned, "{what}: {result:?}");
    })
    .await;
    tdb.cleanup().await;
}

/// Every write the governance and Environment ports offer for `production`,
/// the deletes last.
async fn environment_writes(
    db: &PostgresDb,
    mut check: impl FnMut(&str, Result<(), OrgEnvironmentError>),
) {
    let put = db.put_org_environment(&ui_environment("production")).await;
    check("put", put.map(|_| ()));
    let copy = NewOrgEnvironmentName::parse("production").unwrap();
    let id = EnvironmentId::from_random_bytes([3; 24]);
    let duplicate = db
        .duplicate_environment("acme", "staging", &copy, &id, None, "amy", 20)
        .await;
    check("duplicate onto it", duplicate.map(|_| ()));
    let open = EnvironmentProtectionRules::default();
    let everyone =
        NewEnvironmentProjectEligibility::parse(EnvironmentProjectEligibility::AllProjects)
            .unwrap();
    let grant = |project: &str| EnvironmentProjectPrivilegeGrant {
        org: "acme".into(),
        environment: "production".into(),
        project: project.into(),
        privileged_images: vec![],
        permit_k8s_overlay: true,
    };
    let (web, api) = (grant("web"), grant("api"));
    let (org, environment) = ("acme", "production");
    for (what, change) in [
        (
            "baseline",
            EnvironmentGovernanceChange::Baseline {
                org,
                environment,
                rules: &open,
                expected: None,
            },
        ),
        (
            "eligibility",
            EnvironmentGovernanceChange::Eligibility {
                org,
                environment,
                eligibility: &everyone,
                expected: None,
            },
        ),
        (
            "grant",
            EnvironmentGovernanceChange::ProjectPrivilegeGrant {
                grant: &web,
                expected: None,
            },
        ),
        (
            "first grant",
            EnvironmentGovernanceChange::ProjectPrivilegeGrant {
                grant: &api,
                expected: Some(None),
            },
        ),
        (
            "changed grant",
            EnvironmentGovernanceChange::ProjectPrivilegeGrant {
                grant: &web,
                expected: Some(Some(&web)),
            },
        ),
    ] {
        let result = db
            .change_environment_governance(change, "amy", 20, None)
            .await;
        check(what, result.map(|_| ()));
    }
    let ungrant = db
        .delete_environment_project_privilege_grant("acme", "production", "web", None)
        .await;
    check("ungrant", ungrant.map(|_| ()));
    let delete = db.delete_org_environment("acme", "production").await;
    check("delete", delete.map(|_| ()));
    let cascade = db.delete_environment_cascade("acme", "production").await;
    check("cascade", cascade.map(|_| ()));
}

/// Every write the Policy port offers for `policy` and its name, the delete
/// last.
async fn policy_writes(
    db: &PostgresDb,
    policy: &StoredPolicy,
    mut check: impl FnMut(&str, Result<StoredPolicy, PolicyStoreError>),
) {
    let change = PolicyChange {
        author: "amy".into(),
        reason: String::new(),
        step_up_ref: None,
        at: 20,
    };
    let named = |name: &str| Policy {
        name: name.into(),
        ..policy.body.clone()
    };
    let create = |id: &str, name: &str| NewPolicy {
        id: id.into(),
        scope: policy.scope.clone(),
        body: named(name),
        source: None,
        author: "amy".into(),
        reason: String::new(),
        step_up_ref: None,
        at: 20,
    };
    check(
        "create",
        db.create(&create(&format!("p{}", policy.version), &policy.name))
            .await,
    );
    let renamed = named("other");
    let update = db.update(&policy.id, 1, &renamed, None, &change).await;
    check("update", update);
    check("delete", db.delete(&policy.id, 2, &change).await);
    check("delete", db.delete(&policy.id, 1, &change).await);
}

fn group(id: &str, name: &str) -> MemberGroup {
    MemberGroup {
        id: id.into(),
        org: "acme".into(),
        name: name.into(),
        created_by: "amy".into(),
        created_at: 1,
        members: vec![],
    }
}

/// A forge team at the path `acme/platform`.
fn team(id: &str, team_id: u64) -> ForgeGroup {
    ForgeGroup {
        id: format!("~t_{}", id.repeat(32)),
        org: "acme".into(),
        forge_url: "https://github.com".into(),
        account_id: 1,
        team_id,
        path: "acme/platform".into(),
        members: vec![],
        read_at: 13,
        failed_at: None,
        read_error: None,
        unreadable: false,
        tried_at: 13,
        next_read_at: 13,
        created_by: "amy".into(),
        created_at: 13,
    }
}

/// A group is bound by the act that makes it exist under the name: creating
/// it, or, confirmed, renaming one or picking the team. A later start never
/// looks the name up again.
#[tokio::test]
async fn a_waiting_group_is_bound_by_an_admins_act_and_not_by_a_start() {
    let Some((tdb, db)) = migrated().await else {
        return;
    };
    let chart = values(&[acme(
        &production(
            "{kind: group, name: releasers}, {kind: group, name: ops}, \
             {kind: forge_group, name: acme/platform}",
            "",
        ),
        "",
    )]);
    let first = written(&db, &chart, 10).await;
    assert_eq!(first.waiting.len(), 3);
    let waiting = [
        "~group:releasers",
        "~group:ops",
        "~forge_group:acme/platform",
    ];
    assert_eq!(approvers(&db).await, waiting);

    let releasers = format!("~g_{}", "a".repeat(32));
    db.create_group(
        &group(&releasers, "Releasers"),
        &event("created", "amy", 11),
    )
    .await
    .unwrap();
    let ops = format!("~g_{}", "b".repeat(32));
    db.create_group(&group(&ops, "people"), &event("created", "bob", 11))
        .await
        .unwrap();
    assert_eq!(
        approvers(&db).await,
        [&releasers[..], waiting[1], waiting[2]]
    );

    // Its members would approve from now on, so both need a confirmation.
    let rename = event("renamed", "amy", 12);
    let refused = db.rename_group("acme", &ops, "OPS", false, &rename).await;
    assert!(
        matches!(&refused, Err(MemberGroupError::ApproverWaits(e)) if e == &["production"]),
        "{refused:?}"
    );
    let team = team("c", 2);
    let picked = event("picked", "amy", 13);
    assert!(matches!(
        db.add_forge_group(&team, false, &picked).await,
        Err(MemberGroupError::ApproverWaits(_))
    ));
    assert_eq!(
        approvers(&db).await,
        [&releasers[..], waiting[1], waiting[2]]
    );
    db.rename_group("acme", &ops, "OPS", true, &rename)
        .await
        .unwrap();
    db.add_forge_group(&team, true, &picked).await.unwrap();
    let bound = [&releasers[..], &ops, &team.id];
    assert_eq!(approvers(&db).await, bound);

    // Renamed away, and another group takes the name: the ids stay.
    db.rename_group("acme", &ops, "old ops", false, &event("renamed", "amy", 14))
        .await
        .unwrap();
    let other = format!("~g_{}", "d".repeat(32));
    db.create_group(&group(&other, "ops"), &event("created", "eve", 14))
        .await
        .unwrap();
    assert!(written(&db, &chart, 20).await.is_empty());
    assert_eq!(approvers(&db).await, bound);
    tdb.cleanup().await;
}

/// The org has two teams of one path: one was deleted and made again on the
/// forge. A take-over keeps the one the Environment has; where none is
/// listed, nobody can say which is meant, so it waits. Mutation killed: a
/// path with two teams counts as not found.
#[tokio::test]
async fn a_take_over_keeps_the_team_the_environment_has() {
    let Some((tdb, db)) = migrated().await else {
        return;
    };
    let (gone, live) = (team("c", 2), team("d", 3));
    for t in [&gone, &live] {
        db.add_forge_group(t, false, &event("picked", &t.id, 1))
            .await
            .unwrap();
    }
    db.put_org_environment(&ui_environment("production"))
        .await
        .unwrap();
    sqlx::query("UPDATE org_environments SET approvers = $1 WHERE name = 'production'")
        .bind(vec![live.id.clone()])
        .execute(&tdb.pool)
        .await
        .unwrap();

    let path = "{kind: forge_group, name: acme/platform}";
    let staging = production(path, "").replace("name: production", "name: staging");
    let both = format!("{}, {staging}", production(path, ", take_over: true"));
    let done = written(&db, &values(&[acme(&both, "")]), 10).await;
    assert_eq!(done.taken_over.len(), 1, "{done:?}");
    assert_eq!(approvers(&db).await, [&live.id[..]]);
    let waiting: Vec<&str> = done.waiting.iter().map(|w| &*w.environment).collect();
    assert_eq!(waiting, ["staging"]);
    tdb.cleanup().await;
}

/// A login is not approved by name unless its person is a member of the org:
/// nobody may have had it when the chart named it, or somebody else signed in
/// with it first. An admin says who it is, and the person they were shown is
/// the one that is bound.
#[tokio::test]
async fn a_reused_login_is_not_approved_by_name() {
    let Some((tdb, db)) = migrated().await else {
        return;
    };
    let known = sign_in(&db, "1", "known").await;
    join(&db, &known, "acme").await;
    let listed = sign_in(&db, "3", "listed").await;
    db.replace_forge_org_memberships(&listed, "github", &["acme".into()], &[], 1)
        .await
        .unwrap();
    // Signed in before the chart named them, and no member of acme: one has
    // a role in another org, one has theirs from the admin of a Project, and
    // one role is stored under the login alone.
    let elsewhere = sign_in(&db, "4", "elsewhere").await;
    join(&db, &elsewhere, "globex").await;
    let guest = sign_in(&db, "6", "guest").await;
    let web = Scope::Project {
        org: "acme".into(),
        name: "web".into(),
    };
    role(&db, &guest, web).await;
    sign_in(&db, "5", "impostor").await;
    join(&db, "github:impostor", "acme").await;
    let people = ["known", "listed", "elsewhere", "guest", "impostor", "amy"]
        .map(|who| format!("{{kind: person, name: github:{who}}}"))
        .join(", ");
    let chart = values(&[acme(&production(&people, ""), "")]);
    let first = written(&db, &chart, 10).await;
    assert_eq!(first.waiting.len(), 4);
    let bound = [
        &known[..],
        &listed,
        "~person:github:elsewhere",
        "~person:github:guest",
        "~person:github:impostor",
    ];
    let with = |last: &str| [&bound[..], &[last]].concat().join(" ");
    assert_eq!(approvers(&db).await.join(" "), with("~person:github:amy"));

    let someone = sign_in(&db, "2", "amy").await;
    let next = written(&db, &chart, 20).await;
    assert_eq!((next.is_empty(), next.waiting.len()), (true, 4));
    assert_eq!(approvers(&db).await.join(" "), with("~person:github:amy"));

    let amy = NamedApproverEntry {
        kind: ApproverKind::Person,
        name: "github:amy".into(),
    };
    let said = event("confirmed", "bob", 21);
    let confirm = |who: String| {
        let (db, amy, said) = (&db, &amy, &said);
        async move {
            db.confirm_person("acme", "production", amy, &who, 21, said)
                .await
        }
    };
    let shown_another = confirm(known.clone()).await;
    assert!(matches!(shown_another, Err(ChartItemError::Conflict(_))));
    confirm(someone.clone()).await.unwrap();
    assert_eq!(approvers(&db).await.join(" "), with(&someone));
    assert!(matches!(
        confirm(someone.clone()).await,
        Err(ChartItemError::Conflict(_))
    ));
    assert!(
        written(&db, &chart, 30).await.is_empty(),
        "a start keeps it"
    );
    tdb.cleanup().await;
}

/// The server takes a leaver off a chart Environment, and neither a start
/// nor linking their account to another person puts them back.
#[tokio::test]
async fn a_leaver_stays_off_until_confirmed_again() {
    let Some((tdb, db)) = migrated().await else {
        return;
    };
    let (amy, bob) = (
        sign_in(&db, "1", "amy").await,
        sign_in(&db, "2", "bob").await,
    );
    join(&db, &amy, "acme").await;
    join(&db, &bob, "acme").await;
    let people = "{kind: person, name: github:amy}, {kind: person, name: github:bob}";
    let chart = values(&[acme(&production(people, ""), "")]);
    written(&db, &chart, 10).await;
    let list = ApproverList::Baseline {
        org: "acme",
        environment: "production",
        required_approvals: None,
    };
    let left = event("left_org.approver_removed", &amy, 20);
    let from = [amy.clone(), bob.clone()];
    let removed = db
        .rewrite_approvers_recorded(list, &from, &from[1..], "server", 20, &left)
        .await;
    assert!(removed.unwrap(), "the one write the chart did not make");

    let next = written(&db, &chart, 30).await;
    assert_eq!((next.is_empty(), next.waiting.len()), (true, 1));
    assert_eq!(approvers(&db).await, [&bob[..]]);
    // Even when the entry is written again for another reason.
    let more = production(people, ", description: more");
    written(&db, &values(&[acme(&more, "")]), 40).await;
    assert_eq!(approvers(&db).await, [&bob[..]]);

    let on_forgejo = ProviderIdentity {
        provider: "forgejo".into(),
        ..identity("3", "carol")
    };
    let carol = db.sign_in(&on_forgejo, "forgejo:carol", Placeholder::Never, 1);
    let carol = carol.await.unwrap().id;
    let unproven = FoldedPasskey::Unproven;
    db.link(&carol, &identity("1", "amy"), 45, &unproven)
        .await
        .unwrap();
    written(&db, &chart, 46).await;
    let waits = "~person:github:amy";
    assert_eq!(approvers(&db).await, [waits, &bob], "not as carol");

    let named = NamedApproverEntry {
        kind: ApproverKind::Person,
        name: "github:amy".into(),
    };
    let said = event("confirmed", "bob", 50);
    db.confirm_person("acme", "production", &named, &carol, 50, &said)
        .await
        .unwrap();
    assert_eq!(approvers(&db).await, [&carol[..], &bob]);
    tdb.cleanup().await;
}

/// A clash is for values that are new. Once they are applied, nothing an
/// org admin does in the UI refuses a restart with them (a Policy of every
/// other name there is room for, a group renamed or deleted), nor does an
/// item an older server let someone delete.
#[tokio::test]
async fn nothing_in_the_ui_refuses_a_restart_with_applied_values() {
    let Some((tdb, db)) = migrated().await else {
        return;
    };
    let group_id = format!("~g_{}", "a".repeat(32));
    db.create_group(&group(&group_id, "ops"), &event("created", "amy", 1))
        .await
        .unwrap();
    let policy = format!("{{name: no-prod, {RULES}}}");
    let chart = values(&[acme(&production("{kind: group, name: ops}", ""), &policy)]);
    written(&db, &chart, 10).await;

    let scope = PolicyScope::Org { org: "acme".into() };
    let owned = db.list(&scope).await.unwrap().remove(0);
    for i in 0..MAX_POLICIES_PER_SCOPE {
        db.create(&NewPolicy {
            id: format!("ui-{i}"),
            scope: scope.clone(),
            body: Policy {
                name: format!("ui-{i}"),
                ..owned.body.clone()
            },
            source: None,
            author: "amy".into(),
            reason: String::new(),
            step_up_ref: None,
            at: 11,
        })
        .await
        .unwrap();
    }
    db.put_org_environment(&ui_environment("staging"))
        .await
        .unwrap();
    db.rename_group(
        "acme",
        &group_id,
        "old",
        false,
        &event("renamed", "amy", 12),
    )
    .await
    .unwrap();
    assert!(written(&db, &chart, 20).await.is_empty());
    // Refused while an Environment names it, and no matter to a restart.
    let _ = db
        .delete_group("acme", &group_id, &event("deleted", "amy", 13))
        .await;
    assert!(written(&db, &chart, 30).await.is_empty());

    for sql in [
        "DELETE FROM org_environments WHERE name = 'production'",
        "UPDATE policies SET deleted = true WHERE name = 'no-prod'",
    ] {
        sqlx::query(sql).execute(&tdb.pool).await.unwrap();
    }
    let back = written(&db, &chart, 40).await;
    assert_eq!(back.changed.len(), 2, "{back:?}");
    tdb.cleanup().await;
}
