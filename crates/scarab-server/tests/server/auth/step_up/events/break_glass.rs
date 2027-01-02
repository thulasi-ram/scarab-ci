//! The operator break-glass and the operator grant.

use axum::http::StatusCode;
use serde_json::{json, Value};

use crate::common::{fresh_db, fresh_pg};
use scarab_db_postgres::{BindingRow, PostgresDb};
use scarab_identity::{
    Binding, BindingOrigin, IdentityStore, OrgSecurityEventLog, PasskeyStore, ProviderIdentity,
    RbacStore, Role, Scope, SecurityEventFilter, StepUpStore,
};
use scarab_server::step_up::admin::end_access::end_access;
use scarab_server::step_up::admin::{
    grant_role, reset_passkeys, OperatorGrant, OperatorInfo, NO_PRINCIPAL,
};
use scarab_testkit::SeedRoles;

use crate::step_up_harness::*;

use crate::auth::step_up::events::resets::session_hash;
use crate::auth::step_up::events::{kinds, member};

// ---------------------------------------------------------------------------
// The operator break-glass
// ---------------------------------------------------------------------------

/// `scarab-server admin reset-passkeys`: removes every passkey of the
/// principal and its standing step-ups, records `passkey.break_glass_reset`
/// (Org-less, caller `operator:break-glass`, host, user and reason) — and
/// refuses a database whose schema predates the event log, without
/// migrating it.
#[tokio::test]
async fn the_break_glass_resets_and_is_recorded() {
    let Some((tdb, pg)) = fresh_pg().await else {
        return;
    };
    let h = harness_on(Backend::Pg(pg.clone()), |st| st);
    // amy is a Principal (she signed in once).
    crate::common::seed_principal(&pg, "github", "1", "amy").await;
    let (amy, mut soft) = member(&h, "amy", "acme", Role::Owner).await;
    h.open_window(&amy, &mut soft).await;

    let operator = OperatorInfo {
        host: "ops-1".into(),
        os_user: "root".into(),
    };
    let now = h.now().await;
    let done = reset_passkeys(&pg, "amy", Some("lost laptop"), &operator, now)
        .await
        .unwrap();
    assert_eq!((done.subject.as_str(), done.removed), ("amy", 1));
    assert_eq!(done.windows_revoked, 1);
    assert!(PasskeyStore::list(pg.as_ref(), "amy")
        .await
        .unwrap()
        .is_empty());
    assert!(
        !StepUpStore::has_window(pg.as_ref(), &session_hash(&amy.id), "amy", now)
            .await
            .unwrap()
    );

    let events = OrgSecurityEventLog::list(
        pg.as_ref(),
        &SecurityEventFilter {
            kinds: vec!["passkey.break_glass_reset".into()],
            limit: 10,
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert_eq!(events.len(), 1);
    let e = &events[0];
    assert_eq!(e.subject, "amy");
    assert_eq!(e.org, None);
    assert_eq!(e.caller, "operator:break-glass");
    assert_eq!(e.detail["host"], "ops-1");
    assert_eq!(e.detail["os_user"], "root");
    assert_eq!(e.detail["reason"], "lost laptop");
    assert_eq!(e.detail["removed"], 1);
    // amy's admins see it in acme's log (she is a member).
    let (st, acme) = {
        let s = h.browser_session(scoped("amy")).await;
        h.cookie(
            "GET",
            "/v1/orgs/acme/security/events?kind=passkey.break_glass_reset",
            None,
            &s,
        )
        .await
    };
    assert_eq!(st, StatusCode::OK, "{acme}");
    assert_eq!(kinds(&acme), vec!["passkey.break_glass_reset"]);

    // No such principal.
    let err = reset_passkeys(&pg, "nobody", None, &operator, now)
        .await
        .unwrap_err();
    assert!(err.contains("no principal"), "{err}");

    // A schema older than the event log: refused, and NOT migrated.
    sqlx::query("DELETE FROM _sqlx_migrations WHERE version >= 62")
        .execute(&tdb.pool)
        .await
        .unwrap();
    let err = reset_passkeys(&pg, "amy", None, &operator, now)
        .await
        .unwrap_err();
    assert!(err.contains("never migrates"), "{err}");
    assert!(
        pg.schema_version().await.unwrap().unwrap() < 62,
        "untouched"
    );
    tdb.cleanup().await;
}

/// `scarab-server admin grant`: seeds a native binding for a principal that
/// signed in once, records `binding.operator_grant` in the Org's log (caller
/// `operator:grant`, host, user, reason, previous role), does nothing and
/// records nothing when the role is already held, and refuses an id no
/// Principal holds with a message a script can recognise.
#[tokio::test]
async fn the_operator_grant_is_idempotent_and_recorded() {
    let Some((tdb, pg)) = fresh_pg().await else {
        return;
    };
    crate::common::seed_principal(&pg, "github", "7", "github:alice").await;
    let operator = OperatorInfo {
        host: "laptop".into(),
        os_user: "ops".into(),
    };
    let acme = Scope::Org("acme".into());
    let grants = || async {
        OrgSecurityEventLog::list(
            pg.as_ref(),
            &SecurityEventFilter {
                kinds: vec!["binding.operator_grant".into()],
                limit: 10,
                ..Default::default()
            },
        )
        .await
        .unwrap()
    };

    // Nobody signed in as bob: refused, nothing bound, nothing recorded.
    let err = grant_role(
        &pg,
        "acme",
        "github:bob",
        "member",
        false,
        None,
        &operator,
        T0,
    )
    .await
    .unwrap_err();
    assert!(err.starts_with(NO_PRINCIPAL), "{err}");
    assert!(err.contains("sign in"), "{err}");
    assert_eq!(
        RbacStore::role_of(pg.as_ref(), "github:bob", &acme)
            .await
            .unwrap(),
        None
    );
    // An unknown role is refused before anything is read.
    let err = grant_role(
        &pg,
        "acme",
        "github:alice",
        "root",
        false,
        None,
        &operator,
        T0,
    )
    .await
    .unwrap_err();
    assert!(err.contains("unknown role"), "{err}");
    assert!(grants().await.is_empty());

    // The first grant binds and records.
    let done = grant_role(
        &pg,
        "acme",
        "github:alice",
        "member",
        false,
        Some("staging seed"),
        &operator,
        T0,
    )
    .await
    .unwrap();
    assert_eq!(
        done,
        OperatorGrant::Granted {
            subject: "github:alice".into(),
            previous: None
        }
    );
    assert_eq!(
        RbacStore::role_of(pg.as_ref(), "github:alice", &acme)
            .await
            .unwrap(),
        Some(Role::Member)
    );
    let events = grants().await;
    assert_eq!(events.len(), 1);
    let e = &events[0];
    assert_eq!(e.org.as_deref(), Some("acme"));
    assert_eq!(e.subject, "github:alice");
    assert_eq!(e.caller, "operator:grant");
    assert_eq!(e.detail["role"], "member");
    assert_eq!(e.detail["previous"], Value::Null);
    assert_eq!(e.detail["reason"], "staging seed");
    assert_eq!(e.detail["host"], "laptop");
    assert_eq!(e.detail["os_user"], "ops");

    // Again: unchanged, and not recorded a second time.
    let again = grant_role(
        &pg,
        "acme",
        "github:alice",
        "member",
        false,
        None,
        &operator,
        T0,
    )
    .await
    .unwrap();
    assert_eq!(
        again,
        OperatorGrant::Unchanged {
            subject: "github:alice".into()
        }
    );
    assert_eq!(grants().await.len(), 1);

    // A different role replaces it, and says what it replaced.
    let up = grant_role(
        &pg,
        "acme",
        "github:alice",
        "admin",
        false,
        None,
        &operator,
        T0,
    )
    .await
    .unwrap();
    assert_eq!(
        up,
        OperatorGrant::Granted {
            subject: "github:alice".into(),
            previous: Some(BindingRow {
                project: String::new(),
                role: Some("member".into()),
                origin: "native".into(),
            })
        }
    );
    assert_eq!(
        RbacStore::role_of(pg.as_ref(), "github:alice", &acme)
            .await
            .unwrap(),
        Some(Role::Admin)
    );
    let events = grants().await;
    assert_eq!(events.len(), 2);
    assert_eq!(events[0].detail["previous"], "member", "newest first");

    // Without --if-absent the role is set exactly: an admin is lowered.
    let down = grant_role(
        &pg,
        "acme",
        "github:alice",
        "member",
        false,
        None,
        &operator,
        T0,
    )
    .await
    .unwrap();
    assert!(matches!(down, OperatorGrant::Granted { .. }), "{down:?}");
    assert_eq!(
        RbacStore::role_of(pg.as_ref(), "github:alice", &acme)
            .await
            .unwrap(),
        Some(Role::Member)
    );
    tdb.cleanup().await;
}

/// `login` signed in once through the `github` provider: a Principal with
/// handle `github:<login>` exists. Returns its (random) id.
async fn signed_in(pg: &PostgresDb, login: &str, external_id: &str) -> String {
    IdentityStore::sign_in(
        pg,
        &ProviderIdentity {
            provider: "github".into(),
            external_id: external_id.into(),
            handle: login.into(),
            email: None,
            email_verified: false,
            display_name: None,
        },
        &format!("github:{login}"),
        scarab_identity::Placeholder::Never,
        T0,
    )
    .await
    .unwrap()
    .id
}

fn operator() -> OperatorInfo {
    OperatorInfo {
        host: "laptop".into(),
        os_user: "ops".into(),
    }
}

async fn operator_grants(pg: &PostgresDb) -> usize {
    OrgSecurityEventLog::list(
        pg,
        &SecurityEventFilter {
            kinds: vec!["binding.operator_grant".into()],
            limit: 50,
            ..Default::default()
        },
    )
    .await
    .unwrap()
    .len()
}

/// `--if-absent` (what deploy/kind/seed.sh runs on every `just stack up
/// dogfood`): it writes only when the principal has no binding row in the
/// Org, so an Owner who promoted someone, revoked them, or bound them to one
/// Project keeps that change. Nothing is written or recorded in those cases.
#[tokio::test]
async fn the_if_absent_grant_leaves_existing_bindings_alone() {
    let Some((tdb, pg)) = fresh_pg().await else {
        return;
    };
    let op = operator();
    let acme = Scope::Org("acme".into());
    let alice = signed_in(&pg, "alice", "7").await;
    let bob = signed_in(&pg, "bob", "8").await;
    let carol = signed_in(&pg, "carol", "9").await;

    // Absent: written and recorded.
    let first = grant_role(&pg, "acme", &alice, "member", true, None, &op, T0)
        .await
        .unwrap();
    assert_eq!(
        first,
        OperatorGrant::Granted {
            subject: "github:alice".into(),
            previous: None
        }
    );
    assert_eq!(operator_grants(&pg).await, 1);

    // The Owner promotes alice in the UI; the seed runs again.
    SeedRoles::grant(
        pg.as_ref(),
        &Binding {
            subject: alice.clone(),
            scope: acme.clone(),
            role: Role::Admin,
        },
        BindingOrigin::Native,
    )
    .await
    .unwrap();
    let again = grant_role(&pg, "acme", &alice, "member", true, None, &op, T0)
        .await
        .unwrap();
    assert!(
        matches!(&again, OperatorGrant::Exists { rows, .. }
            if rows.len() == 1 && rows[0].role.as_deref() == Some("admin")),
        "{again:?}"
    );
    assert_eq!(
        RbacStore::role_of(pg.as_ref(), &alice, &acme)
            .await
            .unwrap(),
        Some(Role::Admin),
        "the promotion stays"
    );

    // The Owner removed bob: a revoked row. The seed does not restore him.
    SeedRoles::revoke(pg.as_ref(), &bob, &acme).await.unwrap();
    let revoked = grant_role(&pg, "acme", &bob, "member", true, None, &op, T0)
        .await
        .unwrap();
    assert!(
        matches!(&revoked, OperatorGrant::Exists { rows, .. }
            if rows.len() == 1 && rows[0].role.is_none()),
        "{revoked:?}"
    );
    assert_eq!(
        RbacStore::role_of(pg.as_ref(), &bob, &acme).await.unwrap(),
        None
    );

    // carol holds a role in one Project only: that is a binding in the Org.
    SeedRoles::grant(
        pg.as_ref(),
        &Binding {
            subject: carol.clone(),
            scope: Scope::Project {
                org: "acme".into(),
                name: "web".into(),
            },
            role: Role::Viewer,
        },
        BindingOrigin::Native,
    )
    .await
    .unwrap();
    let project = grant_role(&pg, "acme", &carol, "member", true, None, &op, T0)
        .await
        .unwrap();
    assert!(
        matches!(&project, OperatorGrant::Exists { rows, .. }
            if rows.len() == 1 && rows[0].project == "web"),
        "{project:?}"
    );
    assert_eq!(
        RbacStore::role_of(pg.as_ref(), &carol, &acme)
            .await
            .unwrap(),
        None
    );

    assert_eq!(
        operator_grants(&pg).await,
        1,
        "nothing recorded after the first"
    );
    tdb.cleanup().await;
}

/// A role a forge import gave (origin `import`). A plain grant of the same
/// role makes it a native binding and records it, rather than reporting
/// "unchanged": an import row is the forge sync's to change, so the operator
/// would otherwise lose the role on the next sync. `--if-absent` leaves it as
/// it is, like any other row.
#[tokio::test]
async fn a_grant_over_an_imported_role_makes_it_native() {
    let Some((tdb, pg)) = fresh_pg().await else {
        return;
    };
    let op = operator();
    let dave = signed_in(&pg, "dave", "10").await;
    scarab_testkit::serve_org(pg.as_ref(), "acme").await;
    SeedRoles::grant(
        pg.as_ref(),
        &Binding {
            subject: dave.clone(),
            scope: Scope::Org("acme".into()),
            role: Role::Member,
        },
        BindingOrigin::Import,
    )
    .await
    .unwrap();
    let imported = BindingRow {
        project: String::new(),
        role: Some("member".into()),
        origin: "import".into(),
    };

    let seeded = grant_role(&pg, "acme", &dave, "member", true, None, &op, T0)
        .await
        .unwrap();
    assert_eq!(
        seeded,
        OperatorGrant::Exists {
            subject: "github:dave".into(),
            rows: vec![imported.clone()]
        }
    );
    assert_eq!(operator_grants(&pg).await, 0);

    let granted = grant_role(&pg, "acme", &dave, "member", false, None, &op, T0)
        .await
        .unwrap();
    assert_eq!(
        granted,
        OperatorGrant::Granted {
            subject: "github:dave".into(),
            previous: Some(imported)
        }
    );
    assert_eq!(
        pg.binding_rows(&dave, "acme").await.unwrap(),
        vec![BindingRow {
            project: String::new(),
            role: Some("member".into()),
            origin: "native".into(),
        }]
    );
    assert_eq!(operator_grants(&pg).await, 1);
    // Now native at that role: unchanged.
    let again = grant_role(&pg, "acme", &dave, "member", false, None, &op, T0)
        .await
        .unwrap();
    assert_eq!(
        again,
        OperatorGrant::Unchanged {
            subject: "github:dave".into()
        }
    );
    tdb.cleanup().await;
}

/// The event, the org and the binding are one transaction: when the binding
/// write fails, the log does not show a grant that was not made.
#[tokio::test]
async fn a_failed_operator_grant_records_nothing() {
    let Some((tdb, pg)) = fresh_pg().await else {
        return;
    };
    let alice = signed_in(&pg, "alice", "7").await;
    sqlx::query(
        "CREATE FUNCTION refuse_binding() RETURNS trigger LANGUAGE plpgsql AS
         $$ BEGIN RAISE EXCEPTION 'refused by the test'; END $$",
    )
    .execute(&tdb.pool)
    .await
    .unwrap();
    sqlx::query(
        "CREATE TRIGGER refuse_binding BEFORE INSERT ON rbac_bindings
         FOR EACH ROW EXECUTE FUNCTION refuse_binding()",
    )
    .execute(&tdb.pool)
    .await
    .unwrap();

    let err = grant_role(&pg, "acme", &alice, "member", false, None, &operator(), T0)
        .await
        .unwrap_err();
    assert!(err.contains("refused by the test"), "{err}");
    assert!(err.contains("nothing was granted or recorded"), "{err}");
    assert_eq!(
        operator_grants(&pg).await,
        0,
        "the event rolled back with the binding"
    );
    let orgs: i64 = sqlx::query_scalar("SELECT count(*) FROM orgs WHERE name = 'acme'")
        .fetch_one(&tdb.pool)
        .await
        .unwrap();
    assert_eq!(orgs, 0, "the org rolled back too");
    tdb.cleanup().await;
}

/// `scarab-server admin grant` exits 3 for a principal that never signed in
/// (deploy/kind/seed.sh reads that as "ask them to sign in"), 0 for a grant
/// and for an `--if-absent` that found a binding, and 1 for other refusals.
#[tokio::test]
async fn the_grant_command_exits_3_for_someone_who_never_signed_in() {
    let Some((tdb, pg)) = fresh_pg().await else {
        return;
    };
    let alice = signed_in(&pg, "alice", "7").await;
    let url = tdb.url();
    let run = |subject: &str, role: &str, extra: &[&str]| {
        let out = std::process::Command::new(env!("CARGO_BIN_EXE_scarab-server"))
            .env("SCARAB_DATABASE_URL", &url)
            .args(["admin", "grant", "--org", "acme", "--subject", subject])
            .args(["--role", role])
            .args(extra)
            .output()
            .expect("run scarab-server");
        (
            out.status.code(),
            String::from_utf8_lossy(&out.stdout).into_owned(),
            String::from_utf8_lossy(&out.stderr).into_owned(),
        )
    };

    let (code, _, stderr) = run("github:nobody", "member", &[]);
    assert_eq!(code, Some(3), "{stderr}");
    assert!(stderr.contains("sign in"), "{stderr}");

    let (code, _, stderr) = run(&alice, "root", &[]);
    assert_eq!(code, Some(1), "{stderr}");

    // Typed as people type it: the handle (ADR-0080).
    let (code, stdout, stderr) = run("github:alice", "member", &["--if-absent"]);
    assert_eq!(code, Some(0), "{stderr}");
    assert!(stdout.contains("now holds member"), "{stdout}");
    let (code, stdout, stderr) = run(&alice, "owner", &["--if-absent"]);
    assert_eq!(code, Some(0), "{stderr}");
    assert!(stdout.contains("member in acme (native)"), "{stdout}");
    assert_eq!(
        RbacStore::role_of(pg.as_ref(), &alice, &Scope::Org("acme".into()))
            .await
            .unwrap(),
        Some(Role::Member)
    );
    tdb.cleanup().await;
}

/// `scarab-server admin end-access`, as an operator runs it in the server's
/// Pod after a restore.
/// Kills: a command that ends something in a dry run, without a reason, or
/// without a record of who and why; one that does not say what it ended; and
/// one that starts on a database it does not fit.
#[tokio::test]
async fn end_access_says_what_it_ended_and_records_who_and_why() {
    let Some((tdb, pg)) = fresh_pg().await else {
        return;
    };
    let alice = signed_in(&pg, "alice", "7").await;
    let session = scarab_identity::Session {
        id: "s1".into(),
        principal: scarab_identity::Principal::unpinned(&alice, None, vec![]),
        // The command reads the database's clock.
        expires_at: i64::MAX,
        csrf_hash: String::new(),
        created_at: 1,
        login_kind: scarab_identity::LoginKind::Browser,
    };
    let via = scarab_identity::SignInVia::default();
    scarab_identity::SessionStore::put(pg.as_ref(), &session, via)
        .await
        .unwrap();
    let signed_in = || async {
        scarab_identity::SessionStore::get(pg.as_ref(), "s1")
            .await
            .unwrap()
            .is_some()
    };
    let url = tdb.url();
    let run = |args: &[&str]| {
        let out = std::process::Command::new(env!("CARGO_BIN_EXE_scarab-server"))
            .env("SCARAB_DATABASE_URL", &url)
            .env("HOSTNAME", "ops-1")
            .args(["admin", "end-access"])
            .args(args)
            .output()
            .expect("run scarab-server");
        let said = [out.stdout, out.stderr].concat();
        (
            out.status.code(),
            String::from_utf8_lossy(&said).into_owned(),
        )
    };
    let events = || async {
        let filter = SecurityEventFilter {
            kinds: vec!["access.operator_ended".into()],
            limit: 10,
            ..Default::default()
        };
        OrgSecurityEventLog::list(pg.as_ref(), &filter)
            .await
            .unwrap()
    };

    assert_eq!(run(&[]).0, Some(2), "no reason");
    assert_eq!(run(&["--reason", " "]).0, Some(1), "a blank reason");
    let (code, said) = run(&["--reason", "restored", "--dry-run"]);
    assert_eq!(code, Some(0), "{said}");
    assert!(said.contains("would end 1 session(s), 0 API"), "{said}");
    assert!(signed_in().await);

    let (code, said) = run(&["--reason", "restored"]);
    assert_eq!(code, Some(0), "{said}");
    assert!(said.contains("ended 1 session(s), 0 API"), "{said}");
    assert!(!signed_in().await);
    let recorded = events().await;
    assert_eq!(
        recorded.len(),
        1,
        "one look found nothing more: {recorded:?}"
    );
    let last = &recorded[0];
    assert_eq!(
        (last.org.as_deref(), last.caller.as_str()),
        (None, "operator:end-access")
    );
    for (field, want) in [
        ("reason", json!("restored")),
        ("host", json!("ops-1")),
        ("sessions", json!(1)),
    ] {
        assert_eq!(last.detail[field], want, "{last:?}");
    }

    sqlx::query("DELETE FROM _sqlx_migrations WHERE version >= 193")
        .execute(&tdb.pool)
        .await
        .unwrap();
    let (code, said) = run(&["--reason", "restored"]);
    assert_eq!(code, Some(1), "{said}");
    assert!(said.contains("never migrates"), "{said}");
    tdb.cleanup().await;
}

/// A server goes on while the command runs. One token is being stored when the
/// command starts; another is for a caller who was let in before the sessions
/// ended, and is stored once they have.
/// Kills: a command that takes no lock, and misses the first; one that looks
/// once, and misses the second; one that reports neither.
#[tokio::test]
async fn end_access_ends_what_a_running_server_mints_meanwhile() {
    let Some((tdb, pg)) = fresh_pg().await else {
        return;
    };
    let token = |id: &str| scarab_identity::ApiToken {
        id: id.into(),
        name: id.into(),
        owner_subject: "alice".into(),
        scope: Scope::Org("acme".into()),
        role: Role::Member,
        expires_at: i64::MAX,
        created_by: "alice".into(),
        created_at: 1,
        last_used_at: None,
        use_count: 0,
        revoked_at: None,
        kind: scarab_identity::PrincipalTokenKind::Issued,
        operations: None,
        audience: None,
        oauth_client: None,
    };
    let put = |id: &'static str| {
        let (pg, token) = (pg.clone(), token(id));
        async move { scarab_identity::ApiTokenStore::put(pg.as_ref(), &token, id).await }
    };
    let blocked = |query: &'static str| {
        let pool = tdb.pool.clone();
        async move {
            for _ in 0..200 {
                let waits: bool = sqlx::query_scalar(
                    "SELECT EXISTS (SELECT 1 FROM pg_stat_activity
                      WHERE datname = current_database() AND wait_event_type = 'Lock'
                        AND query LIKE $1)",
                )
                .bind(query)
                .fetch_one(&pool)
                .await
                .unwrap();
                if waits {
                    return;
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
            panic!("nothing like {query} waits for a lock");
        }
    };
    let alice = signed_in(&pg, "alice", "7").await;
    let session = scarab_identity::Session {
        id: "s1".into(),
        principal: scarab_identity::Principal::unpinned(&alice, None, vec![]),
        expires_at: i64::MAX,
        csrf_hash: String::new(),
        created_at: 1,
        login_kind: scarab_identity::LoginKind::Browser,
    };
    let via = scarab_identity::SignInVia::default();
    scarab_identity::SessionStore::put(pg.as_ref(), &session, via)
        .await
        .unwrap();

    // The command stops at this row, with its lock on the tables held.
    let mut row = tdb.pool.begin().await.unwrap();
    let held = sqlx::query("SELECT 1 FROM sessions FOR UPDATE")
        .fetch_all(&mut *row)
        .await
        .unwrap();
    assert_eq!(held.len(), 1, "the command has a row to wait for");
    put("held").await.unwrap();
    let mut storing = tdb.pool.begin().await.unwrap();
    sqlx::query(
        "INSERT INTO api_tokens (id, token_hash, name, owner_subject, scope_org, role, expires_at,
                                 created_by, created_at, kind)
         SELECT 'storing', 'storing', name, owner_subject, scope_org, role, expires_at, created_by,
                created_at, kind FROM api_tokens WHERE id = 'held'",
    )
    .execute(&mut *storing)
    .await
    .unwrap();

    let operator = OperatorInfo {
        host: "ops-1".into(),
        os_user: "root".into(),
    };
    let command = {
        let pg = pg.clone();
        tokio::spawn(async move { end_access(&pg, "restored, amy", false, &operator).await })
    };
    blocked("LOCK TABLE sessions%").await;
    storing.commit().await.unwrap();
    blocked("DELETE FROM sessions%").await;
    let late = tokio::spawn(put("late"));
    blocked("INSERT INTO api_tokens%").await;
    row.rollback().await.unwrap();

    late.await.unwrap().unwrap();
    let ended = command.await.unwrap().unwrap();
    assert_eq!((ended.first.sessions, ended.first.api_tokens), (1, 2));
    assert_eq!((ended.late.sessions, ended.late.api_tokens), (0, 1));
    let works: i64 = sqlx::query_scalar("SELECT count(*) FROM api_tokens WHERE revoked_at IS NULL")
        .fetch_one(&tdb.pool)
        .await
        .unwrap();
    assert_eq!(works, 0);
    let recorded: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM org_security_events WHERE kind = 'access.operator_ended'",
    )
    .fetch_one(&tdb.pool)
    .await
    .unwrap();
    assert_eq!(recorded, 2);
    tdb.cleanup().await;
}

/// A database never migrated at all is refused too.
#[tokio::test]
async fn the_break_glass_refuses_an_unmigrated_database() {
    let Some(tdb) = fresh_db().await else { return };
    let pg = PostgresDb::with_pool(tdb.pool.clone());
    let err = reset_passkeys(
        &pg,
        "amy",
        None,
        &OperatorInfo {
            host: "h".into(),
            os_user: "u".into(),
        },
        0,
    )
    .await
    .unwrap_err();
    assert!(err.contains("never been migrated"), "{err}");
    assert_eq!(pg.schema_version().await.unwrap(), None);
    tdb.cleanup().await;
}

/// A first passkey refused for a stale login is a refusal like any other:
/// recorded, with who and what for.
#[tokio::test]
async fn a_stale_login_s_enrollment_refusal_is_recorded() {
    let h = harness();
    let s = h.browser_session(scoped("bob")).await;
    h.clock.advance(6 * 60 * 1000);
    let (st, b) = h
        .cookie(
            "POST",
            "/v1/me/passkeys/registration/options",
            Some(json!({"label": "Laptop"})),
            &s,
        )
        .await;
    assert_eq!(st, StatusCode::FORBIDDEN, "{b}");
    assert_eq!(b["code"], "fresh_login_required");
    let refused = h.events("step_up.refused").await;
    assert_eq!(refused.len(), 1);
    assert_eq!(refused[0].subject, "bob");
    assert_eq!(refused[0].caller, "session:cookie");
    assert_eq!(refused[0].op.as_deref(), Some("passkey.add"));
    assert_eq!(refused[0].detail["reason"], "fresh login required");
}
