//! A delivery's lifecycle: a client that went away, the shutdown drain, the
//! slot limit, a missing id, and reads repaired by the redelivery.

use std::sync::Arc;

use axum::http::StatusCode;
use tower::ServiceExt;

use scarab_engine::stores::*;
use scarab_server::router;
use scarab_testkit::{FakeForge, InMemoryDb};

use crate::triggers::webhook::checks::{multi_forge_app_arc, multi_forge_state, statuses_on_push};
use crate::triggers::webhook::pull_requests::INFRA_ONLY_YAML;
use crate::triggers::webhook::repos::{json_of, push_request};
use crate::triggers::webhook::{
    enable_app, forgejo_request, multi_forge_app, push_body, webhook_request,
    webhook_request_with_id, CI_YAML, SECRET,
};

/// ADR-0081 §7, git-bug 23e3a09: a forge that stops waiting for the answer
/// closes the connection, and the HTTP server drops the handler. The
/// delivery id is already recorded, so a redelivery is answered "duplicate
/// delivery" and could not repair it. Dropping the router's response future
/// while the compare is pending is what the server does on a disconnect;
/// the Run must still be created.
#[tokio::test]
async fn a_delivery_whose_client_went_away_still_creates_its_runs() {
    let body = include_bytes!("../../../../../scarab-forge-github/tests/fixtures/push_merge.json");
    let payload: serde_json::Value = serde_json::from_slice(body).unwrap();
    let id = |k: &str| payload[k].as_str().unwrap().to_string();
    let forge = Arc::new(FakeForge::new().with_file(".scarab/infra.yaml", INFRA_ONLY_YAML));
    forge.set_push_paths(
        &id("before"),
        &id("after"),
        scarab_forge::ChangedPaths::from_paths(["infra/main.tf".to_string()]),
    );
    let gate = forge.hold_push_paths();
    let db: Arc<InMemoryDb> = Arc::new(InMemoryDb::new());
    enable_app(&db, scarab_forge::ForgeKind::GitHub).await;
    let app = multi_forge_app_arc(db.clone(), forge.clone());

    let sig = scarab_forge_github::sign_hex(SECRET, body);
    let mut answer = Box::pin(app.oneshot(webhook_request("push", body, &sig)));
    tokio::select! {
        _ = &mut answer => panic!("the delivery was answered before the compare"),
        _ = gate.entered() => {}
    }
    drop(answer);
    gate.release();

    let created = tokio::time::timeout(std::time::Duration::from_secs(10), async {
        loop {
            if !db.active_runs().await.unwrap().is_empty() {
                return;
            }
            tokio::task::yield_now().await;
        }
    })
    .await;
    assert!(created.is_ok(), "the Run was lost with the dropped handler");
    assert_eq!(db.active_runs().await.unwrap().len(), 1);
}

/// Hold the next `method` call of `db`: the first channel fires when the
/// call got there, and the call goes on when the second is sent. Never
/// sending it is a server that stopped there.
pub(super) fn hold_next(
    db: &InMemoryDb,
    method: &'static str,
) -> (
    tokio::sync::oneshot::Receiver<()>,
    tokio::sync::oneshot::Sender<()>,
) {
    let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
    let (release_tx, release_rx) = tokio::sync::oneshot::channel::<()>();
    db.interleave_before_next(method, hold_hook(entered_tx, release_rx));
    (entered_rx, release_tx)
}

/// The hook [`hold_next`] arms.
pub(super) fn hold_hook(
    entered: tokio::sync::oneshot::Sender<()>,
    release: tokio::sync::oneshot::Receiver<()>,
) -> scarab_testkit::DbHook {
    Box::new(move || {
        Box::pin(async move {
            let _ = entered.send(());
            let _ = release.await;
        })
    })
}

/// The delivery row's begin, where a try records the delivery id.
const BEGIN_TRY: &str = "begin_delivery_try";

/// The red team's case (RT-12): the forge closes the connection while the
/// delivery id is being recorded. Recorded in the handler, before the
/// task was spawned, the id could commit with nothing spawned, and the
/// redelivery was a duplicate. Recorded inside the task, the work goes on
/// and creates the Run.
#[tokio::test]
async fn a_delivery_dropped_while_its_id_is_recorded_still_creates_its_runs() {
    let db: Arc<InMemoryDb> = Arc::new(InMemoryDb::new());
    enable_app(&db, scarab_forge::ForgeKind::GitHub).await;
    let forge = Arc::new(FakeForge::new().with_file(".scarab/ci.yaml", CI_YAML));
    let state = multi_forge_state(db.clone(), forge);
    let app = router(state.clone());
    let (entered, release) = hold_next(&db, BEGIN_TRY);

    let mut answer = Box::pin(app.clone().oneshot(push_request("delivery-1")));
    tokio::select! {
        _ = &mut answer => panic!("the delivery was answered before its id was recorded"),
        _ = entered => {}
    }
    drop(answer);
    release.send(()).unwrap();

    let running =
        scarab_server::drain_webhook_deliveries(&state, std::time::Duration::from_secs(10)).await;
    assert_eq!(running, 0);
    assert_eq!(db.active_runs().await.unwrap().len(), 1, "the Run was lost");
    let again = app.oneshot(push_request("delivery-1")).await.unwrap();
    assert_eq!(json_of(again).await["ignored"], "duplicate delivery");
}

/// RT-13: a delivery whose forge stopped waiting runs in a task no
/// connection waits for. The shutdown drain waits for it, so a rollout does
/// not kill it after its id was recorded.
#[tokio::test]
async fn the_shutdown_drain_waits_for_a_delivery_whose_client_went_away() {
    let body = include_bytes!("../../../../../scarab-forge-github/tests/fixtures/push_merge.json");
    let payload: serde_json::Value = serde_json::from_slice(body).unwrap();
    let id = |k: &str| payload[k].as_str().unwrap().to_string();
    let forge = Arc::new(FakeForge::new().with_file(".scarab/infra.yaml", INFRA_ONLY_YAML));
    forge.set_push_paths(
        &id("before"),
        &id("after"),
        scarab_forge::ChangedPaths::from_paths(["infra/main.tf".to_string()]),
    );
    let gate = forge.hold_push_paths();
    let db: Arc<InMemoryDb> = Arc::new(InMemoryDb::new());
    enable_app(&db, scarab_forge::ForgeKind::GitHub).await;
    let state = multi_forge_state(db.clone(), forge);
    let app = router(state.clone());

    let sig = scarab_forge_github::sign_hex(SECRET, body);
    let mut answer = Box::pin(app.oneshot(webhook_request("push", body, &sig)));
    tokio::select! {
        _ = &mut answer => panic!("the delivery was answered before the compare"),
        _ = gate.entered() => {}
    }
    drop(answer);

    let drain = tokio::spawn(async move {
        scarab_server::drain_webhook_deliveries(&state, std::time::Duration::from_secs(20)).await
    });
    for _ in 0..10 {
        tokio::task::yield_now().await;
    }
    assert!(
        !drain.is_finished(),
        "the drain ended while a delivery was running"
    );
    gate.release();
    assert_eq!(drain.await.unwrap(), 0);
    assert_eq!(db.active_runs().await.unwrap().len(), 1);
}

/// RT-13 / m7: deliveries run in tasks of their own, so their number is
/// bounded. A delivery that finds every slot taken is answered 503 before
/// its id is recorded, so the forge's redelivery is processed.
#[tokio::test]
async fn a_delivery_that_finds_every_slot_taken_is_answered_503_and_records_nothing() {
    let db: Arc<InMemoryDb> = Arc::new(InMemoryDb::new());
    enable_app(&db, scarab_forge::ForgeKind::GitHub).await;
    let forge = Arc::new(FakeForge::new().with_file(".scarab/ci.yaml", CI_YAML));
    let app = router(
        multi_forge_state(db.clone(), forge)
            .with_webhook_delivery_slots(1, std::time::Duration::ZERO),
    );
    let (entered, release) = hold_next(&db, BEGIN_TRY);

    let first = tokio::spawn(app.clone().oneshot(push_request("delivery-1")));
    entered.await.unwrap();
    let second = app
        .clone()
        .oneshot(push_request("delivery-2"))
        .await
        .unwrap();
    assert_eq!(second.status(), StatusCode::SERVICE_UNAVAILABLE);

    release.send(()).unwrap();
    assert_eq!(first.await.unwrap().unwrap().status(), StatusCode::ACCEPTED);
    let redelivery = app.oneshot(push_request("delivery-2")).await.unwrap();
    assert_eq!(
        redelivery.status(),
        StatusCode::ACCEPTED,
        "the refused delivery's id was recorded"
    );
}

/// m7: with a registry wired, a verified delivery without a delivery id
/// could never be deduplicated; it is refused, on both endpoints.
#[tokio::test]
async fn a_delivery_without_an_id_is_refused() {
    let db: Arc<InMemoryDb> = Arc::new(InMemoryDb::new());
    enable_app(&db, scarab_forge::ForgeKind::GitHub).await;
    let app = multi_forge_app(db.clone());

    let body = push_body();
    let sig = scarab_forge_github::sign_hex(SECRET, &body);
    let github = app
        .clone()
        .oneshot(webhook_request_with_id("push", "", &body, &sig))
        .await
        .unwrap();
    assert_eq!(github.status(), StatusCode::BAD_REQUEST);

    let body = serde_json::to_vec(&serde_json::json!({
        "ref": "refs/heads/main",
        "after": "abc123",
        "repository": { "name": "app", "owner": { "username": "acme" } }
    }))
    .unwrap();
    let sig = scarab_forge_forgejo::sign_hex(b"forgejo-secret", &body);
    let forgejo = app
        .oneshot(forgejo_request("push", "", &body, &sig))
        .await
        .unwrap();
    assert_eq!(forgejo.status(), StatusCode::BAD_REQUEST);
    assert!(db.active_runs().await.unwrap().is_empty());
}

/// RT-11: the forge fails to read the Pipeline file on every try of the
/// first delivery. Nothing was created, so the id is forgotten and the
/// answer is 502; the redelivery of the same id creates the Run. Before,
/// the first try answered "no matching pipeline" and the redelivery was a
/// duplicate. Time is paused: the retries' pauses pass at once.
#[tokio::test(start_paused = true)]
async fn a_delivery_whose_pipeline_could_not_be_read_is_repaired_by_its_redelivery() {
    let db: Arc<InMemoryDb> = Arc::new(InMemoryDb::new());
    enable_app(&db, scarab_forge::ForgeKind::GitHub).await;
    let forge = Arc::new(FakeForge::new().with_file(".scarab/ci.yaml", CI_YAML));
    let app = multi_forge_app_arc(db.clone(), forge.clone());

    forge.set_read_error(Some("502 bad gateway"));
    let first = app
        .clone()
        .oneshot(push_request("delivery-1"))
        .await
        .unwrap();
    assert_eq!(first.status(), StatusCode::BAD_GATEWAY);
    assert!(db.active_runs().await.unwrap().is_empty());

    forge.set_read_error(None);
    let redelivery = app.oneshot(push_request("delivery-1")).await.unwrap();
    assert_eq!(redelivery.status(), StatusCode::ACCEPTED);
    assert_eq!(db.active_runs().await.unwrap().len(), 1);
}

/// A read of the Pipeline file that fails once is tried again, and the
/// delivery creates its Run.
#[tokio::test(start_paused = true)]
async fn a_pipeline_read_that_fails_once_is_tried_again() {
    let db: Arc<InMemoryDb> = Arc::new(InMemoryDb::new());
    enable_app(&db, scarab_forge::ForgeKind::GitHub).await;
    let forge = Arc::new(FakeForge::new().with_file(".scarab/ci.yaml", CI_YAML));
    let app = multi_forge_app_arc(db.clone(), forge.clone());

    forge.fail_next_reads(1);
    let resp = app.oneshot(push_request("delivery-1")).await.unwrap();
    assert_eq!(resp.status(), StatusCode::ACCEPTED);
    assert_eq!(db.active_runs().await.unwrap().len(), 1);
}

/// The forge answers the read of `.scarab/` with an error that is not
/// retried (here its rate limit). Nothing was recorded, so the id is
/// forgotten and the answer is 502; the redelivery creates the Run.
#[tokio::test]
async fn a_delivery_whose_pipeline_listing_failed_is_answered_502_and_repaired() {
    let db: Arc<InMemoryDb> = Arc::new(InMemoryDb::new());
    enable_app(&db, scarab_forge::ForgeKind::GitHub).await;
    let forge = Arc::new(FakeForge::new().with_file(".scarab/ci.yaml", CI_YAML));
    let app = multi_forge_app_arc(db.clone(), forge.clone());

    forge.set_rate_limited(true);
    let first = app
        .clone()
        .oneshot(push_request("delivery-1"))
        .await
        .unwrap();
    assert_eq!(first.status(), StatusCode::BAD_GATEWAY);
    assert!(db.active_runs().await.unwrap().is_empty());

    forge.set_rate_limited(false);
    let redelivery = app.oneshot(push_request("delivery-1")).await.unwrap();
    assert_eq!(redelivery.status(), StatusCode::ACCEPTED);
    assert_eq!(db.active_runs().await.unwrap().len(), 1);
}

/// A Pipeline that invokes a library in its repository.
const INVOKES_LIB_YAML: &str = r#"
on:
  push: {}
steps:
  - { id: c, invoke: file:.scarab/lib/l.yaml }
"#;

const LIB_YAML: &str = r#"
kind: library
steps:
  - { id: inner, image: busybox, command: ["true"] }
"#;

/// Round-2 red team W2: the forge fails (three tries) to read an `invoke:`
/// library. That says nothing about the file, so the Pipeline is not
/// refused as "no library found": nothing was recorded, the id is
/// forgotten and the answer is 502; the redelivery creates the Run.
#[tokio::test(start_paused = true)]
async fn a_delivery_whose_library_could_not_be_read_is_repaired_by_its_redelivery() {
    let db: Arc<InMemoryDb> = Arc::new(InMemoryDb::new());
    enable_app(&db, scarab_forge::ForgeKind::GitHub).await;
    let forge = Arc::new(
        FakeForge::new()
            .with_file(".scarab/ci.yaml", INVOKES_LIB_YAML)
            .with_file(".scarab/lib/l.yaml", LIB_YAML),
    );
    forge.set_read_error_for(".scarab/lib/l.yaml", Some("502 bad gateway"));
    let app = multi_forge_app_arc(db.clone(), forge.clone());

    let first = app
        .clone()
        .oneshot(push_request("delivery-1"))
        .await
        .unwrap();
    assert_eq!(first.status(), StatusCode::BAD_GATEWAY);
    assert!(db.active_runs().await.unwrap().is_empty());
    assert!(
        statuses_on_push(&forge, &db).await.is_empty(),
        "no failure status for an outage"
    );

    forge.set_read_error_for(".scarab/lib/l.yaml", None);
    let redelivery = app.oneshot(push_request("delivery-1")).await.unwrap();
    assert_eq!(redelivery.status(), StatusCode::ACCEPTED);
    assert_eq!(db.active_runs().await.unwrap().len(), 1);
}

/// A library that is not in the repository is the author's mistake, not an
/// outage: the Pipeline is refused (200, listed under `refused`), and the id
/// is kept.
#[tokio::test]
async fn a_delivery_whose_library_is_missing_is_refused() {
    let db: Arc<InMemoryDb> = Arc::new(InMemoryDb::new());
    enable_app(&db, scarab_forge::ForgeKind::GitHub).await;
    let forge = Arc::new(FakeForge::new().with_file(".scarab/ci.yaml", INVOKES_LIB_YAML));
    let app = multi_forge_app_arc(db.clone(), forge);

    let first = app
        .clone()
        .oneshot(push_request("delivery-1"))
        .await
        .unwrap();
    assert_eq!(
        first.status(),
        StatusCode::OK,
        "refused, listed in the body"
    );
    let body = json_of(first).await;
    assert_eq!(body["refused"][0]["pipeline"], ".scarab/ci.yaml", "{body}");
    let again = app.oneshot(push_request("delivery-1")).await.unwrap();
    assert_eq!(json_of(again).await["ignored"], "duplicate delivery");
    assert!(db.active_runs().await.unwrap().is_empty());
}
