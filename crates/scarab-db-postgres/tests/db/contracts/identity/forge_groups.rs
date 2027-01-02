//! `ForgeGroupStore` (ADR-0098 §4): fake/real parity. Written once and run
//! against the in-memory store the server tests use and the Postgres adapter
//! (skipping when `SCARAB_TEST_DATABASE_URL` is unset; CI sets it).

use std::sync::Arc;

use crate::common::migrated_db;
use scarab_db_postgres::PostgresDb;
use scarab_identity::{
    FailedRead, ForgeGroup, ForgeGroupMember, ForgeGroupStore, ForgeLogin, IdentityStore,
    MembersChange, OrgSecurityEventLog, Placeholder, ProviderIdentity, SecurityEvent,
    SecurityEventFilter, CLAIM_MS, COPY_FRESH_MS, READ_EVERY_MS,
};
use scarab_project::{
    EnvironmentGovernanceChange, EnvironmentGovernanceStore, EnvironmentProjectOverlay,
    EnvironmentProtectionRules,
};
use scarab_testkit::{
    InMemoryEnvironmentGovernance, InMemoryForgeGroups, InMemoryIdentities, InMemorySecurityEvents,
};

const PLATFORM: &str = "~t_00000000000000000000000000000001";
const RELEASE: &str = "~t_00000000000000000000000000000002";
const QA: &str = "~t_00000000000000000000000000000003";
const GITHUB: &str = "https://api.github.com";
const FORGEJO: &str = "https://git.acme.test";

/// The stores one implementation is made of.
struct Stores<'a> {
    teams: &'a dyn ForgeGroupStore,
    identities: &'a dyn IdentityStore,
    governance: &'a dyn EnvironmentGovernanceStore,
    log: &'a dyn OrgSecurityEventLog,
}

#[tokio::test]
async fn in_memory() {
    let governance = Arc::new(InMemoryEnvironmentGovernance::new().with_environment(
        "acme",
        "prod",
        Default::default(),
    ));
    let log = Arc::new(InMemorySecurityEvents::new());
    let identities = Arc::new(InMemoryIdentities::default());
    let teams = InMemoryForgeGroups::new(governance.clone(), identities.clone(), log.clone());
    contract(Stores {
        teams: &teams,
        identities: &*identities,
        governance: &*governance,
        log: &*log,
    })
    .await;
}

#[tokio::test]
async fn postgres() {
    let Some(tdb) = migrated_db().await else {
        eprintln!("skipping: SCARAB_TEST_DATABASE_URL unset");
        return;
    };
    let db = PostgresDb::with_pool(tdb.pool.clone());
    db.migrate().await.unwrap();
    sqlx::query(
        "INSERT INTO org_environments (id, org, name, created_at, updated_at, updated_by)
         VALUES ($1, 'acme', 'prod', 1, 1, 'seed')",
    )
    .bind(scarab_testkit::environment_id_for("acme", "prod").as_str())
    .execute(&tdb.pool)
    .await
    .unwrap();
    contract(Stores {
        teams: &db,
        identities: &db,
        governance: &db,
        log: &db,
    })
    .await;
    tdb.cleanup().await;
}

fn logins() -> [ForgeLogin; 2] {
    [("github", GITHUB), ("forgejo", FORGEJO)].map(|(provider, url)| ForgeLogin {
        provider: provider.into(),
        forge_url: url.into(),
    })
}

fn member(account_id: &str, login: &str) -> ForgeGroupMember {
    ForgeGroupMember {
        account_id: account_id.into(),
        login: login.into(),
        person: None,
    }
}

/// Team `id` of acme on `forge_url`, first read at 1000.
fn team(id: &str, forge_url: &str, team_id: u64, path: &str) -> ForgeGroup {
    ForgeGroup {
        id: id.into(),
        org: "acme".into(),
        forge_url: forge_url.into(),
        account_id: 900,
        team_id,
        path: path.into(),
        members: vec![member("11", "amy"), member("12", "bob")],
        read_at: 1_000,
        failed_at: None,
        read_error: None,
        unreadable: false,
        tried_at: 1_000,
        next_read_at: 1_000 + COPY_FRESH_MS,
        created_by: "eve".into(),
        created_at: 1_000,
    }
}

fn event(id: &str, kind: &str, detail: serde_json::Value) -> SecurityEvent {
    SecurityEvent {
        seq: 0,
        id: id.into(),
        org: Some("acme".into()),
        at: 5,
        kind: kind.into(),
        subject: "eve".into(),
        caller: "test".into(),
        op: None,
        target: None,
        confirmation_id: None,
        request_id: None,
        passkey_id: None,
        session_hash: None,
        detail,
    }
}

/// The event of `team`'s members having changed, with both lists.
fn changed(team: &ForgeGroup, change: &MembersChange) -> SecurityEvent {
    event(
        &format!("changed-{}-{}", team.id, change.joined.join("+")),
        "forge_group.test_changed",
        serde_json::json!({ "joined": change.joined, "left": change.left }),
    )
}

async fn stored(s: &Stores<'_>, id: &str) -> ForgeGroup {
    let found = s
        .teams
        .forge_groups_by_id("acme", &[id.to_string()], &logins())
        .await
        .unwrap();
    found.into_iter().next().expect("the team is stored")
}

fn failed(at: i64, cause: &str) -> FailedRead {
    FailedRead {
        at,
        cause: cause.into(),
        unreadable: false,
        next_read_at: at + 10_000,
        whole_account: false,
    }
}

async fn contract(s: Stores<'_>) {
    let sign_in = |provider: &'static str, account: &'static str, handle: &'static str| {
        let identities = s.identities;
        async move {
            let identity = ProviderIdentity {
                provider: provider.into(),
                external_id: account.into(),
                handle: handle.into(),
                email: None,
                email_verified: false,
                display_name: None,
            };
            let handle = format!("{provider}:{handle}");
            identities
                .sign_in(&identity, &handle, Placeholder::Never, 1)
                .await
                .unwrap()
                .id
        }
    };
    // Account 11 is one person on GitHub and another on Forgejo.
    let amy = sign_in("github", "11", "amy").await;
    let ann = sign_in("forgejo", "11", "ann").await;

    for (n, t) in [
        team(PLATFORM, GITHUB, 1, "acme/platform"),
        team(RELEASE, GITHUB, 2, "acme/release"),
        team(QA, FORGEJO, 1, "acme/qa"),
    ]
    .iter()
    .enumerate()
    {
        let added = event(
            &format!("added-{n}"),
            "forge_group.test_added",
            serde_json::json!({}),
        );
        assert_eq!(
            s.teams.add_forge_group(t, false, &added).await.unwrap(),
            t.id
        );
    }
    // The same team again, renamed on the forge: one row, no second event.
    let mut again = team("~t_9", GITHUB, 1, "acme/platform-eng");
    again.members.clear();
    let added = event(
        "added-again",
        "forge_group.test_added",
        serde_json::json!({}),
    );
    assert_eq!(
        s.teams
            .add_forge_group(&again, false, &added)
            .await
            .unwrap(),
        PLATFORM
    );

    // Members are matched to who signed in on that forge, and to nobody
    // with no login provider there.
    let all = s.teams.forge_groups("acme", &logins()).await.unwrap();
    let paths: Vec<_> = all.iter().map(|t| t.path.as_str()).collect();
    assert_eq!(paths, ["acme/platform-eng", "acme/qa", "acme/release"]);
    let people = |t: &ForgeGroup| t.people().map(str::to_string).collect::<Vec<_>>();
    assert_eq!(
        people(&stored(&s, PLATFORM).await),
        std::slice::from_ref(&amy)
    );
    assert_eq!(people(&stored(&s, QA).await), [ann]);
    let ids = [PLATFORM.to_string(), "~t_none".into()];
    let unmatched = s.teams.forge_groups_by_id("acme", &ids, &[]).await.unwrap();
    assert_eq!(unmatched.len(), 1);
    assert!(people(&unmatched[0]).is_empty());
    assert_eq!(unmatched[0].members.len(), 2);
    let elsewhere = s.teams.forge_groups_by_id("globex", &ids, &logins()).await;
    assert!(elsewhere.unwrap().is_empty(), "another org's team");

    // One read at a time, and none while the copy is fresh.
    let claim = |now| s.teams.claim_read(PLATFORM, now);
    assert!(claim(60_999).await.unwrap().is_none(), "fresh");
    let first = claim(100_000).await.unwrap().expect("due");
    assert!(claim(100_001).await.unwrap().is_none(), "being read");
    let second = claim(100_000 + CLAIM_MS).await.unwrap().expect("given up");

    // The later read is stored first; the earlier one then changes nothing.
    let later = [member("12", "bobby"), member("13", "cy")];
    let store = |began: i64, members: Vec<ForgeGroupMember>| async move {
        s.teams
            .store_read(PLATFORM, began, &members, &changed)
            .await
            .unwrap()
    };
    assert!(store(second.tried_at, later.to_vec()).await);
    assert!(!store(first.tried_at, vec![member("11", "amy")]).await);
    let after = stored(&s, PLATFORM).await;
    let logins_in: Vec<_> = after.members.iter().map(|m| m.login.as_str()).collect();
    assert_eq!(logins_in, ["bobby", "cy"]);
    assert_eq!(after.read_at, second.tried_at);

    // A failure of the read that was given up is not recorded over the good
    // one; one of a new read keeps the members and says why.
    s.teams
        .store_failure(&first, &failed(115_500, "too late"))
        .await
        .unwrap();
    assert_eq!(stored(&s, PLATFORM).await.read_error, None);
    let third = claim(200_000).await.unwrap().expect("due");
    s.teams
        .store_failure(
            &third,
            &FailedRead {
                unreadable: true,
                ..failed(200_100, "gone")
            },
        )
        .await
        .unwrap();
    let kept = stored(&s, PLATFORM).await;
    assert_eq!(kept.members, after.members);
    assert_eq!(
        (kept.failed_at, kept.read_error.as_deref(), kept.unreadable),
        (Some(200_100), Some("gone"), true)
    );
    assert_eq!(kept.read_at, second.tried_at);
    assert!(claim(210_099).await.unwrap().is_none());

    // The same members again: read, the failure cleared, no event.
    let fourth = claim(210_100).await.unwrap().expect("due");
    assert!(
        store(
            fourth.tried_at,
            vec![member("13", "cy"), member("12", "bobby")]
        )
        .await
    );
    let read = stored(&s, PLATFORM).await;
    assert_eq!(read.read_at, 210_100);
    assert_eq!(
        (read.failed_at, read.read_error, read.unreadable),
        (None, None, false)
    );

    let kinds = |kind: &'static str| async move {
        let filter = SecurityEventFilter {
            kinds: vec![kind.into()],
            limit: 100,
            ..Default::default()
        };
        s.log.list(&filter).await.unwrap()
    };
    assert_eq!(kinds("forge_group.test_added").await.len(), 3);
    let changes = kinds("forge_group.test_changed").await;
    assert_eq!(changes.len(), 1, "{changes:?}");
    assert_eq!(
        changes[0].detail,
        serde_json::json!({ "joined": ["cy"], "left": ["amy"] })
    );

    due(&s).await;
}

/// Teams an Environment or an overlay names come due 15 minutes after their
/// last read, the longest unread first; a team nobody names never does. A
/// rate limit puts off every team of the account, and no other forge's; it
/// says nothing about the team, so one that could not be read is only unread.
async fn due(s: &Stores<'_>) {
    let now = 210_100 + READ_EVERY_MS;
    assert!(s.teams.claim_due(now).await.unwrap().is_none(), "unnamed");
    let names = |id: &str| EnvironmentProtectionRules {
        approvers: vec![id.to_string()],
        ..Default::default()
    };
    let overlay = EnvironmentProjectOverlay {
        org: "acme".into(),
        environment: "prod".into(),
        project: "web".into(),
        rules: names(QA),
    };
    let mut both = names(PLATFORM);
    both.approvers.push(RELEASE.into());
    for change in [
        EnvironmentGovernanceChange::Baseline {
            org: "acme",
            environment: "prod",
            rules: &both,
            expected: None,
        },
        EnvironmentGovernanceChange::ProjectOverlay {
            overlay: &overlay,
            expected: None,
        },
    ] {
        s.governance
            .change_environment_governance(change, "eve", 2, None)
            .await
            .unwrap();
    }
    let early = s.teams.claim_due(1_000 + READ_EVERY_MS - 1).await.unwrap();
    assert!(early.is_none(), "{early:?}");
    let next = s.teams.claim_due(now).await.unwrap().expect("due");
    assert_eq!(next.id, RELEASE, "unread longest, by id on a tie");
    let gone = FailedRead {
        unreadable: true,
        next_read_at: now,
        ..failed(now, "no such team")
    };
    let platform = stored(s, PLATFORM).await;
    s.teams.store_failure(&platform, &gone).await.unwrap();
    assert!(stored(s, PLATFORM).await.unreadable);
    s.teams
        .store_failure(
            &next,
            &FailedRead {
                next_read_at: now + 3_600_000,
                whole_account: true,
                ..failed(now, "rate limited")
            },
        )
        .await
        .unwrap();
    let forgejo = s.teams.claim_due(now).await.unwrap().expect("due");
    assert_eq!(forgejo.id, QA);
    assert!(s.teams.claim_due(now).await.unwrap().is_none());
    let put_off = stored(s, PLATFORM).await;
    assert_eq!(put_off.read_error.as_deref(), Some("rate limited"));
    assert_eq!(put_off.next_read_at, now + 3_600_000);
    assert!(!put_off.unreadable);
}
