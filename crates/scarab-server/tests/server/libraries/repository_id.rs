//! git-bug 221ee73: a library's name can pass to another repository. What an
//! org gave the first one stays with it, found by the forge's repository id.
//!
//! Real router over libraries in a real Postgres (`fresh_pg`; skipped
//! without `SCARAB_TEST_DATABASE_URL`); the forge's answers are served by a
//! stand-in for the https fetcher.

use std::sync::Arc;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use serde_json::{json, Value};
use tower::ServiceExt;

use scarab_policy::library::content_hash;
use scarab_server::test_support::StaticFetcher;
use scarab_server::{router, AppState, LogService};
use scarab_testkit::{FakeClock, FakeForge, InMemoryDb, InMemoryObjectStore};

const FILE: &str = "github.com/acme/libs//image.yaml";
const REPOSITORY: &str = "https://api.github.com/repos/acme/libs";
/// 2026-01-01, and a repository's creation before it and after it.
const NOW: i64 = 1_767_225_600_000;
const LONG_BEFORE: &str = "2020-05-01T00:00:00Z";
const AFTER: &str = "2026-01-02T00:00:00Z";

/// A library that lists a secret and the registry credential.
fn library(image: &str) -> String {
    format!(
        "kind: library\nrequires: {{ scarab: \">=0.26.0\" }}\npermissions:\n  secrets:\n    - {{ \
         name: npm_token, reason: Reads the packages }}\n  registry_credential: {{ reason: Pushes \
         the image }}\nsteps:\n  - {{ id: push, image: \"{image}\", registry_auth: true, secrets: \
         [npm_token] }}\n"
    )
}

fn commit(digit: char) -> String {
    digit.to_string().repeat(40)
}

struct World {
    app: axum::Router,
    http: Arc<StaticFetcher>,
    _tdb: crate::common::TestDb,
}

impl World {
    /// `library("one")` fetched while the forge gives no id, as an org has
    /// one from before 0.27.0, and installed with what it asks for. `None`
    /// without Postgres.
    async fn installed_before_ids() -> Option<Self> {
        let (tdb, pg) = crate::common::fresh_pg().await?;
        let http = Arc::new(StaticFetcher::new());
        for (image, digit) in [("one", '1'), ("two", '2'), ("three", '3')] {
            http.serve(&format!("{FILE}@{}", commit(digit)), &library(image));
        }
        let db = Arc::new(InMemoryDb::new());
        let logs = Arc::new(LogService::new(
            Arc::new(InMemoryObjectStore::new()),
            db.clone(),
        ));
        let st = AppState::new(db.clone(), Arc::new(FakeClock::new(NOW)), logs)
            .with_forge(Arc::new(FakeForge::new()))
            .with_forge_connections(db)
            .with_libraries(pg.clone())
            .with_cloud_identities(pg)
            .with_library_fetcher(http.clone());
        let w = Self {
            app: router(st),
            http,
            _tdb: tdb,
        };
        let v = w.fetch('1').await;
        assert_eq!(v["repository"], Value::Null, "{v}");
        assert!(v["repository_unread"].is_string(), "{v}");
        let (status, b) = w
            .install(json!({
                "name": "image",
                "content_hash": content_hash(&library("one")),
                "accept": ["secret:npm_token", "registry_credential"],
                "allow": ["registry_credential"],
            }))
            .await;
        assert_eq!(status, StatusCode::OK, "{b}");
        Some(w)
    }

    /// The forge names the repository `id` at the library's name.
    fn names_repository(&self, id: u64, created_at: &str) {
        let answer = json!({
            "id": id,
            "full_name": "acme/libs",
            "owner": { "id": 1, "login": "acme" },
            "created_at": created_at,
        });
        self.http.serve_url(REPOSITORY, &answer.to_string());
    }

    async fn call(&self, method: &str, path: &str, body: Value) -> (StatusCode, Value) {
        let req = Request::builder()
            .method(method)
            .uri(format!("/v1/orgs/acme/{path}"))
            .header("content-type", "application/json")
            .body(Body::from(body.to_string()))
            .unwrap();
        let resp = self.app.clone().oneshot(req).await.unwrap();
        let status = resp.status();
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let body = serde_json::from_slice(&bytes)
            .unwrap_or_else(|_| json!(String::from_utf8_lossy(&bytes)));
        (status, body)
    }

    async fn try_fetch(&self, digit: char) -> (StatusCode, Value) {
        let body = json!({ "source": format!("{FILE}@{}", commit(digit)), "name": "image" });
        self.call("POST", "libraries/fetch", body).await
    }

    async fn fetch(&self, digit: char) -> Value {
        let (status, b) = self.try_fetch(digit).await;
        assert_eq!(status, StatusCode::OK, "{b}");
        b
    }

    async fn install(&self, body: Value) -> (StatusCode, Value) {
        self.call("POST", "library-installations", body).await
    }

    /// The keys of the entries an install has to accept.
    fn changes(fetched: &Value) -> Vec<&str> {
        fetched["permissions"]["entries"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|e| !e["change"].is_null())
            .map(|e| e["key"].as_str().unwrap())
            .collect()
    }
}

/// An org's install from before ids were kept is upgraded from the same
/// repository with nothing asked again. Then the name passes to another
/// repository, whose file lists the same: it holds nothing, and every entry
/// has to be accepted, the secret included, which no grant stands for.
/// Kills: a grant found by the name alone; "asks for nothing new" said of
/// another repository's file; a fetch stored without an id, beside grants
/// with one, when the forge does not answer.
#[tokio::test]
async fn a_name_that_passes_to_another_repository_starts_with_nothing() {
    let Some(w) = World::installed_before_ids().await else {
        return;
    };
    w.names_repository(100, LONG_BEFORE);
    let two = w.fetch('2').await;
    assert_eq!(two["repository"]["id"], 100, "{two}");
    assert_eq!(two["repository"]["owner"], "acme", "{two}");
    assert_eq!(two["repository_recorded"], true, "{two}");
    assert_eq!(two["repository_changed"], false, "{two}");
    assert_eq!(two["carried_grants"], json!(["registry_credential"]));
    assert!(World::changes(&two).is_empty(), "{two}");
    let (status, b) = w
        .install(json!({
            "name": "image",
            "content_hash": content_hash(&library("two")),
            "replaces": content_hash(&library("one")),
            "carry_grants": ["registry_credential"],
        }))
        .await;
    assert_eq!(status, StatusCode::OK, "{b}");
    assert_eq!(b["repository_id"], 100, "{b}");

    w.http.serve_url(REPOSITORY, "{}");
    let (status, b) = w.try_fetch('3').await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{b}");
    assert!(b.to_string().contains("could not read the repository id"));

    w.names_repository(200, LONG_BEFORE);
    let three = w.fetch('3').await;
    assert_eq!(three["repository_changed"], true, "{three}");
    assert_eq!(three["repository_recorded"], false, "{three}");
    assert_eq!(three["carried_grants"], json!([]), "{three}");
    let changes = World::changes(&three);
    assert_eq!(changes.len(), 2, "{three}");
    let upgrade = |carry: Value, accept: Value| {
        json!({
            "name": "image",
            "content_hash": content_hash(&library("three")),
            "replaces": content_hash(&library("two")),
            "carry_grants": carry,
            "accept": accept,
            "allow": ["registry_credential"],
        })
    };
    for (carry, accept) in [
        (json!(["registry_credential"]), json!(changes)),
        (json!([]), json!([])),
        (json!([]), json!(["registry_credential"])),
    ] {
        let (status, b) = w.install(upgrade(carry, accept)).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{b}");
    }

    let trust = |id: u64| json!({ "source": FILE, "grant": "build_sandbox", "repository_id": id });
    let (status, b) = w.call("POST", "library-trust", trust(999)).await;
    assert_eq!(status, StatusCode::CONFLICT, "{b}");
    // Not named, it is the installed version's, not the last fetched one's.
    let unnamed = json!({ "source": FILE, "grant": "build_sandbox" });
    let (status, b) = w.call("POST", "library-trust", unnamed).await;
    assert_eq!(status, StatusCode::OK, "{b}");
    assert_eq!(b["repository_id"], 100, "{b}");

    let (status, b) = w.install(upgrade(json!([]), json!(changes))).await;
    assert_eq!(status, StatusCode::OK, "{b}");
    assert_eq!(b["repository_id"], 200, "{b}");
    let again = w.fetch('3').await;
    assert_eq!(again["repository_changed"], false, "{again}");
    assert_eq!(again["carried_grants"], json!(["registry_credential"]));
}

/// A repository created after the grants were given is not the one they were
/// given to, though the org had no id for it. The installed version keeps
/// them.
/// Kills: the first id read after the upgrade to 0.27.0 taken for the
/// repository the admin reviewed, whatever the forge says of its age.
#[tokio::test]
async fn a_repository_newer_than_the_grant_does_not_get_it() {
    let Some(w) = World::installed_before_ids().await else {
        return;
    };
    w.names_repository(200, AFTER);
    let two = w.fetch('2').await;
    assert_eq!(two["repository_recorded"], false, "{two}");
    assert_eq!(two["repository_changed"], true, "{two}");
    assert_eq!(two["carried_grants"], json!([]), "{two}");
    assert_eq!(World::changes(&two).len(), 2, "{two}");

    let (_, list) = w.call("GET", "libraries", Value::Null).await;
    let id = list["installations"][0]["id"].as_str().unwrap();
    let path = format!("library-installations/{id}");
    let (status, page) = w.call("GET", &path, Value::Null).await;
    assert_eq!(status, StatusCode::OK, "{page}");
    let held = page["permissions"]["entries"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["key"] == "registry_credential")
        .unwrap();
    assert_eq!(held["held"], true, "{page}");
}

/// A cloud identity is limited to a library the org installed, by the
/// repository Scarab recorded for it. A request that says nothing of the
/// limit cannot remove it.
/// Kills: a limit stored by the name alone; one set from the caller's id; an
/// older client's change that opens the identity to every Step.
#[tokio::test]
async fn a_cloud_identity_is_limited_to_an_installed_library_and_stays_so() {
    let Some(w) = World::installed_before_ids().await else {
        return;
    };
    let define = |limit: Value| {
        json!({
            "name": "ecr-push", "form": "token", "audience": "sts.example",
            "only_library": limit,
        })
    };
    let ours = json!({ "source": format!("{FILE}@{}", commit('1')) });
    let (status, b) = w
        .call("POST", "cloud-identities", define(ours.clone()))
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{b}");
    assert!(b.to_string().contains("fetch the library again"), "{b}");

    w.names_repository(100, LONG_BEFORE);
    w.fetch('2').await;
    for limit in [
        json!({ "source": "github.com/acme/libs//other.yaml" }),
        json!({ "source": FILE, "repository_id": 999 }),
    ] {
        let (status, b) = w.call("POST", "cloud-identities", define(limit)).await;
        assert_eq!(status, StatusCode::CONFLICT, "{b}");
    }
    let (status, b) = w.call("POST", "cloud-identities", define(ours)).await;
    assert_eq!(status, StatusCode::CREATED, "{b}");
    let limited = json!({ "source": FILE, "repository_id": 100 });
    assert_eq!(b["only_library"], limited, "{b}");

    let one = format!("cloud-identities/{}", b["id"].as_str().unwrap());
    let (status, b) = w.call("PUT", &one, json!({ "audience": "b" })).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{b}");
    assert!(b.to_string().contains(FILE), "{b}");
    let (_, b) = w.call("GET", &one, Value::Null).await;
    assert_eq!(b["audience"], "sts.example", "{b}");
    assert_eq!(b["only_library"], limited, "{b}");

    let kept = json!({ "audience": "b", "only_library": { "source": FILE } });
    let (status, b) = w.call("PUT", &one, kept).await;
    assert_eq!(status, StatusCode::OK, "{b}");
    assert_eq!(b["only_library"], limited, "{b}");
    let opened = json!({ "audience": "b", "only_library": null });
    let (status, b) = w.call("PUT", &one, opened).await;
    assert_eq!(status, StatusCode::OK, "{b}");
    assert_eq!(b["only_library"], Value::Null, "{b}");
}
