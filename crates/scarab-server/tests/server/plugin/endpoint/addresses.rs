//! Readable addresses of Plugin endpoints (ADR-0102), over the harness of
//! [`super::oauth`]: what a move, a stop and an uninstall end, what
//! a caller without a token learns, and who may change an address. That each
//! change asks for a passkey is in `auth/step_up/conditional`.

use std::collections::BTreeMap;
use std::sync::Arc;

use axum::body::Body;
use axum::http::{HeaderMap, Request, StatusCode};
use axum::Router;
use serde_json::{json, Value};

use scarab_db_postgres::PostgresDb;
use scarab_forge::ForgeConnectionStore;
use scarab_identity::{Binding, BindingOrigin, Role, Scope};
use scarab_plugin::PluginStore;
use scarab_server::router;
use scarab_testkit::SeedRoles;

use super::oauth::{
    as_browser, authorization, browser, call_endpoint, connect, error_of, exchange, installation,
    listing, login, manifest, read, refresh, send, state, verifier, world, World, CLIENT,
    CLOCK_START_MS, ID, NAME, PUBLIC, PUBLISHER, REDIRECT,
};

/// A second installation of the same Plugin.
const ID2: &str = "0000000002";
const ADDRESS: &str = "https://ci.example.com/v1/plugins/acme/mcp";

/// `w`'s server with addresses and the Org list; sessions are its own.
fn app(w: &World, oauth_on: bool) -> Router {
    app_at(w, PUBLIC, oauth_on)
}

/// ... at `public_url`.
fn app_at(w: &World, public_url: &str, oauth_on: bool) -> Router {
    let st = state(
        &w.pg,
        &w.clock,
        &w.fetcher,
        &w.upstream,
        &[PUBLISHER],
        oauth_on,
    );
    router(
        st.with_public_url(public_url)
            .with_plugin_endpoint_addresses(w.pg.clone())
            .with_forge_connections(w.pg.clone())
            .with_security_events(w.pg.clone()),
    )
}

/// The world with `mcp-2` installed beside the first one.
async fn addressed_world() -> Option<World> {
    let mut w = world().await?;
    w.pg.record_org("acme").await.unwrap();
    PluginStore::install(&*w.pg, &installation(ID2, "mcp-2"))
        .await
        .unwrap();
    w.app = app(&w, true);
    w.ada = session(&w.app, "ada-code").await;
    w.amy = browser(&w.app, "amy-code").await;
    Some(w)
}

async fn session(app: &Router, credential: &str) -> String {
    let v = login(app, credential).await;
    v["session"].as_str().unwrap().to_string()
}

/// An API call with `who`'s session.
async fn api(
    app: &Router,
    who: &str,
    method: &str,
    uri: &str,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let req = Request::builder()
        .method(method)
        .uri(uri)
        .header("content-type", "application/json")
        .header("authorization", format!("Bearer {who}"))
        .body(body.map_or_else(Body::empty, |b| Body::from(b.to_string())))
        .unwrap();
    let (status, text) = read(send(app, req).await).await;
    let value = serde_json::from_str(&text).unwrap_or(Value::String(text));
    (status, value)
}

const ADDRESSES: &str = "/v1/orgs/acme/plugin-addresses";

fn target(id: &str, version: i64) -> Value {
    json!({ "installation_id": id, "endpoint_path": "mcp", "version": version })
}

/// ada points `label` of `acme` at installation `id`.
async fn set(w: &World, label: &str, id: &str, version: i64) -> (StatusCode, Value) {
    let uri = format!("{ADDRESSES}/{label}");
    api(&w.app, &w.ada, "PUT", &uri, Some(target(id, version))).await
}

/// ... and it works.
async fn set_ok(w: &World, label: &str, id: &str, version: i64) -> Value {
    let (status, body) = set(w, label, id, version).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    body
}

async fn stop(w: &World, label: &str, version: i64) -> (StatusCode, Value) {
    let uri = format!("{ADDRESSES}/{label}/stop");
    let body = json!({ "version": version });
    api(&w.app, &w.ada, "POST", &uri, Some(body)).await
}

/// ada's `kill` or `enable` of installation `name`.
async fn switch(w: &World, name: &str, which: &str) {
    let uri = format!("/v1/orgs/acme/plugins/{name}/{which}");
    let (status, body) = api(&w.app, &w.ada, "POST", &uri, None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
}

async fn uninstall(app: &Router, who: &str, name: &str) {
    let uri = format!("/v1/orgs/acme/plugins/{name}");
    let (status, body) = api(app, who, "DELETE", &uri, None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
}

/// amy's consent at [`ADDRESS`] on a page that showed `id`.
async fn consent_seeing(w: &World, id: Option<&str>, seed: char) -> (StatusCode, Value) {
    let mut body = authorization(CLIENT, REDIRECT, &verifier(seed), "S256");
    body["resource"] = json!(ADDRESS);
    body["operations"] = json!(["run.read"]);
    if let Some(id) = id {
        body["installation_id"] = json!(id);
        body["endpoint_path"] = json!("mcp");
    }
    as_browser(&w.app, &w.amy, "/v1/oauth/consent", &body).await
}

/// ... and it works: the code.
async fn code_at(w: &World, id: &str, seed: char) -> String {
    let (status, answer) = consent_seeing(w, Some(id), seed).await;
    assert_eq!(status, StatusCode::OK, "{answer}");
    let to = reqwest::Url::parse(answer["redirect_to"].as_str().unwrap()).unwrap();
    let pairs: BTreeMap<String, String> = to.query_pairs().into_owned().collect();
    pairs["code"].clone()
}

/// amy's app connected through [`ADDRESS`]: (access token, refresh secret).
async fn connect_at(w: &World, id: &str, seed: char) -> (String, String) {
    let code = code_at(w, id, seed).await;
    let (status, t) = exchange(&w.app, &code, CLIENT, REDIRECT, &verifier(seed)).await;
    assert_eq!(status, StatusCode::OK, "{t}");
    let part = |k: &str| t[k].as_str().unwrap().to_string();
    (part("access_token"), part("refresh_token"))
}

/// The endpoint called at [`ADDRESS`] with access token `token`.
async fn call_at(app: &Router, token: &str) -> StatusCode {
    let req = Request::builder()
        .method("POST")
        .uri("/v1/plugins/acme/mcp")
        .header("content-type", "application/json")
        .header("authorization", format!("Bearer {token}"))
        .body(Body::from(listing("ok")))
        .unwrap();
    send(app, req).await.status()
}

/// What each part of a consent at [`ADDRESS`] gives now: the access token,
/// the refresh secret, and the unused `code` of verifier `seed`.
async fn given(
    w: &World,
    (access, secret): &(String, String),
    code: &str,
    seed: char,
) -> [(StatusCode, String); 3] {
    let called = call_at(&w.app, access).await;
    let (refreshed, r) = refresh(&w.app, secret).await;
    let (exchanged, e) = exchange(&w.app, code, CLIENT, REDIRECT, &verifier(seed)).await;
    [
        (called, String::new()),
        (refreshed, error_of(&r).to_string()),
        (exchanged, error_of(&e).to_string()),
    ]
}

/// Nothing: a 401, and `invalid_grant` twice.
fn nothing() -> [(StatusCode, String); 3] {
    [
        (StatusCode::UNAUTHORIZED, String::new()),
        (StatusCode::BAD_REQUEST, "invalid_grant".into()),
        (StatusCode::BAD_REQUEST, "invalid_grant".into()),
    ]
}

/// A person connects at the readable address, and only there: their token is
/// refused at the long address of the same endpoint, and one for the long
/// address is refused here.
#[tokio::test]
async fn a_token_is_good_at_the_address_it_was_granted_for() {
    let Some(w) = addressed_world().await else {
        return;
    };
    let made = set_ok(&w, "mcp", ID, 0).await;
    assert_eq!(made["url"], ADDRESS, "{made}");
    assert_eq!(made["installation_name"], NAME, "{made}");

    let mut asked = authorization(CLIENT, REDIRECT, &verifier('a'), "S256");
    asked["resource"] = json!(ADDRESS);
    let uri = "/v1/oauth/authorization-requests";
    let (status, page) = as_browser(&w.app, &w.amy, uri, &asked).await;
    assert_eq!(status, StatusCode::OK, "{page}");
    assert_eq!(page["installation_id"], ID);
    assert_eq!(page["installation_name"], NAME);
    assert_eq!(page["resource"], ADDRESS);

    let (at_address, secret) = connect_at(&w, ID, 'a').await;
    let (at_long, _) = connect(&w, 'b').await;
    assert_eq!(call_at(&w.app, &at_address).await, StatusCode::OK);
    assert_eq!(
        call_endpoint(&w.app, &at_long, "ok").await.0,
        StatusCode::OK
    );
    assert_eq!(w.plugin_saw().len(), 2);
    let crossed = [
        call_endpoint(&w.app, &at_address, "ok").await.0,
        call_at(&w.app, &at_long).await,
    ];
    assert_eq!(crossed, [StatusCode::UNAUTHORIZED; 2]);
    assert_eq!(w.plugin_saw().len(), 2);
    let (status, refreshed) = refresh(&w.app, &secret).await;
    assert_eq!(status, StatusCode::OK, "{refreshed}");
    w.cleanup().await;
}

/// After a move, a stop, and an uninstall, nothing granted before works: not
/// at the address then, and not after an admin points it back.
#[tokio::test]
async fn nothing_granted_before_a_move_works_after_it_or_when_it_moves_back() {
    let Some(w) = addressed_world().await else {
        return;
    };
    set_ok(&w, "mcp", ID, 0).await;
    let app_1 = connect_at(&w, ID, 'a').await;
    let code_1 = code_at(&w, ID, 'b').await;
    set_ok(&w, "mcp", ID2, 1).await;
    assert_eq!(given(&w, &app_1, &code_1, 'b').await, nothing(), "moved");
    set_ok(&w, "mcp", ID, 2).await;
    let app_1 = connect_at(&w, ID, 'c').await;
    let code_1 = code_at(&w, ID, 'd').await;
    set_ok(&w, "mcp", ID2, 3).await;
    set_ok(&w, "mcp", ID, 4).await;
    assert_eq!(given(&w, &app_1, &code_1, 'd').await, nothing(), "and back");

    let app_2 = connect_at(&w, ID, 'e').await;
    let code_2 = code_at(&w, ID, 'f').await;
    let (status, stopped) = stop(&w, "mcp", 5).await;
    assert_eq!(status, StatusCode::OK, "{stopped}");
    set_ok(&w, "mcp", ID, 6).await;
    assert_eq!(given(&w, &app_2, &code_2, 'f').await, nothing(), "stopped");

    // An uninstall while the OAuth server is off, and the same Plugin again.
    let app_3 = connect_at(&w, ID, 'g').await;
    let code_3 = code_at(&w, ID, 'h').await;
    let off = app(&w, false);
    let ada = session(&off, "ada-code").await;
    uninstall(&off, &ada, NAME).await;
    set_ok(&w, "mcp", ID2, 7).await;
    assert_eq!(given(&w, &app_3, &code_3, 'h').await, nothing(), "removed");
    assert!(w.plugin_saw().is_empty(), "a plugin was reached");
    w.cleanup().await;
}

/// Also when the server had another public URL during the move: what was
/// granted under the first URL stays ended once that URL is back, and the
/// address points where it did.
#[tokio::test]
async fn a_move_under_another_public_url_ends_what_was_granted_before() {
    let Some(w) = addressed_world().await else {
        return;
    };
    set_ok(&w, "mcp", ID, 0).await;
    let connected = connect_at(&w, ID, 'a').await;
    let code = code_at(&w, ID, 'b').await;
    let (at_long, _) = connect(&w, 'c').await;

    let moved = app_at(&w, "https://scarab.example.com", true);
    let ada = session(&moved, "ada-code").await;
    let uri = format!("{ADDRESSES}/mcp");
    let (status, body) = api(&moved, &ada, "PUT", &uri, Some(target(ID2, 1))).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        body["url"],
        "https://scarab.example.com/v1/plugins/acme/mcp"
    );

    set_ok(&w, "mcp", ID, 2).await;
    assert_eq!(given(&w, &connected, &code, 'b').await, nothing());
    assert!(w.plugin_saw().is_empty(), "a plugin was reached");
    // What was granted at the endpoint's long address is not the address's.
    let (status, _) = call_endpoint(&w.app, &at_long, "ok").await;
    assert_eq!(status, StatusCode::OK);
    w.cleanup().await;
}

/// A consent that finishes during a move leaves a live grant for what the
/// address pointed at before. It gives nothing: each check compares the
/// installation and the endpoint with what the address points at now.
#[tokio::test]
async fn a_grant_the_move_did_not_see_gives_nothing() {
    let Some(w) = addressed_world().await else {
        return;
    };
    set_ok(&w, "mcp", ID, 0).await;
    for (column, other, seeds) in [
        ("installation_id", ID2, ['a', 'b']),
        ("endpoint_path", "other", ['c', 'd']),
    ] {
        let app = connect_at(&w, ID, seeds[0]).await;
        let code = code_at(&w, ID, seeds[1]).await;
        let point = |to: &'static str| {
            let sql = format!("UPDATE plugin_endpoint_addresses SET {column} = $1");
            let pool = w.tdb.pool.clone();
            async move {
                sqlx::query(&sql).bind(to).execute(&pool).await.unwrap();
            }
        };
        point(other).await;
        assert_eq!(
            given(&w, &app, &code, seeds[1]).await,
            nothing(),
            "{column}"
        );
        point(if other == ID2 { ID } else { "mcp" }).await;
    }
    assert!(w.plugin_saw().is_empty(), "a plugin was reached");
    w.cleanup().await;
}

/// The person agrees to the installation the page named. When the address
/// leads elsewhere by then, or the page named none, no code is made.
#[tokio::test]
async fn a_consent_shown_for_one_installation_does_not_grant_for_another() {
    let Some(w) = addressed_world().await else {
        return;
    };
    set_ok(&w, "mcp", ID, 0).await;
    set_ok(&w, "mcp", ID2, 1).await;
    for shown in [Some(ID), None] {
        let (status, body) = consent_seeing(&w, shown, 'a').await;
        assert_eq!(status, StatusCode::CONFLICT, "{shown:?}: {body}");
    }
    let codes: i64 = sqlx::query_scalar("SELECT count(*) FROM oauth_authorization_codes")
        .fetch_one(&w.tdb.pool)
        .await
        .unwrap();
    assert_eq!(codes, 0);
    code_at(&w, ID2, 'a').await;
    w.cleanup().await;
}

/// Everything a caller can see of an answer but its request id, which is new
/// each time.
type Seen = (StatusCode, HeaderMap, String);

async fn seen(app: &Router, method: &str, uri: &str, headers: &[(&str, &str)]) -> Seen {
    let mut req = Request::builder().method(method).uri(uri);
    for (k, v) in headers {
        req = req.header(*k, *v);
    }
    let resp = send(app, req.body(Body::from(listing("ok"))).unwrap()).await;
    let mut headers = resp.headers().clone();
    assert!(headers.remove("x-request-id").is_some());
    let (status, body) = read(resp).await;
    (status, headers, body)
}

/// What `app` answers to every kind of request without a token for the
/// address `label` of `org`, the address itself written `<address>`.
async fn all_seen(app: &Router, org: &str, label: &str, token: &str) -> Vec<(String, String)> {
    let json_type = ("content-type", "application/json");
    let bearer = format!("Bearer {token}");
    let path = format!("/v1/plugins/{org}/{label}");
    let mut out = Vec::new();
    for prefix in ["", "/.well-known/oauth-protected-resource"] {
        for method in ["GET", "HEAD", "POST", "PUT", "PATCH", "DELETE", "OPTIONS"] {
            for headers in [
                vec![],
                vec![json_type],
                vec![json_type, ("authorization", "Bearer scarab_oat_guess")],
                vec![json_type, ("authorization", bearer.as_str())],
                vec![
                    json_type,
                    ("accept", "text/html"),
                    ("origin", "https://x.example"),
                ],
            ] {
                let what = format!("{method} {prefix} {headers:?}");
                let uri = format!("{prefix}{path}");
                let answer = seen(app, method, &uri, &headers).await;
                let answer = format!("{answer:?}").replace(&path, "<address>");
                out.push((what, answer));
            }
        }
    }
    out
}

/// Without a token for it, an address in use, one that was stopped, one
/// whose Plugin is gone, one whose Plugin is killed, one nobody made, and one
/// of an org nobody made answer the same, headers included. (Their names have one
/// length, so that the length of an answer does not differ either.)
#[tokio::test]
async fn without_a_token_every_address_looks_the_same() {
    let Some(w) = addressed_world().await else {
        return;
    };
    for (id, name) in [("0000000003", "mcp-3"), ("0000000004", "mcp-4")] {
        PluginStore::install(&*w.pg, &installation(id, name))
            .await
            .unwrap();
    }
    set_ok(&w, "mcp", ID, 0).await;
    set_ok(&w, "st1", ID2, 0).await;
    set_ok(&w, "gn1", "0000000003", 0).await;
    set_ok(&w, "kl1", "0000000004", 0).await;
    // A token of the same server for the endpoint's long address.
    let (other_token, _) = connect(&w, 'a').await;
    assert_eq!(stop(&w, "st1", 1).await.0, StatusCode::OK);
    uninstall(&w.app, &w.ada, "mcp-3").await;
    switch(&w, "mcp-4", "kill").await;

    let in_use = all_seen(&w.app, "acme", "mcp", &other_token).await;
    let find = |what: &str| &in_use.iter().find(|(w, _)| w.starts_with(what)).unwrap().1;
    assert!(find("POST  [(\"content").starts_with("(401"), "{in_use:?}");
    assert!(find("GET /.well-known").starts_with("(200"), "{in_use:?}");
    for (org, label) in [
        ("acme", "st1"),
        ("acme", "gn1"),
        ("acme", "kl1"),
        ("acme", "no1"),
        ("zeta", "mcp"),
        ("Acme", "mcp"),
    ] {
        let other = all_seen(&w.app, org, label, &other_token).await;
        for (known, other) in in_use.iter().zip(&other) {
            assert_eq!(known, other, "{org}/{label}");
        }
    }

    // One that no address can be is a 404 in every org.
    for label in ["MCP", "-mcp", "m%22cp", "m%0Acp", "mcp%2Fx", "caf%C3%A9"] {
        let here = all_seen(&w.app, "acme", label, &other_token).await;
        let there = all_seen(&w.app, "zeta", label, &other_token).await;
        for (here, there) in here.iter().zip(&there) {
            let there = (&there.0, there.1.replace("zeta", "acme"));
            assert_eq!((&here.0, here.1.clone()), there, "{label}");
        }
        for (method, prefix) in [
            ("POST", ""),
            ("GET", "/.well-known/oauth-protected-resource"),
        ] {
            let uri = format!("{prefix}/v1/plugins/acme/{label}");
            let headers = [("content-type", "application/json")];
            let (status, headers, body) = seen(&w.app, method, &uri, &headers).await;
            assert_eq!(status, StatusCode::NOT_FOUND, "{uri}: {body}");
            assert!(headers.get("www-authenticate").is_none(), "{uri}");
        }
    }
    let odd_org = seen(&w.app, "POST", "/v1/plugins/a%22b/mcp", &[]).await;
    assert_eq!(odd_org.0, StatusCode::NOT_FOUND);
    assert!(w.plugin_saw().is_empty(), "a plugin was reached");

    // With the OAuth server off nothing is served, in use or not.
    let off = app(&w, false);
    let known = all_seen(&off, "acme", "mcp", &other_token).await;
    let unknown = all_seen(&off, "zeta", "mcp", &other_token).await;
    assert_eq!(known, unknown);
    assert!(known.iter().all(|(_, a)| !a.starts_with("(2")), "{known:?}");
    w.cleanup().await;
}

/// The two documents a client starts from, whole.
#[tokio::test]
async fn the_challenge_and_the_metadata_come_from_the_request_alone() {
    let Some(w) = addressed_world().await else {
        return;
    };
    let json_type = [("content-type", "application/json")];
    let (status, headers, _) = seen(&w.app, "POST", "/v1/plugins/acme/mcp", &json_type).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let metadata = "/.well-known/oauth-protected-resource/v1/plugins/acme/mcp";
    assert_eq!(
        headers["www-authenticate"],
        format!("Bearer resource_metadata=\"{PUBLIC}{metadata}\"")
    );
    let (status, _, body) = seen(&w.app, "GET", metadata, &[]).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        serde_json::from_str::<Value>(&body).unwrap(),
        json!({
            "resource": ADDRESS,
            "authorization_servers": [PUBLIC],
            "bearer_methods_supported": ["header"],
        })
    );
    w.cleanup().await;
}

/// The kill switch stops the address's callers and keeps the address and the
/// grants. A person with no role in the org gets one answer at the consent
/// page, whether or not the address is there.
#[tokio::test]
async fn a_killed_plugin_keeps_its_address_and_grants() {
    let Some(w) = addressed_world().await else {
        return;
    };
    set_ok(&w, "mcp", ID, 0).await;
    let (access, _) = connect_at(&w, ID, 'a').await;
    switch(&w, NAME, "kill").await;
    assert_eq!(
        call_at(&w.app, &access).await,
        StatusCode::SERVICE_UNAVAILABLE
    );
    switch(&w, NAME, "enable").await;
    assert_eq!(call_at(&w.app, &access).await, StatusCode::OK);

    let eve = browser(&w.app, "eve-code").await;
    let mut answers = Vec::new();
    for label in ["mcp", "nobody-made-it"] {
        let mut asked = authorization(CLIENT, REDIRECT, &verifier('b'), "S256");
        asked["resource"] = json!(format!("{PUBLIC}/v1/plugins/acme/{label}"));
        let uri = "/v1/oauth/authorization-requests";
        answers.push(as_browser(&w.app, &eve, uri, &asked).await);
    }
    assert_eq!(answers[0].0, StatusCode::NOT_FOUND);
    assert_eq!(answers[0], answers[1]);
    w.cleanup().await;
}

/// How many of `answers` are 200; the others must be 409.
fn winners(answers: &[(StatusCode, Value)]) -> usize {
    let (won, lost): (Vec<_>, Vec<_>) = answers.iter().partition(|a| a.0 == StatusCode::OK);
    for a in lost {
        assert_eq!(a.0, StatusCode::CONFLICT, "{}", a.1);
    }
    won.len()
}

/// Of two changes made at once from the same page, one is made and the other
/// is refused: two new addresses of one name, two moves, two addresses for
/// one endpoint, a move and a stop.
#[tokio::test]
async fn of_two_changes_at_once_one_wins() {
    let Some(w) = addressed_world().await else {
        return;
    };
    let third = "0000000003";
    PluginStore::install(&*w.pg, &installation(third, "mcp-3"))
        .await
        .unwrap();
    let (a, b) = tokio::join!(set(&w, "mcp", ID, 0), set(&w, "mcp", ID2, 0));
    assert_eq!(winners(&[a, b]), 1, "two new addresses of one name");
    let row = |label: &'static str| {
        let pool = w.tdb.pool.clone();
        async move {
            let sql = "SELECT installation_id, version FROM plugin_endpoint_addresses \
                       WHERE label = $1";
            sqlx::query_as::<_, (String, i64)>(sql)
                .bind(label)
                .fetch_one(&pool)
                .await
                .unwrap()
        }
    };
    let (at, version) = row("mcp").await;
    assert_eq!(version, 1);
    let free = if at == ID { ID2 } else { ID };
    let (a, b) = tokio::join!(set(&w, "mcp", free, 1), set(&w, "mcp", third, 1));
    assert_eq!(winners(&[a, b]), 1, "two moves");
    let (at, version) = row("mcp").await;
    assert_eq!(version, 2);

    let free = if at == third { free } else { third };
    let (a, b) = tokio::join!(set(&w, "one", free, 0), set(&w, "two", free, 0));
    assert_eq!(winners(&[a, b]), 1, "two addresses for one endpoint");
    let (a, b) = tokio::join!(stop(&w, "mcp", 2), set(&w, "mcp", &at, 2));
    assert_eq!(winners(&[a, b]), 1, "a stop and a move");
    w.cleanup().await;
}

/// A page read before a change is refused even when nobody races: the version
/// is compared inside the change's own transaction too.
#[tokio::test]
async fn a_change_judged_against_an_old_version_is_refused_by_the_store() {
    use scarab_identity::{
        PluginEndpointAddressChange as Change, PluginEndpointAddressError as Refused,
        PluginEndpointAddressStore as Addresses, PluginEndpointTarget as Target,
    };
    let Some(w) = addressed_world().await else {
        return;
    };
    set_ok(&w, "mcp", ID, 0).await;
    let change = |expected_version| Change {
        org: "acme",
        label: "mcp",
        expected_version,
        url_path: ADDRESS.trim_start_matches(PUBLIC),
    };
    let to = Target {
        installation_id: ID2.into(),
        endpoint_path: "mcp".into(),
    };
    let event = event("e1");
    for old in [0, 2] {
        let moved = Addresses::set_address(&*w.pg, change(old), &to, &event).await;
        assert!(matches!(moved, Err(Refused::Changed)), "{moved:?}");
        let stopped = Addresses::stop_address(&*w.pg, change(old), &event).await;
        assert!(matches!(stopped, Err(Refused::Changed)), "{stopped:?}");
    }
    let of_globex = Change {
        org: "globex",
        ..change(0)
    };
    let taken = Addresses::set_address(&*w.pg, of_globex, &to, &event).await;
    assert!(matches!(taken, Err(Refused::NoSuchEndpoint)), "{taken:?}");
    Addresses::set_address(&*w.pg, change(1), &to, &event)
        .await
        .unwrap();
    w.cleanup().await;
}

pub(crate) fn event(id: &str) -> scarab_identity::SecurityEvent {
    scarab_identity::SecurityEvent {
        seq: 0,
        id: id.into(),
        org: Some("acme".into()),
        at: CLOCK_START_MS,
        kind: scarab_identity::security_event_kind::PLUGIN_ADDRESS_SET.into(),
        subject: "ada".into(),
        caller: "session:cookie".into(),
        op: None,
        target: None,
        confirmation_id: None,
        request_id: None,
        passkey_id: None,
        session_hash: None,
        detail: json!({}),
    }
}

async fn grant(pg: &Arc<PostgresDb>, subject: &str, org: &str, role: Role) {
    let binding = Binding {
        subject: subject.into(),
        scope: Scope::Org(org.into()),
        role,
    };
    SeedRoles::grant(&**pg, &binding, BindingOrigin::Native)
        .await
        .unwrap();
}

/// Only an admin of the org reads, sets, moves or stops its addresses, and
/// only at its own installations.
#[tokio::test]
async fn another_org_s_admin_and_a_member_can_do_nothing() {
    let Some(w) = addressed_world().await else {
        return;
    };
    set_ok(&w, "mcp", ID, 0).await;
    w.pg.record_org("globex").await.unwrap();
    grant(&w.pg, "eve", "globex", Role::Admin).await;
    let eve = session(&w.app, "eve-code").await;
    let amy = session(&w.app, "amy-code").await;
    for who in [&eve, &amy] {
        for (method, uri, body) in [
            ("GET", ADDRESSES.to_string(), None),
            ("PUT", format!("{ADDRESSES}/new"), Some(target(ID2, 0))),
            ("PUT", format!("{ADDRESSES}/mcp"), Some(target(ID2, 1))),
            (
                "POST",
                format!("{ADDRESSES}/mcp/stop"),
                Some(json!({ "version": 1 })),
            ),
        ] {
            let (status, body) = api(&w.app, who, method, &uri, body).await;
            assert_eq!(status, StatusCode::FORBIDDEN, "{method} {uri}: {body}");
        }
    }
    // eve's own org has neither acme's installation nor its address.
    let globex = "/v1/orgs/globex/plugin-addresses";
    let (status, list) = api(&w.app, &eve, "GET", globex, None).await;
    assert_eq!(status, StatusCode::OK, "{list}");
    assert_eq!(list["addresses"], json!([]));
    for (method, uri, body) in [
        ("PUT", format!("{globex}/mcp"), target(ID2, 0)),
        ("PUT", format!("{globex}/mcp"), target(ID2, 1)),
        (
            "POST",
            format!("{globex}/mcp/stop"),
            json!({ "version": 1 }),
        ),
    ] {
        let (status, body) = api(&w.app, &eve, method, &uri, Some(body)).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{method} {uri}: {body}");
    }
    let (_, list) = api(&w.app, &w.ada, "GET", ADDRESSES, None).await;
    assert_eq!(list["addresses"].as_array().unwrap().len(), 1, "{list}");
    assert_eq!(list["addresses"][0]["installation_id"], ID, "{list}");
    assert_eq!(list["addresses"][0]["version"], 1, "{list}");
    w.cleanup().await;
}

/// What cannot be an address, or not now: a label or an endpoint that is not
/// one, a second address for an endpoint, and a new one while another org's
/// name differs only in case, which leaves the addresses there are alone.
#[tokio::test]
async fn an_address_needs_a_plain_name_an_endpoint_without_one_and_no_twin_org() {
    let Some(w) = addressed_world().await else {
        return;
    };
    for label in ["MCP", "-mcp", "m_cp", "a".repeat(64).as_str()] {
        let (status, body) = set(&w, label, ID, 0).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{label}: {body}");
    }
    let unknown = json!({ "installation_id": ID, "endpoint_path": "other", "version": 0 });
    let uri = format!("{ADDRESSES}/mcp");
    let (status, _) = api(&w.app, &w.ada, "PUT", &uri, Some(unknown)).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    set_ok(&w, "mcp", ID, 0).await;
    for (label, version) in [("mcp", 1), ("second", 0)] {
        let (status, body) = set(&w, label, ID, version).await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert!(body.to_string().contains("already has"), "{body}");
    }

    let new_refused = |list: Value| list["no_new_address"].is_string();
    let list = api(&w.app, &w.ada, "GET", ADDRESSES, None).await.1;
    assert!(!new_refused(list));
    w.pg.record_org("ACME").await.unwrap();
    let list = api(&w.app, &w.ada, "GET", ADDRESSES, None).await.1;
    assert!(new_refused(list));
    let (status, body) = set(&w, "new", ID2, 0).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    set_ok(&w, "mcp", ID2, 1).await;
    w.cleanup().await;
}

/// The review of an upgrade names an address in use whose endpoint the new
/// manifest does not register, and no other.
#[tokio::test]
async fn an_upgrade_s_review_names_the_addresses_it_leaves_without_an_endpoint() {
    let Some(w) = addressed_world().await else {
        return;
    };
    set_ok(&w, "mcp", ID, 0).await;
    set_ok(&w, "other", ID2, 0).await;
    let mut renamed = serde_json::to_value(manifest()).unwrap();
    renamed["extensions"][0]["path"] = json!("v2");
    let sources = [
        ("same", serde_json::to_value(manifest()).unwrap(), json!([])),
        ("renamed", renamed, json!([ADDRESS])),
    ];
    for (file, served, left) in sources {
        let commit = "a".repeat(40);
        let source = format!("github.com/acme/mcp//{file}.json@{commit}");
        w.fetcher.serve(&source, &served.to_string());
        let uri = format!("/v1/orgs/acme/plugins/{NAME}/upgrade-fetch");
        let body = Some(json!({ "source": source }));
        let (status, review) = api(&w.app, &w.ada, "POST", &uri, body).await;
        assert_eq!(status, StatusCode::OK, "{review}");
        assert_eq!(review["addresses_without_endpoint"], left, "{file}");
    }
    w.cleanup().await;
}

/// People are counted once, whatever they connected, and an address that
/// ended still says how many it had. An upgrade that drops the endpoint is
/// another matter: the address stays with it, and the review names it.
#[tokio::test]
async fn an_address_counts_its_people_and_remembers_them_when_it_ends() {
    let Some(w) = addressed_world().await else {
        return;
    };
    set_ok(&w, "mcp", ID, 0).await;
    connect(&w, 'z').await;
    let of_mcp = || async {
        let (status, list) = api(&w.app, &w.ada, "GET", ADDRESSES, None).await;
        assert_eq!(status, StatusCode::OK, "{list}");
        let a = &list["addresses"][0];
        (a["people"].clone(), a["ended_at"].is_null())
    };
    assert_eq!(of_mcp().await, (json!(0), true), "the long address's own");
    connect_at(&w, ID, 'a').await;
    connect_at(&w, ID, 'b').await;
    assert_eq!(of_mcp().await, (json!(1), true));
    let moved = set_ok(&w, "mcp", ID2, 1).await;
    assert_eq!(moved["people"], 0, "{moved}");
    connect_at(&w, ID2, 'c').await;
    w.clock.advance(1_000);
    let (_, stopped) = stop(&w, "mcp", 2).await;
    assert_eq!(stopped["people"], 1, "{stopped}");
    assert_eq!(of_mcp().await, (json!(1), false));
    assert_eq!(stop(&w, "mcp", 3).await.0, StatusCode::CONFLICT);

    set_ok(&w, "mcp", ID, 3).await;
    connect_at(&w, ID, 'd').await;
    w.clock.advance(1_000);
    uninstall(&w.app, &w.ada, NAME).await;
    let list = api(&w.app, &w.ada, "GET", ADDRESSES, None).await.1;
    assert_eq!(list["addresses"][0]["installation_name"], NAME, "{list}");
    assert_eq!(of_mcp().await, (json!(1), false), "removed");
    let (status, _) = stop(&w, "mcp", 4).await;
    assert_eq!(status, StatusCode::CONFLICT, "it answers nothing already");
    w.cleanup().await;
}
