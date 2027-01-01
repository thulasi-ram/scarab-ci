//! [`PostgresDb::migrate`]: an index a failed `CONCURRENTLY` build left
//! invalid, or that is missing, is built again, and servers that start at once take turns. Of
//! Postgres alone, so not a contract.

use super::{attempt, seed_run_and_step};
use crate::common::fresh_db;
use scarab_db_postgres::PostgresDb;
use scarab_engine::stores::*;
use scarab_engine::{ConcurrencyPolicy, RunId, StepId, Timestamp};

/// An index a `CONCURRENTLY` migration builds, as Postgres holds it:
/// `(valid, unique)`, or `None` with no index of that name.
async fn index_state(pool: &sqlx::PgPool, name: &str) -> Option<(bool, bool)> {
    sqlx::query_as(
        "SELECT i.indisvalid, i.indisunique FROM pg_index i
         WHERE i.indexrelid = to_regclass($1)",
    )
    .bind(name)
    .fetch_optional(pool)
    .await
    .unwrap()
}

/// Index `name` as Postgres would write its `CREATE INDEX`.
async fn index_def(pool: &sqlx::PgPool, name: &str) -> Option<String> {
    sqlx::query_scalar("SELECT pg_get_indexdef(to_regclass($1))")
        .bind(name)
        .fetch_one(pool)
        .await
        .unwrap()
}

/// Leave index `name` on `table (column)` invalid the way a failed
/// `CONCURRENTLY` build does: a unique build over two rows with one value
/// fails.
async fn break_index(pool: &sqlx::PgPool, name: &str, table: &str, column: &str) {
    sqlx::raw_sql(&format!("DROP INDEX IF EXISTS {name}"))
        .execute(pool)
        .await
        .unwrap();
    sqlx::raw_sql(&format!(
        "CREATE UNIQUE INDEX CONCURRENTLY {name} ON {table} ({column})"
    ))
    .execute(pool)
    .await
    .unwrap_err();
    assert_eq!(index_state(pool, name).await, Some((false, true)));
}

/// A migration's `CONCURRENTLY` index: a build that fails or is killed
/// leaves an invalid index of its name, which `IF NOT EXISTS` passes over;
/// `migrate` builds it again, when the migration runs again (the failed run
/// was not recorded) and when it is recorded already. `seed` writes two rows
/// with one value of the column. Kills: an invalid index left in place,
/// which the planner never uses; a missing one never built; an index left out of
/// `CONCURRENT_INDEXES`, or written there otherwise than in its migration.
async fn rebuilds_an_invalid_concurrent_index(
    name: &str,
    table: &str,
    column: &str,
    version: i64,
    seed: impl for<'a> Fn(
        &'a PostgresDb,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + 'a>>,
) {
    let Some(tdb) = fresh_db().await else {
        eprintln!("skipping: SCARAB_TEST_DATABASE_URL unset");
        return;
    };
    let db = PostgresDb::with_pool(tdb.pool.clone());
    db.migrate().await.unwrap();
    let built = index_state(&tdb.pool, name).await;
    assert!(matches!(built, Some((true, _))), "{built:?}");
    let built_as = index_def(&tdb.pool, name).await;
    seed(&db).await;

    // The build failed, so the migration was not recorded: it runs again.
    break_index(&tdb.pool, name, table, column).await;
    sqlx::query("DELETE FROM _sqlx_migrations WHERE version = $1")
        .bind(version)
        .execute(&tdb.pool)
        .await
        .unwrap();
    db.migrate().await.unwrap();
    assert_eq!(index_state(&tdb.pool, name).await, built);
    assert_eq!(index_def(&tdb.pool, name).await, built_as);

    // The migration recorded with the index invalid.
    break_index(&tdb.pool, name, table, column).await;
    db.migrate().await.unwrap();
    assert_eq!(index_state(&tdb.pool, name).await, built);
    assert_eq!(index_def(&tdb.pool, name).await, built_as);

    // Recorded with no index: a server killed between the drop of the invalid
    // one and the build.
    sqlx::raw_sql(&format!("DROP INDEX {name}"))
        .execute(&tdb.pool)
        .await
        .unwrap();
    db.migrate().await.unwrap();
    assert_eq!(index_state(&tdb.pool, name).await, built);
    assert_eq!(index_def(&tdb.pool, name).await, built_as);
    tdb.cleanup().await;
}

/// 0100's `attempts_started_at_idx`.
#[tokio::test]
async fn migrate_builds_again_an_index_a_failed_concurrent_build_left_invalid() {
    rebuilds_an_invalid_concurrent_index(
        "attempts_started_at_idx",
        "attempts",
        "started_at",
        100,
        |db| {
            Box::pin(async move {
                let (run, step) = (RunId("r-idx".into()), StepId("build".into()));
                seed_run_and_step(db, &run, &step).await;
                for a in ["a1", "a2"] {
                    db.record_attempt(&run, &step, &attempt(a, 7))
                        .await
                        .unwrap();
                }
            })
        },
    )
    .await;
}

/// M3: 0105's `webhook_deliveries_at_idx` (ADR-0083 §9).
#[tokio::test]
async fn migrate_builds_webhook_deliveries_at_idx_again_when_it_is_invalid() {
    rebuilds_an_invalid_concurrent_index(
        "webhook_deliveries_at_idx",
        "webhook_deliveries",
        "at",
        105,
        |db| {
            Box::pin(async move {
                for id in ["d1", "d2"] {
                    sqlx::query(
                        "INSERT INTO webhook_deliveries (forge, id, at) VALUES ('github', $1, 7)",
                    )
                    .bind(id)
                    .execute(db.pool_for_tests())
                    .await
                    .unwrap();
                }
            })
        },
    )
    .await;
}

/// 0132's `runs_tenant_project_key_idx`, the repository runs list's index
/// by the folded Project name.
#[tokio::test]
async fn migrate_builds_runs_tenant_project_key_idx_again_when_it_is_invalid() {
    rebuilds_an_invalid_concurrent_index(
        "runs_tenant_project_key_idx",
        "runs",
        "tenant_org",
        132,
        |db| {
            Box::pin(async move {
                for id in ["r1", "r2"] {
                    let run = RunId(id.into());
                    db.create_run(&run, 1, 1, Timestamp(7)).await.unwrap();
                    db.set_run_tenant(&run, "acme", "web").await.unwrap();
                }
            })
        },
    )
    .await;
}

/// 0187's `runs_pipeline_recent_idx` and 0188's `runs_started_by_hand_idx`,
/// which the Run pipeline page reads.
#[tokio::test]
async fn migrate_builds_the_run_pipeline_page_indexes_again_when_invalid() {
    for (name, version) in [
        ("runs_pipeline_recent_idx", 187),
        ("runs_started_by_hand_idx", 188),
    ] {
        rebuilds_an_invalid_concurrent_index(name, "runs", "tenant_org", version, |db| {
            Box::pin(async move {
                for id in ["r1", "r2"] {
                    let run = RunId(id.into());
                    db.create_run(&run, 1, 1, Timestamp(7)).await.unwrap();
                    db.set_run_tenant(&run, "acme", "web").await.unwrap();
                }
            })
        })
        .await;
    }
}

/// 0192's `org_security_events_last_change_idx`, who changed a secret last.
#[tokio::test]
async fn migrate_builds_the_last_change_index_again_when_it_is_invalid() {
    rebuilds_an_invalid_concurrent_index(
        "org_security_events_last_change_idx",
        "org_security_events",
        "kind",
        192,
        |db| {
            Box::pin(async move {
                for id in ["e1", "e2"] {
                    sqlx::query(
                        "INSERT INTO org_security_events (id, org, at, kind, subject, caller, detail)
                         VALUES ($1, 'acme', 7, 'op.completed', 'amy', 'cookie', '{}')",
                    )
                    .bind(id)
                    .execute(db.pool_for_tests())
                    .await
                    .unwrap();
                }
            })
        },
    )
    .await;
}

/// 0172's `runs_origin_sha_idx`, the Runs of one commit.
#[tokio::test]
async fn migrate_builds_runs_origin_sha_idx_again_when_it_is_invalid() {
    rebuilds_an_invalid_concurrent_index("runs_origin_sha_idx", "runs", "origin_sha", 172, |db| {
        Box::pin(async move {
            for id in ["r1", "r2"] {
                let run = RunId(id.into());
                db.create_run(&run, 1, 1, Timestamp(7)).await.unwrap();
                db.set_run_origin(&run, "push", None, None, Some("abc123"), None, None, None)
                    .await
                    .unwrap();
            }
        })
    })
    .await;
}

/// 0174's `runs_start_key_idx`, one Run per Idempotency key. No failed build
/// can leave it over two rows with one key, so the invalid index here is on
/// another column.
#[tokio::test]
async fn migrate_builds_runs_start_key_idx_again_when_it_is_invalid() {
    rebuilds_an_invalid_concurrent_index("runs_start_key_idx", "runs", "status", 174, |db| {
        Box::pin(async move {
            for id in ["r1", "r2"] {
                db.create_run(&RunId(id.into()), 1, 1, Timestamp(7))
                    .await
                    .unwrap();
            }
        })
    })
    .await;
}

/// 0175's `outbox_refusal_sha_idx`, the refused Runs of one commit.
#[tokio::test]
async fn migrate_builds_outbox_refusal_sha_idx_again_when_it_is_invalid() {
    rebuilds_an_invalid_concurrent_index("outbox_refusal_sha_idx", "outbox", "kind", 175, |db| {
        Box::pin(async move {
            for key in ["r1", "r2"] {
                let refusal = super::msg(&RunId(key.into()), scarab_engine::REFUSAL_STATUS, key);
                db.enqueue_outbox(&refusal).await.unwrap();
            }
        })
    })
    .await;
}

/// 0180's `runs_active_idx` and 0181's `runs_finished_idx`. The invalid index
/// is on `status`, which two new Runs share.
#[tokio::test]
async fn migrate_builds_the_indexes_by_whether_a_run_ended_again_when_they_are_invalid() {
    for (name, version) in [("runs_active_idx", 180), ("runs_finished_idx", 181)] {
        rebuilds_an_invalid_concurrent_index(name, "runs", "status", version, |db| {
            Box::pin(async move {
                for id in ["r1", "r2"] {
                    db.create_run(&RunId(id.into()), 1, 1, Timestamp(7))
                        .await
                        .unwrap();
                }
            })
        })
        .await;
    }
}

/// 0184's `events_gate_approved_idx`, the approvals of Gates by Run.
#[tokio::test]
async fn migrate_builds_events_gate_approved_idx_again_when_it_is_invalid() {
    rebuilds_an_invalid_concurrent_index(
        "events_gate_approved_idx",
        "events",
        "run_id",
        184,
        |db| {
            Box::pin(async move {
                sqlx::query(
                    "INSERT INTO events (run_id, version, at, payload)
                     VALUES ('r', 1, 7, '{}'), ('r', 1, 7, '{}')",
                )
                .execute(db.pool_for_tests())
                .await
                .unwrap();
            })
        },
    )
    .await;
}

#[tokio::test]
async fn migrate_builds_runs_replace_waiting_idx_again_when_it_is_invalid() {
    rebuilds_an_invalid_concurrent_index(
        "runs_replace_waiting_idx",
        "runs",
        "concurrency_group",
        141,
        |db| {
            Box::pin(async move {
                for id in ["r1", "r2"] {
                    let run = RunId(id.into());
                    db.create_run(&run, 1, 1, Timestamp(7)).await.unwrap();
                    db.set_run_concurrency(
                        &run,
                        "acme/web:deploy",
                        ConcurrencyPolicy::ReplaceWaiting,
                    )
                    .await
                    .unwrap();
                }
            })
        },
    )
    .await;
}

/// 0160's and 0161's indexes on drain records, by error (git-bug 06f4c08), and
/// 0166's by Run.
#[tokio::test]
async fn migrate_builds_the_drain_record_indexes_again_when_they_are_invalid() {
    for (name, column, version) in [
        ("depot_drain_records_error_idx", "posted_at", 160),
        ("depot_drain_records_success_idx", "posted_at", 161),
        ("depot_drain_records_run_idx", "run", 166),
    ] {
        rebuilds_an_invalid_concurrent_index(
            name,
            "depot_drain_records",
            column,
            version,
            |db| {
                Box::pin(async move {
                    sqlx::query(
                        "INSERT INTO depot_drain_records
                             (fence_key, run, step, attempt, version, posted_at, record)
                         VALUES ('f1', 'r', 's', 'a1', 1, 7, '{}'), ('f2', 'r', 's', 'a2', 1, 7, '{}')",
                    )
                    .execute(db.pool_for_tests())
                    .await
                    .unwrap();
                })
            },
        )
        .await;
    }
}

/// 0169's `outbox_pending_kind_idx` replaces `idx_outbox_pending`, which the
/// server drops at start and no migration does.
/// Kills: the old index left to cost a write per message; the new one left
/// invalid with the old one dropped, so no claim has an index.
#[tokio::test]
async fn migrate_leaves_the_outbox_with_its_new_index_only() {
    const NEW: &str = "outbox_pending_kind_idx";
    const OLD: &str = "idx_outbox_pending";
    rebuilds_an_invalid_concurrent_index(NEW, "outbox", "kind", 169, |db| {
        Box::pin(async move {
            for key in ["m1", "m2"] {
                db.enqueue_outbox(&super::msg(&RunId("r".into()), "launch_step", key))
                    .await
                    .unwrap();
            }
        })
    })
    .await;

    let Some(tdb) = fresh_db().await else {
        eprintln!("skipping: SCARAB_TEST_DATABASE_URL unset");
        return;
    };
    let db = PostgresDb::with_pool(tdb.pool.clone());
    db.migrate().await.unwrap();
    assert_eq!(index_state(&tdb.pool, NEW).await, Some((true, false)));
    assert_eq!(index_state(&tdb.pool, OLD).await, None);

    // An upgrade whose build failed: the new index invalid, the old one there.
    for key in ["m1", "m2"] {
        db.enqueue_outbox(&super::msg(&RunId("r".into()), "launch_step", key))
            .await
            .unwrap();
    }
    break_index(&tdb.pool, NEW, "outbox", "kind").await;
    sqlx::raw_sql("CREATE INDEX idx_outbox_pending ON outbox (id) WHERE dispatched_at IS NULL")
        .execute(&tdb.pool)
        .await
        .unwrap();
    db.migrate().await.unwrap();
    assert_eq!(index_state(&tdb.pool, NEW).await, Some((true, false)));
    assert_eq!(index_state(&tdb.pool, OLD).await, None);
    tdb.cleanup().await;
}

/// The old index cannot be dropped: here a table has its name, so Postgres
/// refuses the statement. The server starts, and its connection keeps no
/// timeout of the migration's.
/// Kills: a failed drop that stops every start.
#[tokio::test]
async fn a_failed_drop_of_the_replaced_index_does_not_stop_the_start() {
    let Some(tdb) = fresh_db().await else {
        eprintln!("skipping: SCARAB_TEST_DATABASE_URL unset");
        return;
    };
    // One connection, so the one asked below is the one that migrated.
    let pool = sqlx::postgres::PgPoolOptions::new()
        .max_connections(1)
        .connect(&tdb.url())
        .await
        .unwrap();
    let db = PostgresDb::with_pool(pool.clone());
    db.migrate().await.unwrap();
    sqlx::raw_sql("CREATE TABLE idx_outbox_pending ()")
        .execute(&pool)
        .await
        .unwrap();
    let timeouts = "SELECT current_setting('statement_timeout') || current_setting('lock_timeout')";
    db.migrate().await.unwrap();
    let after: String = sqlx::query_scalar(timeouts).fetch_one(&pool).await.unwrap();
    let default: String = sqlx::query_scalar(timeouts)
        .fetch_one(&tdb.pool)
        .await
        .unwrap();
    assert_eq!(after, default);
    pool.close().await;
    tdb.cleanup().await;
}

/// Two servers start at once with one index to build and one that an earlier
/// build left invalid: both come up, and both indexes are valid. The test
/// holds the migration lock until both have asked for it, so one is still
/// waiting while the other builds. Kills: a wait inside
/// `SELECT pg_advisory_lock(..)`, whose snapshot the `CONCURRENTLY` build
/// waits for ("deadlock detected"); an invalid index accepted as present.
#[tokio::test]
async fn two_servers_that_migrate_at_once_build_the_indexes() {
    let Some(tdb) = fresh_db().await else {
        eprintln!("skipping: SCARAB_TEST_DATABASE_URL unset");
        return;
    };
    let (missing, invalid) = (
        "depot_drain_records_error_idx",
        "depot_drain_records_success_idx",
    );
    let db = PostgresDb::with_pool(tdb.pool.clone());
    db.migrate().await.unwrap();
    sqlx::query(
        "INSERT INTO depot_drain_records (fence_key, run, step, attempt, version, posted_at, record)
         VALUES ('f1', 'r', 's', 'a1', 1, 7, '{}'), ('f2', 'r', 's', 'a2', 1, 7, '{}')",
    )
    .execute(&tdb.pool)
    .await
    .unwrap();
    sqlx::raw_sql(&format!("DROP INDEX {missing}"))
        .execute(&tdb.pool)
        .await
        .unwrap();
    break_index(&tdb.pool, invalid, "depot_drain_records", "posted_at").await;
    sqlx::query("DELETE FROM _sqlx_migrations WHERE version IN (160, 161)")
        .execute(&tdb.pool)
        .await
        .unwrap();

    let mut holder = tdb.pool.acquire().await.unwrap();
    // Named here, not read from the crate: servers of two versions meet on it.
    let key = "SELECT pg_advisory_lock(hashtextextended('scarab:migrate', 0))";
    sqlx::query(key).execute(&mut *holder).await.unwrap();
    let start = || async {
        let db = PostgresDb::with_pool(tdb.pool.clone());
        db.migrate().await
    };
    let release = async {
        let both_asked = async {
            loop {
                let asked: i64 = sqlx::query_scalar(
                    "SELECT count(*) FROM pg_stat_activity
                 WHERE datname = current_database() AND pid <> pg_backend_pid()
                   AND query LIKE 'SELECT pg_%advisory_lock(%'",
                )
                .fetch_one(&mut *holder)
                .await
                .unwrap();
                if asked == 2 {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        };
        tokio::time::timeout(std::time::Duration::from_secs(20), both_asked)
            .await
            .expect("both servers ask for the migration lock");
        sqlx::query("SELECT pg_advisory_unlock(hashtextextended('scarab:migrate', 0))")
            .execute(&mut *holder)
            .await
            .unwrap();
    };
    // Joined, not spawned: the future of `migrate` is not `Send`.
    let (one, two, ()) = tokio::join!(start(), start(), release);
    drop(holder);
    assert!(one.is_ok() && two.is_ok(), "one: {one:?}, two: {two:?}");
    for name in [missing, invalid] {
        assert_eq!(index_state(&tdb.pool, name).await, Some((true, false)));
    }
    tdb.cleanup().await;
}
