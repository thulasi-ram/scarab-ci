//! A Forgejo event sent to both hooks while its repository's hook moves to
//! the connection's own endpoint (review A1), with the store's writes put
//! between a delivery's steps: in-process, on the in-memory store, whose
//! interleaving hook places the move's mark exactly where a concurrent
//! mover would land it.

use std::sync::Arc;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use tower::ServiceExt;

use scarab_engine::stores::*;
use scarab_forge::{ForgeConnectionStore, ForgeKind, ForgePort, RepoHook, RepoRef};
use scarab_secrets::SecretScope;
use scarab_server::{router, AppState, LogService, FORGE_CREDENTIALS_ORG};
use scarab_testkit::{FakeClock, FakeForge, FakeSecrets, InMemoryDb, InMemoryObjectStore};

use crate::triggers::webhook::{enable_app, CI_YAML};

const SHARED_SECRET: &[u8] = b"forgejo-secret";
const OWN_SECRET: &str = "acme-conn-own-secret";

fn app(db: Arc<InMemoryDb>) -> axum::Router {
    app_with(
        db,
        Arc::new(FakeClock::new(1_000)),
        Arc::new(FakeForge::new().with_file(".scarab/ci.yaml", CI_YAML)),
    )
}

/// The app on `db`, reading the time from `clock` and `.scarab/` from
/// `forge`.
fn app_with(db: Arc<InMemoryDb>, clock: Arc<FakeClock>, forge: Arc<FakeForge>) -> axum::Router {
    let logs = Arc::new(LogService::new(
        Arc::new(InMemoryObjectStore::new()),
        db.clone(),
    ));
    let forge: Arc<dyn ForgePort> = forge;
    let secrets = FakeSecrets::new().with_secret(
        &SecretScope::Org {
            org: FORGE_CREDENTIALS_ORG.into(),
        },
        "acme-conn-webhook-secret",
        OWN_SECRET.as_bytes(),
    );
    router(
        AppState::new(db.clone(), clock, logs)
            .with_forgejo_webhook_secret(SHARED_SECRET.to_vec())
            .with_forge_connections(db)
            .with_secrets(Arc::new(secrets))
            .with_forge(forge),
    )
}

fn acme_app() -> RepoRef {
    RepoRef {
        owner: "acme".into(),
        name: "app".into(),
    }
}

/// A push of `acme/app`, posted to `uri`, signed with `secret`.
fn push(uri: &str, secret: &[u8], delivery: &str) -> Request<Body> {
    let body = serde_json::to_vec(&serde_json::json!({
        "ref": "refs/heads/main",
        "before": "aaaa000",
        "after": "aaaa001",
        "repository": { "name": "app", "owner": { "username": "acme" } },
        "sender": { "username": "pusher", "id": 7 }
    }))
    .unwrap();
    Request::builder()
        .method("POST")
        .uri(uri)
        .header("content-type", "application/json")
        .header("x-forgejo-event", "push")
        .header("x-forgejo-delivery", delivery)
        .header(
            "x-forgejo-signature",
            scarab_forge_forgejo::sign_hex(secret, &body),
        )
        .body(Body::from(body))
        .unwrap()
}

async fn send(app: &axum::Router, req: Request<Body>) -> (StatusCode, serde_json::Value) {
    let resp = app.clone().oneshot(req).await.unwrap();
    let status = resp.status();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    (status, serde_json::from_slice(&bytes).unwrap_or_default())
}

/// The copy on the shared endpoint reads the repository as not moved and
/// takes the move's id; the move marks it moved before that copy decides
/// anything. The copy still runs, and the copy on the connection's endpoint
/// is its duplicate: one Run.
/// Kills: reading the repository's hook a second time when deciding which
/// endpoint reaches it (the first copy is finished as "repository not
/// enabled" under the move's id, the second is answered as its duplicate,
/// and the event starts no Run).
#[tokio::test]
async fn the_move_marking_the_repo_between_a_copys_steps_still_runs_it_once() {
    let db = Arc::new(InMemoryDb::new());
    enable_app(&db, ForgeKind::Forgejo).await;
    let app = app(db.clone());
    let marker = db.clone();
    db.interleave_before_next(
        "begin_delivery_try",
        Box::new(move || {
            Box::pin(async move {
                marker
                    .set_repo_hook("acme-conn", &acme_app(), RepoHook::Own)
                    .await
                    .unwrap();
            })
        }),
    );

    let (status, body) = send(&app, push("/webhooks/forgejo", SHARED_SECRET, "old-hook-1")).await;
    assert!(
        !db.interleave_armed(),
        "the mark landed inside the delivery"
    );
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    let (status, body) = send(
        &app,
        push(
            "/webhooks/forgejo/acme-conn",
            OWN_SECRET.as_bytes(),
            "new-hook-1",
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["ignored"], "duplicate delivery", "{body}");
    assert_eq!(db.active_runs().await.unwrap().len(), 1);
}

/// The copy on the shared endpoint reads the repository as not moved and
/// takes the move's id; the move then marks it moved, and the copy on the
/// connection's endpoint is processed whole before the first records
/// anything. The second copy takes the move's id too, as the repository
/// was marked moved within the hour, so the first copy is its duplicate:
/// one Run.
/// Kills: a copy of a repository marked moved that takes its own delivery
/// id while no delivery is recorded under the move's id yet (both copies
/// run).
#[tokio::test]
async fn a_copy_after_the_mark_and_one_read_before_it_meet_on_the_moves_id() {
    let db = Arc::new(InMemoryDb::new());
    enable_app(&db, ForgeKind::Forgejo).await;
    let app = app(db.clone());
    let (marker, second) = (db.clone(), app.clone());
    let answered = Arc::new(std::sync::Mutex::new(None));
    let out = answered.clone();
    db.interleave_before_next(
        "begin_delivery_try",
        Box::new(move || {
            Box::pin(async move {
                marker
                    .set_repo_hook("acme-conn", &acme_app(), RepoHook::Own)
                    .await
                    .unwrap();
                let copy = push(
                    "/webhooks/forgejo/acme-conn",
                    OWN_SECRET.as_bytes(),
                    "new-hook-1",
                );
                *out.lock().unwrap() = Some(send(&second, copy).await);
            })
        }),
    );

    let (status, body) = send(&app, push("/webhooks/forgejo", SHARED_SECRET, "old-hook-1")).await;
    let (second_status, second_body) = answered
        .lock()
        .unwrap()
        .take()
        .expect("the second copy ran inside the first");
    assert_eq!(second_status, StatusCode::ACCEPTED, "{second_body}");
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["ignored"], "duplicate delivery", "{body}");
    assert_eq!(db.active_runs().await.unwrap().len(), 1);
}

/// A copy whose try ends 502 with one Pipeline decided, replayed from
/// Forgejo more than an hour later while the repository has not moved, is
/// a later try of that copy: only the undecided Pipeline runs.
/// Kills: matching an unfinished delivery under the move's id only within
/// the hour (the replay is a first try under its own id, and the decided
/// Pipeline runs again).
#[tokio::test]
async fn a_copy_left_unfinished_is_tried_again_under_the_moves_id_after_the_hour() {
    let db = Arc::new(InMemoryDb::new());
    let clock = Arc::new(FakeClock::new(1_000));
    db.use_clock(clock.clone());
    enable_app(&db, ForgeKind::Forgejo).await;
    let forge = Arc::new(
        FakeForge::new()
            .with_file(".scarab/a.yaml", CI_YAML)
            .with_file(".scarab/c.yaml", CI_YAML),
    );
    forge.set_read_error_for(".scarab/c.yaml", Some("502 bad gateway"));
    let app = app_with(db.clone(), clock.clone(), forge.clone());

    let (status, body) = send(&app, push("/webhooks/forgejo", SHARED_SECRET, "old-hook-1")).await;
    assert_eq!(status, StatusCode::BAD_GATEWAY, "{body}");
    assert_eq!(db.active_runs().await.unwrap().len(), 1);

    clock.advance(2 * 60 * 60 * 1000);
    forge.set_read_error_for(".scarab/c.yaml", None);
    let (status, body) = send(&app, push("/webhooks/forgejo", SHARED_SECRET, "old-hook-1")).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    assert_eq!(
        db.active_runs().await.unwrap().len(),
        2,
        "only c runs: {body}"
    );
}
