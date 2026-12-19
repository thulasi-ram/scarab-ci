//! A repository served by a tiny in-test fake Forgejo, registered with the
//! release the way production registers one (ADR-0046): a `ForgeConnection`
//! whose `base_url` is the fake, a repo binding, and the connection's
//! credential at the reserved `_forge` secret scope. The fake serves fixed
//! files at one pinned commit on the branch `main`.

use std::sync::Arc;

use axum::extract::{Path, State};
use axum::response::IntoResponse;
use axum::routing::get;
use scarab_forge::{ForgeConnection, ForgeConnectionStore, ForgeKind, RepoRef};

use super::{database_url, pod_host};

/// The commit every fixture repository is at.
pub const FIXTURE_SHA: &str = "e2e0000000000000000000000000000000000000";

/// Serve `files` (`path → content`) at [`FIXTURE_SHA`] on a fake Forgejo and
/// register a fresh repository `e2e/<prefix>-<pid>` on it. Returns
/// `(org, repo)`. Fresh names per invocation: the server caches adapters
/// (and their `base_url`) by connection id, and a repo binds to one
/// connection, so fixed names would hit the previous run's.
pub async fn fixture_repo(
    http: &reqwest::Client,
    base: &str,
    prefix: &str,
    files: &[(&str, &str)],
) -> (String, String) {
    let files: Arc<Vec<(String, String)>> = Arc::new(
        files
            .iter()
            .map(|(p, c)| (p.to_string(), c.to_string()))
            .collect(),
    );
    let forge_url = serve(files).await;
    let conn_id = format!("e2e-{prefix}-forgejo-{}", std::process::id());
    let cred_ref = format!("{conn_id}-token");
    let org = "e2e".to_string();
    let repo = format!("{prefix}-{}", std::process::id());

    let registry = scarab_db_postgres::PostgresDb::connect(&database_url())
        .await
        .expect("connect the e2e database (`just test e2e` port-forwards it)");
    registry
        .put_connection(&ForgeConnection {
            id: conn_id.clone(),
            kind: ForgeKind::Forgejo,
            base_url: forge_url,
            credential_ref: cred_ref.clone(),
            org: Some(org.clone()),
            installation_id: None,
            account_id: None,
            account_login: None,
        })
        .await
        .expect("register e2e forge connection");
    registry
        .bind_repo(
            &conn_id,
            &RepoRef {
                owner: org.clone(),
                name: repo.clone(),
            },
            &org,
            &repo,
        )
        .await
        .expect("bind e2e repo");

    // Credential at the reserved connection scope (`_forge/<credential_ref>`),
    // through the same API reseed.sh uses.
    let resp = http
        .post(format!("{base}/v1/secrets"))
        .json(&serde_json::json!({ "org": "_forge", "name": cred_ref, "value": "e2e-token" }))
        .send()
        .await
        .expect("PUT forge credential");
    assert!(
        resp.status().is_success(),
        "storing the forge credential failed: {}",
        resp.status()
    );
    (org, repo)
}

/// The slice of the Forgejo REST API the dispatch path touches:
/// `latest_commit` (commits list), `ref_commit` (one branch) and
/// `read_file_at_ref` (raw contents). Everything else (e.g. commit-status
/// posts after the run settles) is accepted by the fallback.
async fn serve(files: Arc<Vec<(String, String)>>) -> String {
    type Files = Arc<Vec<(String, String)>>;
    fn status(code: u16, body: &'static str) -> axum::response::Response {
        axum::response::Response::builder()
            .status(code)
            .body(axum::body::Body::from(body))
            .unwrap()
    }
    async fn commits() -> axum::Json<serde_json::Value> {
        axum::Json(serde_json::json!([
            { "sha": FIXTURE_SHA, "commit": { "message": "e2e fixture commit" } }
        ]))
    }
    // `GET branches/{name}`: the one branch, `main`, at the fixture commit.
    // Dispatch looks a bare ref name up as a branch and as a tag; `tags/main`
    // and every other GET fall through to a 404, so `main` is a branch only.
    async fn branch(
        Path((_o, _r, name)): Path<(String, String, String)>,
    ) -> axum::response::Response {
        if name == "main" {
            axum::Json(serde_json::json!({ "name": "main", "commit": { "id": FIXTURE_SHA } }))
                .into_response()
        } else {
            status(404, "{}")
        }
    }
    async fn raw(
        State(files): State<Files>,
        Path((_o, _r, path)): Path<(String, String, String)>,
    ) -> axum::response::Response {
        match files.iter().find(|(p, _)| *p == path) {
            Some((_, content)) => {
                axum::response::Response::new(axum::body::Body::from(content.clone()))
            }
            None => status(404, "no such file"),
        }
    }
    async fn fallback(req: axum::extract::Request) -> axum::response::Response {
        // Status posts etc.: acknowledge. Unknown GETs: a forge-API miss.
        if req.method() == axum::http::Method::GET {
            status(404, "{}")
        } else {
            status(200, "{}")
        }
    }

    let app = axum::Router::new()
        .route("/api/v1/repos/{owner}/{repo}/commits", get(commits))
        .route("/api/v1/repos/{owner}/{repo}/branches/{*name}", get(branch))
        .route("/api/v1/repos/{owner}/{repo}/raw/{*path}", get(raw))
        .fallback(fallback)
        .with_state(files);
    // The server runs in the kind cluster, so it calls this fake through the
    // host address a Pod reaches (probed by `just test e2e`), not loopback.
    let listener = tokio::net::TcpListener::bind("0.0.0.0:0")
        .await
        .expect("bind fake forgejo");
    let port = listener.local_addr().expect("local addr").port();
    tokio::spawn(async move {
        axum::serve(listener, app).await.ok();
    });
    format!("http://{}:{port}", pod_host())
}
