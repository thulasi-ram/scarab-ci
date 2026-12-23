//! What a Plugin endpoint's grants are bound to, over the harness of
//! [`super::endpoint_oauth`]: the installation the person consented to
//! (git-bug e2b1bc6), whatever URL the token names. And the challenge of a
//! 401, which is built from the request's path (git-bug 481293e).

use axum::body::Body;
use axum::http::{Request, StatusCode};

use super::endpoint_oauth::{
    as_bearer, call_endpoint, connect, consent, error_of, exchange, listing, login, refresh, send,
    verifier, world, World, CLIENT, ID, NAME, PUBLIC, PUBLISHER, REDIRECT,
};

/// Everything a consent leads to is refused: `access`, `secret`, and the
/// unused `code` of verifier `seed`.
async fn nothing_works(w: &World, access: &str, secret: &str, code: &str, seed: char) {
    let (called, _) = call_endpoint(&w.app, access, "ok").await;
    let (refreshed, refresh_error) = refresh(&w.app, secret).await;
    let (exchanged, code_error) = exchange(&w.app, code, CLIENT, REDIRECT, &verifier(seed)).await;
    assert_eq!(
        [
            ("the access token", called, ""),
            ("the refresh secret", refreshed, error_of(&refresh_error)),
            ("the unused code", exchanged, error_of(&code_error)),
        ],
        [
            ("the access token", StatusCode::UNAUTHORIZED, ""),
            (
                "the refresh secret",
                StatusCode::BAD_REQUEST,
                "invalid_grant"
            ),
            ("the unused code", StatusCode::BAD_REQUEST, "invalid_grant"),
        ]
    );
    assert!(w.plugin_saw().is_empty(), "the plugin was reached");
}

/// A token, a refresh secret and a code whose URL names an installation that
/// is not the one consented to give nothing, though all three are live.
#[tokio::test]
async fn a_grant_for_another_installation_gives_nothing_at_the_one_its_url_names() {
    let Some(w) = world().await else {
        return;
    };
    let (access, secret) = connect(&w, 'a').await;
    let code = consent(&w, CLIENT, REDIRECT, &verifier('b')).await;
    for table in ["oauth_grants", "oauth_authorization_codes"] {
        let sql = format!("UPDATE {table} SET installation_id = '0000000002'");
        sqlx::query(&sql).execute(&w.tdb.pool).await.unwrap();
    }
    nothing_works(&w, &access, &secret, &code, 'b').await;
    w.cleanup().await;
}

/// An uninstall while the OAuth server is off revokes the grants all the
/// same, so nothing of them works when it is on again.
#[tokio::test]
async fn an_uninstall_while_the_oauth_server_is_off_ends_the_grants() {
    let Some(w) = world().await else {
        return;
    };
    let (access, secret) = connect(&w, 'a').await;
    let code = consent(&w, CLIENT, REDIRECT, &verifier('b')).await;
    let off = w.app_with(&[PUBLISHER], false);
    let ada = login(&off, "ada-code").await;
    let ada = ada["session"].as_str().unwrap();
    let uri = format!("/v1/orgs/acme/plugins/{NAME}");
    let status = as_bearer(&off, "DELETE", &uri, ada, None).await;
    assert_eq!(status, StatusCode::OK);

    let live: i64 = sqlx::query_scalar(
        "SELECT (SELECT count(*) FROM oauth_grants WHERE revoked_at IS NULL)
              + (SELECT count(*) FROM api_tokens WHERE kind = 'oauth' AND revoked_at IS NULL)",
    )
    .fetch_one(&w.tdb.pool)
    .await
    .unwrap();
    assert_eq!(live, 0, "a grant or a token is still live");
    nothing_works(&w, &access, &secret, &code, 'b').await;
    w.cleanup().await;
}

/// The challenge names the metadata of the path asked for, as it was asked
/// for: a quote, a comma or a line break in a segment stays encoded and adds
/// no parameter to the header.
#[tokio::test]
async fn a_path_segment_cannot_change_the_challenge() {
    let Some(w) = world().await else {
        return;
    };
    for (org, id, path) in [
        ("acme", ID, "mcp"),
        (
            "x%22%2C%20error%3D%22invalid_token%22%2C%20scope%3D%22y",
            ID,
            "mcp",
        ),
        ("acme%0D%0AX-Evil%3A%201", ID, "mcp"),
        ("acme", "%22%5C", "m%22cp/%0Alist"),
        ("a%2Fb", ID, "mcp"),
        ("caf%C3%A9", ID, "mcp"),
    ] {
        let uri = format!("/v1/orgs/{org}/plugin-installations/{id}/endpoints/{path}");
        let req = Request::builder()
            .method("POST")
            .uri(&uri)
            .header("content-type", "application/json")
            .body(Body::from(listing("ok")))
            .unwrap();
        let resp = send(&w.app, req).await;
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED, "{uri}");
        assert!(resp.headers().get("x-evil").is_none(), "{uri}");
        let challenge = resp.headers().get("www-authenticate");
        assert_eq!(
            challenge.and_then(|v| v.to_str().ok()),
            Some(
                format!(
                    "Bearer resource_metadata=\"{PUBLIC}/.well-known/oauth-protected-resource{uri}\""
                )
                .as_str()
            ),
            "{uri}"
        );
    }
    w.cleanup().await;
}
