//! A migrated Postgres database for one test, copied from a template.
//!
//! Running every migration on an empty database takes about half a second, and
//! over a thousand tests need nothing but the result. So the first test process
//! that asks migrates one database, and each test gets a copy of it.
//!
//! - The template is named after the migrations in this test binary
//!   (`scarab_tpl_<hash>`), so a checkout with other migrations has another one.
//! - It is built under another name and renamed when it is complete. A process
//!   killed part-way leaves `scarab_tpl_<hash>_building`, which nobody copies
//!   and the next builder drops.
//! - A template that cannot be built or copied is a panic, never a quiet
//!   migration from empty.
//! - `SCARAB_TEST_NO_TEMPLATE=1` migrates each database from empty instead, to
//!   ask whether a failure comes from the template.
//! - The hash does not see a change in the Rust code of `PostgresDb::migrate`.
//!   So a test still calls it on its copy, and `deploy/test-services/env.sh`
//!   drops every template when `just test` starts.
//!
//! A table has the same OID in every copy. So a test that looks for a lock on it
//! in `pg_locks`, which lists the whole server, must name its database too, or it
//! finds the lock of another test.
//!
//! A test about the migrations themselves starts from an empty database, and
//! does not come here.

use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};

use scarab_db_postgres::{PostgresDb, MIGRATOR};
use sqlx::postgres::{PgConnectOptions, PgPoolOptions};
use sqlx::{Connection, PgConnection, PgPool};

/// The advisory lock of every template, in the maintenance database: shared
/// while one is copied, exclusive while one is built or dropped.
/// `deploy/test-services/env.sh` takes it by the same name.
const LOCK: &str = "hashtextextended('scarab test template', 0)";

/// The columns in which a migration leaves the time it ran: table, column, and
/// that time. A copy gets them anew: with the template's, a test that puts
/// something "before the migration", or counts a week from it, passes or fails
/// by the age of the template.
pub const MIGRATED_AT: [(&str, &str, &str); 3] = [
    // Moved together, as what lies between two of them counts too.
    (
        "_sqlx_migrations",
        "installed_on",
        "installed_on + (now() - (SELECT max(installed_on) FROM _sqlx_migrations))",
    ),
    (
        "depot_borrow_tracking_epoch",
        "epoch",
        "extract(epoch FROM now())::bigint",
    ),
    (
        "log_store_epoch",
        "at",
        "(extract(epoch FROM now()) * 1000)::bigint",
    ),
];

/// Create the database `dbname` on the server of `admin_url`, migrated, and
/// connect to it. An older database of that name is dropped.
pub async fn create_migrated(admin_url: &str, dbname: &str) -> PgPool {
    let server: PgConnectOptions = admin_url.parse().expect("SCARAB_TEST_DATABASE_URL");
    // One connection and not a pool: a session holds the lock.
    let mut admin = PgConnection::connect_with(&server)
        .await
        .expect("connect admin db");
    // A builder takes some seconds. One that hangs must not hang every test.
    run(&mut admin, "SET lock_timeout = '120s'").await;
    run(
        &mut admin,
        &format!("DROP DATABASE IF EXISTS {dbname} WITH (FORCE)"),
    )
    .await;

    let options = server.clone().database(dbname);
    if std::env::var("SCARAB_TEST_NO_TEMPLATE").is_ok_and(|v| v == "1") {
        run(&mut admin, &format!("CREATE DATABASE {dbname}")).await;
        let _ = admin.close().await;
        let pool = PgPool::connect_with(options)
            .await
            .expect("connect test db");
        migrate(&pool).await;
        return pool;
    }

    let template = template_name();
    run(
        &mut admin,
        &format!("SELECT pg_advisory_lock_shared({LOCK})"),
    )
    .await;
    while !exists(&mut admin, &template).await {
        run(
            &mut admin,
            &format!("SELECT pg_advisory_unlock_shared({LOCK})"),
        )
        .await;
        build(&mut admin, &server, &template).await;
        run(
            &mut admin,
            &format!("SELECT pg_advisory_lock_shared({LOCK})"),
        )
        .await;
    }
    // FILE_COPY, not the default WAL_LOG: 81 ms against 293 for one copy, and 27
    // against 173 with ten at once (12 MB, compose Postgres 16, a suite running).
    // It makes two checkpoints a copy, which are cheap there because fsync is off.
    // With fsync on and nothing else writing the two cost about the same (63 and
    // 41 ms alone, 25 and 30 with ten); a checkpoint also flushes what other
    // tests wrote, so expect more under a suite.
    run_alone(
        &mut admin,
        &template,
        &format!("CREATE DATABASE {dbname} TEMPLATE {template} STRATEGY FILE_COPY"),
    )
    .await;
    // Ends the session, and with it the lock.
    let _ = admin.close().await;

    let pool = PgPool::connect_with(options)
        .await
        .expect("connect test db");
    for (table, column, time) in MIGRATED_AT {
        sqlx::query(&format!("UPDATE {table} SET {column} = {time}"))
            .execute(&pool)
            .await
            .unwrap_or_else(|e| panic!("{table}.{column}: {e}"));
    }
    pool
}

/// Build the template, unless another process did while this one waited.
async fn build(admin: &mut PgConnection, server: &PgConnectOptions, template: &str) {
    run(admin, &format!("SELECT pg_advisory_lock({LOCK})")).await;
    if !exists(admin, template).await {
        let building = format!("{template}_building");
        // Under the lock nobody builds it, so it is from a process that was killed.
        run(
            admin,
            &format!("DROP DATABASE IF EXISTS {building} WITH (FORCE)"),
        )
        .await;
        run(admin, &format!("CREATE DATABASE {building}")).await;
        let pool = PgPoolOptions::new()
            .max_connections(1)
            .connect_with(server.clone().database(&building))
            .await
            .expect("connect the template");
        migrate(&pool).await;
        pool.close().await;
        // Postgres copies no database that somebody is connected to.
        run(
            admin,
            &format!("ALTER DATABASE {building} ALLOW_CONNECTIONS false"),
        )
        .await;
        run_alone(
            admin,
            &building,
            &format!("ALTER DATABASE {building} RENAME TO {template}"),
        )
        .await;
    }
    run(admin, &format!("SELECT pg_advisory_unlock({LOCK})")).await;
}

async fn migrate(pool: &PgPool) {
    PostgresDb::with_pool(pool.clone())
        .migrate()
        .await
        .expect("migrate test db");
}

/// Of the migrations, and of the Rust code that applies them: `migrate()` does
/// more than run the files, and so does [`build`].
fn template_name() -> String {
    let mut hasher = DefaultHasher::new();
    include_str!("../../scarab-db-postgres/src/lib.rs").hash(&mut hasher);
    include_str!("postgres.rs").hash(&mut hasher);
    for m in MIGRATOR.iter() {
        (m.version, &m.checksum).hash(&mut hasher);
    }
    format!("scarab_tpl_{:016x}", hasher.finish())
}

async fn exists(admin: &mut PgConnection, dbname: &str) -> bool {
    sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM pg_database WHERE datname = $1)")
        .bind(dbname)
        .fetch_one(admin)
        .await
        .expect("read pg_database")
}

/// Run `sql`, for which nobody may be connected to `dbname`. Postgres waits 5 s
/// for the others to go and then refuses. On a busy machine a session that was
/// closed can need longer, and an autovacuum worker can come at any time.
async fn run_alone(admin: &mut PgConnection, dbname: &str, sql: &str) {
    const OBJECT_IN_USE: &str = "55006";
    for _ in 0..6 {
        sqlx::query(
            "SELECT pg_terminate_backend(pid) FROM pg_stat_activity
             WHERE datname = $1 AND backend_type = 'client backend'",
        )
        .bind(dbname)
        .execute(&mut *admin)
        .await
        .expect("end the sessions of a template");
        match sqlx::raw_sql(sql).execute(&mut *admin).await {
            Ok(_) => return,
            Err(e)
                if e.as_database_error()
                    .is_some_and(|e| e.code().as_deref() == Some(OBJECT_IN_USE)) => {}
            Err(e) => panic!("{sql}: {e}"),
        }
    }
    let there: Vec<String> = sqlx::query_scalar(
        "SELECT concat_ws(' ', pid, backend_type, application_name, state, left(query, 80))
         FROM pg_stat_activity WHERE datname = $1",
    )
    .bind(dbname)
    .fetch_all(&mut *admin)
    .await
    .expect("read pg_stat_activity");
    panic!("{sql}: others stay connected to {dbname}: {there:?}");
}

async fn run(admin: &mut PgConnection, sql: &str) {
    sqlx::raw_sql(sql)
        .execute(admin)
        .await
        .unwrap_or_else(|e| panic!("{sql}: {e}"));
}
