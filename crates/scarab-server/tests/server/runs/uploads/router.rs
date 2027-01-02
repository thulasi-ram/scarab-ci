//! Who may upload, what the row records, and what is refused before the
//! body is read.

use std::sync::atomic::Ordering;
use std::sync::Arc;

use axum::body::Body;
use axum::http::StatusCode;
use serde_json::Value;
use sha2::{Digest, Sha256};

use scarab_engine::ports::{SignedInVia, Upload, UPLOAD_TTL_MS};
use scarab_engine::stores::UploadStore;
use scarab_identity::{LoginKind, PrincipalTokenKind};
use scarab_server::state::UploadLimits;
use scarab_server::step_up::ops;
use scarab_server::{router, AppState, LogService};
use scarab_storage::ObjectStore;
use scarab_testkit::{FakeClock, InMemoryDb, InMemoryObjectStore};

use super::*;

/// The stored row of a 201's answer, after checking the answer against it
/// and the object against `bytes`.
async fn stored(
    db: &InMemoryDb,
    store: &InMemoryObjectStore,
    answer: &Value,
    bytes: &[u8],
) -> Upload {
    let id = answer["id"].as_str().expect("an id");
    let row = db.upload(id).await.unwrap().expect("a row");
    let sha = format!("{:x}", Sha256::digest(bytes));
    assert_eq!(answer["sha256"], sha.as_str(), "{answer}");
    assert_eq!(answer["size"], bytes.len() as u64, "{answer}");
    assert_eq!(row.sha256, sha);
    assert_eq!(row.size, bytes.len() as u64);
    assert_eq!(row.object_key, format!("uploads/{id}"));
    assert_eq!(store.get(&row.object_key).await.unwrap(), bytes);
    assert_eq!(answer["expires_at"], row.expires_at.0, "{answer}");
    assert_eq!(row.expires_at.0, row.created_at.0 + UPLOAD_TTL_MS);
    assert_eq!(row.claimed_by_run, None);
    row
}

/// A Member stores a file by cookie, by a CLI session presented as Bearer
/// and by an issued token, and each row records how. The Project is stored
/// as the registry spells it (`Web`), not as typed (`web`), so the Run that
/// claims it compares the same names.
/// Kills: object bytes or digest that differ from the body; a row keyed by
/// the typed name; a `signed_in_via` that cannot tell a browser from the
/// CLI or a token; a token row without its token id.
#[tokio::test]
async fn a_member_uploads_and_the_row_records_how_they_signed_in() {
    let w = world(UploadLimits::default()).await;
    let browser = w.h.browser_session(scoped("wes")).await;
    let cli = w.h.session(scoped("wes"), LoginKind::Api).await;
    let pat = token(&w.h, "wes", "wes-ci", PrincipalTokenKind::Issued, None).await;

    let cases: [(Auth<'_>, &[u8], SignedInVia, Option<&str>); 3] = [
        (
            Auth::Cookie(&browser),
            b"release notes\n",
            SignedInVia::Session,
            None,
        ),
        (
            Auth::Bearer(&cli.id),
            // A file is stored as sent, also one with a NUL or its JSON escape.
            b"\x00\x01\\u0000binary\xff",
            SignedInVia::CliSession,
            None,
        ),
        (
            Auth::Bearer(&pat),
            b"from a token",
            SignedInVia::ApiToken,
            Some("wes-ci"),
        ),
    ];
    for (auth, bytes, via, token_id) in cases {
        let (st, answer) =
            w.h.send(upload_req(
                &uri("notes.md", ""),
                auth,
                Body::from(bytes.to_vec()),
            ))
            .await;
        assert_eq!(st, StatusCode::CREATED, "{via:?}: {answer}");
        assert_eq!(answer["filename"], "notes.md");
        let row = stored(&w.h.db, &w.store, &answer, bytes).await;
        assert_eq!((row.org.as_str(), row.project.as_str()), ("acme", "Web"));
        assert_eq!(row.uploader, "wes");
        assert_eq!(row.signed_in_via, via);
        assert_eq!(row.api_token_id.as_deref(), token_id);
    }
}

/// A server started with `SCARAB_DEV_INSECURE` and no login: the caller is
/// the synthetic Owner, with no session or token behind it.
/// Kills: a caller with no `via` mapped to a value the table's CHECK
/// refuses (a 500 on Postgres), or refused outright.
#[tokio::test]
async fn the_dev_insecure_caller_uploads_as_dev_insecure() {
    let registry = registry().await;
    let store = Arc::new(InMemoryObjectStore::new());
    let db = Arc::new(InMemoryDb::new());
    let logs = Arc::new(LogService::new(
        Arc::new(InMemoryObjectStore::new()),
        db.clone(),
    ));
    let st = AppState::new(db.clone(), Arc::new(FakeClock::new(T0)), logs)
        .with_forge_connections(registry)
        .with_artifact_store(store.clone());
    let app = router(st);
    let req = upload_req(&uri("a.txt", ""), Auth::Nobody, Body::from("dev"));
    let resp = tower::ServiceExt::oneshot(app, req).await.unwrap();
    let status = resp.status();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let answer: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    assert_eq!(status, StatusCode::CREATED, "{bytes:?}");
    let row = stored(&db, &store, &answer, b"dev").await;
    assert_eq!(row.signed_in_via, SignedInVia::DevInsecure);
    assert_eq!(row.uploader, "anonymous");
}

/// Every refusal of who the caller is comes before one byte of the body is
/// read: nobody, a Viewer, a cookie without its CSRF token, a token whose
/// list lacks `repo.upload`, and an app's OAuth token.
/// Kills: a handler that reads (or a layer that buffers) the body before it
/// authorizes; a CSRF check skipped on this route; a token's operation list
/// not applied to it; an OAuth token accepted on a core route.
#[tokio::test]
async fn refusals_of_the_caller_come_before_the_body_is_read() {
    let w = world(UploadLimits::default()).await;
    let reader = w.h.browser_session(scoped("rita")).await;
    let member = w.h.browser_session(scoped("wes")).await;
    let reads_only = token(
        &w.h,
        "wes",
        "wes-read",
        PrincipalTokenKind::Issued,
        Some(&["run.read"]),
    )
    .await;
    let app = token(&w.h, "wes", "wes-app", PrincipalTokenKind::Oauth, None).await;

    let cases: Vec<(&str, Auth<'_>, StatusCode, Option<&str>)> = vec![
        ("nobody", Auth::Nobody, StatusCode::UNAUTHORIZED, None),
        (
            "a Viewer",
            Auth::Cookie(&reader),
            StatusCode::FORBIDDEN,
            None,
        ),
        (
            "a cookie without its CSRF token",
            Auth::CookieWithoutCsrf(&member),
            StatusCode::FORBIDDEN,
            None,
        ),
        (
            "a token without repo.upload",
            Auth::Bearer(&reads_only),
            StatusCode::FORBIDDEN,
            Some("operation_not_granted"),
        ),
        // An OAuth token is accepted only at its audience: on a core route it
        // authenticates nothing.
        (
            "an app's OAuth token",
            Auth::Bearer(&app),
            StatusCode::UNAUTHORIZED,
            None,
        ),
    ];
    for (who, auth, want, code) in cases {
        let (body, polled) = tripwire_body();
        let (st, answer) = w.h.send(upload_req(&uri("x", ""), auth, body)).await;
        assert_eq!(st, want, "{who}: {answer}");
        if let Some(code) = code {
            assert_eq!(answer["code"], code, "{who}: {answer}");
        }
        assert!(!polled.load(Ordering::SeqCst), "{who}: the body was read");
    }
    assert_eq!(w.objects().await, 0);
    assert_eq!(w.rows_of("wes").await, 0);
}

/// `repo.upload` is not an operation a Plugin may use for its caller, so
/// PluginApi never serves the route (the handler refuses a Plugin caller
/// too, as a second guard).
/// Kills: `repo.upload` added to the delegable list.
#[test]
fn an_app_cannot_be_given_the_upload_operation() {
    assert!(!ops::DELEGABLE_OPERATIONS.contains(&"repo.upload"));
    assert!(ops::delegable(&ops::REPO_UPLOAD).is_err());
}

/// A Project the org does not have is 404, before the body is read: an
/// Owner cannot park a file against an arbitrary name.
/// Kills: a check that answers Ok when the registry does not know the
/// repository.
#[tokio::test]
async fn an_upload_to_a_project_the_org_lacks_is_404() {
    let w = world(UploadLimits::default()).await;
    let amy = w.h.browser_session(owner("amy")).await;
    for path in [
        "/v1/repos/acme/nope/uploads?filename=x",
        "/v1/repos/globex/Web/uploads?filename=x",
    ] {
        let (body, polled) = tripwire_body();
        let (st, answer) = w.h.send(upload_req(path, Auth::Cookie(&amy), body)).await;
        assert_eq!(st, StatusCode::NOT_FOUND, "{path}: {answer}");
        assert!(!polled.load(Ordering::SeqCst), "{path}: the body was read");
    }
    assert_eq!(w.objects().await, 0);
    // The registry was asked, and still holds only `acme/Web`.
    assert_eq!(
        scarab_forge::ForgeConnectionStore::project_named(w.registry.as_ref(), "acme", "web")
            .await
            .unwrap()
            .as_deref(),
        Some("Web")
    );
}

/// The stored name is the sent one with its control and bidirectional
/// characters removed; a name with nothing left is 400.
/// Kills: a raw name stored, which the UI and the MCP Plugin then show with
/// a right-to-left override in it.
#[tokio::test]
async fn the_stored_file_name_has_no_control_or_bidi_characters() {
    let w = world(UploadLimits::default()).await;
    let wes = w.h.browser_session(scoped("wes")).await;
    // "re" U+202E "lease" BEL ".md", percent-encoded.
    let (st, answer) =
        w.h.send(upload_req(
            &uri("re%E2%80%AElease%07.md", ""),
            Auth::Cookie(&wes),
            Body::from("x"),
        ))
        .await;
    assert_eq!(st, StatusCode::CREATED, "{answer}");
    assert_eq!(answer["filename"], "release.md");
    let row = stored(&w.h.db, &w.store, &answer, b"x").await;
    assert_eq!(row.filename, "release.md");

    let (body, polled) = tripwire_body();
    let (st, answer) =
        w.h.send(upload_req(
            &uri("%E2%80%8F%09", ""),
            Auth::Cookie(&wes),
            body,
        ))
        .await;
    assert_eq!(st, StatusCode::BAD_REQUEST, "{answer}");
    assert!(!polled.load(Ordering::SeqCst));
}

/// A Project whose repository its connection no longer reaches is 409, as a
/// dispatch of it is, before the body is read: no Run of it could take the
/// file.
/// Kills: a file parked against a repository no Run can start from.
#[tokio::test]
async fn an_upload_to_an_unreachable_repository_is_409() {
    let w = world(UploadLimits::default()).await;
    let wes = w.h.browser_session(scoped("wes")).await;
    scarab_forge::ForgeConnectionStore::mark_repo_unreachable(
        w.registry.as_ref(),
        "fj",
        &scarab_forge::RepoRef {
            owner: "acme".into(),
            name: "Web".into(),
        },
        5,
    )
    .await
    .unwrap();
    let (body, polled) = tripwire_body();
    let (st, answer) =
        w.h.send(upload_req(&uri("x", ""), Auth::Cookie(&wes), body))
            .await;
    assert_eq!(st, StatusCode::CONFLICT, "{answer}");
    assert!(!polled.load(Ordering::SeqCst), "the body was read");
    assert_eq!(w.objects().await, 0);
    assert_eq!(w.rows_of("wes").await, 0);
}
