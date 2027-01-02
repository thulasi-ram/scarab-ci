//! The maintainers of an Environment (ADR-0103, migration 0164) against real
//! Postgres: which grants count, what ends one, and the one write a
//! maintainer makes. What the Helm chart does to them is in
//! `chart_items.rs`.

use crate::common::{migrated_db, TestDb};
use scarab_db_postgres::PostgresDb;
use scarab_identity::{
    Binding, BindingOrigin, FoldedPasskey, IdentityStore, LinkOutcome, OrgSecurityEventLog,
    Placeholder, ProviderIdentity, Role, Scope, SecurityEvent,
};
use scarab_project::{
    EnvironmentId, EnvironmentMaintainer, EnvironmentMaintainerStore, EnvironmentProtectionRules,
    MaintainerGrant, OrgEnvironment, OrgEnvironmentError, OrgEnvironmentStore,
};
use scarab_testkit::SeedRoles;

const PROD: &str = "prod";

/// acme with `prod` and `staging`, and globex with a `prod` of its own.
async fn world() -> Option<(TestDb, PostgresDb)> {
    let tdb = migrated_db().await?;
    let db = PostgresDb::with_pool(tdb.pool.clone());
    db.migrate().await.unwrap();
    for (n, org, name) in [
        (1, "acme", PROD),
        (2, "acme", "staging"),
        (3, "globex", PROD),
    ] {
        environment(&db, n, org, name).await;
    }
    Some((tdb, db))
}

async fn environment(db: &PostgresDb, id: u8, org: &str, name: &str) {
    db.put_org_environment(&OrgEnvironment {
        id: EnvironmentId::from_random_bytes([id; 24]),
        org: org.into(),
        name: name.into(),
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

async fn person(db: &PostgresDb, account: &str, login: &str) -> String {
    let handle = format!("github:{login}");
    db.sign_in(&identity(account, login), &handle, Placeholder::Never, 1)
        .await
        .unwrap()
        .id
}

fn org(name: &str) -> Scope {
    Scope::Org(name.into())
}

async fn give_role(db: &PostgresDb, person: &str, scope: Scope) {
    let binding = Binding {
        subject: person.into(),
        scope,
        role: Role::Viewer,
    };
    SeedRoles::grant(db, &binding, BindingOrigin::Native)
        .await
        .unwrap();
}

fn event(kind: &str, org: &str, subject: &str, at: i64) -> SecurityEvent {
    SecurityEvent {
        seq: 0,
        id: format!("{kind}-{org}-{subject}-{at}"),
        org: Some(org.into()),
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

async fn grant(db: &PostgresDb, in_org: &str, env: &str, who: &str, at: i64) -> MaintainerGrant {
    let maintainer = EnvironmentMaintainer {
        principal: who.into(),
        granted_by: "amy".into(),
        granted_at: at,
    };
    let granted = event(&format!("test.granted.{env}"), in_org, who, at);
    db.grant_maintainer(in_org, env, &maintainer, &granted)
        .await
        .unwrap()
}

/// A grant put in past the store, as an older server that knows nothing of
/// them leaves one behind.
async fn leftover(tdb: &TestDb, id: u8, who: &str, at: i64) {
    sqlx::query(
        "INSERT INTO environment_maintainers (environment_id, principal_id, granted_by, granted_at)
         VALUES ($1, $2, 'amy', $3)",
    )
    .bind(EnvironmentId::from_random_bytes([id; 24]).as_str())
    .bind(who)
    .bind(at)
    .execute(&tdb.pool)
    .await
    .unwrap();
}

/// What `who` maintains, by the read a page makes; each is asked of the read
/// a write makes too.
async fn maintained(db: &PostgresDb, who: &str) -> Vec<String> {
    let mut found = Vec::new();
    for (in_org, env) in db.maintained_by(who).await.unwrap() {
        if db.maintains(&in_org, &env, who).await.unwrap() {
            found.push(format!("{in_org}/{env}"));
        }
    }
    found
}

/// The `reason` of each event that ended a grant of `who`, oldest first.
async fn ended(tdb: &TestDb, who: &str) -> Vec<String> {
    sqlx::query_scalar(
        "SELECT detail->>'reason' FROM org_security_events
          WHERE kind = 'environment_maintainer.revoked' AND detail->>'person_id' = $1
          ORDER BY seq",
    )
    .bind(who)
    .fetch_all(&tdb.pool)
    .await
    .unwrap()
}

/// A grant counts for one Environment, while the person holds a role on the
/// Org itself and has not left it since. Taking the role away ends it for
/// good.
/// Kills: a grant that comes back with a role given later, a Project's role
/// taken for the Org's, and a check by the Environment's name alone.
#[tokio::test]
async fn a_grant_counts_for_one_environment_while_the_person_is_in_the_org() {
    let Some((tdb, db)) = world().await else {
        eprintln!("skipping: SCARAB_TEST_DATABASE_URL unset");
        return;
    };
    let bob = person(&db, "2", "bob").await;
    let web = Scope::Project {
        org: "acme".into(),
        name: "web".into(),
    };
    give_role(&db, &bob, web).await;
    assert_eq!(
        grant(&db, "acme", PROD, &bob, 10).await,
        MaintainerGrant::NoOrgRole
    );
    give_role(&db, &bob, org("acme")).await;
    give_role(&db, &bob, org("globex")).await;
    assert_eq!(
        grant(&db, "acme", PROD, &bob, 10).await,
        MaintainerGrant::Granted
    );
    assert_eq!(maintained(&db, &bob).await, ["acme/prod"]);

    SeedRoles::revoke(&db, &bob, &org("acme")).await.unwrap();
    assert_eq!(maintained(&db, &bob).await, [""; 0]);
    assert_eq!(ended(&tdb, &bob).await, ["org_role_removed"]);
    // What a server from before the table leaves when it takes the role.
    leftover(&tdb, 1, &bob, 11).await;
    give_role(&db, &bob, org("acme")).await;
    assert_eq!(
        maintained(&db, &bob).await,
        [""; 0],
        "it does not come back"
    );
    assert_eq!(ended(&tdb, &bob).await.len(), 2);
    // The same for a role the operator gives.
    SeedRoles::revoke(&db, &bob, &org("acme")).await.unwrap();
    leftover(&tdb, 1, &bob, 12).await;
    let given = event("binding.operator_grant", "acme", "operator", 13);
    let binding = Binding {
        subject: bob.clone(),
        scope: org("acme"),
        role: Role::Viewer,
    };
    assert!(db.operator_grant(&given, &binding, false).await.unwrap());
    assert_eq!(maintained(&db, &bob).await, [""; 0]);
    assert_eq!(ended(&tdb, &bob).await.len(), 3);

    grant(&db, "acme", PROD, &bob, 20).await;
    let left = event("left_org.token_revoked", "acme", &bob, 30);
    db.append(&left).await.unwrap();
    assert!(!db.maintains("acme", PROD, &bob).await.unwrap(), "he left");
    assert_eq!(db.maintainers("acme", PROD).await.unwrap(), vec![]);
    grant(&db, "acme", PROD, &bob, 40).await;
    assert!(
        db.maintains("acme", PROD, &bob).await.unwrap(),
        "granted again"
    );

    // Another Environment of the same name.
    db.delete_org_environment("acme", PROD).await.unwrap();
    environment(&db, 4, "acme", PROD).await;
    assert_eq!(maintained(&db, &bob).await, [""; 0]);
    assert_eq!(db.maintainers("acme", PROD).await.unwrap(), vec![]);
    tdb.cleanup().await;
}

/// A maintainer's write lands with its event while the grant and the rules
/// are what they were, and otherwise writes neither.
/// Kills: a check of the grant outside the transaction that writes.
#[tokio::test]
async fn a_maintainer_writes_only_while_the_grant_and_the_rules_stand() {
    let Some((tdb, db)) = world().await else {
        eprintln!("skipping: SCARAB_TEST_DATABASE_URL unset");
        return;
    };
    let bob = person(&db, "2", "bob").await;
    give_role(&db, &bob, org("acme")).await;
    grant(&db, "acme", PROD, &bob, 10).await;
    let was = EnvironmentProtectionRules::default();
    let named = EnvironmentProtectionRules {
        approvers: vec![bob.clone()],
        ..Default::default()
    };
    let write = |at: i64, env: &'static str, expected: EnvironmentProtectionRules| {
        let (db, bob, named) = (&db, &bob, &named);
        async move {
            let changed = event("test.changed", "acme", bob, at);
            db.change_baseline_as_maintainer("acme", env, bob, named, &expected, at, &changed)
                .await
        }
    };
    let stored = write(11, PROD, was.clone()).await.unwrap().unwrap();
    assert_eq!(stored.protection, named);
    assert_eq!((stored.updated_by.as_str(), stored.updated_at), (&*bob, 11));

    let stale = write(12, PROD, was).await;
    assert!(
        matches!(stale, Err(OrgEnvironmentError::Conflict(_))),
        "{stale:?}"
    );
    let theirs = write(13, "staging", Default::default()).await;
    assert_eq!(theirs.unwrap(), None);
    assert_eq!(write(14, "gone", Default::default()).await.unwrap(), None);
    let revoked = event("test.revoked", "acme", "amy", 15);
    assert!(db
        .revoke_maintainer("acme", PROD, &bob, &revoked)
        .await
        .unwrap());
    assert_eq!(write(16, PROD, named.clone()).await.unwrap(), None);
    let written: i64 =
        sqlx::query_scalar("SELECT count(*) FROM org_security_events WHERE kind = 'test.changed'")
            .fetch_one(&tdb.pool)
            .await
            .unwrap();
    assert_eq!(written, 1, "only the change that was made");
    tdb.cleanup().await;
}

/// `into` links the account `login` signs in with.
async fn link(db: &PostgresDb, into: &str, account: &str, login: &str, at: i64) {
    let linked = db
        .link(
            into,
            &identity(account, login),
            at,
            &FoldedPasskey::Unproven,
        )
        .await
        .unwrap();
    assert!(matches!(linked, LinkOutcome::Merged { .. }), "{linked:?}");
}

/// Someone who signs in with a gitlab account, so a github one can be linked.
async fn on_gitlab(db: &PostgresDb, account: &str, login: &str) -> String {
    let signs_in = ProviderIdentity {
        provider: "gitlab".into(),
        ..identity(account, login)
    };
    let handle = format!("gitlab:{login}");
    db.sign_in(&signs_in, &handle, Placeholder::Never, 1)
        .await
        .unwrap()
        .id
}

/// A link moves the grants that counted, each with an event, and keeps those
/// of the account that stays.
/// Kills: a link that deletes the other account's own grants, and one that
/// moves a grant unrecorded.
#[tokio::test]
async fn a_link_moves_the_grants_that_count() {
    let Some((tdb, db)) = world().await else {
        eprintln!("skipping: SCARAB_TEST_DATABASE_URL unset");
        return;
    };
    let bob = person(&db, "2", "bob").await;
    let carol = on_gitlab(&db, "3", "carol").await;
    for who in [&bob, &carol] {
        give_role(&db, who, org("acme")).await;
    }
    give_role(&db, &carol, org("globex")).await;
    grant(&db, "acme", PROD, &bob, 10).await;
    grant(&db, "acme", "staging", &carol, 11).await;
    grant(&db, "globex", PROD, &carol, 12).await;
    link(&db, &carol, "2", "bob", 20).await;
    assert_eq!(
        maintained(&db, &carol).await,
        ["acme/prod", "acme/staging", "globex/prod"]
    );
    let moved: Vec<(String, String, String)> = sqlx::query_as(
        "SELECT target, detail->>'person_id', detail->>'from_id' FROM org_security_events
          WHERE kind = 'environment_maintainer.moved'",
    )
    .fetch_all(&tdb.pool)
    .await
    .unwrap();
    assert_eq!(moved, [(PROD.to_string(), carol, bob)]);
    tdb.cleanup().await;
}

/// A link brings back no grant that had ended, whichever account held it and
/// whichever brings the role on the Org.
/// Kills: a link that moves every row of the account it folds in, and a role
/// folded in that wakes a grant of the account that stays.
#[tokio::test]
async fn a_link_wakes_no_grant_that_had_ended() {
    let Some((tdb, db)) = world().await else {
        eprintln!("skipping: SCARAB_TEST_DATABASE_URL unset");
        return;
    };
    // Folded into someone who has a role in acme: an account whose role there
    // was taken, and one whose person left.
    let revoked = person(&db, "2", "revoked").await;
    give_role(&db, &revoked, org("acme")).await;
    SeedRoles::revoke(&db, &revoked, &org("acme"))
        .await
        .unwrap();
    leftover(&tdb, 1, &revoked, 10).await;
    let left = person(&db, "3", "left").await;
    give_role(&db, &left, org("acme")).await;
    grant(&db, "acme", PROD, &left, 10).await;
    let event = event("left_org.token_revoked", "acme", &left, 11);
    db.append(&event).await.unwrap();
    for (n, (account, login)) in [("2", "revoked"), ("3", "left")].into_iter().enumerate() {
        let member = on_gitlab(&db, &format!("1{n}"), &format!("member{n}")).await;
        give_role(&db, &member, org("acme")).await;
        link(&db, &member, account, login, 20).await;
        assert_eq!(maintained(&db, &member).await, [""; 0], "{login}");
    }

    // The account that stays has the old grant, and no role in acme until
    // the link brings one.
    let carol = on_gitlab(&db, "4", "carol").await;
    leftover(&tdb, 1, &carol, 10).await;
    let bob = person(&db, "5", "bob").await;
    give_role(&db, &bob, org("acme")).await;
    link(&db, &carol, "5", "bob", 20).await;
    assert_eq!(maintained(&db, &carol).await, [""; 0]);
    assert_eq!(ended(&tdb, &carol).await, ["accounts_linked"]);
    grant(&db, "acme", PROD, &carol, 21).await;
    assert_eq!(
        maintained(&db, &carol).await,
        ["acme/prod"],
        "she has the role"
    );
    tdb.cleanup().await;
}
