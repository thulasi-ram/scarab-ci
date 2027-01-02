//! Ending a person's access to the whole install (ADR-0111 §3) against *real*
//! Postgres: what one removal takes and keeps, that no write gives a removed
//! person anything, and that a write at the same moment is either refused or
//! ended too. Skips cleanly when `SCARAB_TEST_DATABASE_URL` is unset.

use std::sync::Arc;
use std::time::Duration;

use crate::common::{fresh_db, wait_until_blocked, TestDb};
use scarab_db_postgres::{
    AccessChange, AccessEnded, AccessKind, AccessRemoval, EndEveryonesAccess, EveryonesAccessEnded,
    OrgAccessEnded, PostgresDb,
};
use scarab_identity::{
    session_id_hash, AllOrgsRole, ApiTokenStore, Binding, BindingOrigin, FoldedPasskey,
    IdentityError, IdentityStore, LoginKind, OAuthAuthorizationCode, OAuthGrant, OAuthStore,
    Passkey, PasskeyStore, Principal, PrincipalToken, PrincipalTokenKind, ProviderIdentity,
    RbacStore, Role, RoleChange, RoleChanger, Scope, SecurityEvent, Session, SessionStore,
    SignInVia,
};
use sqlx::PgPool;

/// Ada, with every kind of access: two people folded into one (`old` signed in
/// through another provider once), a role an admin took from her in `closed`,
/// and rows from before ids that name her by handle. Bob has one of most. The
/// service account `bot` of acme is hers to answer for.
const EVERYTHING: &str = "
    INSERT INTO principals (id, handle, created_at, claimed_at, merged_into, kind) VALUES
        ('ada', 'github:ada', 0, 1, NULL, 'person'), ('old', 'okta:ada', 0, 1, 'ada', 'person'),
        ('bob', 'github:bob', 0, 1, NULL, 'person'), ('root', 'root', 0, 1, NULL, 'person'),
        ('bot', 'service:acme/bot', 0, NULL, NULL, 'service');
    INSERT INTO principal_identities
        (provider, external_id, principal_id, handle, linked_at, last_login_at) VALUES
        ('github', '11', 'ada', 'ada', 0, 0), ('github', '12', 'bob', 'bob', 0, 0);
    INSERT INTO rbac_bindings (subject, org, project, role, origin, imported_via) VALUES
        ('ada', 'acme', '', 'owner', 'native', NULL),
        ('ada', 'globex', 'web', 'member', 'import', 'github'),
        ('github:ada', 'acme', 'docs', 'viewer', 'native', NULL),
        ('ada', 'closed', '', NULL, 'native', NULL),
        ('bob', 'acme', '', 'member', 'native', NULL);
    INSERT INTO all_orgs_roles (principal_id, role, granted_by, granted_at) VALUES
        ('ada', 'admin', 'root', 1);
    INSERT INTO sessions (id, principal, expires_at, login_kind)
        SELECT repeat(n, 64), jsonb_build_object('subject', who, 'handle', who, 'roles', '[]'::jsonb),
               until, 'browser'
          FROM (VALUES ('1', 'ada', 9000), ('2', 'old', 9000), ('3', 'ada', 10),
                       ('4', 'bob', 9000)) AS s (n, who, until);
    INSERT INTO api_tokens
        (id, token_hash, name, owner_subject, scope_org, role, expires_at, created_by, created_at,
         kind, oauth_grant_id) VALUES
        ('hers', 'h1', 'CI', 'ada', 'acme', 'member', 9000, 'ada', 0, 'issued', NULL),
        ('agent', 'h2', 'agent', 'ada', 'globex', 'member', 9000, 'ada', 0, 'agent', NULL),
        ('app', 'h3', 'app', 'ada', 'acme', 'member', 9000, 'ada', 0, 'oauth', 'g1'),
        ('ended', 'h4', 'ended', 'ada', 'acme', 'member', 10, 'ada', 0, 'issued', NULL),
        ('bots', 'h5', 'bot', 'bot', 'acme', 'viewer', 9000, 'ada', 0, 'service', NULL),
        ('bobs', 'h6', 'CI', 'bob', 'acme', 'member', 9000, 'bob', 0, 'issued', NULL);
    INSERT INTO oauth_grants
        (id, org, installation_id, resource, client_id, client_host, principal_subject, operations,
         role, created_at, last_used_at, expires_at) VALUES
        ('g1', 'acme', '1', 'r', 'c', 'app.example.com', 'ada', '{run.read}', 'member', 0, 0, 9000);
    INSERT INTO oauth_authorization_codes
        (code_hash, org, installation_id, resource, client_id, client_host, redirect_uri,
         code_challenge, principal_subject, operations, role, created_at, expires_at, grant_id)
        VALUES ('code', 'acme', '1', 'r', 'c', 'app.example.com', 'u', 'x', 'ada', '{run.read}',
                'member', 0, 9000, 'g2');
    INSERT INTO passkeys
        (id, principal_id, credential_id, public_key_cose, alg, sign_count, label, created_at,
         created_session_hash) VALUES
        ('pk-ada', 'ada', 'c1', 'k', -7, 0, 'Laptop', 0, 's'),
        ('pk-bob', 'bob', 'c2', 'k', -7, 0, 'Laptop', 0, 's');
    INSERT INTO step_up_confirmations
        (id, principal_id, session_hash, passkey_id, kind, confirmed_at, expires_at) VALUES
        ('w-ada', 'ada', 's', 'pk-ada', 'window', 0, 9000),
        ('w-bob', 'bob', 's', 'pk-bob', 'window', 0, 9000);
    INSERT INTO service_accounts (principal_id, org, name, contact, created_by, created_at) VALUES
        ('bot', 'acme', 'bot', 'ada', 'ada', 0);
    INSERT INTO service_account_roles (principal_id, role, given_by, given_at) VALUES
        ('bot', 'viewer', 'ada', 0);";

async fn world() -> Option<(TestDb, Arc<PostgresDb>)> {
    let Some(tdb) = fresh_db().await else {
        eprintln!("skipping: SCARAB_TEST_DATABASE_URL unset");
        return None;
    };
    let db = Arc::new(PostgresDb::with_pool(tdb.pool.clone()));
    db.migrate().await.unwrap();
    sqlx::raw_sql(EVERYTHING).execute(&tdb.pool).await.unwrap();
    Some((tdb, db))
}

fn event(kind: &str, org: Option<&str>, at: i64, detail: serde_json::Value) -> SecurityEvent {
    SecurityEvent {
        seq: 0,
        id: format!("{kind}-{org:?}-{at}"),
        org: org.map(Into::into),
        at,
        kind: kind.into(),
        subject: "root".into(),
        caller: "session".into(),
        op: None,
        target: Some("ada".into()),
        confirmation_id: None,
        request_id: None,
        passkey_id: None,
        session_hash: None,
        detail,
    }
}

/// Root removes ada at `at`.
async fn remove(db: &PostgresDb, at: i64) -> AccessEnded {
    removal(db, at).await.unwrap().ended
}

async fn removal(db: &PostgresDb, at: i64) -> Result<AccessRemoval, IdentityError> {
    let install = |ended: &AccessEnded| event("person.removed", None, at, ended.detail());
    let in_org = |org: &str, ended: OrgAccessEnded| {
        let detail = serde_json::json!({ "roles": ended.roles, "tokens": ended.tokens });
        event("left_org.access_removed", Some(org), at, detail)
    };
    let change = AccessChange {
        principal: "ada",
        by: "root",
        at,
        event: &install,
    };
    db.remove_access(&change, &in_org).await
}

async fn text(pool: &PgPool, sql: &str) -> String {
    let found: Option<String> = sqlx::query_scalar(sql).fetch_one(pool).await.unwrap();
    found.unwrap_or_default()
}

/// Who still holds something, as `table:owner` sorted.
const LEFT: &str = "SELECT string_agg(t, ' ' ORDER BY t) FROM (
    SELECT 'session:' || (principal->>'subject') FROM sessions
    UNION ALL SELECT 'token:' || id FROM api_tokens WHERE revoked_at IS NULL
    UNION ALL SELECT 'app:' || id FROM oauth_grants WHERE revoked_at IS NULL
    UNION ALL SELECT 'code:' || principal_subject FROM oauth_authorization_codes
    UNION ALL SELECT 'role:' || subject || '@' || org FROM rbac_bindings WHERE role IS NOT NULL
    UNION ALL SELECT 'revoked:' || subject || '@' || org FROM rbac_bindings WHERE role IS NULL
    UNION ALL SELECT 'all-orgs:' || principal_id FROM all_orgs_roles
    UNION ALL SELECT 'passkey:' || principal_id FROM passkeys
    UNION ALL SELECT 'window:' || principal_id FROM step_up_confirmations
    UNION ALL SELECT 'bot-role:' || principal_id FROM service_account_roles) AS l (t)";

const EVENTS: &str =
    "SELECT string_agg(kind || '@' || COALESCE(org, '-'), ' ' ORDER BY org NULLS FIRST)
    FROM org_security_events";

/// Kills: a kind of access a removal leaves behind, under the person's id, an
/// account folded into them or their old handle; one that takes another
/// person's, or the service account's they made; an import that gives a role
/// back because the record of its being taken went too; a count that includes
/// what had expired; and a second removal that writes the same events again or
/// moves the time.
#[tokio::test]
async fn a_removal_ends_everything_once_and_leaves_everyone_else_alone() {
    let Some((tdb, db)) = world().await else {
        return;
    };
    let held = db.access_held("ada", 100).await.unwrap();
    assert_eq!(
        (
            held.sessions,
            held.tokens,
            held.connected_apps,
            held.passkeys
        ),
        (2, 2, 1, 1)
    );
    assert_eq!(held.only_owner_of, ["acme"]);

    let ended = remove(&db, 100).await;
    assert_eq!(
        (
            ended.sessions,
            ended.tokens,
            ended.connected_apps,
            ended.roles,
            ended.passkeys
        ),
        (2, 3, 1, 3, 1)
    );
    assert_eq!(ended.all_orgs_role.as_deref(), Some("admin"));
    let left = "bot-role:bot passkey:bob revoked:ada@closed role:bob@acme session:bob token:bobs \
                token:bots window:bob";
    assert_eq!(text(&tdb.pool, LEFT).await, left);
    let events = "person.removed@- left_org.access_removed@acme left_org.access_removed@globex";
    assert_eq!(text(&tdb.pool, EVENTS).await, events);

    let again = removal(&db, 200).await.unwrap();
    assert_eq!((again.ended, again.since), (AccessEnded::default(), 100));
    assert_eq!(text(&tdb.pool, EVENTS).await, events);
    tdb.cleanup().await;
}

/// Everybody's access ends at once, as after a restore: one kind, all of it
/// without changing anything, and all of it.
/// Kills: a kind left working; an option that ends another kind, or the tokens
/// of an app counted as API tokens; a dry run that changes something; a role, a
/// passkey or a service account that ends too; a count that includes what had
/// expired; a session with no record of its end.
#[tokio::test]
async fn everybodys_sessions_and_tokens_end_and_nothing_else_does() {
    let Some((tdb, db)) = world().await else {
        return;
    };
    let end = |only, dry_run, at| {
        let db = db.clone();
        async move {
            let event = |_: &EveryonesAccessEnded| {
                event("access.operator_ended", None, at, serde_json::json!({}))
            };
            let end = EndEveryonesAccess {
                only,
                by: "operator:end-access",
                at,
                dry_run,
                event: &event,
            };
            let ended = db.end_everyones_access(&end).await.unwrap();
            [
                ended.sessions,
                ended.api_tokens,
                ended.service_account_tokens,
                ended.connected_apps,
            ]
        }
    };
    let before = text(&tdb.pool, LEFT).await;
    assert_eq!(end(None, true, 100).await, [3, 3, 1, 1]);
    assert_eq!(text(&tdb.pool, LEFT).await, before);
    assert_eq!(text(&tdb.pool, EVENTS).await, "");

    let tokens = Some(AccessKind::ApiTokens);
    assert_eq!(end(tokens, false, 100).await, [0, 3, 0, 0]);
    let mut others = before;
    for token in ["token:agent ", "token:bobs ", "token:hers "] {
        others = others.replace(token, "");
    }
    assert_eq!(text(&tdb.pool, LEFT).await, others);
    assert_eq!(end(None, false, 200).await, [3, 0, 1, 1]);
    // `token:ended` and the session at 10 had expired.
    let left = "all-orgs:ada bot-role:bot passkey:ada passkey:bob revoked:ada@closed \
                role:ada@acme role:ada@globex role:bob@acme role:github:ada@acme session:ada \
                token:ended window:ada window:bob";
    assert_eq!(text(&tdb.pool, LEFT).await, left);
    assert_eq!(
        text(&tdb.pool, EVENTS).await,
        "access.operator_ended@- access.operator_ended@-"
    );
    let logged = "SELECT string_agg(principal_id || ' by ' || ended_by, ', ' ORDER BY seq)
                    FROM sign_ins WHERE kind = 'ended' AND at = 200";
    let by = "operator:end-access";
    assert_eq!(
        text(&tdb.pool, logged).await,
        format!("ada by {by}, old by {by}, bob by {by}")
    );
    tdb.cleanup().await;
}

/// Ada approved and signed in under `old` before she linked it to her account.
/// Kills: a removal that marks her and not `old`, whose approvals then go on
/// counting; one that lists her twice; and a restore that leaves `old` removed.
#[tokio::test]
async fn a_removal_and_a_restore_reach_the_accounts_folded_into_a_person() {
    let Some((tdb, db)) = world().await else {
        return;
    };
    let marked = || async {
        let ids = ["ada".to_string(), "old".to_string(), "bob".to_string()];
        let mut found = Vec::new();
        for p in db.lookup_many(&ids).await.unwrap() {
            if p.removed_at.is_some() {
                found.push(p.id);
            }
        }
        found.sort();
        found
    };
    remove(&db, 100).await;
    assert_eq!(marked().await, ["ada", "old"]);
    let listed = db.removed_people().await.unwrap();
    assert_eq!(listed.len(), 1, "{listed:?}");
    assert_eq!((listed[0].id.as_str(), listed[0].removed_at), ("ada", 100));
    let as_old = SessionStore::put(&*db, &session("s9", "old"), SignInVia::default()).await;
    assert!(
        matches!(as_old, Err(IdentityError::AccessRemoved)),
        "{as_old:?}"
    );

    let restored = |ended: &AccessEnded| event("person.restored", None, 200, ended.detail());
    let change = AccessChange {
        principal: "ada",
        by: "root",
        at: 200,
        event: &restored,
    };
    assert!(db.restore_access(&change).await.unwrap().is_some());
    assert!(marked().await.is_empty());
    tdb.cleanup().await;
}

/// Somebody else holds ada's row for longer than a removal waits.
/// Kills: a removal that waits for ever, or that answers as if the database
/// were broken; and one that leaves her half removed.
#[tokio::test]
async fn a_removal_that_waits_too_long_changes_nothing_and_says_busy() {
    let Some((tdb, db)) = world().await else {
        return;
    };
    let before = text(&tdb.pool, LEFT).await;
    let mut holder = tdb.pool.begin().await.unwrap();
    sqlx::query("SELECT 1 FROM principals WHERE id = 'ada' FOR UPDATE")
        .execute(&mut *holder)
        .await
        .unwrap();
    let hasty =
        PostgresDb::with_pool(tdb.pool.clone()).with_person_lock_wait(Duration::from_millis(50));
    let tried = removal(&hasty, 100).await;
    assert!(matches!(tried, Err(IdentityError::Busy)), "{tried:?}");
    holder.rollback().await.unwrap();
    assert_eq!(text(&tdb.pool, LEFT).await, before);
    assert!(db.removed_people().await.unwrap().is_empty());
    tdb.cleanup().await;
}

/// A server from before this version, still running during an upgrade, writes
/// a session and a token for the removed ada without looking at the mark.
/// Kills: a lookup that lets either in; a second removal that does not end
/// them; and a restore that brings them to life.
#[tokio::test]
async fn what_an_older_server_writes_for_a_removed_person_does_not_work() {
    let Some((tdb, db)) = world().await else {
        return;
    };
    remove(&db, 100).await;
    let older = || {
        let sql = format!(
            "INSERT INTO sessions (id, principal, expires_at, login_kind) VALUES
                 ('{}', '{{\"subject\": \"ada\", \"handle\": \"\", \"roles\": []}}', 9000, 'browser');
             INSERT INTO api_tokens (id, token_hash, name, owner_subject, scope_org, role,
                                     expires_at, created_by, created_at)
                 VALUES (gen_random_uuid(), gen_random_uuid(), 'late', 'ada', 'acme', 'member',
                         9000, 'ada', 0)",
            session_id_hash("late")
        );
        let pool = tdb.pool.clone();
        async move { sqlx::raw_sql(&sql).execute(&pool).await.unwrap() }
    };
    let late = "SELECT id FROM api_tokens WHERE name = 'late' AND revoked_at IS NULL";
    older().await;
    assert_eq!(db.get("late").await.unwrap(), None);
    // What a plugin's page asks with.
    let by_hash = db.binding_by_id_hash(&session_id_hash("late")).await;
    assert!(by_hash.unwrap().is_none());
    let id = text(&tdb.pool, late).await;
    assert_eq!(db.by_id(&id).await.unwrap(), None);

    let again = remove(&db, 200).await;
    assert_eq!((again.sessions, again.tokens), (1, 1));

    older().await;
    let restored = |ended: &AccessEnded| event("person.restored", None, 300, ended.detail());
    let change = AccessChange {
        principal: "ada",
        by: "root",
        at: 300,
        event: &restored,
    };
    let ended = db
        .restore_access(&change)
        .await
        .unwrap()
        .expect("she was removed");
    assert_eq!((ended.sessions, ended.tokens), (1, 1));
    assert_eq!(db.get("late").await.unwrap(), None);
    assert!(db.restore_access(&change).await.unwrap().is_none());
    // She signs in again, with nothing.
    SessionStore::put(&*db, &session("new", "ada"), SignInVia::default())
        .await
        .unwrap();
    assert!(db.get("new").await.unwrap().is_some());
    assert!(db.access_held("ada", 300).await.unwrap().roles.is_empty());
    tdb.cleanup().await;
}

fn session(id: &str, who: &str) -> Session {
    Session {
        id: id.into(),
        principal: Principal::unpinned(who, None, vec![]),
        expires_at: 9_000,
        csrf_hash: String::new(),
        created_at: 50,
        login_kind: LoginKind::Browser,
    }
}

fn token(id: &str, owner: &str, by: &str) -> PrincipalToken {
    PrincipalToken {
        id: id.into(),
        name: "CI".into(),
        owner_subject: owner.into(),
        scope: Scope::Org("acme".into()),
        role: Role::Member,
        expires_at: 9_000,
        created_by: by.into(),
        created_at: 50,
        last_used_at: None,
        use_count: 0,
        revoked_at: None,
        kind: PrincipalTokenKind::Issued,
        operations: None,
        audience: None,
        oauth_client: None,
    }
}

/// Kills: a credential or a role written for somebody who was removed: by a
/// sign-in that was under way, a mint, a consent, the code and the refresh of a
/// connected app, a passkey, an admin's grant, an all-orgs grant, a token of a
/// service account they make, and an account somebody links to take theirs
/// over.
#[tokio::test]
async fn nothing_is_written_for_a_removed_person() {
    let Some((tdb, db)) = world().await else {
        return;
    };
    remove(&db, 100).await;
    let before = text(&tdb.pool, LEFT).await;

    let code = OAuthAuthorizationCode {
        org: "acme".into(),
        installation_id: "1".into(),
        endpoint_path: None,
        resource: "r".into(),
        client_id: "c".into(),
        client_host: "app.example.com".into(),
        redirect_uri: "u".into(),
        code_challenge: "x".into(),
        principal_subject: "ada".into(),
        operations: vec!["run.read".into()],
        role: Role::Member,
        created_at: 50,
        expires_at: 9_000,
        grant_id: "g3".into(),
    };
    let grant = OAuthGrant {
        id: "g3".into(),
        org: "acme".into(),
        installation_id: "1".into(),
        endpoint_path: None,
        resource: "r".into(),
        client_id: "c".into(),
        client_host: "app.example.com".into(),
        principal_subject: "ada".into(),
        operations: vec!["run.read".into()],
        role: Role::Member,
        created_at: 50,
        last_used_at: 50,
        expires_at: 9_000,
        generation: 0,
        rotated_at: None,
        access_token_id: None,
        retried: false,
        revoked_at: None,
        revoked_reason: None,
        loopback_redirect: Some(false),
    };
    let passkey = Passkey {
        id: "pk-new".into(),
        principal: "ada".into(),
        credential_id: b"c3".to_vec(),
        public_key_cose: vec![1],
        alg: -7,
        sign_count: 0,
        label: "New".into(),
        transports: vec![],
        aaguid: None,
        backup_eligible: false,
        backup_state: false,
        created_at: 50,
        created_session_hash: "s".into(),
        last_used_at: None,
        clone_suspected_at: None,
        user_handle: None,
    };
    let all_orgs = AllOrgsRole {
        subject: "ada".into(),
        role: Role::Viewer,
        granted_by: "root".into(),
        granted_at: 50,
    };
    let role = RoleChange {
        subject: "ada".into(),
        scope: Scope::Org("acme".into()),
        to: Some(Role::Member),
        by: RoleChanger {
            subject: "root".into(),
            global: Some(Role::Owner),
            ceiling: None,
            caller: "session".into(),
        },
        at: 50,
    };
    let app_token = PrincipalToken {
        kind: PrincipalTokenKind::Oauth,
        ..token("t3", "ada", "ada")
    };
    let other = ProviderIdentity {
        provider: "forgejo".into(),
        external_id: "99".into(),
        handle: "ada".into(),
        email: None,
        email_verified: false,
        display_name: None,
    };
    for (what, done) in [
        (
            "a session",
            SessionStore::put(&*db, &session("s9", "ada"), SignInVia::default()).await,
        ),
        (
            "a token",
            ApiTokenStore::put(&*db, &token("t1", "ada", "ada"), "n1").await,
        ),
        (
            "a token she makes for the service account",
            ApiTokenStore::put(&*db, &token("t2", "bot", "ada"), "n2").await,
        ),
        (
            "an app's code",
            db.put_authorization_code(&code, "code3").await,
        ),
        (
            "a connected app",
            db.put_oauth_grant(&grant).await.map(|_| ()),
        ),
        (
            "an app's token",
            db.put_oauth_access_token(&app_token, "n3", "g1").await,
        ),
        ("a passkey", PasskeyStore::insert(&*db, &passkey).await),
        (
            "a role on all orgs",
            db.grant_all_orgs_role(&all_orgs).await.map(|_| ()),
        ),
        ("a role", db.change_role(&role).await.map(|_| ())),
        (
            "an account",
            db.link("ada", &other, 50, &FoldedPasskey::Unproven)
                .await
                .map(|_| ()),
        ),
    ] {
        assert!(
            matches!(done, Err(IdentityError::AccessRemoved)),
            "{what}: {done:?}"
        );
    }
    // Ada's GitHub account is not for bob to take over.
    let hers = ProviderIdentity {
        provider: "github".into(),
        external_id: "11".into(),
        ..other
    };
    sqlx::query("DELETE FROM principal_identities WHERE principal_id = 'bob'")
        .execute(&tdb.pool)
        .await
        .unwrap();
    let taken = db.link("bob", &hers, 50, &FoldedPasskey::Unproven).await;
    assert!(
        matches!(taken, Err(IdentityError::Conflict(_))),
        "{taken:?}"
    );
    // An import goes on without her.
    let seeds = [
        ("ada".to_string(), Role::Member),
        ("bob".to_string(), Role::Member),
    ];
    db.import_seeds(&Scope::Org("globex".into()), "github", &seeds, false)
        .await
        .unwrap();
    assert_eq!(
        text(&tdb.pool, LEFT).await,
        before.replace("role:bob@acme", "role:bob@acme role:bob@globex")
    );
    tdb.cleanup().await;
}

/// The three writes that race a removal. Each is the real call.
#[derive(Clone, Copy, Debug)]
enum Race {
    SignIn,
    Mint,
    Import,
}

const RACES: [Race; 3] = [Race::SignIn, Race::Mint, Race::Import];

impl Race {
    async fn run(self, db: Arc<PostgresDb>) -> Result<(), IdentityError> {
        match self {
            Race::SignIn => {
                SessionStore::put(&*db, &session("race", "ada"), SignInVia::default()).await
            }
            Race::Mint => ApiTokenStore::put(&*db, &token("race", "ada", "ada"), "race").await,
            Race::Import => db
                .import_seeds(
                    &Scope::Org("initech".into()),
                    "github",
                    &[("ada".to_string(), Role::Member)],
                    false,
                )
                .await
                .map(|_| ()),
        }
    }

    /// A row with the key the write is about to use, to hold the write after it
    /// has looked at the person.
    fn same_key(self) -> String {
        match self {
            Race::SignIn => format!(
                "INSERT INTO sessions (id, principal, expires_at) VALUES ('{}', '{{}}', 0)",
                session_id_hash("race")
            ),
            Race::Mint => "INSERT INTO api_tokens (id, token_hash, name, owner_subject, scope_org,
                               role, expires_at, created_by, created_at)
                           VALUES ('other', 'race', '', '', '', 'viewer', 0, '', 0)"
                .into(),
            Race::Import => {
                "INSERT INTO rbac_bindings (subject, org) VALUES ('ada', 'initech')".into()
            }
        }
    }
}

/// A removal has marked ada and is not committed when a sign-in, a mint or an
/// import comes: it waits, and then finds her removed.
/// Kills: a write that reads the mark of before the removal and commits after
/// it, a live session or token of somebody who is out.
#[tokio::test]
async fn a_write_during_a_removal_waits_and_gives_nothing() {
    for race in RACES {
        let Some((tdb, db)) = world().await else {
            return;
        };
        // The removal ends her passkeys last, so this holds it there.
        let mut holder = tdb.pool.begin().await.unwrap();
        sqlx::query("SELECT 1 FROM passkeys WHERE id = 'pk-ada' FOR UPDATE")
            .execute(&mut *holder)
            .await
            .unwrap();
        let removal = tokio::spawn({
            let db = db.clone();
            async move { remove(&db, 100).await }
        });
        wait_until_blocked(&tdb.pool, "DELETE FROM passkeys%").await;
        let write = tokio::spawn(race.run(db.clone()));
        wait_until_blocked(&tdb.pool, "SELECT %FROM principals%FOR SHARE").await;
        holder.rollback().await.unwrap();

        removal.await.unwrap();
        let written = write.await.unwrap();
        match race {
            Race::Import => written.unwrap(),
            _ => assert!(
                matches!(written, Err(IdentityError::AccessRemoved)),
                "{race:?}: {written:?}"
            ),
        }
        let left = text(&tdb.pool, LEFT).await;
        assert_eq!(left.matches(":ada").count(), 1, "{race:?}: {left}");
        assert!(left.contains("revoked:ada@closed"), "{race:?}: {left}");
        assert!(!left.contains("token:race"), "{race:?}: {left}");
        tdb.cleanup().await;
    }
}

/// The write has looked at ada and not committed when the removal comes: the
/// removal waits for it, and takes what it wrote.
/// Kills: a removal that does not wait, so that what was written a moment
/// before it lives on.
#[tokio::test]
async fn a_removal_during_a_write_waits_and_takes_what_it_wrote() {
    for race in RACES {
        let Some((tdb, db)) = world().await else {
            return;
        };
        let mut holder = tdb.pool.begin().await.unwrap();
        sqlx::raw_sql(&race.same_key())
            .execute(&mut *holder)
            .await
            .unwrap();
        let write = tokio::spawn(race.run(db.clone()));
        wait_until_blocked(&tdb.pool, "INSERT INTO%").await;
        let removal = tokio::spawn({
            let db = db.clone();
            async move { remove(&db, 100).await }
        });
        wait_until_blocked(&tdb.pool, "SELECT 1 FROM principals%FOR UPDATE").await;
        holder.rollback().await.unwrap();

        write
            .await
            .unwrap()
            .unwrap_or_else(|e| panic!("{race:?}: {e}"));
        let ended = removal.await.unwrap();
        // One more than what she had.
        let more = match race {
            Race::SignIn => (3, 3, 3),
            Race::Mint => (2, 4, 3),
            Race::Import => (2, 3, 4),
        };
        assert_eq!(
            (ended.sessions, ended.tokens, ended.roles),
            more,
            "{race:?}"
        );
        let left = text(&tdb.pool, LEFT).await;
        assert_eq!(left.matches(":ada").count(), 1, "{race:?}: {left}");
        tdb.cleanup().await;
    }
}

/// An admin gives ada a role at the moment she is removed: the two take the
/// org's lock and hers in one order, so neither fails, and she holds nothing.
/// Kills: a deadlock between the two, which ends one of them with an error.
#[tokio::test]
async fn a_grant_and_a_removal_at_once_both_end() {
    let Some((tdb, db)) = world().await else {
        return;
    };
    let mut holder = tdb.pool.begin().await.unwrap();
    sqlx::query("SELECT 1 FROM principals WHERE id = 'ada' FOR UPDATE")
        .execute(&mut *holder)
        .await
        .unwrap();
    let granted = tokio::spawn({
        let db = db.clone();
        async move {
            let binding = Binding {
                subject: "ada".into(),
                scope: Scope::Project {
                    org: "acme".into(),
                    name: "api".into(),
                },
                role: Role::Admin,
            };
            scarab_testkit::SeedRoles::grant(&*db, &binding, BindingOrigin::Native).await
        }
    });
    wait_until_blocked(&tdb.pool, "SELECT removed_at%FOR SHARE").await;
    let removal = tokio::spawn({
        let db = db.clone();
        async move { remove(&db, 100).await }
    });
    wait_until_blocked(&tdb.pool, "%pg_advisory%").await;
    holder.rollback().await.unwrap();
    granted.await.unwrap().expect("the grant came first");
    removal.await.unwrap();
    let left = text(&tdb.pool, LEFT).await;
    assert_eq!(left.matches(":ada").count(), 1, "{left}");
    tdb.cleanup().await;
}
