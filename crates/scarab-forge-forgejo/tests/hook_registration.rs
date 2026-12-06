//! Registering a hook that already exists (git-bug 27006cc), and moving one
//! to a new callback URL (flow audit A1).
//!
//! Forgejo never returns a hook's secret, so the adapter cannot tell whether
//! an existing hook signs with the connection's current secret, and its hook
//! edit keeps the old secret. A hook made before the secret changed kept the
//! old one, and the server refused every delivery with 401. Registration
//! creates the hook with the current secret, then deletes the old one, and
//! the hooks at a URL it replaces. Served over a real socket, because the
//! requests on the wire are what is checked.

use std::sync::{Arc, Mutex};

use axum::http::{Method, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use scarab_forge::{ForgePort, HookRegistration, RepoRef};
use scarab_forge_forgejo::ForgejoForge;
use serde_json::{json, Value};

const CALLBACK: &str = "http://scarab.example/webhooks/forgejo/forgejo-1a2b3c4d";
/// The shared endpoint hooks posted to before each connection had its own.
const SHARED: &str = "http://scarab.example/webhooks/forgejo";

/// What the stub saw: each request's method, path and JSON body.
type Seen = Arc<Mutex<Vec<(Method, String, Value)>>>;

/// A Forgejo whose repo `acme/app` holds the given hooks.
async fn forgejo_with_hooks(hooks: Value) -> (String, Seen) {
    let seen: Seen = Arc::new(Mutex::new(Vec::new()));
    let record = seen.clone();
    let app = axum::Router::new().fallback(move |method: Method, uri: Uri, body: String| {
        let record = record.clone();
        let hooks = hooks.clone();
        async move {
            let parsed = serde_json::from_str(&body).unwrap_or(Value::Null);
            record
                .lock()
                .unwrap()
                .push((method.clone(), uri.path().to_string(), parsed));
            let answer: Response = match (method, uri.path()) {
                (Method::GET, "/api/v1/repos/acme/app/hooks") => {
                    axum::Json(page_of(&hooks, uri.query().unwrap_or_default())).into_response()
                }
                (Method::DELETE, p) if p.starts_with("/api/v1/repos/acme/app/hooks/") => {
                    StatusCode::NO_CONTENT.into_response()
                }
                (Method::POST, "/api/v1/repos/acme/app/hooks") => {
                    (StatusCode::CREATED, axum::Json(json!({ "id": MADE }))).into_response()
                }
                _ => StatusCode::NOT_FOUND.into_response(),
            };
            answer
        }
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (base, seen)
}

/// The id the stub answers a hook create with: above every listed hook's.
const MADE: u64 = 1000;

/// The page of `hooks` that `query` asks for, as Forgejo pages a list: page
/// 1 when none is named, 30 items when no `limit` is, at most 50.
fn page_of(hooks: &Value, query: &str) -> Value {
    let param = |name: &str| {
        query
            .split('&')
            .find_map(|kv| kv.strip_prefix(&format!("{name}=")))
            .and_then(|v| v.parse::<usize>().ok())
    };
    let page = param("page").unwrap_or(1).max(1);
    let limit = param("limit").unwrap_or(30).min(50);
    let all = hooks.as_array().cloned().unwrap_or_default();
    Value::Array(
        all.into_iter()
            .skip((page - 1) * limit)
            .take(limit)
            .collect(),
    )
}

fn repo() -> RepoRef {
    RepoRef {
        owner: "acme".into(),
        name: "app".into(),
    }
}

fn hook(replaces: &[&str]) -> HookRegistration {
    HookRegistration {
        callback_url: CALLBACK.into(),
        secret: Some("secret-now".into()),
        replaces: replaces.iter().map(|u| u.to_string()).collect(),
    }
}

/// The requests that changed something, in order.
fn writes(seen: &Seen) -> Vec<(Method, String, Value)> {
    seen.lock()
        .unwrap()
        .iter()
        .filter(|(m, _, _)| *m != Method::GET)
        .cloned()
        .collect()
}

#[tokio::test]
async fn an_existing_hook_is_created_again_with_the_current_secret() {
    // Forgejo 16 lists the callback at top-level `url`; the secret is never
    // in the listing.
    let (base, seen) = forgejo_with_hooks(json!([
        { "id": 7, "url": CALLBACK, "config": { "content_type": "json" } },
        { "id": 3, "url": "http://elsewhere.example/hook" }
    ]))
    .await;
    let forge = ForgejoForge::new(&base, "token");

    forge
        .register_webhook(&repo(), &hook(&[]))
        .await
        .expect("register over an existing hook");

    let writes = writes(&seen);
    assert_eq!(writes.len(), 2, "a create, then a delete: {writes:?}");
    let (method, path, body) = &writes[0];
    assert_eq!(*method, Method::POST, "the new hook comes first");
    assert_eq!(path, "/api/v1/repos/acme/app/hooks");
    assert_eq!(body["config"]["secret"], "secret-now");
    assert_eq!(body["config"]["url"], CALLBACK);
    assert_eq!(body["active"], true);
    assert_eq!(
        (writes[1].0.clone(), writes[1].1.as_str()),
        (Method::DELETE, "/api/v1/repos/acme/app/hooks/7"),
        "only the matching hook goes"
    );
}

#[tokio::test]
async fn a_repo_without_the_hook_gets_one_with_the_secret() {
    let (base, seen) = forgejo_with_hooks(json!([])).await;
    let forge = ForgejoForge::new(&base, "token");

    forge
        .register_webhook(&repo(), &hook(&[]))
        .await
        .expect("register on a repo with no hook");

    let writes = writes(&seen);
    assert_eq!(writes.len(), 1, "{writes:?}");
    let (method, path, body) = &writes[0];
    assert_eq!(*method, Method::POST);
    assert_eq!(path, "/api/v1/repos/acme/app/hooks");
    assert_eq!(body["config"]["secret"], "secret-now");
}

/// A hook on the shared endpoint is replaced by the connection's own: the
/// new one is created, then the old one deleted, and a hook to another
/// address stays.
#[tokio::test]
async fn a_hook_on_a_replaced_url_is_deleted_after_the_new_one_is_made() {
    let (base, seen) = forgejo_with_hooks(json!([
        { "id": 4, "url": SHARED },
        { "id": 3, "url": "http://elsewhere.example/hook" }
    ]))
    .await;
    let forge = ForgejoForge::new(&base, "token");

    forge
        .register_webhook(&repo(), &hook(&[SHARED]))
        .await
        .expect("move the hook");

    let writes = writes(&seen);
    assert_eq!(writes.len(), 2, "{writes:?}");
    assert_eq!(writes[0].0, Method::POST);
    assert_eq!(writes[0].2["config"]["url"], CALLBACK);
    assert_eq!(
        (writes[1].0.clone(), writes[1].1.as_str()),
        (Method::DELETE, "/api/v1/repos/acme/app/hooks/4")
    );
}

/// A repo with more hooks at the callback URL than one page holds (an
/// earlier race, or hand-made copies) ends with only the new one: every
/// page of the list is read. One unpaged read saw Forgejo's first 30 and
/// left the rest, each delivering every event.
#[tokio::test]
async fn hooks_past_the_first_page_are_deleted_too() {
    let hooks: Vec<Value> = (1..=60)
        .map(|id| json!({ "id": id, "url": CALLBACK }))
        .chain([json!({ "id": 61, "url": "http://elsewhere.example/hook" })])
        .collect();
    let (base, seen) = forgejo_with_hooks(Value::Array(hooks)).await;
    let forge = ForgejoForge::new(&base, "token");

    forge
        .register_webhook(&repo(), &hook(&[]))
        .await
        .expect("register over many hooks");

    let mut deleted: Vec<u64> = writes(&seen)
        .iter()
        .filter(|(m, _, _)| *m == Method::DELETE)
        .map(|(_, path, _)| path.rsplit('/').next().unwrap().parse().unwrap())
        .collect();
    deleted.sort();
    assert_eq!(deleted, (1..=60).collect::<Vec<u64>>());
}
