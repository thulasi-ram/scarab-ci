//! Shared test harness: provision an isolated, migrated Postgres database.
//!
//! Per ADR-0017 Postgres is a *real collaborator*. Tests run against a live
//! server given by `SCARAB_TEST_DATABASE_URL` and carve a throwaway database
//! each, so runs are isolated. When the variable is unset, `fresh_db` returns
//! `None` and the caller skips (loudly, on stderr) — keeping `cargo test`
//! green without Postgres. CI sets `SCARAB_TEST_REQUIRE_PG=1`, which turns
//! that skip into a panic so the suite can never silently lose its PG tests.

use std::sync::atomic::{AtomicU32, Ordering};

use sqlx::PgPool;

static COUNTER: AtomicU32 = AtomicU32::new(0);

/// A provisioned database plus the info needed to drop it.
pub struct TestDb {
    pub pool: PgPool,
    admin_url: String,
    dbname: String,
}

impl TestDb {
    /// The connection URL of this database, for a test that runs the
    /// `scarab-server` binary against it.
    pub fn url(&self) -> String {
        swap_db(&self.admin_url, &self.dbname)
    }

    /// Drop the throwaway database. Call at the end of a test.
    pub async fn cleanup(self) {
        self.pool.close().await;
        if let Ok(admin) = PgPool::connect(&self.admin_url).await {
            let _ = sqlx::query(&format!(
                "DROP DATABASE IF EXISTS {} WITH (FORCE)",
                self.dbname
            ))
            .execute(&admin)
            .await;
            admin.close().await;
        }
    }
}

/// The test server and the name of a new database on it, or `None` when no
/// test server is configured.
fn new_name() -> Option<(String, String)> {
    let Ok(admin_url) = std::env::var("SCARAB_TEST_DATABASE_URL") else {
        if std::env::var("SCARAB_TEST_REQUIRE_PG").is_ok_and(|v| v == "1") {
            panic!("PG-backed test skipped but SCARAB_TEST_REQUIRE_PG=1");
        }
        eprintln!(
            "SKIPPED (PG-backed test): set SCARAB_TEST_DATABASE_URL to run — `just test` wires it up"
        );
        return None;
    };
    let n = COUNTER.fetch_add(1, Ordering::SeqCst);
    let dbname = format!("scarab_srv_test_{}_{}", std::process::id(), n);
    Some((admin_url, dbname))
}

/// Provision an isolated, empty database, or `None` when no test server is
/// configured. For a test about the migrations themselves, or about a database
/// without them; any other starts from [`migrated_db`].
pub async fn fresh_db() -> Option<TestDb> {
    let (admin_url, dbname) = new_name()?;
    let admin = PgPool::connect(&admin_url).await.expect("connect admin db");
    sqlx::query(&format!("DROP DATABASE IF EXISTS {dbname} WITH (FORCE)"))
        .execute(&admin)
        .await
        .expect("drop stale test db");
    sqlx::query(&format!("CREATE DATABASE {dbname}"))
        .execute(&admin)
        .await
        .expect("create test db");
    admin.close().await;

    let url = swap_db(&admin_url, &dbname);
    let pool = PgPool::connect(&url).await.expect("connect test db");
    Some(TestDb {
        pool,
        admin_url,
        dbname,
    })
}

/// [`fresh_db`] with every migration applied, copied from a template
/// (`scarab_testkit::postgres`).
pub async fn migrated_db() -> Option<TestDb> {
    let (admin_url, dbname) = new_name()?;
    let pool = scarab_testkit::postgres::create_migrated(&admin_url, &dbname).await;
    Some(TestDb {
        pool,
        admin_url,
        dbname,
    })
}

/// [`migrated_db`], with a `PostgresDb` over its pool.
pub async fn fresh_pg() -> Option<(TestDb, std::sync::Arc<scarab_db_postgres::PostgresDb>)> {
    let tdb = migrated_db().await?;
    let pg = std::sync::Arc::new(scarab_db_postgres::PostgresDb::with_pool(tdb.pool.clone()));
    pg.migrate().await.unwrap();
    Some((tdb, pg))
}

/// A claimed Principal whose **id is its handle**, pinned to `(provider,
/// external_id)`: a later sign-in with that identity lands on it. For tests
/// that are about step-up, merges or grants rather than id minting, so they
/// can name people by readable strings. Production ids are random
/// (`p_` + 32 hex, ADR-0080); the store never relies on their shape beyond
/// [`scarab_identity::is_principal_id`].
pub async fn seed_principal(
    pg: &scarab_db_postgres::PostgresDb,
    provider: &str,
    external_id: &str,
    handle: &str,
) -> String {
    let pool = pg.pool_for_tests();
    sqlx::query(
        "INSERT INTO principals (id, handle, created_at, claimed_at) VALUES ($1, $1, 0, 0)",
    )
    .bind(handle)
    .execute(pool)
    .await
    .expect("seed a principal");
    sqlx::query(
        "INSERT INTO principal_identities
             (provider, external_id, principal_id, handle, linked_at, last_login_at)
         VALUES ($1, $2, $3, $3, 0, 0)",
    )
    .bind(provider)
    .bind(external_id)
    .bind(handle)
    .execute(pool)
    .await
    .expect("seed its identity");
    handle.to_string()
}

/// End `principal`'s access in the store, as an owner's removal does, without
/// the lists that name them.
pub async fn end_access(pg: &scarab_db_postgres::PostgresDb, principal: &str) {
    let event = |kind: &str, org: Option<&str>| scarab_identity::SecurityEvent {
        seq: 0,
        id: uuid::Uuid::new_v4().simple().to_string(),
        org: org.map(Into::into),
        at: 1,
        kind: kind.into(),
        subject: "root".into(),
        caller: "test".into(),
        op: None,
        target: Some(principal.into()),
        confirmation_id: None,
        request_id: None,
        passkey_id: None,
        session_hash: None,
        detail: serde_json::json!({}),
    };
    let install = |_: &scarab_db_postgres::AccessEnded| event("person.removed", None);
    let change = scarab_db_postgres::AccessChange {
        principal,
        by: "root",
        at: 1,
        event: &install,
    };
    pg.remove_access(&change, &|org, _| {
        event("left_org.access_removed", Some(org))
    })
    .await
    .expect("end their access");
}

/// Replace the database path in a connection URL, preserving query params.
fn swap_db(url: &str, dbname: &str) -> String {
    let (base, query) = match url.split_once('?') {
        Some((b, q)) => (b, Some(q)),
        None => (url, None),
    };
    let slash = base.rfind('/').expect("url has a path");
    let mut out = format!("{}/{}", &base[..slash], dbname);
    if let Some(q) = query {
        out.push('?');
        out.push_str(q);
    }
    out
}

/// Seeding org-level Environment governance (ADR-0071) on real Postgres.
pub mod cloud_identity;
pub mod governance;

/// The open wait of gate `step` of `run`: the id of its latest Attempt while
/// that Attempt runs. An approve or a reject names it (flow audit 0.14.0
/// L10). Panics when the gate has no open wait.
pub async fn open_wait(
    db: &dyn scarab_engine::Db,
    run: &scarab_engine::RunId,
    step: &str,
) -> String {
    let steps = db.steps_of_run(run).await.expect("read the steps");
    let gate = steps
        .iter()
        .find(|s| s.step.0 == step)
        .unwrap_or_else(|| panic!("no step `{step}`"));
    let last = gate
        .attempts
        .last()
        .unwrap_or_else(|| panic!("gate `{step}` has no wait"));
    assert_eq!(
        last.outcome,
        scarab_engine::AttemptOutcome::Running,
        "gate `{step}`'s wait is open"
    );
    last.id.0.clone()
}

/// The body that approves gate `step`'s open wait: `{"attempt": …}`. A
/// gate with no open wait (not reached, released, not a gate) gets a wait
/// id that names none, so the request reaches the route's own refusal.
pub async fn approve_body(
    db: &dyn scarab_engine::Db,
    run: &scarab_engine::RunId,
    step: &str,
) -> serde_json::Value {
    let steps = db.steps_of_run(run).await.expect("read the steps");
    let wait = steps
        .iter()
        .find(|s| s.step.0 == step)
        .and_then(|s| s.attempts.last())
        .filter(|a| a.outcome == scarab_engine::AttemptOutcome::Running)
        .map_or_else(|| "no-open-wait".to_string(), |a| a.id.0.clone());
    serde_json::json!({ "attempt": wait })
}

/// Create `run` with one step, an `external` gate `step` that needs
/// nothing, and tick it until the gate's wait opens and the run suspends.
/// Returns the wait's id, which an external gate's verdict names as
/// `attempt`.
pub async fn waiting_on_external_gate(
    db: &dyn scarab_engine::Db,
    run: &scarab_engine::RunId,
    step: &scarab_engine::StepId,
) -> String {
    use scarab_engine::{RunStatus, Scheduler, Timestamp};
    db.create_run(run, 1, 1, Timestamp(0))
        .await
        .expect("create the run");
    db.create_step_run(run, step, None, &[], Timestamp(0))
        .await
        .expect("create the gate");
    db.set_step_gate(run, step, "external", None)
        .await
        .expect("make it an external gate");
    let clock = scarab_testkit::FakeClock::new(1_000);
    let exec = scarab_testkit::FakeExecutor::new();
    let sched = Scheduler::new(db, &clock, &exec, "sched");
    for _ in 0..4 {
        sched.tick(run).await.expect("tick");
        if db.run_status(run).await.expect("read the run") == Some(RunStatus::Suspended) {
            break;
        }
    }
    assert_eq!(
        db.run_status(run).await.expect("read the run"),
        Some(RunStatus::Suspended),
        "the run waits on its gate"
    );
    open_wait(db, run, &step.0).await
}

/// The body that rejects gate `step`'s open wait with `reason`.
pub async fn reject_body(
    db: &dyn scarab_engine::Db,
    run: &scarab_engine::RunId,
    step: &str,
    reason: &str,
) -> serde_json::Value {
    serde_json::json!({ "attempt": open_wait(db, run, step).await, "reason": reason })
}
