//! The Run dialog's dispatch requests against the server (git-bug b60d54e).
//!
//! The web UI dispatched a manual Run with the commit the form was read at
//! as its `ref`. The server recorded the SHA as the Run's ref, so an
//! Environment that allows only `refs/heads/main` refused every manual Run
//! from the UI, and a Run it let through was treated as fork code: its Steps
//! got none of their declared secrets and an OIDC subject of `env/none`, and
//! nothing said so. The UI tests mocked the server and these tests sent
//! CLI-shaped requests, so nothing tied the two together.
//!
//! The bodies the dialog sends live in one fixture both sides read: the UI
//! suite checks the dialog builds exactly them (`dispatch-request.test.ts`),
//! and this suite posts them.
//!
//! A FakeForge serves the Pipeline. The Environment is the reported one:
//! `prod`, shared by every Project, with `allowed_refs` = `refs/heads/main`
//! on the Environment itself. The admitted and the locked-out cases run on
//! Postgres (skipped without `SCARAB_TEST_DATABASE_URL`) and on InMemoryDb.

use std::sync::Arc;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use serde_json::{json, Value};
use tower::ServiceExt;

use scarab_db_postgres::PostgresDb;
use scarab_engine::ports::Executor;
use scarab_engine::{Db, RunId, StepId};
use scarab_project::{
    EnvironmentGovernanceChange, EnvironmentGovernanceStore, EnvironmentProjectEligibility,
    EnvironmentProtectionRules, NewEnvironmentProjectEligibility, OrgEnvironment,
    OrgEnvironmentStore,
};
use scarab_secrets::SecretScope;
use scarab_server::oidc::{verify, Rs256Issuer};
use scarab_server::{router, AppState, LogService, SecretInjectingExecutor};
use scarab_testkit::{
    FakeClock, FakeExecutor, FakeForge, FakeSecrets, InMemoryDb, InMemoryEnvironmentGovernance,
    InMemoryObjectStore,
};

/// The Run dialog's request bodies, one per kind of ref the form was read at.
const CONTRACT: &str = include_str!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../ui/scarab-web-ui/src/fixtures/dispatch-requests.json"
));

/// A commit `main` does not point at.
const OTHER: &str = "abcdef0123456789abcdef0123456789abcdef01";

/// A deploy into `prod` from the web UI: a manual trigger, one Step that
/// declares a secret and one that declares none.
const DEPLOY_YAML: &str = r#"
on:
  manual: {}
environment: prod
steps:
  - { id: build, image: busybox, command: ["true"] }
  - { id: ship, image: busybox, command: ["true"], needs: [build], secrets: [DEPLOY_TOKEN] }
"#;

fn contract() -> Value {
    serde_json::from_str(CONTRACT).expect("the fixture is JSON")
}

/// The commit the fixture's form was read at.
fn sha() -> String {
    contract()["sha"].as_str().unwrap().to_string()
}

/// The fixture's body for a form read at a `name` (`branch`, `tag`, `commit`).
fn body(name: &str) -> Value {
    contract()["cases"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["name"] == name)
        .unwrap_or_else(|| panic!("the fixture has a `{name}` case"))["body"]
        .clone()
}

/// The repository: `main` and the tag `v1.0.0` both point at the fixture's
/// commit, which the forge also resolves as itself.
fn forge() -> FakeForge {
    let sha = sha();
    FakeForge::new()
        .with_file(".scarab/deploy.yaml", DEPLOY_YAML)
        .with_commit("refs/heads/main", sha.clone())
        .with_commit("refs/tags/v1.0.0", sha.clone())
        .with_commit(sha.clone(), sha.clone())
        .with_branch("main", sha.clone())
        .with_tag("v1.0.0", sha)
}

/// `prod`'s baseline: the refs `allowed_refs` lists (any ref when empty).
/// No approvers, so a Step's OIDC subject names `prod`.
fn prod_rules(allowed_refs: &[&str]) -> EnvironmentProtectionRules {
    EnvironmentProtectionRules {
        allowed_refs: allowed_refs.iter().map(|r| r.to_string()).collect(),
        ..Default::default()
    }
}

/// Give `prod` the baseline `rules`, as an org admin does.
async fn set_baseline(store: &dyn EnvironmentGovernanceStore, rules: &EnvironmentProtectionRules) {
    store
        .change_environment_governance(
            EnvironmentGovernanceChange::Baseline {
                org: "acme",
                environment: "prod",
                rules,
                expected: None,
            },
            "amy",
            2,
        )
        .await
        .unwrap();
}

/// The store a test runs on.
enum Store {
    InMemory,
    Postgres,
}

struct Server {
    db: Arc<dyn Db>,
    governance: Arc<dyn EnvironmentGovernanceStore>,
    app: axum::Router,
    /// Keeps the Postgres test database alive.
    _pg: Option<crate::common::TestDb>,
}

/// The server on `store`, with `prod` admitting every Project from
/// `allowed_refs`. `None` when Postgres is asked for and not configured.
async fn server(store: Store, allowed_refs: &[&str]) -> Option<Server> {
    let rules = prod_rules(allowed_refs);
    let (db, governance, pg): (Arc<dyn Db>, Arc<dyn EnvironmentGovernanceStore>, _) = match store {
        Store::InMemory => {
            let governance = InMemoryEnvironmentGovernance::new().with_environment(
                "acme",
                "prod",
                EnvironmentProjectEligibility::AllProjects,
            );
            set_baseline(&governance, &rules).await;
            (Arc::new(InMemoryDb::new()), Arc::new(governance), None)
        }
        Store::Postgres => {
            let tdb = crate::common::fresh_db().await?;
            let pg = Arc::new(PostgresDb::with_pool(tdb.pool.clone()));
            pg.migrate().await.unwrap();
            pg.put_org_environment(&OrgEnvironment {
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
                EnvironmentGovernanceChange::Eligibility {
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
            )
            .await
            .unwrap();
            set_baseline(pg.as_ref(), &rules).await;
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
            .with_environment_governance(governance.clone()),
    );
    Some(Server {
        db,
        governance,
        app,
        _pg: pg,
    })
}

/// [`server`] on InMemoryDb.
async fn in_memory(allowed_refs: &[&str]) -> Server {
    server(Store::InMemory, allowed_refs).await.unwrap()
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

    async fn dispatch(&self, body: &Value) -> (StatusCode, String) {
        self.send("POST", "/v1/repos/acme/web/dispatch", Some(body))
            .await
    }

    async fn runs(&self) -> usize {
        self.db.list_runs(100).await.unwrap().len()
    }

    /// `GET /v1/runs/{run}`.
    async fn run_detail(&self, run: &str) -> Value {
        let (status, text) = self.send("GET", &format!("/v1/runs/{run}"), None).await;
        assert_eq!(status, StatusCode::OK, "{text}");
        serde_json::from_str(&text).unwrap()
    }

    /// Launch Step `ship` of `run` through the secret-injecting executor, as
    /// the scheduler would, and return the spec the backend got and the
    /// claims of the OIDC token mounted with it.
    async fn launch_ship(&self, run: &str) -> (scarab_engine::StepSpec, Value) {
        let run = RunId(run.into());
        let ship = StepId("ship".into());
        let step = self
            .db
            .steps_of_run(&run)
            .await
            .unwrap()
            .into_iter()
            .find(|s| s.step == ship)
            .expect("the Run has `ship`");
        let spec = self.db.step_spec(&run, &ship).await.unwrap().unwrap();
        let secrets = FakeSecrets::new().with_secret(
            &SecretScope::EnvironmentProject {
                org: "acme".into(),
                project: "web".into(),
                environment: "prod".into(),
            },
            "DEPLOY_TOKEN",
            b"s3cr3t",
        );
        let issuer = Arc::new(Rs256Issuer::generate("https://scarab.example").unwrap());
        let backend = Arc::new(FakeExecutor::new());
        let logs = Arc::new(LogService::new(
            Arc::new(InMemoryObjectStore::new()),
            self.db.clone(),
        ));
        let exec =
            SecretInjectingExecutor::new(backend.clone(), self.db.clone(), Arc::new(secrets), logs)
                .with_oidc(issuer.clone(), "https://scarab.example", "sts.example.com")
                .with_environment_governance(self.governance.clone());
        let handle = exec.launch(&step, &spec).await.expect("`ship` launches");
        let launched = backend.launched_spec(&handle).unwrap();
        let jwks = issuer.jwks();
        let key = &jwks["keys"][0];
        let claims = verify(
            launched.oidc_token.as_deref().expect("a token is mounted"),
            key["n"].as_str().unwrap(),
            key["e"].as_str().unwrap(),
            "sts.example.com",
        )
        .expect("the token verifies against the JWKS");
        (launched, claims)
    }
}

fn run_id(text: &str) -> String {
    serde_json::from_str::<Value>(text).unwrap()["id"]
        .as_str()
        .unwrap()
        .to_string()
}

/// The dialog's three bodies against `prod`, which allows only `main`:
/// - a form read at `main` is admitted, is the repository's own code, and
///   its Step gets its declared secret and the `prod` OIDC subject;
/// - a form read at a tag is refused by `allowed_refs`, naming the tag;
/// - a form read at a commit is refused, and the refusal says a commit
///   matches no branch or tag pattern.
///
/// Kills: the dialog sending the commit as the ref for a branch (refused,
/// then fork code); `sha` breaking the branch's own-code check.
/// Runs `$scenario` on Postgres and on InMemoryDb, with `prod` allowing
/// `$allowed_refs`.
macro_rules! both {
    ($scenario:ident, $allowed_refs:expr) => {
        mod $scenario {
            #[tokio::test]
            async fn pg() {
                if let Some(s) = super::server(super::Store::Postgres, $allowed_refs).await {
                    super::$scenario(s).await;
                }
            }
            #[tokio::test]
            async fn inmemory() {
                super::$scenario(super::in_memory($allowed_refs).await).await;
            }
        }
    };
}

async fn the_run_dialogs_requests_against_an_environment_that_allows_main(s: Server) {
    let (status, text) = s.dispatch(&body("branch")).await;
    assert_eq!(status, StatusCode::CREATED, "{text}");
    let run = run_id(&text);
    let ctx =
        s.db.run_deploy_context(&RunId(run.clone()))
            .await
            .unwrap()
            .expect("prod governs the Run");
    assert_eq!(ctx.git_ref, "refs/heads/main");
    assert!(!ctx.locked_out, "main at its own commit is not fork code");
    let (launched, claims) = s.launch_ship(&run).await;
    assert_eq!(
        launched.resolved_secrets.0,
        vec![("DEPLOY_TOKEN".to_string(), b"s3cr3t".to_vec())]
    );
    assert_eq!(
        claims["sub"],
        "scarab:org/acme/repo/web/env/prod/ref/refs/heads/main"
    );
    assert_eq!(claims["sha"], sha().as_str());
    let detail = s.run_detail(&run).await;
    assert!(detail.get("secrets_withheld").is_none(), "{detail}");

    // "Read the form again" reads the interface at the ref the dispatch
    // names, which the server resolves as it resolves the dispatch.
    let (status, text) = s
        .send(
            "GET",
            "/v1/repos/acme/web/pipelines/deploy/interface?ref=refs/heads/main",
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{text}");
    let form: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(form["sha"], sha().as_str());

    let (status, text) = s.dispatch(&body("tag")).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{text}");
    assert_eq!(
        text,
        "ref `refs/tags/v1.0.0` is not allowed to deploy to this environment"
    );

    let (status, text) = s.dispatch(&body("commit")).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{text}");
    assert_eq!(
        text,
        format!(
            "ref `{}` is not allowed to deploy to this environment: a commit matches no \
             branch or tag pattern, so dispatch the branch or tag instead",
            sha()
        )
    );
    assert_eq!(s.runs().await, 1, "a refused dispatch creates no Run");
}
both!(
    the_run_dialogs_requests_against_an_environment_that_allows_main,
    &["refs/heads/main"]
);

/// The form was read at a commit `main` no longer points at: 409, and no
/// Run. Kills: a dispatch that runs the inputs of an old form against new
/// config.
#[tokio::test]
async fn a_branch_that_moved_since_the_form_was_read_is_a_409() {
    let s = in_memory(&[]).await;
    let mut stale = body("branch");
    stale["sha"] = json!(OTHER);
    let (status, text) = s.dispatch(&stale).await;
    assert_eq!(status, StatusCode::CONFLICT, "{text}");
    assert_eq!(
        text,
        format!(
            "`main` moved to {} since the form was read at abcdef0; read the form again",
            &sha()[..7]
        )
    );
    assert_eq!(s.runs().await, 0);
}

/// A `sha` that is not a full lowercase commit SHA, or a commit `ref` with
/// another `sha`, is a malformed request: 400, and no Run.
#[tokio::test]
async fn a_malformed_sha_is_a_400() {
    let s = in_memory(&[]).await;
    for bad in [
        json!("1234567"),
        json!(sha().to_uppercase()),
        json!(format!("{}0", sha())),
        json!(""),
    ] {
        let mut req = body("branch");
        req["sha"] = bad.clone();
        let (status, text) = s.dispatch(&req).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{bad}: {text}");
        assert!(text.contains("40 lowercase hex"), "{text}");
    }
    let mut req = body("commit");
    req["sha"] = json!(OTHER);
    let (status, text) = s.dispatch(&req).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{text}");
    assert!(text.contains("pass the same commit"), "{text}");
    assert_eq!(s.runs().await, 0);
}

/// A dispatch of a commit is fork code (ADR-0086 §9), so `ship` gets none of
/// the secrets it declares. The Run detail says so for the Run and for
/// `ship`, and not for `build`, which declares none. Kills: a lockout the
/// Run page does not show.
async fn a_run_locked_out_of_its_secrets_says_so_in_the_run_detail(s: Server) {
    let (status, text) = s.dispatch(&body("commit")).await;
    assert_eq!(status, StatusCode::CREATED, "{text}");
    let run = run_id(&text);
    let detail = s.run_detail(&run).await;
    assert_eq!(detail["secrets_withheld"], true, "{detail}");
    let step = |id: &str| {
        detail["steps"]
            .as_array()
            .unwrap()
            .iter()
            .find(|s| s["id"] == id)
            .unwrap()
            .clone()
    };
    assert_eq!(step("ship")["secrets_withheld"], true);
    assert!(step("build").get("secrets_withheld").is_none());

    let (launched, claims) = s.launch_ship(&run).await;
    assert!(launched.resolved_secrets.0.is_empty());
    assert_eq!(
        claims["sub"],
        format!("scarab:org/acme/repo/web/env/none/ref/{}", sha())
    );
}
both!(
    a_run_locked_out_of_its_secrets_says_so_in_the_run_detail,
    &[]
);

/// A form read at a tag, with an Environment that admits any ref: the tag
/// at its own commit is the repository's code, so `ship` gets its secret.
/// Kills: `sha` breaking the own-code check for a tag.
#[tokio::test]
async fn a_tag_at_its_own_commit_is_the_repositorys_code() {
    let s = in_memory(&[]).await;
    let (status, text) = s.dispatch(&body("tag")).await;
    assert_eq!(status, StatusCode::CREATED, "{text}");
    let run = run_id(&text);
    let ctx =
        s.db.run_deploy_context(&RunId(run.clone()))
            .await
            .unwrap()
            .expect("prod governs the Run");
    assert_eq!(ctx.git_ref, "refs/tags/v1.0.0");
    assert!(!ctx.locked_out);
    let (launched, claims) = s.launch_ship(&run).await;
    assert_eq!(launched.resolved_secrets.0.len(), 1);
    assert_eq!(
        claims["sub"],
        "scarab:org/acme/repo/web/env/prod/ref/refs/tags/v1.0.0"
    );
}
