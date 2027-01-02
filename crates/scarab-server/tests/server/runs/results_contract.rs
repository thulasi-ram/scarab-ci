//! A Step's declared results are a contract (git-bug 869e9e3, RS1-RS3), and
//! what the server's config or the Run's settings take from a Run is said
//! on its page (A2, RS4, P3, X1). Each case goes through the trigger path,
//! the real scheduler, the results ingest route a k8s sidecar posts to, and
//! `GET /v1/runs/{id}`; only the executor backend and the forge are fakes.
//!
//! - RS2: a Step that exits 0 without a result it declares fails as `Config`
//!   (as a declared `outputs:` path missing does): one attempt whatever its
//!   `retry:`, not an exit code `allow_failure` allows, its dependents never
//!   launched, the Run `failed`.
//! - RS3: results the backend collected and did not deliver fail the Step as
//!   post-start infra (as lost drain evidence does): the Run dead-letters.
//!   Results the server refused as too large are the author's: `Config`.
//! - RS1: files the sidecar did not read are named on the Step.

use std::sync::Arc;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use serde_json::Value;
use tower::ServiceExt;

use scarab_db_postgres::PostgresDb;
use scarab_engine::ports::{ExecState, FailureClass};
use scarab_engine::{ArtifactMeta, Clock, Db, RunId, Scheduler};
use scarab_forge::{Event, RepoRef};
use scarab_server::{results_token_message, router, trigger_run_from_event, AppState, LogService};
use scarab_testkit::{FakeClock, FakeExecutor, FakeForge, InMemoryDb, InMemoryObjectStore};

const SECRET: &[u8] = b"results-secret";
const SHA: &str = "0123456789abcdef0123456789abcdef01234567";

/// `build` declares `tag`; `ship` reads it.
const CI: &str = r#"
on:
  push: {}
steps:
  - id: build
    image: busybox
    command: ["true"]
    results: [tag]
  - id: ship
    image: busybox
    command: ["true"]
    needs: [build]
    env: [[SCARAB_TAG, "${{ outputs.build.tag }}"]]
"#;

/// [`CI`] with `build` retried and its every exit code allowed.
const CI_RETRY_ALLOW: &str = r#"
on:
  push: {}
steps:
  - id: build
    image: busybox
    command: ["true"]
    results: [tag]
    retry: { max: 2 }
    allow_failure: { exit_codes: any }
  - id: ship
    image: busybox
    command: ["true"]
    needs: [build]
    env: [[SCARAB_TAG, "${{ outputs.build.tag }}"]]
"#;

/// [`CI`] with `build` retried once.
const CI_RETRY: &str = r#"
on:
  push: {}
steps:
  - id: build
    image: busybox
    command: ["true"]
    results: [tag]
    retry: { max: 1 }
  - id: ship
    image: busybox
    command: ["true"]
    needs: [build]
    env: [[SCARAB_TAG, "${{ outputs.build.tag }}"]]
"#;

enum Store {
    InMemory,
    Postgres,
}

struct Stack {
    db: Arc<dyn Db>,
    clock: Arc<FakeClock>,
    forge: FakeForge,
    exec: Arc<FakeExecutor>,
    app: axum::Router,
    _pg: Option<crate::common::TestDb>,
}

impl Stack {
    /// The stack on `store`, its forge serving `yaml`, its server taking
    /// results from a sidecar. `None` when Postgres is asked for and not
    /// configured.
    async fn new(store: Store, yaml: &str) -> Option<Self> {
        let (db, pg): (Arc<dyn Db>, _) = match store {
            Store::InMemory => (Arc::new(InMemoryDb::new()), None),
            Store::Postgres => {
                let tdb = crate::common::migrated_db().await?;
                let pg = Arc::new(PostgresDb::with_pool(tdb.pool.clone()));
                pg.migrate().await.unwrap();
                (pg, Some(tdb))
            }
        };
        let clock = Arc::new(FakeClock::new(1_000));
        let logs = Arc::new(LogService::new(
            Arc::new(InMemoryObjectStore::new()),
            db.clone(),
        ));
        let st = AppState::new(db.clone(), clock.clone(), logs)
            .with_results_token_secret(SECRET.to_vec());
        Some(Self {
            app: router(st),
            db,
            clock,
            forge: FakeForge::new()
                .with_file(".scarab/ci.yaml", yaml)
                .with_commit("refs/heads/main", SHA),
            exec: Arc::new(FakeExecutor::new()),
            _pg: pg,
        })
    }

    async fn trigger(&self) -> RunId {
        let push = Event::Push {
            actor: "octocat".into(),
            actor_id: String::new(),
            repo: RepoRef {
                owner: "acme".into(),
                name: "web".into(),
            },
            r#ref: "refs/heads/main".into(),
            after: SHA.into(),
            message: "ship it".into(),
            before: String::new(),
            changed_paths: Default::default(),
        };
        trigger_run_from_event(
            &self.forge,
            self.db.as_ref(),
            self.clock.as_ref(),
            scarab_server::AdmissionPorts::governance(None),
            &push,
        )
        .await
        .expect("the Run is created")
        .pop()
        .expect("the push starts a Run")
    }

    /// Tick `run` until it is terminal, the backend reporting `outcomes` in
    /// order (unscripted polls stay Running).
    async fn run_to_end(&self, run: &RunId, outcomes: Vec<ExecState>) {
        self.run_to_end_collecting(run, outcomes, true).await
    }

    /// [`run_to_end`](Self::run_to_end) on a server that collects results
    /// (`collects`) or collects none.
    async fn run_to_end_collecting(&self, run: &RunId, outcomes: Vec<ExecState>, collects: bool) {
        for o in outcomes {
            self.exec.script_outcome(o);
        }
        let sched = Scheduler::new(
            self.db.as_ref(),
            self.clock.as_ref() as &dyn Clock,
            self.exec.as_ref(),
            "sched",
        )
        .with_results_collected(collects);
        for _ in 0..40 {
            sched.tick(run).await.expect("tick");
            if self
                .db
                .run_status(run)
                .await
                .unwrap()
                .unwrap()
                .is_terminal()
            {
                return;
            }
        }
        panic!("the Run did not end");
    }

    async fn detail(&self, run: &RunId) -> Value {
        let resp = self
            .app
            .clone()
            .oneshot(
                Request::builder()
                    .uri(format!("/v1/runs/{}", run.0))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        serde_json::from_slice(&bytes).unwrap()
    }

    /// The `ship` Step's launches.
    fn ship_launches(&self, run: &RunId) -> u32 {
        (1..=3)
            .map(|n| {
                self.exec
                    .launch_count(&scarab_engine::ports::ExecHandle(format!(
                        "fake://{}/ship/a{n}",
                        run.0
                    )))
            })
            .sum()
    }

    /// Have the results sidecar of the attempt `step` runs at the next poll
    /// post `body` (and the `skipped` header) through the ingest route; the
    /// answer's status lands in the returned cell.
    fn post_at_next_poll(
        &self,
        run: &RunId,
        step: &str,
        body: String,
        skipped: Option<&str>,
    ) -> Arc<std::sync::Mutex<Option<StatusCode>>> {
        let answer = Arc::new(std::sync::Mutex::new(None));
        let (app, db, run, step, skipped, cell) = (
            self.app.clone(),
            self.db.clone(),
            run.clone(),
            step.to_string(),
            skipped.map(str::to_string),
            answer.clone(),
        );
        self.exec.during_next_poll(Box::new(move || {
            Box::pin(async move {
                let attempt = db
                    .steps_of_run(&run)
                    .await
                    .unwrap()
                    .into_iter()
                    .find(|s| s.step.0 == step)
                    .and_then(|s| s.current_attempt().map(|a| a.id.0.clone()))
                    .expect("the step runs an attempt");
                let token = scarab_forge_github::sign_hex(
                    SECRET,
                    results_token_message(&run.0, &step, &attempt).as_bytes(),
                );
                let mut req = Request::builder()
                    .method("POST")
                    .uri(format!("/v1/runs/{}/steps/{step}/results", run.0))
                    .header("content-type", "application/json")
                    .header("x-scarab-attempt", &attempt)
                    .header("x-scarab-results-token", token);
                if let Some(skipped) = skipped {
                    req = req.header("x-scarab-results-skipped", skipped);
                }
                let resp = app
                    .oneshot(req.body(Body::from(body)).unwrap())
                    .await
                    .unwrap();
                *cell.lock().unwrap() = Some(resp.status());
            })
        }));
        answer
    }
}

fn step<'a>(detail: &'a Value, id: &str) -> &'a Value {
    detail["steps"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["id"] == id)
        .unwrap_or_else(|| panic!("no step {id}: {detail:#}"))
}

/// `(kind, cause, reason)` of each `withheld` item of Step `id`.
fn withheld(detail: &Value, id: &str) -> Vec<(String, String, String)> {
    step(detail, id)["withheld"]
        .as_array()
        .map(|list| {
            list.iter()
                .map(|w| {
                    (
                        w["kind"].as_str().unwrap().to_string(),
                        w["cause"].as_str().unwrap().to_string(),
                        w["reason"].as_str().unwrap().to_string(),
                    )
                })
                .collect()
        })
        .unwrap_or_default()
}

fn attempts(detail: &Value, id: &str) -> Vec<Value> {
    step(detail, id)["attempt_list"].as_array().unwrap().clone()
}

// ---------------------------------------------------------------------------
// RS2: a declared result not written
// ---------------------------------------------------------------------------

/// `build` exits 0 and writes no `tag`. It fails as `Config`, naming `tag`
/// and the file to write, on its one attempt though it asks for two retries
/// and allows any exit code; `ship`, which reads `tag`, never launches; the
/// Run is `failed`, a developer signal, not dead-lettered.
async fn a_declared_result_not_written_fails_its_step(store: Store) {
    let Some(s) = Stack::new(store, CI_RETRY_ALLOW).await else {
        return;
    };
    let run = s.trigger().await;
    s.run_to_end(&run, vec![ExecState::Succeeded; 3]).await;

    let detail = s.detail(&run).await;
    assert_eq!(detail["status"], "failed", "{detail:#}");
    let build = step(&detail, "build");
    assert_eq!(build["status"], "failed");
    assert_ne!(build["allowed_failure"], true, "{build:#}");
    let tries = attempts(&detail, "build");
    assert_eq!(
        tries.len(),
        1,
        "a Config failure is never retried: {tries:#?}"
    );
    assert_eq!(tries[0]["failure"], "config", "{tries:#?}");
    let why = tries[0]["failure_detail"].as_str().unwrap_or_default();
    assert!(
        why.contains("`tag`") && why.contains("/scarab/results/tag.json"),
        "{why}"
    );
    assert_eq!(s.ship_launches(&run), 0, "ship never reads a missing tag");
}

#[tokio::test]
async fn a_declared_result_not_written_fails_its_step_in_memory() {
    a_declared_result_not_written_fails_its_step(Store::InMemory).await;
}

#[tokio::test]
async fn a_declared_result_not_written_fails_its_step_on_postgres() {
    a_declared_result_not_written_fails_its_step(Store::Postgres).await;
}

/// The result posted through the ingest route, as a k8s sidecar does: the
/// Step succeeds, and `ship` launches with the value rendered.
async fn a_result_posted_by_the_sidecar_lets_its_step_succeed(store: Store) {
    let Some(s) = Stack::new(store, CI).await else {
        return;
    };
    let run = s.trigger().await;
    let answer = s.post_at_next_poll(&run, "build", r#"{"tag":"v1.2.3"}"#.into(), None);
    s.run_to_end(&run, vec![ExecState::Succeeded; 2]).await;

    assert_eq!(*answer.lock().unwrap(), Some(StatusCode::ACCEPTED));
    let detail = s.detail(&run).await;
    assert_eq!(detail["status"], "succeeded", "{detail:#}");
    let shipped = s
        .exec
        .launched_spec(&scarab_engine::ports::ExecHandle(format!(
            "fake://{}/ship/a1",
            run.0
        )))
        .expect("ship launched");
    assert!(
        shipped
            .env
            .iter()
            .any(|(k, v)| k == "SCARAB_TAG" && v == "v1.2.3"),
        "{:?}",
        shipped.env
    );
}

#[tokio::test]
async fn a_result_posted_by_the_sidecar_lets_its_step_succeed_in_memory() {
    a_result_posted_by_the_sidecar_lets_its_step_succeed(Store::InMemory).await;
}

#[tokio::test]
async fn a_result_posted_by_the_sidecar_lets_its_step_succeed_on_postgres() {
    a_result_posted_by_the_sidecar_lets_its_step_succeed(Store::Postgres).await;
}

/// Attempt 1 posts `tag` and exits 1; its retry exits 0 having written
/// nothing. The check reads the attempt's own results, not the Step's
/// latest (which still hold attempt 1's `tag`), so attempt 2 fails.
#[tokio::test]
async fn a_retry_that_writes_nothing_fails_though_an_earlier_attempt_wrote_it() {
    let s = Stack::new(Store::InMemory, CI_RETRY).await.unwrap();
    let run = s.trigger().await;
    let answer = s.post_at_next_poll(&run, "build", r#"{"tag":"old"}"#.into(), None);
    s.run_to_end(
        &run,
        vec![
            ExecState::Failed {
                exit_code: Some(1),
                class: FailureClass::Step,
                cause: None,
            },
            ExecState::Succeeded,
        ],
    )
    .await;

    assert_eq!(*answer.lock().unwrap(), Some(StatusCode::ACCEPTED));
    let detail = s.detail(&run).await;
    assert_eq!(detail["status"], "failed", "{detail:#}");
    let tries = attempts(&detail, "build");
    assert_eq!(tries.len(), 2, "{tries:#?}");
    assert_eq!(tries[0]["failure"], "step");
    assert_eq!(tries[1]["failure"], "config", "{tries:#?}");
    assert_eq!(s.ship_launches(&run), 0);
}

// ---------------------------------------------------------------------------
// RS3: results not delivered
// ---------------------------------------------------------------------------

/// The sidecar gave up: the Step fails as post-start infra with the
/// backend's clause, and the Run dead-letters (the operator's signal).
#[tokio::test]
async fn results_not_delivered_fail_the_step_and_dead_letter_the_run() {
    let s = Stack::new(Store::InMemory, CI).await.unwrap();
    s.exec.set_results_delivery_failure(
        "build",
        "the results sidecar `scarab-results-egress` exited 1 (Error)",
    );
    let run = s.trigger().await;
    s.run_to_end(&run, vec![ExecState::Succeeded]).await;

    let detail = s.detail(&run).await;
    assert_eq!(detail["status"], "dead_lettered", "{detail:#}");
    let tries = attempts(&detail, "build");
    assert_eq!(tries.len(), 1, "post-start infra retries only on `retry:`");
    assert_eq!(tries[0]["failure"], "infra", "{tries:#?}");
    let why = tries[0]["failure_detail"].as_str().unwrap_or_default();
    assert!(
        why.contains("not delivered") && why.contains("exited 1 (Error)"),
        "{why}"
    );
    assert_eq!(s.ship_launches(&run), 0);
}

/// Flow audit 0.14.0 L3: on a server that collects no results (k8s with no
/// results egress), a Step that declares results fails naming the server's
/// config, not telling the author to write a file the server cannot take.
#[tokio::test]
async fn a_missing_result_on_a_server_that_collects_none_names_the_server() {
    let s = Stack::new(Store::InMemory, CI).await.unwrap();
    let run = s.trigger().await;
    s.run_to_end_collecting(&run, vec![ExecState::Succeeded], false)
        .await;

    let detail = s.detail(&run).await;
    let tries = attempts(&detail, "build");
    assert_eq!(tries[0]["failure"], "config", "{tries:#?}");
    let why = tries[0]["failure_detail"].as_str().unwrap_or_default();
    assert!(
        why.contains("this server collects no results") && !why.contains("write it"),
        "{why}"
    );
}

/// The sidecar's one write landed, and the sidecar was killed after it:
/// the results are stored, so the delivery is not a failure.
#[tokio::test]
async fn a_failed_sidecar_after_its_write_landed_is_not_a_failure() {
    let s = Stack::new(Store::InMemory, CI).await.unwrap();
    s.exec.set_results_delivery_failure(
        "build",
        "the results sidecar `scarab-results-egress` was killed (137)",
    );
    let run = s.trigger().await;
    let answer = s.post_at_next_poll(&run, "build", r#"{"tag":"v1"}"#.into(), None);
    s.run_to_end(&run, vec![ExecState::Succeeded; 2]).await;

    assert_eq!(*answer.lock().unwrap(), Some(StatusCode::ACCEPTED));
    assert_eq!(s.detail(&run).await["status"], "succeeded");
}

/// RS3 is the contract of a Step that declares results. One that declares
/// none (a stray file left in /scarab/results, or a results endpoint down)
/// succeeds, and its page says the delivery failed; its dependents run.
#[tokio::test]
async fn results_not_delivered_by_a_step_that_declares_none_is_a_notice() {
    let yaml = r#"
on:
  push: {}
steps:
  - { id: build, image: busybox, command: ["true"] }
  - { id: ship, image: busybox, command: ["true"], needs: [build] }
"#;
    let s = Stack::new(Store::InMemory, yaml).await.unwrap();
    s.exec.set_results_delivery_failure(
        "build",
        "the results sidecar `scarab-results-egress` exited 1 (Error)",
    );
    let run = s.trigger().await;
    s.run_to_end(&run, vec![ExecState::Succeeded; 2]).await;

    let detail = s.detail(&run).await;
    assert_eq!(detail["status"], "succeeded", "{detail:#}");
    let items = withheld(&detail, "build");
    let notice = items
        .iter()
        .find(|(k, c, _)| k == "results" && c == "unavailable")
        .unwrap_or_else(|| panic!("{items:#?}"));
    assert!(notice.2.contains("not delivered"), "{}", notice.2);
    assert_eq!(s.ship_launches(&run), 1);
}

/// Results over the ingest's 64 KiB, refused with 400 at each of the
/// sidecar's tries: the Step fails as `Config` with the reason the ingest
/// recorded, not as a delivery the operator must look at.
#[tokio::test]
async fn results_too_large_fail_the_step_as_the_authors() {
    let s = Stack::new(Store::InMemory, CI).await.unwrap();
    s.exec.set_results_delivery_failure(
        "build",
        "the results sidecar `scarab-results-egress` exited 1 (Error)",
    );
    let run = s.trigger().await;
    let big = serde_json::json!({ "tag": "x".repeat(70 * 1024) }).to_string();
    let answer = s.post_at_next_poll(&run, "build", big, None);
    s.run_to_end(&run, vec![ExecState::Succeeded]).await;

    assert_eq!(*answer.lock().unwrap(), Some(StatusCode::BAD_REQUEST));
    let detail = s.detail(&run).await;
    assert_eq!(detail["status"], "failed", "{detail:#}");
    let tries = attempts(&detail, "build");
    assert_eq!(tries[0]["failure"], "config", "{tries:#?}");
    assert!(
        tries[0]["failure_detail"]
            .as_str()
            .is_some_and(|d| d.contains("larger than 64 KiB")),
        "{tries:#?}"
    );
}

/// Results over axum's default 2 MiB body limit: the ingest still records
/// why, so the Step fails as `Config`, the author's to fix, and the Run is
/// `failed`, not dead-lettered as a delivery the operator must look at.
#[tokio::test]
async fn results_over_two_mib_fail_the_step_as_the_authors() {
    let s = Stack::new(Store::InMemory, CI).await.unwrap();
    s.exec.set_results_delivery_failure(
        "build",
        "the results sidecar `scarab-results-egress` exited 1 (Error)",
    );
    let run = s.trigger().await;
    let big = serde_json::json!({ "tag": "x".repeat(3 * 1024 * 1024) }).to_string();
    let answer = s.post_at_next_poll(&run, "build", big, None);
    s.run_to_end(&run, vec![ExecState::Succeeded]).await;

    assert_eq!(*answer.lock().unwrap(), Some(StatusCode::BAD_REQUEST));
    let detail = s.detail(&run).await;
    assert_eq!(detail["status"], "failed", "{detail:#}");
    let tries = attempts(&detail, "build");
    assert_eq!(tries[0]["failure"], "config", "{tries:#?}");
    assert!(
        tries[0]["failure_detail"]
            .as_str()
            .is_some_and(|d| d.contains("larger than 64 KiB")),
        "{tries:#?}"
    );
}

// ---------------------------------------------------------------------------
// RS1: files the sidecar did not read
// ---------------------------------------------------------------------------

/// The step wrote `tag` (no `.json`) and two other files that are not
/// results. The sidecar posts no result and lists them; the Step's page
/// names `tag`, the declared result, and counts the others by number only
/// (their names are the step's to choose). The Step then fails for `tag`.
async fn files_the_sidecar_did_not_read_are_named_on_the_step(store: Store) {
    let Some(s) = Stack::new(store, CI).await else {
        return;
    };
    let run = s.trigger().await;
    let answer = s.post_at_next_poll(
        &run,
        "build",
        "{}".into(),
        Some(r#"{"misnamed":["tag","notes.txt"],"invalid":["secret-ish.json"]}"#),
    );
    s.run_to_end(&run, vec![ExecState::Succeeded]).await;

    assert_eq!(*answer.lock().unwrap(), Some(StatusCode::ACCEPTED));
    let detail = s.detail(&run).await;
    let items = withheld(&detail, "build");
    let skipped: Vec<_> = items
        .iter()
        .filter(|(k, c, _)| k == "results" && c == "skipped")
        .collect();
    assert_eq!(skipped.len(), 1, "{items:#?}");
    let reason = &skipped[0].2;
    assert!(
        reason.contains("result `tag` was written to a file not named `tag.json`")
            && reason.contains("2 other files"),
        "{reason}"
    );
    assert!(
        !reason.contains("notes.txt") && !reason.contains("secret-ish"),
        "a file name the pipeline does not declare is not quoted: {reason}"
    );
    assert_eq!(attempts(&detail, "build")[0]["failure"], "config");
}

/// Review F3 and the header cap: a dotfile named like the declared result
/// (`.tag.json`) is named as `tag` written to the wrong file; a
/// sub-directory and the names the sidecar left out of its capped header
/// (`more`) are counted.
#[tokio::test]
async fn a_dotfile_a_sub_directory_and_names_left_out_are_counted() {
    let s = Stack::new(Store::InMemory, CI).await.unwrap();
    let run = s.trigger().await;
    let answer = s.post_at_next_poll(
        &run,
        "build",
        "{}".into(),
        Some(r#"{"misnamed":[".tag.json","out/"],"more":3}"#),
    );
    s.run_to_end(&run, vec![ExecState::Succeeded]).await;

    assert_eq!(*answer.lock().unwrap(), Some(StatusCode::ACCEPTED));
    let detail = s.detail(&run).await;
    let items = withheld(&detail, "build");
    let reason = &items
        .iter()
        .find(|(k, c, _)| k == "results" && c == "skipped")
        .unwrap_or_else(|| panic!("{items:#?}"))
        .2;
    assert!(
        reason.contains("result `tag` was written to a file not named `tag.json`")
            && reason.contains("4 other files"),
        "{reason}"
    );
}

#[tokio::test]
async fn files_the_sidecar_did_not_read_are_named_on_the_step_in_memory() {
    files_the_sidecar_did_not_read_are_named_on_the_step(Store::InMemory).await;
}

#[tokio::test]
async fn files_the_sidecar_did_not_read_are_named_on_the_step_on_postgres() {
    files_the_sidecar_did_not_read_are_named_on_the_step(Store::Postgres).await;
}

// ---------------------------------------------------------------------------
// A2, RS4, P3, X1: notices
// ---------------------------------------------------------------------------

/// A2: of `dist/*` and `coverage/*`, only `dist/*` matched what the step
/// published; the Step succeeds and its page names `coverage/*`.
#[tokio::test]
async fn an_artifact_glob_that_matched_nothing_is_named_on_the_step() {
    let yaml = r#"
on:
  push: {}
steps:
  - id: build
    image: busybox
    command: ["true"]
    artifacts: ["dist/*", "coverage/*"]
"#;
    let s = Stack::new(Store::InMemory, yaml).await.unwrap();
    s.exec.set_artifacts(
        "build",
        vec![ArtifactMeta {
            name: "dist/app.tgz".into(),
            size: 3,
            content_type: "application/gzip".into(),
            object_key: "artifacts/r/dist/app.tgz".into(),
        }],
    );
    let run = s.trigger().await;
    s.run_to_end(&run, vec![ExecState::Succeeded]).await;

    let detail = s.detail(&run).await;
    assert_eq!(detail["status"], "succeeded", "{detail:#}");
    let items = withheld(&detail, "build");
    assert_eq!(items.len(), 1, "{items:#?}");
    let (kind, cause, reason) = &items[0];
    assert_eq!((kind.as_str(), cause.as_str()), ("artifacts", "no_match"));
    assert!(
        reason.contains("`coverage/*`") && !reason.contains("dist/*"),
        "{reason}"
    );
}

/// RS4 and P3, from the server's config: a k8s server with no results
/// egress says a Step that declares results gets none; a placement profile
/// that sets the step container's resources says it replaces the ones the
/// Step declares.
#[tokio::test]
async fn the_servers_config_is_named_on_the_steps_it_takes_from() {
    let yaml = r#"
on:
  push: {}
steps:
  - id: build
    image: busybox
    command: ["true"]
    results: [tag]
  - id: test
    image: busybox
    command: ["true"]
    resources: { cpu_millis: 2000 }
    placement_profiles: [small]
"#;
    let placement: scarab_executor_k8s::PlacementConfig =
        serde_json::from_value(serde_json::json!({
            "profiles": [{
                "name": "small",
                "k8s": { "spec": { "containers": [{
                    "name": "step",
                    "resources": { "limits": { "cpu": "100m" } }
                }] } }
            }]
        }))
        .unwrap();
    let logs =
        |db: Arc<dyn Db>| Arc::new(LogService::new(Arc::new(InMemoryObjectStore::new()), db));
    let s = Stack::new(Store::InMemory, yaml).await.unwrap();
    // The server as a k8s one with no results egress.
    let app = router(
        AppState::new(s.db.clone(), s.clock.clone(), logs(s.db.clone())).with_placement(placement),
    );
    let run = s.trigger().await;

    let detail = {
        let resp = app
            .oneshot(
                Request::builder()
                    .uri(format!("/v1/runs/{}", run.0))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        serde_json::from_slice::<Value>(&bytes).unwrap()
    };
    let build = withheld(&detail, "build");
    assert!(
        build.iter().any(|(k, c, r)| k == "results"
            && c == "not_collected"
            && r.contains("results egress")),
        "{build:#?}"
    );
    let test = withheld(&detail, "test");
    assert!(
        test.iter().any(|(k, c, r)| k == "resources"
            && c == "overridden"
            && r.contains("placement profile `small`")),
        "{test:#?}"
    );
    // Neither appears on a server that collects results and has no such
    // profile.
    let plain = s.detail(&run).await;
    assert!(withheld(&plain, "build").is_empty(), "{plain:#}");
    assert!(withheld(&plain, "test").is_empty(), "{plain:#}");
}

/// The page of a Step with `privileged` names the privileged-only placement
/// profile the server's config gives it now, and why (git-bug 625c337). A
/// config that has none, or two the Step does not choose between, gives it
/// nothing to name; one that has none and allows the Step on shared nodes says
/// so.
#[tokio::test]
async fn a_privileged_step_names_the_profile_the_servers_config_gives_it() {
    let s = Stack::new(Store::InMemory, CI).await.unwrap();
    let (run, now) = (RunId("r1".into()), scarab_engine::Timestamp(1_000));
    let spec: scarab_engine::StepSpec = serde_json::from_value(serde_json::json!({
        "image": "busybox", "command": ["true"], "env": [], "privileged": true,
    }))
    .unwrap();
    s.db.create_run(&run, 1, 1, now).await.unwrap();
    s.db.create_step_run(
        &run,
        &scarab_engine::StepId("flash".into()),
        Some(&spec),
        &[],
        now,
    )
    .await
    .unwrap();

    let on_shed =
        serde_json::json!({ "profile": "shed", "added": true, "because": ["privileged"] });
    for (names, allow_shared, placement, shared) in [
        (vec!["shed"], false, on_shed.clone(), Value::Null),
        (vec!["shed"], true, on_shed, Value::Null),
        (vec![], false, Value::Null, Value::Null),
        (vec![], true, Value::Null, Value::Bool(true)),
        (vec!["shed", "vault"], false, Value::Null, Value::Null),
    ] {
        let profiles: Vec<Value> = names
            .iter()
            .map(|name| {
                serde_json::json!({ "name": name, "privileged_only": true,
                    "k8s": { "spec": { "nodeSelector": { "pool": name } } } })
            })
            .collect();
        let config = serde_json::from_value(serde_json::json!({
            "profiles": profiles,
            "allow_privileged_on_shared_nodes": allow_shared,
        }))
        .unwrap();
        let logs = Arc::new(LogService::new(
            Arc::new(InMemoryObjectStore::new()),
            s.db.clone(),
        ));
        let app = router(AppState::new(s.db.clone(), s.clock.clone(), logs).with_placement(config));
        let resp = app
            .oneshot(
                Request::builder()
                    .uri(format!("/v1/runs/{}", run.0))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let detail: Value = serde_json::from_slice(&bytes).unwrap();
        let step = &detail["steps"][0];
        assert_eq!(
            step["privileged_placement"], placement,
            "{names:?}: {step:#}"
        );
        assert_eq!(
            step["privileged_on_shared_nodes"], shared,
            "{names:?}: {step:#}"
        );
    }
}

/// X1: a deploy Run's `cancel-in-progress` is held as queue; the Run's
/// roll-up carries a run-level entry with no Steps.
#[tokio::test]
async fn a_deploy_runs_cancel_in_progress_is_named_on_the_run() {
    let yaml = r#"
on:
  push: {}
concurrency:
  group: ship
  policy: cancel-in-progress
steps:
  - { id: ship, image: busybox, command: ["true"], deploy: true }
"#;
    let s = Stack::new(Store::InMemory, yaml).await.unwrap();
    let run = s.trigger().await;
    let detail = s.detail(&run).await;
    let entry = detail["withheld"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|w| w["kind"] == "concurrency")
        .unwrap_or_else(|| panic!("no concurrency entry: {detail:#}"));
    assert_eq!(entry["cause"], "queued");
    assert_eq!(entry["steps"], serde_json::json!([]));

    // An ordinary Run keeps its policy, and the page says nothing.
    let plain = r#"
on:
  push: {}
concurrency:
  group: ci
  policy: cancel-in-progress
steps:
  - { id: test, image: busybox, command: ["true"] }
"#;
    let s = Stack::new(Store::InMemory, plain).await.unwrap();
    let run = s.trigger().await;
    let detail = s.detail(&run).await;
    assert!(detail.get("withheld").is_none(), "{detail:#}");
}

// ---------------------------------------------------------------------------
// The local executor, through the production executor stack
// ---------------------------------------------------------------------------

/// On the local executor, through the decorators a server wraps it in: a
/// results file that is not valid JSON is named on the Step (RS1), as the
/// k8s sidecar's list is, and `artifacts:` is said once to be not collected
/// on this executor, not each glob to have matched nothing (the file is
/// there). The Step succeeds.
#[tokio::test]
async fn the_local_executor_says_what_it_did_not_read_or_collect() {
    let yaml = r#"
on:
  push: {}
steps:
  - id: build
    image: busybox
    command: ["sh", "-c", "echo nope > \"$SCARAB_RESULTS/bad.json\"; mkdir -p dist; echo x > dist/app.tgz"]
    artifacts: ["dist/*", "coverage/*"]
"#;
    let s = Stack::new(Store::InMemory, yaml).await.unwrap();
    let logs = Arc::new(LogService::new(
        Arc::new(InMemoryObjectStore::new()),
        s.db.clone(),
    ));
    let db = s.db.clone();
    let exec = scarab_server::build_executor_stack(
        Arc::new(scarab_executor_local::LocalExecutor::new()),
        logs.clone(),
        s.clock.clone(),
        move |ledger| {
            scarab_server::SecretInjectingExecutor::new(
                ledger,
                db,
                Arc::new(scarab_testkit::FakeSecrets::new()),
                logs,
            )
        },
        move |with_secrets, ledger_logs| {
            scarab_server::forge_token::ForgeCredentialExecutor::new(
                with_secrets,
                Arc::new(FakeForge::new()),
                ledger_logs,
            )
        },
    );
    let run = s.trigger().await;
    let sched = Scheduler::new(
        s.db.as_ref(),
        s.clock.as_ref() as &dyn Clock,
        exec.as_ref(),
        "sched",
    )
    // A unit still running is polled again once its claim is visible again.
    .with_outbox_visibility_ms(10);
    let start = std::time::Instant::now();
    while !s.db.run_status(&run).await.unwrap().unwrap().is_terminal() {
        if start.elapsed() > std::time::Duration::from_secs(30) {
            panic!("the Run did not end: {:#}", s.detail(&run).await);
        }
        sched.tick(&run).await.expect("tick");
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }

    let detail = s.detail(&run).await;
    assert_eq!(detail["status"], "succeeded", "{detail:#}");
    let items = withheld(&detail, "build");
    let skipped = items
        .iter()
        .find(|(k, c, _)| k == "results" && c == "skipped")
        .unwrap_or_else(|| panic!("{items:#?}"));
    assert!(skipped.2.contains("1 other file"), "{}", skipped.2);
    let artifacts: Vec<_> = items.iter().filter(|(k, _, _)| k == "artifacts").collect();
    assert_eq!(artifacts.len(), 1, "{items:#?}");
    assert_eq!(artifacts[0].1, "not_collected", "{items:#?}");
    assert!(
        artifacts[0].2.contains("`dist/*`") && artifacts[0].2.contains("`coverage/*`"),
        "{}",
        artifacts[0].2
    );
}
