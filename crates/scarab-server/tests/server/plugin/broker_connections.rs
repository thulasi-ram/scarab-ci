//! The broker's named-connection route (ADR 0097 §4, §6, s2):
//! `/_scarab/plugin/v1/slots/{slot}/connections/{name}/…` reaches that
//! connection and no other, the short route reaches `default` only, every
//! forwarded response says which connection answered, an open stream
//! re-checks its own binding, and the journal records the name.
//!
//! The broker tests' harness ([`super::broker_proxy`]) and the
//! multi-connection manifest ([`super::connections`]); each connection is
//! bound to its own fake upstream, so what is asserted is which server the
//! request actually reached.

use std::time::Duration;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use axum::response::IntoResponse;
use futures::StreamExt;
use serde_json::Value;
use tower::ServiceExt;

use scarab_plugin::{BrokerJournalEntry, BrokerJournalPhase, PLUGIN_BROKER_TOKEN_HEADER};
use scarab_server::plugin::broker_proxy::{
    CONNECTION_HEADER, PROXY_CONCURRENCY_PER_CONNECTION, PROXY_REQUESTS_PER_MINUTE_PER_INSTALLATION,
};

use super::broker_proxy::{
    admin, ends_in_error, harness, install, journal_until, send, spawn_upstream, Harness,
    ARGO_TOKEN, RECHECK,
};
use super::connections::{bind_named, install_multi, multi_harness};

/// A plugin `GET` of `/_scarab/plugin/v1{path}`, as `token`.
fn get(token: &str, path: &str) -> Request<Body> {
    Request::builder()
        .method("GET")
        .uri(format!("/_scarab/plugin/v1{path}"))
        .header("authorization", format!("Bearer {token}"))
        .body(Body::empty())
        .unwrap()
}

/// The `Authorization` an upstream saw on its `i`th request.
fn bearer_seen(up: &super::broker_proxy::Upstream, i: usize) -> String {
    up.seen()[i]
        .headers
        .get("authorization")
        .unwrap()
        .to_str()
        .unwrap()
        .to_string()
}

/// Open the watch stream under `prefix` (`/connections/argocd`,
/// `/slots/argocd/connections/qa`) and read its first chunk.
async fn open_stream_at(
    h: &Harness,
    token: &str,
    prefix: &str,
) -> impl futures::Stream<Item = Result<axum::body::Bytes, axum::Error>> + Unpin {
    let resp = h
        .broker
        .clone()
        .oneshot(get(token, &format!("{prefix}/api/v1/stream/applications")))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK, "{prefix}");
    let mut body = resp.into_body().into_data_stream();
    let first = tokio::time::timeout(Duration::from_secs(5), body.next())
        .await
        .expect("the stream delivers")
        .expect("a chunk")
        .expect("not an error");
    assert!(first.starts_with(b"{\"type\""));
    body
}

/// More chunks than the broker buffers (16) arrive whole from an open
/// stream: it was not cut, since a cut stream ends in an error once its
/// buffer drains.
async fn still_streaming(
    body: &mut (impl futures::Stream<Item = Result<axum::body::Bytes, axum::Error>> + Unpin),
    what: &str,
) {
    for _ in 0..24 {
        let next = tokio::time::timeout(Duration::from_secs(5), body.next())
            .await
            .unwrap_or_else(|_| panic!("{what}: the stream stalled"));
        assert!(
            matches!(next, Some(Ok(_))),
            "{what}: the stream ended: {next:?}"
        );
    }
}

/// The installation's journal through the admin API, with `query`.
async fn journal_api(h: &Harness, query: &str) -> Vec<Value> {
    let (status, body) = admin(
        &h.public,
        "GET",
        &format!("/v1/orgs/acme/plugins/argo/broker-journal?{query}"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let page: Value = serde_json::from_str(&body).unwrap();
    page["entries"].as_array().unwrap().clone()
}

/// With `default` and `qa` bound to two upstreams, each route reaches its
/// own and never the other's, with its own credential; the short route is
/// `default`; every response names the connection; the journal rows carry
/// the name. Kills: the named route reading the slot's first row, or the
/// header set from the request instead of the binding.
#[tokio::test]
async fn each_route_reaches_its_own_connection_and_says_which() {
    let Some(h) = multi_harness().await else {
        return;
    };
    let (id, token) = install_multi(&h).await;
    let (up_default, base_default) = spawn_upstream().await;
    let (up_qa, base_qa) = spawn_upstream().await;
    let (status, body) = bind_named(&h, "argocd", "default", &base_default, ARGO_TOKEN).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, body) = bind_named(&h, "argocd", "qa", &base_qa, "qa-token-s3cr3t").await;
    assert_eq!(status, StatusCode::OK, "{body}");

    for (path, connection) in [
        ("/connections/argocd/api/version", "default"),
        ("/slots/argocd/connections/qa/api/version", "qa"),
        ("/slots/argocd/connections/default/api/version", "default"),
    ] {
        let (status, headers, body) = send(&h.broker, get(&token, path)).await;
        assert_eq!(status, StatusCode::OK, "{path}: {body}");
        assert_eq!(body, "v2.13.0");
        assert_eq!(
            headers.get(CONNECTION_HEADER).unwrap(),
            connection,
            "{path}"
        );
    }
    assert_eq!(up_default.seen().len(), 2);
    assert_eq!(up_qa.seen().len(), 1);
    assert_eq!(bearer_seen(&up_default, 0), format!("Bearer {ARGO_TOKEN}"));
    assert_eq!(bearer_seen(&up_default, 1), format!("Bearer {ARGO_TOKEN}"));
    assert_eq!(bearer_seen(&up_qa, 0), "Bearer qa-token-s3cr3t");

    let entries = journal_until(&h.pg, &id, |e| {
        e.iter()
            .filter(|r| r.phase == BrokerJournalPhase::Head)
            .count()
            == 3
    })
    .await;
    let heads: Vec<&str> = entries
        .iter()
        .filter(|r| r.phase == BrokerJournalPhase::Head)
        .map(|r| r.connection.as_str())
        .collect();
    // Newest first.
    assert_eq!(heads, ["default", "qa", "default"]);
    h.finish().await;
}

/// An upstream that sends its own `x-scarab-connection` cannot name the
/// connection: the plugin gets the broker's value, once.
#[tokio::test]
async fn an_upstream_cannot_name_the_connection() {
    let Some(h) = multi_harness().await else {
        return;
    };
    let (_, token) = install_multi(&h).await;
    let app = axum::Router::new()
        .fallback(|| async { ([("x-scarab-connection", "prod")], "forged").into_response() });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    let (status, body) = bind_named(&h, "argocd", "qa", &format!("http://{addr}"), "t").await;
    assert_eq!(status, StatusCode::OK, "{body}");

    let (status, headers, body) = send(
        &h.broker,
        get(&token, "/slots/argocd/connections/qa/api/version"),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let values: Vec<_> = headers.get_all(CONNECTION_HEADER).iter().collect();
    assert_eq!(values, ["qa"]);
    h.finish().await;
}

/// A name the slot cannot or does not hold — encoded, upper case, a dot
/// segment, an encoded separator, one not bound — is a 404 naming the slot,
/// journaled `refused` as `unknown connection`, and reaches no upstream.
/// An empty name is no route at all. Kills: decoding the name before the
/// compare (`%71a` is not `qa`), or falling back to another connection.
#[tokio::test]
async fn a_name_the_slot_does_not_hold_is_404_and_reaches_no_upstream() {
    let Some(h) = multi_harness().await else {
        return;
    };
    let (id, token) = install_multi(&h).await;
    let (up, base) = spawn_upstream().await;
    for name in ["default", "qa"] {
        let (status, body) = bind_named(&h, "argocd", name, &base, ARGO_TOKEN).await;
        assert_eq!(status, StatusCode::OK, "{body}");
    }
    let names = ["%71a", "QA", "..", ".", "default%2F..", "staging"];
    for name in names {
        let path = format!("/slots/argocd/connections/{name}/api/version");
        let (status, _, body) = send(&h.broker, get(&token, &path)).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{name}: {body}");
        assert!(body.contains("`argocd`"), "{name}: {body}");
        // It never tells the plugin which names the slot does hold.
        for held in ["`qa`", "`default`"] {
            assert!(!body.contains(held), "{name}: {body}");
        }
    }
    let (status, _, _) = send(
        &h.broker,
        get(&token, "/slots/argocd/connections//api/version"),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert!(up.seen().is_empty(), "{:?}", up.seen());

    let entries = journal_until(&h.pg, &id, |e| e.len() >= names.len()).await;
    let refused: Vec<&BrokerJournalEntry> = entries
        .iter()
        .filter(|r| r.phase == BrokerJournalPhase::Refused)
        .collect();
    assert_eq!(refused.len(), names.len(), "{entries:#?}");
    for r in &refused {
        assert_eq!(r.status, Some(404));
        assert_eq!(r.slot, "argocd");
        assert_eq!(r.denied_reason.as_deref(), Some("unknown connection"));
    }
    h.finish().await;
}

/// A slot without `multiple` holds `default` only, whatever the table
/// holds: a `qa` row written past the store is never served by name, and
/// the named route reaches `default`.
#[tokio::test]
async fn a_named_route_on_a_plain_slot_reaches_default_only() {
    let Some(h) = harness().await else { return };
    let (id, token) = install(&h).await;
    let (up, base) = spawn_upstream().await;
    let (status, body) = bind_named(&h, "argocd", "default", &base, ARGO_TOKEN).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    sqlx::query(
        "INSERT INTO plugin_slot_connections
             (installation_id, slot, name, base_url, auth_scheme, credential_ref, ca_pem,
              updated_by, updated_at)
         SELECT installation_id, slot, 'qa', base_url, auth_scheme, 'pc-raw-qa', ca_pem,
                updated_by, updated_at
           FROM plugin_slot_connections WHERE installation_id = $1",
    )
    .bind(&id)
    .execute(&h.tdb.pool)
    .await
    .unwrap();

    let (status, _, body) = send(
        &h.broker,
        get(&token, "/slots/argocd/connections/qa/api/version"),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert!(up.seen().is_empty());
    let (status, headers, body) = send(
        &h.broker,
        get(&token, "/slots/argocd/connections/default/api/version"),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(headers.get(CONNECTION_HEADER).unwrap(), "default");
    assert_eq!(up.seen().len(), 1);
    h.finish().await;
}

/// With only `qa` bound, the short route is still `default`'s: 409, as
/// before named connections, and never `qa`; the named `default` is 404.
#[tokio::test]
async fn without_default_the_short_route_is_409_and_never_another_name() {
    let Some(h) = multi_harness().await else {
        return;
    };
    let (_, token) = install_multi(&h).await;
    let (up, base) = spawn_upstream().await;
    let (status, body) = bind_named(&h, "argocd", "qa", &base, ARGO_TOKEN).await;
    assert_eq!(status, StatusCode::OK, "{body}");

    let (status, _, body) = send(&h.broker, get(&token, "/connections/argocd/api/version")).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    let (status, _, body) = send(
        &h.broker,
        get(&token, "/slots/argocd/connections/default/api/version"),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert!(up.seen().is_empty());
    h.finish().await;
}

/// An open stream re-checks its own (slot, name): re-binding or removing
/// `argocd/qa` cuts that stream, and `argocd/default` and `grafana/qa`
/// stream on. Kills: a re-check keyed by the slot, or by the name alone.
#[tokio::test]
async fn a_rebind_cuts_only_the_streams_of_its_own_connection() {
    let Some(h) = multi_harness().await else {
        return;
    };
    let (id, token) = install_multi(&h).await;
    let (_up, base) = spawn_upstream().await;
    for (slot, name) in [("argocd", "default"), ("argocd", "qa"), ("grafana", "qa")] {
        let (status, body) = bind_named(&h, slot, name, &base, ARGO_TOKEN).await;
        assert_eq!(status, StatusCode::OK, "{body}");
    }
    let mut default = open_stream_at(&h, &token, "/connections/argocd").await;
    let mut grafana_qa = open_stream_at(&h, &token, "/slots/grafana/connections/qa").await;

    // Re-bind `argocd/qa`: its stream is cut.
    let mut qa = open_stream_at(&h, &token, "/slots/argocd/connections/qa").await;
    let (status, _) = bind_named(&h, "argocd", "qa", &base, ARGO_TOKEN).await;
    assert_eq!(status, StatusCode::OK);
    let deadline = tokio::time::Instant::now() + RECHECK + Duration::from_secs(3);
    assert!(ends_in_error(&mut qa, deadline).await, "re-bind");
    still_streaming(&mut default, "argocd/default after the re-bind").await;
    still_streaming(&mut grafana_qa, "grafana/qa after the re-bind").await;

    // Remove `argocd/qa`: its new stream is cut too.
    let mut qa = open_stream_at(&h, &token, "/slots/argocd/connections/qa").await;
    let (status, body) = admin(
        &h.public,
        "DELETE",
        "/v1/orgs/acme/plugins/argo/slots/argocd/connections/qa",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    let deadline = tokio::time::Instant::now() + RECHECK + Duration::from_secs(3);
    assert!(ends_in_error(&mut qa, deadline).await, "unbind");
    still_streaming(&mut default, "argocd/default after the unbind").await;
    still_streaming(&mut grafana_qa, "grafana/qa after the unbind").await;

    let entries = journal_until(&h.pg, &id, |e| {
        e.iter()
            .filter(|r| r.phase == BrokerJournalPhase::End)
            .count()
            >= 2
    })
    .await;
    for end in entries
        .iter()
        .filter(|r| r.phase == BrokerJournalPhase::End)
    {
        assert_eq!(
            (end.slot.as_str(), end.connection.as_str()),
            ("argocd", "qa"),
            "only argocd/qa ended: {end:?}"
        );
        assert_eq!(
            end.denied_reason.as_deref(),
            Some("cut: the connection was re-bound or unbound")
        );
    }
    drop((default, grafana_qa));
    h.finish().await;
}

/// The journal filter names one connection by slot and name: the `qa` of
/// `argocd` and the `qa` of `grafana` are different connections. One of
/// the two alone is 400. Each connection's last call is the newest request
/// forwarded through it; a connection never called has none.
#[tokio::test]
async fn the_journal_filters_by_slot_and_connection_together() {
    let Some(h) = multi_harness().await else {
        return;
    };
    let (id, token) = install_multi(&h).await;
    let (_up, base) = spawn_upstream().await;
    for (slot, name) in [
        ("argocd", "default"),
        ("argocd", "qa"),
        ("grafana", "qa"),
        ("grafana", "staging"),
    ] {
        let (status, body) = bind_named(&h, slot, name, &base, ARGO_TOKEN).await;
        assert_eq!(status, StatusCode::OK, "{body}");
    }
    for path in [
        "/slots/argocd/connections/qa/api/version",
        "/slots/grafana/connections/qa/api/version",
    ] {
        let (status, _, body) = send(&h.broker, get(&token, path)).await;
        assert_eq!(status, StatusCode::OK, "{path}: {body}");
    }
    journal_until(&h.pg, &id, |e| {
        e.iter()
            .filter(|r| r.phase == BrokerJournalPhase::End)
            .count()
            == 2
    })
    .await;

    for slot in ["argocd", "grafana"] {
        let rows = journal_api(&h, &format!("slot={slot}&connection=qa")).await;
        assert_eq!(rows.len(), 2, "a head and an end: {rows:#?}");
        assert!(rows
            .iter()
            .all(|r| r["slot"] == slot && r["connection"] == "qa"));
    }
    assert!(journal_api(&h, "slot=argocd&connection=default")
        .await
        .is_empty());
    for query in ["connection=qa", "slot=argocd"] {
        let (status, body) = admin(
            &h.public,
            "GET",
            &format!("/v1/orgs/acme/plugins/argo/broker-journal?{query}"),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{query}: {body}");
        assert!(body.contains("give both or neither"), "{query}: {body}");
    }

    let (status, body) = admin(
        &h.public,
        "GET",
        "/v1/orgs/acme/plugins/argo/connections",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let listed: Value = serde_json::from_str(&body).unwrap();
    let last_call = |slot: &str, name: &str| -> Value {
        listed
            .as_array()
            .unwrap()
            .iter()
            .find(|s| s["slot"] == slot)
            .unwrap()["connections"]
            .as_array()
            .unwrap()
            .iter()
            .find(|c| c["name"] == name)
            .unwrap()["last_call_at"]
            .clone()
    };
    assert!(last_call("argocd", "qa").as_i64().is_some());
    assert!(last_call("grafana", "qa").as_i64().is_some());
    assert_eq!(last_call("argocd", "default"), Value::Null);
    assert_eq!(last_call("grafana", "staging"), Value::Null);
    h.finish().await;
}

/// ADR 0097 §7: one connection at its 16 in flight does not block another
/// connection of the installation, nor the exchange route, nor whoami; its
/// 17th is refused (429, "per connection") and journaled with its slot and
/// name. A name spelled `%71a` is not `qa`. The 16 streams open one after
/// another, so `qa` has its permits before the 17th (audit 13). Kills: one
/// gate per installation or per slot; a door keyed by the decoded name.
#[tokio::test]
async fn a_connection_at_its_limit_leaves_the_others_free() {
    let Some(h) = multi_harness().await else {
        return;
    };
    let (id, token) = install_multi(&h).await;
    let (up, base) = spawn_upstream().await;
    for name in ["default", "qa"] {
        let (status, body) = bind_named(&h, "argocd", name, &base, ARGO_TOKEN).await;
        assert_eq!(status, StatusCode::OK, "{body}");
    }

    let mut open = Vec::new();
    for _ in 0..PROXY_CONCURRENCY_PER_CONNECTION {
        open.push(open_stream_at(&h, &token, "/slots/argocd/connections/qa").await);
    }
    let (status, _, body) = send(
        &h.broker,
        get(&token, "/slots/argocd/connections/qa/api/version"),
    )
    .await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "{body}");
    assert!(body.contains("per connection"), "{body}");
    let (status, _, _) = send(
        &h.broker,
        get(&token, "/slots/argocd/connections/%71a/api/version"),
    )
    .await;
    assert_ne!(status, StatusCode::OK, "`%71a` is not `qa`");
    let (status, _, body) = send(&h.broker, get(&token, "/connections/argocd/api/version")).await;
    assert_eq!(status, StatusCode::OK, "default is not held by qa: {body}");
    let exchange = Request::builder()
        .method("POST")
        .uri("/_scarab/plugin/v1/step-credential/connections/sessions/sessions")
        .header(PLUGIN_BROKER_TOKEN_HEADER, &token)
        .body(Body::empty())
        .unwrap();
    let (status, _, _) = send(&h.broker, exchange).await;
    assert_ne!(status, StatusCode::TOO_MANY_REQUESTS);
    let whoami = Request::builder()
        .uri("/_scarab/plugin/v1/whoami")
        .header("authorization", format!("Bearer {token}"))
        .body(Body::empty())
        .unwrap();
    let (status, _, body) = send(&h.broker, whoami).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(up.seen().len(), PROXY_CONCURRENCY_PER_CONNECTION + 1);

    let entries = journal_until(&h.pg, &id, |e| {
        e.iter().any(|r| {
            r.phase == BrokerJournalPhase::Refused
                && r.denied_reason.as_deref() == Some("concurrency")
        })
    })
    .await;
    let refused: Vec<(&str, &str)> = entries
        .iter()
        .filter(|r| {
            r.phase == BrokerJournalPhase::Refused
                && r.denied_reason.as_deref() == Some("concurrency")
        })
        .map(|r| (r.slot.as_str(), r.connection.as_str()))
        .collect();
    assert_eq!(refused, [("argocd", "qa")]);
    drop(open);
    h.finish().await;
}

/// ADR 0097 §7: a name nobody bound never gets its own budget. A flood of
/// made-up names is answered 404 and reaches no upstream, and is refused
/// (429, "per installation") once the installation's minute is spent,
/// while `default`, whose permits the store confirmed, still answers. More
/// made-up requests than one minute's budget plus what refills while they
/// run, so the refusal must come. Kills: the door or the admit making a
/// connection's permits before the store returned its row (each made-up
/// name would then get 600 of its own).
#[tokio::test]
async fn made_up_names_spend_the_installation_s_budget() {
    let Some(h) = multi_harness().await else {
        return;
    };
    let (_, token) = install_multi(&h).await;
    let (up, base) = spawn_upstream().await;
    let (status, body) = bind_named(&h, "argocd", "default", &base, ARGO_TOKEN).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, _, body) = send(&h.broker, get(&token, "/connections/argocd/api/version")).await;
    assert_eq!(status, StatusCode::OK, "{body}");

    let started = std::time::Instant::now();
    let tries = PROXY_REQUESTS_PER_MINUTE_PER_INSTALLATION as usize + 200;
    let mut refused = None;
    for n in 0..tries {
        let (status, _, body) = send(
            &h.broker,
            get(
                &token,
                &format!("/slots/argocd/connections/zz{n}/api/version"),
            ),
        )
        .await;
        if status == StatusCode::TOO_MANY_REQUESTS {
            refused = Some((n, body));
            break;
        }
        assert_eq!(status, StatusCode::NOT_FOUND, "zz{n}: {body}");
    }
    let (n, body) = refused.unwrap_or_else(|| {
        panic!(
            "{tries} made-up names in {:?} were never refused",
            started.elapsed()
        )
    });
    assert!(body.contains("per installation"), "{body}");
    // The minute's budget, plus at most what refilled while they ran.
    let refilled = started.elapsed().as_secs_f64()
        * f64::from(PROXY_REQUESTS_PER_MINUTE_PER_INSTALLATION)
        / 60.0;
    assert!(
        (n as f64) <= f64::from(PROXY_REQUESTS_PER_MINUTE_PER_INSTALLATION) + refilled + 1.0,
        "{n} made-up names passed the door"
    );
    assert_eq!(up.seen().len(), 1, "no made-up name reached an upstream");
    let (status, _, body) = send(&h.broker, get(&token, "/connections/argocd/api/version")).await;
    assert_eq!(status, StatusCode::OK, "default has its own budget: {body}");
    h.finish().await;
}

/// POST `…/slots/argocd/connections/{name}/{action}` (`suspend`, `resume`).
async fn suspension(h: &Harness, name: &str, action: &str) {
    let (status, body) = admin(
        &h.public,
        "POST",
        &format!("/v1/orgs/acme/plugins/argo/slots/argocd/connections/{name}/{action}"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{action} {name}: {body}");
}

/// ADR 0097 §7: a suspended connection's calls are refused (403, journaled
/// `suspended`) on the short route and the named one, and its open stream
/// is cut within the recheck; another connection streams on. A resume
/// serves it again with the binding it had. Kills: the check on one route
/// only; a recheck that ignores the suspension; a resume that drops the
/// binding.
#[tokio::test]
async fn a_suspended_connection_is_refused_on_every_route_and_its_streams_cut() {
    let Some(h) = multi_harness().await else {
        return;
    };
    let (id, token) = install_multi(&h).await;
    let (up, base) = spawn_upstream().await;
    for name in ["default", "qa"] {
        let (status, body) = bind_named(&h, "argocd", name, &base, ARGO_TOKEN).await;
        assert_eq!(status, StatusCode::OK, "{body}");
    }
    let mut default = open_stream_at(&h, &token, "/connections/argocd").await;
    let mut qa = open_stream_at(&h, &token, "/slots/argocd/connections/qa").await;

    suspension(&h, "default", "suspend").await;
    let deadline = tokio::time::Instant::now() + RECHECK + Duration::from_secs(3);
    assert!(ends_in_error(&mut default, deadline).await, "suspended");
    still_streaming(&mut qa, "argocd/qa after default was suspended").await;
    for path in [
        "/connections/argocd/api/version",
        "/slots/argocd/connections/default/api/version",
    ] {
        let (status, _, body) = send(&h.broker, get(&token, path)).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{path}: {body}");
        assert!(body.contains("suspended"), "{body}");
    }
    let entries = journal_until(&h.pg, &id, |e| {
        e.iter()
            .filter(|r| r.denied_reason.as_deref() == Some("suspended"))
            .count()
            == 2
            && e.iter().any(|r| r.phase == BrokerJournalPhase::End)
    })
    .await;
    let end = entries
        .iter()
        .find(|r| r.phase == BrokerJournalPhase::End)
        .unwrap();
    assert_eq!(
        (end.connection.as_str(), end.denied_reason.as_deref()),
        ("default", Some("cut: the connection was suspended"))
    );

    let seen = up.seen().len();
    suspension(&h, "default", "resume").await;
    let (status, _, body) = send(&h.broker, get(&token, "/connections/argocd/api/version")).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(up.seen().len(), seen + 1);
    assert_eq!(bearer_seen(&up, seen), format!("Bearer {ARGO_TOKEN}"));
    drop(qa);
    h.finish().await;
}
