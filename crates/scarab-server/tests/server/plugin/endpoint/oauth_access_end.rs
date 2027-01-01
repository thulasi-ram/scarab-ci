//! When a connected app's access ends with its person's, and how long it lasts
//! where tokens are short (ADR-0111 §3, §6), in the world of [`super::oauth`].

use axum::http::StatusCode;
use scarab_server::router;

use super::oauth::*;

/// Amy connected an app and consented to another that has not fetched its
/// token yet, when an owner ends her access.
/// Kills: a connected app that goes on reading as somebody who is out, now, by
/// its refresh token, or by a code spent afterwards.
#[tokio::test]
async fn a_removed_person_s_connected_apps_stop() {
    let Some(w) = world().await else {
        return;
    };
    sqlx::query("INSERT INTO principals (id, handle, created_at) VALUES ('amy', 'amy', 0)")
        .execute(&w.tdb.pool)
        .await
        .unwrap();
    let (access, secret) = connect(&w, 'a').await;
    let v = verifier('b');
    let code = consent(&w, CLIENT, REDIRECT, &v).await;
    assert_eq!(call_endpoint(&w.app, &access, "ok").await.0, StatusCode::OK);

    crate::common::end_access(&w.pg, "amy").await;
    let (status, _) = call_endpoint(&w.app, &access, "ok").await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let (status, answer) = refresh(&w.app, &secret).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{answer}");
    let (status, answer) = exchange(&w.app, &code, CLIENT, REDIRECT, &v).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{answer}");
    w.cleanup().await;
}

/// The server makes tokens for one day at most.
/// Kills: a connected app that lasts its usual 90 days where no token may.
#[tokio::test]
async fn a_connected_app_lasts_no_longer_than_a_token_may() {
    let Some(mut w) = world().await else {
        return;
    };
    let limits = scarab_server::config::CredentialLimits {
        token_days: 1,
        ..Default::default()
    };
    let st = state(&w.pg, &w.clock, &w.fetcher, &w.upstream, &[PUBLISHER], true);
    w.app = router(st.with_credential_limits(limits));
    connect(&w, 'a').await;
    let expires_at: i64 = sqlx::query_scalar("SELECT expires_at FROM oauth_grants")
        .fetch_one(&w.tdb.pool)
        .await
        .unwrap();
    assert_eq!(expires_at, CLOCK_START_MS + 24 * 60 * 60 * 1000);
    w.cleanup().await;
}
