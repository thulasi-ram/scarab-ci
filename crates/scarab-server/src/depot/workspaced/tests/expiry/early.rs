//! What an admin has had deleted before its period is over, and what nothing names.

use super::*;
use crate::depot::depot_expiry::{ExpiryTtls, RetentionRegistry};

const DAY: i64 = 24 * 3600;

/// Every Run here ended within this.
fn a_month() -> RetentionRegistry {
    RetentionRegistry::flat(ExpiryTtls {
        pack_ttl_secs: 30 * DAY,
        workspace_ttl_secs: 30 * DAY,
    })
}

/// An admin asked `secs_ago` to delete the `kind` of `run`.
async fn ask(db: &sqlx::PgPool, run: &str, kind: &str, secs_ago: i64) {
    sqlx::raw_sql(&format!(
        "INSERT INTO run_file_deletions
             (id, run_id, org, project, requested_by, requested_at, reason, run_status, run_ended_at,
              approved_gate, deploy_run, attempts)
         VALUES ('of-{run}', '{run}', 'acme', 'web', 'ada', {}, 'a token', 'succeeded', 0, false, false, '{{}}');
         INSERT INTO run_file_deletion_kinds (deletion_id, run_id, kind)
         VALUES ('of-{run}', '{run}', '{kind}')",
        (now_secs() - secs_ago) * 1000
    ))
    .execute(db)
    .await
    .expect("ask for a deletion");
}

/// `borrower`, a fence of `run`, needs a file that `owner` stored.
async fn needs(db: &sqlx::PgPool, run: &str, borrower: &str, owner: &str) {
    sqlx::query(
        "INSERT INTO depot_fence_borrows (borrower_fence, owner_fence, run, created_at)
         VALUES ($1, $2, $3, 0)",
    )
    .bind(borrower)
    .bind(owner)
    .bind(run)
    .execute(db)
    .await
    .expect("borrow");
}

/// The record `fence` as one of another Step, or of a file that the Run was given.
async fn record_is_of(db: &sqlx::PgPool, fence: &str, run: &str, step: &str, attempt: &str) {
    sqlx::query(
        "UPDATE depot_drain_records SET run = $2, step = $3, attempt = $4 WHERE fence_key = $1",
    )
    .bind(fence)
    .bind(run)
    .bind(step)
    .bind(attempt)
    .execute(db)
    .await
    .expect("move the record");
}

async fn stored(db: &sqlx::PgPool, fence: &str) -> bool {
    expiry_rows_of(db, fence).await.2 > 0
}

/// Of Runs that all ended within their period, only what an admin asked for goes, and of
/// that only what no other Run needs, once no token of the Run is good. The output of a
/// later Step of the same Run keeps none back, in the same pass. What another Run needed
/// goes at the first pass after that Run's own has gone.
/// Kills: the output of a Run nobody asked about; one that another Run borrows from; one
/// of a Run that ended an hour ago, which a Step could store again; an uploaded file when
/// the outputs alone were asked for; one whose Cache a Step can be restoring now; a chain
/// of a hundred Steps that takes a hundred passes.
#[tokio::test]
async fn an_early_deletion_takes_what_was_asked_for_and_nobody_needs() {
    let Some(h) = DepotHarness::start().await else {
        return;
    };
    let db = &h.state.db;
    let mut fences = std::collections::HashMap::new();
    for run in [
        "asked", "later", "given", "other", "young", "now", "needed", "needs",
    ] {
        fences.insert(run, expiry_drain(&h, run, run).await);
    }
    let of = |run: &str| fences[run].as_str();
    record_is_of(db, of("later"), "asked", "test", "a1").await;
    record_is_of(db, of("given"), "asked", "param:notes@a.txt", "").await;
    needs(db, "asked", of("later"), of("asked")).await;
    needs(db, "needs", of("needs"), of("needed")).await;
    for run in ["asked", "other", "now", "needed", "needs"] {
        seed_run(db, run, "succeeded", 3 * DAY, false).await;
    }
    seed_run(db, "young", "succeeded", 3600, false).await;
    for (run, ago) in [("asked", DAY), ("young", DAY), ("needed", DAY), ("now", 60)] {
        ask(db, run, "outputs", ago).await;
    }

    assert_eq!(expire_now(db, &a_month()).await, 2);
    for (run, stays) in [
        ("asked", false),
        ("later", false),
        ("given", true),
        ("other", true),
        ("young", true),
        ("now", true),
        ("needed", true),
        ("needs", true),
    ] {
        assert_eq!(stored(db, of(run)).await, stays, "{run}");
    }

    sqlx::query("DELETE FROM depot_drain_records WHERE fence_key = $1")
        .bind(of("needs"))
        .execute(db)
        .await
        .expect("the other Run's period is over");
    assert_eq!(expire_now(db, &a_month()).await, 1);
    assert!(!stored(db, of("needed")).await);
}

/// A dispatch stored a copy of a file and then failed, so no row names the copy and its
/// Run was never created. It goes days before the period is over. The file of a Run that
/// was created stays.
/// Kills: the copy of a file an admin had deleted, kept for the whole period; a file that
/// a Run was given deleted with it.
#[tokio::test]
async fn a_file_of_a_run_whose_creation_failed_goes_early() {
    let Some(h) = DepotHarness::start().await else {
        return;
    };
    let db = &h.state.db;
    let mut fences = Vec::new();
    for (run, creating) in [("failed", true), ("taken", true), ("created", false)] {
        let fence = expiry_drain(&h, run, run).await;
        record_is_of(db, &fence, run, "param:notes@a.txt", "").await;
        seed_run(db, run, "failed", 2 * DAY, false).await;
        sqlx::query("UPDATE runs SET creating = $2 WHERE id = $1")
            .bind(run)
            .bind(creating)
            .execute(db)
            .await
            .expect("creating");
        fences.push(fence);
    }
    sqlx::query(
        "INSERT INTO run_file_inputs (run_id, param, path, root, created_at)
         VALUES ('taken', 'notes', 'a.txt', 'root', 0)",
    )
    .execute(db)
    .await
    .expect("the file was taken");

    assert_eq!(expire_now(db, &a_month()).await, 1);
    let left = [
        stored(db, &fences[0]).await,
        stored(db, &fences[1]).await,
        stored(db, &fences[2]).await,
    ];
    assert_eq!(left, [false, true, true]);
}
