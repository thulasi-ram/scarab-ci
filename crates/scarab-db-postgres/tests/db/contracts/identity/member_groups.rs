//! `MemberGroupStore` and `OrgSecurityEventLog::last_left` (ADR-0098):
//! fake/real parity. Written once and run against the in-memory stores the
//! server tests use and the Postgres adapter (skipping when
//! `SCARAB_TEST_DATABASE_URL` is unset; CI sets it). What a merge and
//! offboarding do to a group is Postgres-only.

use std::collections::HashMap;
use std::sync::Arc;

use crate::common::migrated_db;
use scarab_db_postgres::PostgresDb;
use scarab_identity::{
    GroupUse, IdentityStore, MemberGroup, MemberGroupError, MemberGroupStore, OrgSecurityEventLog,
    Placeholder, ProviderIdentity, SecurityEvent, SecurityEventFilter, MAX_GROUP_MEMBERS,
};
use scarab_project::{
    EnvironmentGovernanceChange, EnvironmentGovernanceStore, EnvironmentProjectOverlay,
    EnvironmentProtectionRules,
};
use scarab_testkit::{InMemoryEnvironmentGovernance, InMemoryMemberGroups, InMemorySecurityEvents};

const RELEASE: &str = "~g_00000000000000000000000000000001";
const PLATFORM: &str = "~g_00000000000000000000000000000002";
const GLOBEX: &str = "~g_00000000000000000000000000000003";

#[tokio::test]
async fn in_memory() {
    let governance = Arc::new(
        InMemoryEnvironmentGovernance::new()
            .with_environment("acme", "prod", Default::default())
            .with_environment("acme", "staging", Default::default()),
    );
    let log = Arc::new(InMemorySecurityEvents::new());
    let groups = InMemoryMemberGroups::new(governance.clone(), log.clone());
    let people = ["amy", "bob"].map(str::to_string);
    groups_belong_to_one_org(&groups, &*governance, &*log, &people).await;
    the_latest_leave_is_read_per_org(&*log).await;
}

#[tokio::test]
async fn postgres() {
    let Some(tdb) = migrated_db().await else {
        eprintln!("skipping: SCARAB_TEST_DATABASE_URL unset");
        return;
    };
    let db = PostgresDb::with_pool(tdb.pool.clone());
    db.migrate().await.unwrap();
    for env in ["prod", "staging"] {
        sqlx::query(
            "INSERT INTO org_environments (id, org, name, created_at, updated_at, updated_by)
             VALUES ($1, 'acme', $2, 1, 1, 'seed')",
        )
        .bind(scarab_testkit::environment_id_for("acme", env).as_str())
        .bind(env)
        .execute(&tdb.pool)
        .await
        .unwrap();
    }
    let people = [
        person(&db, "11", "amy").await,
        person(&db, "12", "bob").await,
    ];
    groups_belong_to_one_org(&db, &db, &db, &people).await;
    the_latest_leave_is_read_per_org(&db).await;
    tdb.cleanup().await;
}

fn github(external_id: &str, handle: &str) -> ProviderIdentity {
    ProviderIdentity {
        provider: "github".into(),
        external_id: external_id.into(),
        handle: handle.into(),
        email: None,
        email_verified: false,
        display_name: None,
    }
}

async fn person(db: &PostgresDb, external_id: &str, handle: &str) -> String {
    let identity = github(external_id, handle);
    db.sign_in(
        &identity,
        &format!("github:{handle}"),
        Placeholder::Never,
        1,
    )
    .await
    .unwrap()
    .id
}

fn event(id: &str, org: Option<&str>, kind: &str, subject: &str, at: i64) -> SecurityEvent {
    SecurityEvent {
        seq: 0,
        id: id.into(),
        org: org.map(str::to_string),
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

/// An event of a group's change, named `id`.
fn change(id: &str) -> SecurityEvent {
    event(id, Some("acme"), "member_group.test", "eve", 5)
}

fn group(id: &str, org: &str, name: &str) -> MemberGroup {
    MemberGroup {
        id: id.into(),
        org: org.into(),
        name: name.into(),
        created_by: "eve".into(),
        created_at: 1,
        members: Vec::new(),
    }
}

/// `(person, when they were added)` of each member of `org`'s group `id`.
async fn members(groups: &dyn MemberGroupStore, org: &str, id: &str) -> Vec<(String, i64)> {
    let mut found = groups.groups_by_id(org, &[id.to_string()]).await.unwrap();
    let mut members: Vec<_> = found
        .pop()
        .map(|g| g.members)
        .unwrap_or_default()
        .into_iter()
        .map(|m| (m.principal, m.added_at))
        .collect();
    members.sort();
    members
}

async fn groups_belong_to_one_org(
    groups: &dyn MemberGroupStore,
    governance: &dyn EnvironmentGovernanceStore,
    log: &dyn OrgSecurityEventLog,
    [amy, bob]: &[String; 2],
) {
    use MemberGroupError::{InUse, NameTaken, NotFound, TooManyMembers};
    for (n, g) in [
        group(RELEASE, "acme", "Release managers"),
        group(PLATFORM, "acme", "platform"),
        // The same name in another org is another name.
        group(GLOBEX, "globex", "platform"),
    ]
    .iter()
    .enumerate()
    {
        groups
            .create_group(g, &change(&format!("create-{n}")))
            .await
            .unwrap();
    }
    let taken = groups
        .create_group(
            &group("~g_9", "acme", "release MANAGERS"),
            &change("create-taken"),
        )
        .await;
    assert!(matches!(taken, Err(NameTaken(_))), "{taken:?}");
    let taken = groups
        .rename_group(
            "acme",
            PLATFORM,
            "RELEASE managers",
            false,
            &change("name-taken"),
        )
        .await;
    assert!(matches!(taken, Err(NameTaken(_))), "{taken:?}");
    groups
        .rename_group("acme", PLATFORM, "Platform", false, &change("rename"))
        .await
        .unwrap();
    let names: Vec<_> = groups.groups("acme").await.unwrap();
    let names: Vec<_> = names.iter().map(|g| g.name.as_str()).collect();
    assert_eq!(names, ["Platform", "Release managers"]);

    let add = |org: &'static str, id: &'static str, who: Vec<String>, at| async move {
        let event = change(&format!("add-{at}"));
        groups
            .add_group_members(org, id, &who, "eve", at, &event)
            .await
    };
    add("acme", RELEASE, vec![amy.clone(), amy.clone()], 10)
        .await
        .unwrap();
    add("acme", RELEASE, vec![amy.clone(), bob.clone()], 20)
        .await
        .unwrap();
    // Someone added again counts from then.
    let mut both = vec![(amy.clone(), 20), (bob.clone(), 20)];
    both.sort();
    assert_eq!(members(groups, "acme", RELEASE).await, both);
    let crowd = (0..MAX_GROUP_MEMBERS).map(|n| format!("p{n}")).collect();
    let full = add("acme", RELEASE, crowd, 30).await;
    assert!(matches!(full, Err(TooManyMembers)), "{full:?}");

    // Another org's id finds nothing, whatever is asked.
    assert!(members(groups, "globex", RELEASE).await.is_empty());
    let none = change("not-found");
    for refused in [
        add("globex", RELEASE, vec![bob.clone()], 40).await,
        groups
            .rename_group("globex", RELEASE, "x", false, &none)
            .await,
        groups.delete_group("globex", RELEASE, &none).await,
        groups
            .remove_group_member("globex", RELEASE, amy, &none)
            .await
            .map(|_| ()),
        groups.delete_group("acme", GLOBEX, &none).await,
    ] {
        assert!(matches!(refused, Err(NotFound)), "{refused:?}");
    }
    assert_eq!(members(groups, "acme", RELEASE).await, both);

    // A group a baseline or an overlay names stays.
    let names = |id: &str| EnvironmentProtectionRules {
        approvers: vec![id.to_string(), amy.clone()],
        ..Default::default()
    };
    governance
        .change_environment_governance(
            EnvironmentGovernanceChange::Baseline {
                org: "acme",
                environment: "prod",
                rules: &names(RELEASE),
                expected: None,
            },
            "eve",
            2,
            None,
        )
        .await
        .unwrap();
    for environment in ["prod", "staging"] {
        let overlay = EnvironmentProjectOverlay {
            org: "acme".into(),
            environment: environment.into(),
            project: "web".into(),
            rules: names(PLATFORM),
        };
        governance
            .change_environment_governance(
                EnvironmentGovernanceChange::ProjectOverlay {
                    overlay: &overlay,
                    expected: None,
                },
                "eve",
                2,
                None,
            )
            .await
            .unwrap();
    }
    let used = |environment: &str, project: Option<&str>| GroupUse {
        environment: environment.into(),
        project: project.map(str::to_string),
    };
    let expected = HashMap::from([
        (RELEASE.to_string(), vec![used("prod", None)]),
        (
            PLATFORM.to_string(),
            vec![used("prod", Some("web")), used("staging", Some("web"))],
        ),
    ]);
    assert_eq!(groups.group_uses("acme").await.unwrap(), expected);
    assert!(groups.group_uses("globex").await.unwrap().is_empty());
    for (id, uses) in expected {
        match groups.delete_group("acme", &id, &change("in-use")).await {
            Err(InUse(by)) => assert_eq!(by, uses),
            other => panic!("{other:?}"),
        }
    }

    let removed = groups
        .remove_group_member("acme", RELEASE, amy, &change("remove"))
        .await;
    assert!(removed.unwrap());
    let again = groups
        .remove_group_member("acme", RELEASE, amy, &change("remove-again"))
        .await;
    assert!(!again.unwrap());
    assert_eq!(
        members(groups, "acme", RELEASE).await,
        vec![(bob.clone(), 20)]
    );
    groups
        .delete_group("globex", GLOBEX, &change("delete"))
        .await
        .unwrap();
    assert!(groups.groups("globex").await.unwrap().is_empty());

    // One event for each change made, none for one that was refused.
    let mut recorded: Vec<_> = log
        .list(&SecurityEventFilter {
            kinds: vec!["member_group.test".into()],
            limit: 100,
            ..Default::default()
        })
        .await
        .unwrap()
        .into_iter()
        .map(|e| e.id)
        .collect();
    recorded.reverse();
    assert_eq!(
        recorded,
        ["create-0", "create-1", "create-2", "rename", "add-10", "add-20", "remove", "delete"]
    );
}

/// The latest `left_org.*` event of each person asked about, in that org.
async fn the_latest_leave_is_read_per_org(log: &dyn OrgSecurityEventLog) {
    for (n, (org, kind, subject, at)) in [
        (Some("acme"), "left_org.token_revoked", "zoe", 100),
        (Some("acme"), "left_org.approver_kept", "zoe", 300),
        (Some("acme"), "left_org.binding_removed", "zoe", 200),
        (Some("globex"), "left_org.binding_removed", "zoe", 900),
        (Some("acme"), "op.completed", "yan", 400),
        (Some("acme"), "left_orgs", "yan", 400),
        (Some("acme"), "left_org.token_revoked", "xia", 500),
        (None, "left_org.token_revoked", "zoe", 950),
    ]
    .into_iter()
    .enumerate()
    {
        log.append(&event(&format!("left-{n}"), org, kind, subject, at))
            .await
            .unwrap();
    }
    let ask = ["zoe", "yan"].map(str::to_string);
    assert_eq!(
        log.last_left("acme", &ask).await.unwrap(),
        HashMap::from([("zoe".to_string(), 300)])
    );
    assert!(log.last_left("acme", &[]).await.unwrap().is_empty());
}

/// Folding one person into another moves the groups, once each and from the
/// later time. A group of an org the folded person left is not moved, even
/// when a server from before migration 0156 left the row there.
#[tokio::test]
async fn a_merge_moves_the_groups() {
    let Some(tdb) = migrated_db().await else {
        eprintln!("skipping: SCARAB_TEST_DATABASE_URL unset");
        return;
    };
    let db = PostgresDb::with_pool(tdb.pool.clone());
    db.migrate().await.unwrap();
    let ada = person(&db, "11", "ada").await;
    // One person holds one account per provider, so the merged one is on
    // another forge.
    let forgejo = ProviderIdentity {
        provider: "forgejo".into(),
        ..github("12", "ada-old")
    };
    let old = db
        .sign_in(&forgejo, "forgejo:ada-old", Placeholder::Never, 1)
        .await
        .unwrap()
        .id;
    for (id, org, name) in [
        (RELEASE, "acme", "both"),
        (PLATFORM, "acme", "old only"),
        (GLOBEX, "globex", "left"),
    ] {
        db.create_group(&group(id, org, name), &change(&format!("create-{id}")))
            .await
            .unwrap();
        let old = std::slice::from_ref(&old);
        db.add_group_members(org, id, old, "eve", 50, &change(&format!("add-{id}")))
            .await
            .unwrap();
    }
    let new = std::slice::from_ref(&ada);
    db.add_group_members("acme", RELEASE, new, "eve", 10, &change("add-new"))
        .await
        .unwrap();
    db.append(&event(
        "left",
        Some("globex"),
        "left_org.token_revoked",
        &old,
        60,
    ))
    .await
    .unwrap();

    db.link(
        &ada,
        &forgejo,
        100,
        &scarab_identity::FoldedPasskey::Unproven,
    )
    .await
    .unwrap();

    assert_eq!(members(&db, "acme", RELEASE).await, vec![(ada.clone(), 50)]);
    assert_eq!(members(&db, "acme", PLATFORM).await, vec![(ada, 50)]);
    assert!(members(&db, "globex", GLOBEX).await.is_empty());
    tdb.cleanup().await;
}
