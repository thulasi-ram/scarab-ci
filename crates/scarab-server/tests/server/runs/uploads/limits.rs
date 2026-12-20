//! The cap, the slots and the per-person cap on unclaimed Uploads: the
//! bounds on what an upload can make the server hold.

use std::sync::atomic::Ordering;
use std::time::Duration;

use axum::body::{Body, Bytes};
use axum::http::StatusCode;
use tower::ServiceExt;

use scarab_server::state::UploadLimits;

use super::*;

/// Send `req`; its status and its `Retry-After` header, if any.
async fn status_and_retry_after(
    h: &Harness,
    req: axum::http::Request<Body>,
) -> (StatusCode, Option<String>) {
    let resp = h.app.clone().oneshot(req).await.unwrap();
    let retry = resp
        .headers()
        .get(axum::http::header::RETRY_AFTER)
        .map(|v| v.to_str().unwrap().to_string());
    (resp.status(), retry)
}

/// A cap of 1 KiB from the setting: one byte over is 413 and stores
/// nothing, the cap itself is stored, a lower `max_size` applies and a
/// higher one does not raise the cap. A declared `Content-Length` over the
/// cap is refused before the body is read.
/// Kills: an off-by-one at the cap; a partial object or row left by a
/// refusal; a client's `max_size` that raises the server's cap.
#[tokio::test]
async fn the_cap_refuses_a_larger_file_and_stores_nothing() {
    let w = world(UploadLimits::with_max_bytes(1024)).await;
    let wes = w.h.browser_session(scoped("wes")).await;
    let send = |extra: &'static str, n: usize| {
        let req = upload_req(
            &uri("f", extra),
            Auth::Cookie(&wes),
            Body::from(vec![b'x'; n]),
        );
        w.h.send(req)
    };

    for (extra, n) in [("", 1025), ("&max_size=10", 11), ("&max_size=4096", 1025)] {
        let (st, answer) = send(extra, n).await;
        assert_eq!(st, StatusCode::PAYLOAD_TOO_LARGE, "{extra} {n}: {answer}");
        assert_eq!(answer["code"], "upload_too_large", "{answer}");
    }
    assert_eq!(w.objects().await, 0, "a refused upload left an object");
    assert_eq!(w.rows_of("wes").await, 0, "a refused upload left a row");

    let (body, polled) = tripwire_body();
    let mut req = upload_req(&uri("f", ""), Auth::Cookie(&wes), body);
    req.headers_mut()
        .insert("content-length", "1025".parse().unwrap());
    let (st, answer) = w.h.send(req).await;
    assert_eq!(st, StatusCode::PAYLOAD_TOO_LARGE, "{answer}");
    assert!(
        !polled.load(Ordering::SeqCst),
        "read a body declared too large"
    );

    let (st, answer) = send("", 1024).await;
    assert_eq!(st, StatusCode::CREATED, "{answer}");
    assert_eq!(answer["size"], 1024);
    let (st, answer) = send("&max_size=10", 10).await;
    assert_eq!(st, StatusCode::CREATED, "{answer}");
    assert_eq!(w.objects().await, 2);
}

/// Four uploads of one person in progress hold the replica's four slots: a
/// fifth of hers is 429 and another person's is 503, both at once, each
/// with `Retry-After: 2`, since a slot frees up as an upload ends. A client
/// that goes away frees its slot, and the held uploads then finish.
/// Kills: a slot leaked by a dropped request (the replica would refuse
/// everyone for good); a queue that makes a request over a limit wait; a
/// slot refusal a client cannot tell from one that waiting does not clear.
#[tokio::test]
async fn uploads_in_progress_are_limited_per_person_and_per_replica() {
    let w = world(UploadLimits {
        per_person: 4,
        replica: 4,
        ..UploadLimits::default()
    })
    .await;
    let wes = w.h.browser_session(scoped("wes")).await;
    let amy = w.h.browser_session(owner("amy")).await;

    let mut held = Vec::new();
    for _ in 0..4 {
        let (body, polled, tx) = gated_body();
        let req = upload_req(&uri("held", ""), Auth::Cookie(&wes), body);
        let task = tokio::spawn(w.h.app.clone().oneshot(req));
        polled.await.expect("the handler reads the body");
        held.push((task, tx));
    }

    let fifth = upload_req(&uri("fifth", ""), Auth::Cookie(&wes), Body::from("x"));
    assert_eq!(
        status_and_retry_after(&w.h, fifth).await,
        (StatusCode::TOO_MANY_REQUESTS, Some("2".to_string()))
    );
    let other = upload_req(&uri("other", ""), Auth::Cookie(&amy), Body::from("x"));
    assert_eq!(
        status_and_retry_after(&w.h, other).await,
        (StatusCode::SERVICE_UNAVAILABLE, Some("2".to_string()))
    );

    // One client goes away: its request is dropped mid-body.
    let (task, _tx) = held.pop().unwrap();
    task.abort();
    assert!(task.await.unwrap_err().is_cancelled());
    let (st, answer) =
        w.h.send(upload_req(
            &uri("again", ""),
            Auth::Cookie(&wes),
            Body::from("x"),
        ))
        .await;
    assert_eq!(
        st,
        StatusCode::CREATED,
        "the aborted upload's slot is free: {answer}"
    );

    for (task, tx) in held {
        tx.send(Ok(Bytes::from_static(b"held"))).await.unwrap();
        drop(tx);
        let resp = task.await.unwrap().unwrap();
        assert_eq!(resp.status(), StatusCode::CREATED);
    }
    assert_eq!(w.objects().await, 4);
}

/// A body that never finishes is cut off at the total time limit,
/// answered 408, stores nothing, and gives its slot back.
/// Kills: no total limit (a slow client holds a slot and up to the cap of
/// memory for ever), or a slot kept after the cut.
#[tokio::test(start_paused = true)]
async fn a_stalled_body_times_out_and_frees_its_slot() {
    let w = world(UploadLimits {
        per_person: 1,
        body_timeout: Duration::from_secs(60),
        idle_timeout: Duration::from_secs(3600),
        ..UploadLimits::default()
    })
    .await;
    let wes = w.h.browser_session(scoped("wes")).await;
    // The sender stays alive and sends nothing: the body never ends.
    let (body, _polled, _tx) = gated_body();
    let (st, answer) =
        w.h.send(upload_req(&uri("slow", ""), Auth::Cookie(&wes), body))
            .await;
    assert_eq!(st, StatusCode::REQUEST_TIMEOUT, "{answer}");
    assert_eq!(answer["code"], "upload_timed_out", "{answer}");
    assert!(
        answer["message"]
            .as_str()
            .unwrap()
            .contains("within 60 seconds"),
        "{answer}"
    );
    assert_eq!(w.objects().await, 0);
    assert_eq!(w.rows_of("wes").await, 0);

    let (st, answer) =
        w.h.send(upload_req(
            &uri("next", ""),
            Auth::Cookie(&wes),
            Body::from("x"),
        ))
        .await;
    assert_eq!(st, StatusCode::CREATED, "{answer}");
}

/// A body that sends a chunk and then goes quiet is cut off at the idle
/// limit, long before the total one, and its slot is free again.
/// Kills: an idle limit that is not applied to each chunk, so a client
/// that sends one byte holds the slot for the whole total limit.
#[tokio::test(start_paused = true)]
async fn an_idle_body_times_out_and_frees_its_slot() {
    let w = world(UploadLimits {
        per_person: 1,
        body_timeout: Duration::from_secs(3600),
        idle_timeout: Duration::from_millis(50),
        ..UploadLimits::default()
    })
    .await;
    let wes = w.h.browser_session(scoped("wes")).await;
    let (body, _polled, tx) = gated_body();
    tx.send(Ok(Bytes::from_static(b"first"))).await.unwrap();
    let (st, answer) =
        w.h.send(upload_req(&uri("idle", ""), Auth::Cookie(&wes), body))
            .await;
    assert_eq!(st, StatusCode::REQUEST_TIMEOUT, "{answer}");
    assert!(
        answer["message"]
            .as_str()
            .unwrap()
            .contains("no bytes arrived"),
        "{answer}"
    );
    assert_eq!(w.objects().await, 0);
    drop(tx);

    let (st, answer) =
        w.h.send(upload_req(
            &uri("next", ""),
            Auth::Cookie(&wes),
            Body::from("x"),
        ))
        .await;
    assert_eq!(st, StatusCode::CREATED, "{answer}");
}

/// A file that cannot be stored is 503 and leaves nothing: its row is
/// deleted again, so it does not count against the person's cap.
/// Kills: the id answered before the file is stored (a Run would claim an
/// Upload with no bytes); a row left behind by a failed put that holds a
/// place under the cap for a day.
#[tokio::test]
async fn a_file_that_cannot_be_stored_leaves_no_row() {
    let registry = registry().await;
    let store = Arc::new(FailingPut::default());
    let (r, s) = (registry.clone(), store.clone());
    let h = harness_with(move |st| {
        st.with_forge_connections(r)
            .with_artifact_store(s)
            .with_upload_limits(UploadLimits {
                unclaimed_count: 1,
                ..UploadLimits::default()
            })
    });
    h.grant("wes", Scope::Org("acme".into()), Role::Member)
        .await;
    let wes = h.browser_session(scoped("wes")).await;
    for name in ["one", "two"] {
        let (st, answer) = h
            .send(upload_req(
                &uri(name, ""),
                Auth::Cookie(&wes),
                Body::from("x"),
            ))
            .await;
        assert_eq!(st, StatusCode::SERVICE_UNAVAILABLE, "{name}: {answer}");
    }
    use scarab_engine::stores::UploadStore;
    let held =
        h.db.unclaimed_uploads_of("wes", Timestamp(h.now().await))
            .await
            .unwrap();
    assert_eq!(held.count, 0, "a failed upload left its row");
    assert_eq!(store.deletes(), 2, "each failed put's key was deleted");
}

/// A person's unclaimed Uploads are capped by count and by bytes, counted
/// in the database, so slots that free up do not let one person fill the
/// bucket.
/// The 429 carries no `Retry-After`: waiting does not clear it, so a client
/// that retries on the header does not retry it.
/// Kills: a cap counted only in memory per replica, or not at all; a byte
/// cap that ignores the file being sent; a `Retry-After` that sends a
/// client into a retry loop that cannot succeed.
#[tokio::test]
async fn unclaimed_uploads_are_capped_per_person() {
    let w = world(UploadLimits {
        unclaimed_count: 2,
        ..UploadLimits::default()
    })
    .await;
    let wes = w.h.browser_session(scoped("wes")).await;
    let amy = w.h.browser_session(owner("amy")).await;
    for name in ["one", "two"] {
        let (st, answer) =
            w.h.send(upload_req(
                &uri(name, ""),
                Auth::Cookie(&wes),
                Body::from("x"),
            ))
            .await;
        assert_eq!(st, StatusCode::CREATED, "{answer}");
    }
    let (body, polled) = tripwire_body();
    let three = upload_req(&uri("three", ""), Auth::Cookie(&wes), body);
    assert_eq!(
        status_and_retry_after(&w.h, three).await,
        (StatusCode::TOO_MANY_REQUESTS, None)
    );
    assert!(!polled.load(Ordering::SeqCst));
    // Another person's count is their own.
    let (st, answer) =
        w.h.send(upload_req(
            &uri("amy", ""),
            Auth::Cookie(&amy),
            Body::from("x"),
        ))
        .await;
    assert_eq!(st, StatusCode::CREATED, "{answer}");

    let w = world(UploadLimits {
        unclaimed_bytes: 10,
        ..UploadLimits::default()
    })
    .await;
    let wes = w.h.browser_session(scoped("wes")).await;
    let six = || Body::from(vec![b'x'; 6]);
    let (st, answer) =
        w.h.send(upload_req(&uri("a", ""), Auth::Cookie(&wes), six()))
            .await;
    assert_eq!(st, StatusCode::CREATED, "{answer}");
    let (st, answer) =
        w.h.send(upload_req(&uri("b", ""), Auth::Cookie(&wes), six()))
            .await;
    assert_eq!(st, StatusCode::TOO_MANY_REQUESTS, "{answer}");
    assert_eq!(w.objects().await, 1);
    assert_eq!(w.rows_of("wes").await, 1);
}
