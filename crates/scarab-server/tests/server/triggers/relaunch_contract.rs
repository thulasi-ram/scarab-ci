//! "New run with these inputs" against the server (git-bug a58dadf; flow
//! audit A2, B6, C3, C4, C5).
//!
//! The Run dialog relaunches a run from its recorded trigger and inputs.
//! The bodies it sends live in one fixture both sides read: the UI suite
//! checks the dialog builds exactly them (`relaunch-requests.test.ts`), and
//! this suite checks the interface the dialog reads them against and posts
//! them. What this pins:
//!
//! - the interface serves a boolean default written `"false"` as `false`,
//!   so the dialog does not start the box checked (A2);
//! - a number sent as the string typed resolves to the number, a large
//!   integer included (C3), and an emptied optional string stays `""`
//!   rather than taking its default (C4);
//! - a pull request's run is relaunched at its commit, which runs as code
//!   from a fork with its secrets withheld: what the dialog warns of (B6);
//! - a tag push's run is relaunched at its tag (C5);
//! - a Pipeline with a `name:` is relaunched by the file its Run's manifest
//!   records, since the Run's `pipeline` is the `name:` and no file is
//!   found by it (flow audit 0.14.0 M2).
//!
//! On Postgres (skipped without `SCARAB_TEST_DATABASE_URL`) and InMemoryDb.

use std::sync::Arc;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use serde_json::{json, Value};
use tower::ServiceExt;

use scarab_db_postgres::PostgresDb;
use scarab_engine::{Db, RunId};
use scarab_project::{
    EnvironmentGovernanceStore, EnvironmentProjectEligibility, NewEnvironmentProjectEligibility,
    OrgEnvironment, OrgEnvironmentStore,
};
use scarab_server::{router, AppState, LogService};
use scarab_testkit::{
    FakeClock, FakeForge, InMemoryDb, InMemoryEnvironmentGovernance, InMemoryObjectStore,
};

/// The dialog's relaunch bodies, one per kind of run.
const CONTRACT: &str = include_str!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../ui/scarab-web-ui/src/fixtures/relaunch-requests.json"
));

/// A deploy into `prod` with typed inputs and a `name:` other than its
/// file's. `skip_tests`'s default is the string `"false"`.
const DEPLOY_YAML: &str = r#"
name: Deploy to prod
on:
  manual: {}
environment: prod
interface:
  inputs:
    - { name: version, type: string }
    - { name: note, type: string, required: false, default: hello }
    - { name: replicas, type: number, required: false, default: 2 }
    - { name: skip_tests, type: boolean, required: false, default: "false" }
steps:
  - { id: ship, image: busybox, command: ["true"], secrets: [DEPLOY_TOKEN] }
"#;

fn contract() -> Value {
    serde_json::from_str(CONTRACT).expect("the fixture is JSON")
}

fn sha() -> String {
    contract()["sha"].as_str().unwrap().to_string()
}

fn body(name: &str) -> Value {
    contract()["cases"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["name"] == name)
        .unwrap_or_else(|| panic!("the fixture has a `{name}` case"))["body"]
        .clone()
}

/// `main` and the tag `v1.0.0` point at the fixture's commit.
fn forge() -> FakeForge {
    let sha = sha();
    let forge = FakeForge::new()
        .with_file(".scarab/deploy.yaml", DEPLOY_YAML)
        .with_commit("refs/heads/main", sha.clone())
        .with_commit("refs/tags/v1.0.0", sha.clone())
        .with_commit(sha.clone(), sha.clone())
        .with_branch("main", sha.clone())
        .with_tag("v1.0.0", sha);
    forge.set_default_branch("main");
    forge
}

enum Store {
    InMemory,
    Postgres,
}

struct Server {
    db: Arc<dyn Db>,
    app: axum::Router,
    _pg: Option<crate::common::TestDb>,
}

/// The server on `store`, with `prod` admitting every Project from any ref.
async fn server(store: Store) -> Option<Server> {
    let (db, governance, pg): (Arc<dyn Db>, Arc<dyn EnvironmentGovernanceStore>, _) = match store {
        Store::InMemory => {
            let governance = InMemoryEnvironmentGovernance::new().with_environment(
                "acme",
                "prod",
                EnvironmentProjectEligibility::AllProjects,
            );
            (Arc::new(InMemoryDb::new()), Arc::new(governance), None)
        }
        Store::Postgres => {
            let tdb = crate::common::migrated_db().await?;
            let pg = Arc::new(PostgresDb::with_pool(tdb.pool.clone()));
            pg.migrate().await.unwrap();
            pg.put_org_environment(&OrgEnvironment {
                id: scarab_testkit::environment_id_for("acme", "prod"),
                org: "acme".into(),
                name: "prod".into(),
                display_name: None,
                description: String::new(),
                protection: Default::default(),
                eligibility: EnvironmentProjectEligibility::AllProjects,
                created_at: 1,
                updated_at: 1,
                updated_by: "amy".into(),
            })
            .await
            .unwrap();
            pg.change_environment_governance(
                scarab_project::EnvironmentGovernanceChange::Eligibility {
                    org: "acme",
                    environment: "prod",
                    eligibility: &NewEnvironmentProjectEligibility::parse(
                        EnvironmentProjectEligibility::AllProjects,
                    )
                    .unwrap(),
                    expected: None,
                },
                "amy",
                1,
                None,
            )
            .await
            .unwrap();
            (pg.clone(), pg, Some(tdb))
        }
    };
    let logs = Arc::new(LogService::new(
        Arc::new(InMemoryObjectStore::new()),
        db.clone(),
    ));
    let forge: Arc<dyn scarab_forge::ForgePort> = Arc::new(forge());
    let app = router(
        AppState::new(db.clone(), Arc::new(FakeClock::new(1_000)), logs)
            .with_forge(forge)
            .with_environment_governance(governance),
    );
    Some(Server { db, app, _pg: pg })
}

impl Server {
    async fn send(&self, method: &str, uri: &str, body: Option<&Value>) -> (StatusCode, String) {
        let mut req = Request::builder().method(method).uri(uri);
        if body.is_some() {
            req = req.header("content-type", "application/json");
        }
        let req = req
            .body(body.map_or_else(Body::empty, |b| Body::from(b.to_string())))
            .unwrap();
        let resp = self.app.clone().oneshot(req).await.unwrap();
        let status = resp.status();
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        (status, String::from_utf8(bytes.to_vec()).unwrap())
    }

    /// Dispatch `body`: 201 and the new Run's detail.
    async fn dispatch(&self, name: &str, body: &Value) -> Value {
        let (status, text) = self
            .send("POST", "/v1/repos/acme/web/dispatch", Some(body))
            .await;
        assert_eq!(status, StatusCode::CREATED, "{name}: {text}");
        let id = serde_json::from_str::<Value>(&text).unwrap()["id"]
            .as_str()
            .unwrap()
            .to_string();
        let (status, text) = self.send("GET", &format!("/v1/runs/{id}"), None).await;
        assert_eq!(status, StatusCode::OK, "{text}");
        serde_json::from_str(&text).unwrap()
    }
}

macro_rules! both {
    ($scenario:ident) => {
        mod $scenario {
            #[tokio::test]
            async fn pg() {
                if let Some(s) = super::server(super::Store::Postgres).await {
                    super::$scenario(s).await;
                }
            }
            #[tokio::test]
            async fn inmemory() {
                super::$scenario(super::server(super::Store::InMemory).await.unwrap()).await;
            }
        }
    };
}

/// The interface the dialog fills the form from is the fixture's, and each
/// relaunch body starts the Run the fixture's case describes. A fixture
/// case with no expectation here fails the test.
async fn the_run_dialogs_relaunch_requests(s: Server) {
    let recorded = &contract()["run"];
    // The dialog reads the form for the pipeline every body names, as one
    // path segment: the client percent-encodes the `/` of a path.
    let pipeline = body("push-run")["pipeline"].as_str().unwrap().to_string();
    let segment = pipeline.replace('/', "%2F");
    for r#ref in ["refs/heads/main", "refs/tags/v1.0.0", &sha()] {
        let (status, text) = s
            .send(
                "GET",
                &format!("/v1/repos/acme/web/pipelines/{segment}/interface?ref={ref}"),
                None,
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{text}");
        let iface: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(iface["inputs"], contract()["inputs"], "at {ref}");
    }
    // The Run's `pipeline` is the file's `name:`: no file is found by it.
    let (status, text) = s
        .send(
            "GET",
            "/v1/repos/acme/web/pipelines/Deploy%20to%20prod/interface?ref=main",
            None,
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{text}");

    for case in contract()["cases"].as_array().unwrap() {
        let name = case["name"].as_str().unwrap();
        // The Run's ref, whether it is fork code, and its resolved inputs.
        let (git_ref, fork, params) = match name {
            "push-run" => (
                "refs/heads/main".to_string(),
                false,
                json!({ "version": "1.2.0", "note": "", "replicas": 3, "skip_tests": false }),
            ),
            // The dialog relaunches a pull request's Run at its commit. In
            // this fixture that commit is also `main`'s head, so it is in
            // `main`'s history and the repository's code (GH 316); a commit
            // only on a pull request's branch stays fork code
            // (`forge::fork::dispatch_code`).
            "pull-request-run" => (
                sha(),
                false,
                json!({ "version": "1.2.0", "note": "hello", "replicas": 2, "skip_tests": true }),
            ),
            "tag-run" => (
                "refs/tags/v1.0.0".to_string(),
                false,
                json!({ "version": "1.0.0", "note": "hello", "replicas": 2, "skip_tests": false }),
            ),
            other => panic!("no expectation for the fixture's `{other}` case"),
        };
        let detail = s.dispatch(name, &case["body"]).await;
        assert_eq!(detail["params"], params, "{name}");
        // What the Run records is the fixture's `run`, which the dialog
        // relaunches from.
        assert_eq!(detail["pipeline"], recorded["pipeline"], "{name}");
        let (status, text) = s
            .send(
                "GET",
                &format!("/v1/runs/{}/manifest", detail["id"].as_str().unwrap()),
                None,
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{text}");
        let manifest: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(manifest["path"], recorded["path"], "{name}");
        assert_eq!(case["body"]["pipeline"], recorded["path"], "{name}");
        let run = RunId(detail["id"].as_str().unwrap().to_string());
        let ctx =
            s.db.run_deploy_context(&run)
                .await
                .unwrap()
                .expect("prod governs the Run");
        assert_eq!(ctx.git_ref, git_ref, "{name}");
        assert_eq!(ctx.locked_out, fork, "{name}");
        assert_eq!(
            detail.get("secrets_withheld").cloned(),
            fork.then_some(json!(true)),
            "{name}: {detail}"
        );
    }
}
both!(the_run_dialogs_relaunch_requests);

/// A number sent as the string typed keeps every digit of an integer past
/// 2^53, and `1.0` stays a float; hex is refused, as the form refuses it.
/// Kills: the dialog sending `Number(s)`, which rounds 9007199254740993.
#[tokio::test]
async fn a_number_sent_as_typed_resolves_exactly() {
    let s = server(Store::InMemory).await.unwrap();
    let mut req = body("push-run");
    req["params"]["replicas"] = json!("9007199254740993");
    let detail = s.dispatch("large", &req).await;
    assert_eq!(detail["params"]["replicas"], json!(9007199254740993_i64));

    req["params"]["replicas"] = json!("1.0");
    let detail = s.dispatch("float", &req).await;
    assert_eq!(detail["params"]["replicas"].to_string(), "1.0");

    req["params"]["replicas"] = json!("0x10");
    let (status, text) = s
        .send("POST", "/v1/repos/acme/web/dispatch", Some(&req))
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{text}");
    assert!(text.contains("`replicas`"), "{text}");
}
