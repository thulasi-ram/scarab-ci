//! What an admin has had deleted before its period is over.

use scarab_db_postgres::file_deletions::{FileDeletionRequested, NewFileDeletion};
use scarab_db_postgres::PostgresDb;
use scarab_engine::{RunFileKind, RunId};
use scarab_identity::SecurityEvent;

use super::*;
use crate::depot::depot_expiry::{ExpiryTtls, RetentionRegistry};
use crate::depot::workspaced::tests::claim::{holder, owners_of};
use crate::depot::workspaced::tests::org_scope::{Drain, Tree};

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

/// The request of an admin as the server writes it, two hours ago.
async fn request(db: &sqlx::PgPool, run: &str) {
    sqlx::query("UPDATE runs SET tenant_org = 'acme', tenant_project = 'web' WHERE id = $1")
        .bind(run)
        .execute(db)
        .await
        .expect("the repository of the Run");
    let kinds = [RunFileKind::Outputs];
    let event = SecurityEvent {
        seq: 0,
        id: format!("asked-{run}"),
        org: Some("acme".into()),
        at: (now_secs() - 7200) * 1000,
        kind: scarab_identity::security_event_kind::RUN_FILES_DELETION_REQUESTED.into(),
        subject: "ada".into(),
        caller: "session:cookie".into(),
        op: None,
        confirmation_id: None,
        request_id: None,
        passkey_id: None,
        session_hash: None,
        target: Some(run.into()),
        detail: serde_json::json!({}),
    };
    let run = RunId(run.into());
    let new = NewFileDeletion {
        id: "d1",
        run: &run,
        kinds: &kinds,
        reason: "a token",
        event: &event,
    };
    let db = PostgresDb::with_pool(db.clone());
    let asked = db.request_file_deletion(&new).await;
    let asked = asked.expect("ask for a deletion");
    assert_eq!(asked, FileDeletionRequested::Accepted);
}

/// Runs of one repository store the same file. The first stores it and an earlier one
/// needs it there; then an admin has the first one's output deleted. A Run that was told
/// before that the file is stored is refused, and its next try stores it; the Run after
/// it stands on that copy and needs nothing of the first. So the output goes with the one
/// Run that needed it then.
/// Kills: an output that each new Run keeps; a borrow of the directory, which is shared
/// between Orgs; a drain that is refused again and again.
#[tokio::test]
async fn a_kept_output_gets_no_new_borrower_and_goes_with_the_last_one() {
    let Some(h) = DepotHarness::start().await else {
        return;
    };
    let db = &h.state.db;
    let runs = ["asked", "earlier", "between", "later"];
    h.runs_of_one_org(&runs).await;
    let file = b"the same in each Run";
    let hash = hash_hex(file);
    let tree = Tree::of_blobs(std::slice::from_ref(&hash));
    let asked = holder(&h, "asked", file, 0).await;
    let earlier = Drain::of(&h, "earlier", "build");
    assert!(!earlier.have(&[&hash], &[]).await.contains(&hash));
    earlier.tree(&tree, None).await;
    earlier.publish(&tree).await;
    assert_eq!(
        owners_of(&h, &earlier.fence).await,
        std::slice::from_ref(&asked)
    );
    let between = Drain::of(&h, "between", "build");
    between.tree(&tree, None).await;
    for run in ["asked", "earlier"] {
        seed_run(db, run, "succeeded", 3 * DAY, false).await;
    }

    request(db, "asked").await;
    let (status, body) = between.post(&tree).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert!(between.have(&[&hash], &[]).await.contains(&hash));
    between.blob(file, None).await;
    for drain in [between, Drain::of(&h, "later", "build")] {
        drain.tree(&tree, None).await;
        drain.publish(&tree).await;
        let owners = owners_of(&h, &drain.fence).await;
        assert!(!owners.contains(&asked), "{owners:?}");
    }

    assert_eq!(expire_now(db, &a_month()).await, 0);
    assert!(stored(db, &asked).await, "the earlier Run needs it");
    sqlx::query("DELETE FROM depot_drain_records WHERE run = 'earlier'")
        .execute(db)
        .await
        .expect("the earlier Run's period is over");
    assert_eq!(expire_now(db, &a_month()).await, 1);
    assert!(!stored(db, &asked).await);
}

/// A tree is not scoped to an Org, so its own statement leaves the closed pack out.
/// Kills: a directory of a closed pack that a record still stands on.
#[tokio::test]
async fn no_record_stands_on_a_directory_of_a_closed_pack() {
    let Some(h) = DepotHarness::start().await else {
        return;
    };
    let db = &h.state.db;
    h.runs_of_one_org(&["asked", "later"]).await;
    let asked = expiry_drain(&h, "asked", "a directory").await;
    seed_run(db, "asked", "succeeded", 3 * DAY, false).await;
    let trees: Vec<String> = sqlx::query_scalar(
        "SELECT substr(m.address, 8) FROM depot_pack_members m
         JOIN depot_packs p USING (pack_key) WHERE p.fence_key = $1 AND m.kind = 'tree'",
    )
    .bind(&asked)
    .fetch_all(db)
    .await
    .expect("the directories of the pack");
    assert!(!trees.is_empty());
    let trees: HashSet<String> = trees.into_iter().collect();
    for (closed, stands) in [(false, true), (true, false)] {
        if closed {
            request(db, "asked").await;
        }
        let mut tx = db.begin().await.expect("begin");
        let claim = claim_closure(&mut tx, "f-later", "later", &trees, &HashSet::new(), 0).await;
        let claim = claim.unwrap_or_else(|_| panic!("the claim fails"));
        assert_eq!(matches!(claim, Claim::Stands { .. }), stands, "{closed}");
    }
}

/// The outputs of a Run were deleted, it was rerun, and an admin asks for its logs: the
/// new output stays. So does one from before borrows were written down, while a Run of
/// that time can need it.
/// Kills: a finished kind that deletes again; the floor left out of this arm.
#[tokio::test]
async fn an_early_deletion_leaves_a_later_output_and_one_under_the_floor() {
    let Some(h) = DepotHarness::start().await else {
        return;
    };
    let db = &h.state.db;
    let rerun = expiry_drain(&h, "rerun", "rerun").await;
    let old = expiry_drain(&h, "old", "old").await;
    for run in ["rerun", "old", "pinned"] {
        seed_run(db, run, "succeeded", 3 * DAY, run == "pinned").await;
    }
    ask(db, "rerun", "logs", DAY).await;
    sqlx::raw_sql(
        "INSERT INTO run_file_deletions
             (id, run_id, org, project, requested_by, requested_at, reason, run_status, run_ended_at,
              approved_gate, deploy_run, attempts, finished_at)
         VALUES ('first', 'rerun', 'acme', 'web', 'ada', 0, 'a token', 'succeeded', 0, false, false, '{}', 1);
         INSERT INTO run_file_deletion_kinds (deletion_id, run_id, kind, state, finished_at)
         VALUES ('first', 'rerun', 'outputs', 'finished', 1)",
    )
    .execute(db)
    .await
    .expect("the first deletion");
    ask(db, "old", "outputs", DAY).await;
    sqlx::raw_sql(&format!(
        "UPDATE depot_packs SET created_at = e.epoch - 5000
         FROM depot_borrow_tracking_epoch e WHERE fence_key = '{old}';
         UPDATE runs SET created_at =
             (e.epoch + CASE id WHEN 'pinned' THEN -5000 ELSE 5000 END) * 1000
         FROM depot_borrow_tracking_epoch e"
    ))
    .execute(db)
    .await
    .expect("from before the epoch");

    assert_eq!(expire_now(db, &a_month()).await, 0);
    assert!(stored(db, &rerun).await && stored(db, &old).await);
    sqlx::query("UPDATE runs SET snapshots_pinned_at = NULL, updated_at = 0 WHERE id = 'pinned'")
        .execute(db)
        .await
        .expect("nobody of that time needs a file");
    assert_eq!(expire_now(db, &a_month()).await, 1);
    assert!(stored(db, &rerun).await && !stored(db, &old).await);
}
