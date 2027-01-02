//! Shared test harness: provision an isolated, migrated Postgres database.
//!
//! Per ADR-0017 Postgres is a *real collaborator*. Tests run against a live
//! server given by `SCARAB_TEST_DATABASE_URL` (a URL pointing at a maintenance
//! database, e.g. `postgres://user@localhost/postgres`) and carve a throwaway
//! database each, so runs are isolated. When the variable is unset, `fresh_db`
//! returns `None` and the caller skips (loudly, on stderr) — keeping
//! `cargo test` green without Postgres/Docker. CI sets
//! `SCARAB_TEST_REQUIRE_PG=1`, which turns that skip into a panic so the
//! suite can never silently lose its PG tests.

use std::path::{Path, PathBuf};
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
    /// The connection URL of this database, for a pool a test opens itself.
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
    let dbname = format!("scarab_test_{}_{}", std::process::id(), n);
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

/// How many backends of the pool's OWN database are waiting on a lock while
/// running a query that matches `like` (a SQL `LIKE` pattern).
///
/// `pg_stat_activity` is cluster-wide, and nextest runs sibling tests as
/// separate processes on one Postgres, each in a database of its own. Without
/// the `datname` filter another test's blocked query counts, and a wait built
/// on it returns before this test's query blocks (git-bug 789ed54).
pub async fn blocked_count(pool: &PgPool, like: &str) -> i64 {
    sqlx::query_scalar(
        "SELECT count(*) FROM pg_stat_activity
         WHERE datname = current_database() AND wait_event_type = 'Lock' AND query LIKE $1",
    )
    .bind(like)
    .fetch_one(pool)
    .await
    .expect("read pg_stat_activity")
}

/// Wait until a backend of the pool's own database is blocked on a lock
/// running a query that matches `like` ([`blocked_count`]). Polls every 25 ms
/// and panics, naming the pattern, after 5 s. Row locks do not show in
/// `pg_locks`, so a query waiting on a lock is the condition a test can see.
pub async fn wait_until_blocked(pool: &PgPool, like: &str) {
    wait_until_n_blocked(pool, like, 1).await;
}

/// [`wait_until_blocked`], for `n` backends.
pub async fn wait_until_n_blocked(pool: &PgPool, like: &str, n: i64) {
    for _ in 0..200 {
        if blocked_count(pool, like).await >= n {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
    panic!("fewer than {n} queries like {like:?} blocked on a lock in this database within 5 s");
}

/// The scripts of `rollback/` from the newest down to the one of `version`, in
/// the order a rollback runs them.
pub fn reverts_down_to(version: i64) -> Vec<String> {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("rollback");
    let mut scripts: Vec<(i64, PathBuf)> = std::fs::read_dir(&dir)
        .expect("read rollback/")
        .map(|entry| entry.expect("read rollback/").path())
        .filter_map(|path| {
            let name = path.file_name()?.to_str()?;
            let of = name.strip_suffix("_revert.sql")?.parse().ok()?;
            Some((of, path))
        })
        .filter(|(of, _)| *of >= version)
        .collect();
    scripts.sort_by_key(|(of, _)| std::cmp::Reverse(*of));
    let oldest = scripts.last().map(|(of, _)| *of);
    assert_eq!(oldest, Some(version), "no script for that version");
    scripts
        .into_iter()
        .map(|(_, path)| std::fs::read_to_string(path).expect("read a revert"))
        .collect()
}

/// Run [`reverts_down_to`].
pub async fn revert_down_to(pool: &PgPool, version: i64) {
    for script in reverts_down_to(version) {
        sqlx::raw_sql(&script)
            .execute(pool)
            .await
            .unwrap_or_else(|e| panic!("{e}, in the revert that begins {:.60}", script));
    }
}
