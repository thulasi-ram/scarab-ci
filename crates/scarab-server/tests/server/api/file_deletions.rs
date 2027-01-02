//! An admin deletes the logs, artifacts and outputs of one ended Run early (ADR 0113),
//! through the real router on real Postgres with step-up enforced, and the retention
//! pass that removes the bytes. Skips cleanly when `SCARAB_TEST_DATABASE_URL` is unset.

use std::io::Write;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use axum::http::StatusCode;
use serde_json::{json, Value};
use tokio::sync::oneshot;
use tower::ServiceExt;

use scarab_db_postgres::PostgresDb;
use scarab_engine::ports::{RetentionPeriods, RunFileRoot};
use scarab_engine::stores::*;
use scarab_engine::{ArtifactMeta, AttemptId, Clock, DbError, RunId, RunStatus, StepId, Timestamp};
use scarab_forge::ForgeConnectionStore;
use scarab_identity::{
    ApiTokenStore, LoginKind, PrincipalToken, PrincipalTokenKind, Role, Scope, Session,
    SessionStore, SignInVia,
};
use scarab_secrets::SecretScope;
use scarab_server::depot_expiry::{
    expire_committed_fences_once, ExpiryPass, ExpiryTtls, RetentionRegistry,
};
use scarab_server::retention::sweep_file_deletions;
use scarab_server::state::run_file_deletions::RunFileDeletions;
use scarab_server::LogService;
use scarab_storage::{Cas, ObjectStore, StorageError, StoredObject, TreeEntry, TreeTarget};
use scarab_testkit::{FakeSecrets, InMemoryObjectStore};
use scarab_webauthn::soft::SoftPasskey;
use scarab_workspace_client::drain_fence_key;

use crate::common::{fresh_pg, seed_principal, TestDb};
use crate::runs::uploads::download::MemTier;
use crate::step_up_harness::*;

const MINUTE: i64 = 60 * 1000;
const DAY: i64 = 24 * 60 * MINUTE;
/// How long a Run keeps its stored outputs.
const OUTPUTS_KEPT: i64 = 14 * DAY;
const PATH: &str = "/v1/runs/r1/file-deletions";
/// A secret of acme.
const SECRET: &str = "hunter2-hunter2-hunter2";

/// The body of a log object.
fn log_body() -> Vec<u8> {
    let mut gz = flate2::write::GzEncoder::new(Vec::new(), Default::default());
    gz.write_all(b"log-bytes").unwrap();
    gz.finish().unwrap()
}

/// A bucket that refuses every delete while it is `down`.
#[derive(Default)]
struct Bucket {
    objects: InMemoryObjectStore,
    down: AtomicBool,
    /// The next listing says that it was asked for, and waits.
    held: Mutex<Option<(oneshot::Sender<()>, oneshot::Receiver<()>)>>,
}

impl Bucket {
    fn hold_next_listing(&self) -> (oneshot::Receiver<()>, oneshot::Sender<()>) {
        let (asked, was_asked) = oneshot::channel();
        let (go, goes) = oneshot::channel();
        *self.held.lock().unwrap() = Some((asked, goes));
        (was_asked, go)
    }
}

#[async_trait::async_trait]
impl ObjectStore for Bucket {
    async fn get(&self, key: &str) -> Result<Vec<u8>, StorageError> {
        self.objects.get(key).await
    }
    async fn put(&self, key: &str, data: Vec<u8>) -> Result<(), StorageError> {
        self.objects.put(key, data).await
    }
    async fn list_objects(&self, prefix: &str) -> Result<Vec<StoredObject>, StorageError> {
        let held = self.held.lock().unwrap().take();
        if let Some((asked, goes)) = held {
            asked.send(()).unwrap();
            goes.await.unwrap();
        }
        self.objects.list_objects(prefix).await
    }
    async fn delete(&self, key: &str) -> Result<(), StorageError> {
        if self.down.load(Ordering::SeqCst) {
            return Err(StorageError::Backend("the bucket refuses".into()));
        }
        self.objects.delete(key).await
    }
}

struct World {
    h: Harness,
    pg: Arc<PostgresDb>,
    bucket: Arc<Bucket>,
    /// An Admin of acme with a passkey.
    ada: Sess,
    key: SoftPasskey,
    tdb: TestDb,
}

/// Run r1 of acme/web has ended, with one Attempt of `build`, its log and its output
/// with `a.txt`, the artifact `report`, a shared service `db` with a log, and the
/// uploaded file `notes`.
async fn world(enabled: bool) -> Option<World> {
    world_that_refuses_outputs(enabled, None).await
}

async fn world_that_refuses_outputs(
    enabled: bool,
    outputs_refused: Option<&'static str>,
) -> Option<World> {
    let Some((tdb, pg)) = fresh_pg().await else {
        eprintln!("skipping: SCARAB_TEST_DATABASE_URL unset");
        return None;
    };
    for (i, who) in ["ada", "bob", "carl", "dan"].iter().enumerate() {
        seed_principal(&pg, "default", &(i + 1).to_string(), who).await;
    }
    for org in ["acme", "globex"] {
        pg.record_org(org).await.unwrap();
    }
    let bucket = Arc::new(Bucket::default());
    let (store, objects) = (pg.clone(), bucket.clone());
    let depot = Arc::new(MemTier::default());
    let cas: Arc<dyn Cas> = depot.clone();
    let secrets = FakeSecrets::new().with_secret(
        &SecretScope::Org { org: "acme".into() },
        "DEPLOY_KEY",
        SECRET.as_bytes(),
    );
    let h = harness_on(Backend::Pg(pg.clone()), move |mut st| {
        st.db = store.clone();
        st.logs = Arc::new(LogService::new(objects.clone(), store.clone()));
        st.with_auth(
            Arc::new(scarab_testkit::FakeAuthenticator::new()),
            store.clone(),
        )
        .with_identities(store.clone())
        .with_security_events(store.clone())
        .with_api_tokens(store.clone())
        .with_artifact_store(objects)
        .with_workspace_cas(cas)
        .with_secrets(Arc::new(secrets))
        .with_run_file_deletions(RunFileDeletions {
            db: store,
            enabled,
            outputs_refused,
            outputs_kept: RetentionPeriods::flat(OUTPUTS_KEPT),
        })
    });
    h.grant("ada", Scope::Org("acme".into()), Role::Admin).await;
    let mut w = World {
        ada: session(&h, &pg, "ada").await,
        key: passkey(),
        h,
        pg,
        bucket,
        tdb,
    };
    w.h.enroll(&w.ada, &mut w.key, "Laptop").await;

    let run = RunId("r1".into());
    w.pg.create_run(&run, 1, 1, Timestamp(0)).await.unwrap();
    w.pg.set_run_tenant(&run, "acme", "web").await.unwrap();
    w.pg.create_step_run(&run, &StepId("build".into()), None, &[], Timestamp(0))
        .await
        .unwrap();
    w.attempt("a1").await;
    w.pg.create_run_service(None, &run, 1, "db", Timestamp(0))
        .await
        .unwrap();
    w.log("service:db", "t1").await;
    w.store_output(&depot, &run).await;
    w.pg.record_transition(&run, RunStatus::Pending, RunStatus::Running)
        .await
        .unwrap();
    w.pg.record_transition(&run, RunStatus::Running, RunStatus::Succeeded)
        .await
        .unwrap();
    let report = ArtifactMeta {
        name: "report".into(),
        size: 6,
        content_type: "text/plain".into(),
        object_key: "artifacts/r1/report".into(),
    };
    w.bucket
        .put(&report.object_key, b"report".to_vec())
        .await
        .unwrap();
    w.pg.put_artifacts(
        &run,
        &StepId("build".into()),
        &AttemptId("a1".into()),
        true,
        &[report],
        Timestamp(0),
    )
    .await
    .unwrap();
    Some(w)
}

async fn session(h: &Harness, pg: &PostgresDb, who: &str) -> Sess {
    let now = h.now().await;
    let csrf = format!("csrf-{who}");
    let s = Session {
        id: format!("session-of-{who}"),
        principal: scoped(who),
        expires_at: now + 24 * 60 * MINUTE,
        csrf_hash: scarab_identity::csrf_hash(&csrf),
        created_at: now,
        login_kind: LoginKind::Browser,
    };
    SessionStore::put(pg, &s, SignInVia::default())
        .await
        .unwrap();
    Sess { id: s.id, csrf }
}

/// Every read that answers with bytes of r1.
const LOG_READS: [&str; 3] = [
    "/v1/runs/r1/logs",
    "/v1/runs/r1/steps/build/logs",
    "/v1/runs/r1/steps/build/logs/raw",
];
const SERVICE_LOG_READS: [&str; 2] = [
    "/v1/runs/r1/services/db/logs",
    "/v1/runs/r1/services/db/logs/raw",
];
const ARTIFACT_READS: [&str; 2] = ["/v1/runs/r1/artifacts", "/v1/runs/r1/artifacts/report"];
const OUTPUT_READS: [&str; 3] = [
    "/v1/runs/r1/steps/build/workspace",
    "/v1/runs/r1/steps/build/workspace/file?path=a.txt",
    "/v1/runs/r1/params/notes/file",
];

impl World {
    async fn run(&self, sql: &str) {
        sqlx::raw_sql(sql).execute(&self.tdb.pool).await.unwrap();
    }

    async fn count(&self, sql: &str) -> i64 {
        sqlx::query_scalar(sql)
            .fetch_one(&self.tdb.pool)
            .await
            .unwrap()
    }

    /// Attempt `id` of `build`, with a log of one object.
    async fn attempt(&self, id: &str) {
        self.run(&format!(
            "INSERT INTO attempts (run_id, step_id, attempt_id, started_at)
             VALUES ('r1', 'build', '{id}', 0)"
        ))
        .await;
        self.log("build", id).await;
    }

    /// A log of one object, its ledger purged as it is once the unit has ended and its
    /// tokens are revoked.
    async fn log(&self, step: &str, attempt: &str) {
        let key = format!("logs/r1/{step}/{attempt}/0");
        self.bucket.put(&key, log_body()).await.unwrap();
        scarab_testkit::seed_log_row(
            self.pg.as_ref(),
            &RunId("r1".into()),
            &StepId(step.into()),
            &AttemptId(attempt.into()),
            &key,
            9,
        )
        .await;
        self.run("UPDATE log_units SET purged = true").await;
    }

    /// `a.txt`, as the output of `build` and as the file of the input `notes`.
    async fn store_output(&self, depot: &MemTier, run: &RunId) {
        let blob = depot.put_blob(b"hello").await.unwrap();
        let file = TreeEntry::new("a.txt", TreeTarget::Blob(blob));
        let root = depot.put_tree(vec![file]).await.unwrap().0;
        let (build, a1) = (StepId("build".into()), AttemptId("a1".into()));
        self.pg
            .set_step_output(run, &build, &a1, &root, None)
            .await
            .unwrap();
        let input = json!({ "name": "notes", "type": "file", "required": true, "path": "a.txt" });
        let ir = json!({ "ir_version": 1, "interface": { "inputs": [input] }, "steps": [] });
        self.pg.store_run_ir(run, &ir).await.unwrap();
        let sha256 = scarab_storage::sha256_hex(b"hello");
        let pin = json!({ "filename": "a.txt", "size": 5, "sha256": sha256 });
        self.pg
            .set_run_params(run, &[("notes".to_string(), pin)].into())
            .await
            .unwrap();
        let notes = RunFileRoot {
            param: "notes".into(),
            path: "a.txt".into(),
            root,
            upload_id: None,
            from_run: None,
        };
        self.pg
            .insert_run_file_roots(run, &[notes], Timestamp(0))
            .await
            .unwrap();
    }

    /// The status alone: a log is a stream, which this does not read to its end.
    async fn get(&self, uri: &str) -> StatusCode {
        let req = cookie_req("GET", uri, None, &self.ada);
        self.h.app.clone().oneshot(req).await.unwrap().status()
    }

    /// Ada's request, confirmed with her passkey when it asks for one.
    async fn ask(&mut self, body: Value) -> (StatusCode, Value) {
        let (st, b) = self
            .h
            .cookie("POST", PATH, Some(body.clone()), &self.ada)
            .await;
        if !is_step_up(st, &b) {
            return (st, b);
        }
        assert_step_up(st, &b, "action");
        let (st, b) = self
            .h
            .answer(&self.ada, &mut self.key, &b["challenge"])
            .await;
        assert_eq!(st, StatusCode::OK, "{b}");
        self.h.cookie("POST", PATH, Some(body), &self.ada).await
    }

    /// The first delete of each kind began `minutes` longer ago.
    async fn later(&self, minutes: i64) {
        self.run(&format!(
            "UPDATE run_file_deletion_kinds SET started_at = started_at - {minutes} * 60000,
                    listed_at = listed_at - {minutes} * 60000
             WHERE finished_at IS NULL"
        ))
        .await;
    }

    /// The Run ended `days` longer ago.
    async fn days_later(&self, days: i64) {
        self.run(&format!(
            "UPDATE runs SET updated_at = updated_at - {days} * {DAY} WHERE id = 'r1'"
        ))
        .await;
    }

    /// What the Depot has of r1: a pack of its output with a record, a pack that a
    /// failed Attempt `a0` left, and the file it was given.
    async fn in_the_depot(&self) {
        self.run(
            "INSERT INTO attempts (run_id, step_id, attempt_id, started_at)
             VALUES ('r1', 'build', 'a0', 0)",
        )
        .await;
        for (step, attempt) in [("build", "a0"), ("build", "a1"), ("param:notes@a.txt", "")] {
            let fence = drain_fence_key("r1", step, attempt);
            let pack = format!("packs/{fence}/0-000001.pack");
            self.bucket.put(&pack, b"pack".to_vec()).await.unwrap();
            if attempt == "a0" {
                continue;
            }
            self.run(&format!(
                "INSERT INTO depot_drain_records
                     (fence_key, run, step, attempt, version, posted_at, record)
                 VALUES ('{fence}', 'r1', '{step}', '{attempt}', 1, 0, '{{}}');
                 INSERT INTO depot_packs
                     (pack_key, fence_key, kind, created_at, bytes, committed, dedup_scope)
                 VALUES ('{pack}', '{fence}', 'body', extract(epoch FROM now()), 4, true, 'org:acme')"
            ))
            .await;
        }
    }

    /// One expiry pass of the Depot, where no output is old enough to go by its age: how
    /// many it took.
    async fn the_depot_expires(&self) -> u32 {
        let kept = RetentionRegistry::flat(ExpiryTtls {
            pack_ttl_secs: 1000 * 365 * DAY / 1000,
            workspace_ttl_secs: 1000 * 365 * DAY / 1000,
        });
        loop {
            let pass = expire_committed_fences_once(&self.tdb.pool, &kept, 100).await;
            match pass.unwrap() {
                ExpiryPass::Ran { expired } => return expired,
                ExpiryPass::LockBusy => tokio::task::yield_now().await,
            }
        }
    }

    /// What its reclaimer does with the packs that no row names any more.
    async fn the_depot_reclaims(&self) {
        for pack in self.bucket.list_objects("packs/").await.unwrap() {
            self.bucket.delete(&pack.key).await.unwrap();
        }
    }

    /// The latest deletion, and its kind `kind`.
    async fn shown(&self, kind: &str) -> (Value, Value) {
        let (_, b) = self.h.cookie("GET", PATH, None, &self.ada).await;
        let kinds = b[0]["kinds"].as_array().unwrap();
        let k = kinds.iter().find(|k| k["kind"] == kind).unwrap();
        (b[0].clone(), k.clone())
    }

    async fn pass(&self) -> u32 {
        let store: Arc<dyn ObjectStore> = self.bucket.clone();
        let clock: Arc<dyn Clock> = self.h.clock.clone();
        sweep_file_deletions(&self.pg, &store, &clock, "me")
            .await
            .unwrap()
    }

    async fn keys(&self, prefix: &str) -> usize {
        self.bucket.list_objects(prefix).await.unwrap().len()
    }

    /// Nothing was asked for: no row, and no event.
    async fn assert_nothing_recorded(&self, why: &str) {
        let rows = self.count("SELECT count(*) FROM run_file_deletions").await;
        assert_eq!(rows, 0, "{why}");
        let events = self.h.events("run.files.deletion_requested").await;
        assert!(events.is_empty(), "{why}");
    }

    /// The Run's record, as text.
    async fn record(&self) -> String {
        let mut out = String::new();
        for (table, key) in [
            ("runs", "id"),
            ("step_runs", "run_id"),
            ("attempts", "run_id"),
            ("events", "run_id"),
            ("policy_decisions", "run_id"),
        ] {
            let rows: Value = sqlx::query_scalar(&format!(
                "SELECT COALESCE(jsonb_agg(to_jsonb(t) ORDER BY to_jsonb(t)::text), '[]')
                 FROM {table} t WHERE {key} = 'r1'"
            ))
            .fetch_one(&self.tdb.pool)
            .await
            .unwrap();
            out.push_str(&format!("{table}: {rows}\n"));
        }
        out
    }
}

fn outputs() -> Value {
    json!({ "outputs": true, "reason": "a token was stored" })
}

fn logs_and_artifacts() -> Value {
    json!({ "logs": true, "artifacts": true, "reason": "a token was printed" })
}

/// The bytes are still in the bucket, which refuses every delete, and nobody reads
/// them from the answer on.
/// Kills: a read door that is missing, or that asks whether the bytes are there; a
/// request that closes only what a pass has deleted.
#[tokio::test]
async fn files_asked_to_be_deleted_are_read_by_nobody_while_their_bytes_are_there() {
    let Some(mut w) = world(true).await else {
        return;
    };
    let reads = || {
        let logs = LOG_READS.iter().chain(&SERVICE_LOG_READS);
        logs.chain(&ARTIFACT_READS).chain(&OUTPUT_READS)
    };
    for uri in reads() {
        assert_eq!(w.get(uri).await, StatusCode::OK, "before: {uri}");
    }
    w.bucket.down.store(true, Ordering::SeqCst);

    let mut all = logs_and_artifacts();
    all["outputs"] = json!(true);
    let (st, b) = w.ask(all).await;
    assert_eq!(st, StatusCode::ACCEPTED, "{b}");
    w.pass().await;
    let (b, k) = w.shown("outputs").await;
    assert!(b.get("finished_at").is_none(), "{b}");
    assert!(k["note"].as_str().unwrap().contains("nobody can read"));

    assert_eq!(w.keys("logs/r1/").await, 2, "the bytes are there");
    assert_eq!(w.keys("artifacts/r1/").await, 1, "the bytes are there");
    for uri in reads() {
        assert_eq!(w.get(uri).await, StatusCode::GONE, "{uri}");
    }
    let events = w.h.events("run.files.deletion_requested").await;
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].subject, "ada");
    assert_eq!(events[0].org.as_deref(), Some("acme"));
    assert!(events[0].confirmation_id.is_some());
    assert_eq!(events[0].detail["reason"], "a token was printed");
}

/// Kills: a door that closes every kind for a deletion of one.
#[tokio::test]
async fn only_the_kinds_asked_for_are_closed() {
    let Some(mut w) = world(true).await else {
        return;
    };
    let (st, b) = w.ask(json!({ "logs": true, "reason": "a token" })).await;
    assert_eq!(st, StatusCode::ACCEPTED, "{b}");
    assert_eq!(w.get(LOG_READS[1]).await, StatusCode::GONE);
    assert_eq!(w.get(ARTIFACT_READS[1]).await, StatusCode::OK);
}

/// Only an Admin of the Run's own org, in a browser, is even asked for a passkey.
/// Kills: a role checked at the repository; a token that passes the browser rule; a
/// prompt, a row or an event before the refusal.
#[tokio::test]
async fn nobody_else_deletes_a_runs_files() {
    let Some(mut w) = world(true).await else {
        return;
    };
    let globex = Scope::Org("globex".into());
    w.h.grant("bob", globex, Role::Admin).await;
    let web = Scope::Project {
        org: "acme".into(),
        name: "web".into(),
    };
    w.h.grant("carl", web, Role::Admin).await;
    w.h.grant("dan", Scope::Org("acme".into()), Role::Member)
        .await;
    for (who, want) in [
        ("bob", StatusCode::FORBIDDEN),
        ("carl", StatusCode::FORBIDDEN),
        ("dan", StatusCode::FORBIDDEN),
    ] {
        let s = session(&w.h, &w.pg, who).await;
        let (st, b) =
            w.h.cookie("POST", PATH, Some(logs_and_artifacts()), &s)
                .await;
        assert!(!is_step_up(st, &b), "{who} is asked for no passkey: {b}");
        assert_eq!(st, want, "{who}: {b}");
        let preview = format!("{PATH}/preview");
        let (st, b) = w.h.cookie("GET", &preview, None, &s).await;
        assert_eq!(st, want, "{who} previews: {b}");
    }

    let now = w.h.now().await;
    let token = PrincipalToken {
        id: "t1".into(),
        name: "CI".into(),
        owner_subject: "ada".into(),
        scope: Scope::Org("acme".into()),
        role: Role::Admin,
        expires_at: now + 60 * MINUTE,
        created_by: "ada".into(),
        created_at: now,
        last_used_at: None,
        use_count: 0,
        revoked_at: None,
        kind: PrincipalTokenKind::Issued,
        operations: None,
        audience: None,
        oauth_client: None,
    };
    let value = "scarab_pat_ada";
    let hash = token.stored_hash(value);
    ApiTokenStore::put(w.pg.as_ref(), &token, &hash)
        .await
        .unwrap();
    for bearer in [value, w.ada.id.as_str()] {
        let (st, b) =
            w.h.bearer("POST", PATH, Some(logs_and_artifacts()), bearer)
                .await;
        assert_eq!(st, StatusCode::FORBIDDEN, "{b}");
        assert!(!is_step_up(st, &b), "{b}");
    }
    w.assert_nothing_recorded("nobody who may not").await;
    let (st, b) = w.ask(logs_and_artifacts()).await;
    assert_eq!(st, StatusCode::ACCEPTED, "the Admin may: {b}");
}

/// Kills: a request kept although its event is not.
#[tokio::test]
async fn without_its_event_there_is_no_deletion() {
    let Some(mut w) = world(true).await else {
        return;
    };
    w.run(
        "CREATE FUNCTION refuse() RETURNS trigger LANGUAGE plpgsql AS
           $$ BEGIN RAISE EXCEPTION 'the log is down'; END $$;
         CREATE TRIGGER refuse BEFORE INSERT ON org_security_events FOR EACH ROW
           WHEN (NEW.kind = 'run.files.deletion_requested') EXECUTE FUNCTION refuse();",
    )
    .await;
    let (st, b) = w.ask(logs_and_artifacts()).await;
    assert_eq!(st, StatusCode::SERVICE_UNAVAILABLE, "{b}");
    w.assert_nothing_recorded("the event failed").await;
    assert_eq!(w.get(LOG_READS[1]).await, StatusCode::OK);
}

/// What stands against a deletion is said before a passkey is asked for.
/// Kills: a deletion of a Run that goes on or is pinned; outputs taken although nothing
/// here deletes them, which would close the Run for good; a reason that is empty, too long,
/// has a line break or text that reads backwards; a date for outputs that nothing deletes
/// any more.
#[tokio::test]
async fn a_deletion_that_cannot_be_is_refused_without_a_prompt() {
    let off = Some("no pass deletes them");
    let Some(w) = world_that_refuses_outputs(true, off).await else {
        return;
    };
    let ask = |body: Value| w.h.cookie("POST", PATH, Some(body), &w.ada);

    let (st, b) = ask(outputs()).await;
    assert_eq!(st, StatusCode::CONFLICT, "{b}");
    assert!(b.to_string().contains("no pass deletes them"), "{b}");
    for body in [
        json!({ "reason": "nothing is named" }),
        json!({ "logs": true, "reason": "  " }),
        json!({ "logs": true, "reason": "x".repeat(201) }),
        json!({ "logs": true, "reason": "two\nlines" }),
        json!({ "logs": true, "reason": "a \u{202E}nekot" }),
    ] {
        let (st, b) = ask(body.clone()).await;
        assert_eq!(st, StatusCode::BAD_REQUEST, "{body}: {b}");
    }
    for (change, back) in [
        ("status = 'running'", "status = 'succeeded'"),
        ("snapshots_pinned_at = 1", "snapshots_pinned_at = NULL"),
    ] {
        w.run(&format!("UPDATE runs SET {change} WHERE id = 'r1'"))
            .await;
        let (st, b) = ask(logs_and_artifacts()).await;
        assert_eq!(st, StatusCode::CONFLICT, "{change}: {b}");
        w.run(&format!("UPDATE runs SET {back} WHERE id = 'r1'"))
            .await;
    }
    w.assert_nothing_recorded("refused").await;
    let (st, b) = ask(logs_and_artifacts()).await;
    assert!(is_step_up(st, &b), "nothing stands against it: {st} {b}");

    w.run(
        "INSERT INTO run_file_deletions
             (id, run_id, org, project, requested_by, requested_at, reason, run_status,
              run_ended_at, approved_gate, deploy_run, attempts)
         VALUES ('d', 'r1', 'acme', 'web', 'ada', 0, 'a token', 'succeeded', 0, false, false, '{}');
         INSERT INTO run_file_deletion_kinds (deletion_id, run_id, kind) VALUES ('d', 'r1', 'outputs')",
    )
    .await;
    let note = w.shown("outputs").await.1["note"].to_string();
    assert!(
        note.contains("SCARAB_DEPOT_EXPIRY"),
        "turned off since: {note}"
    );
}

/// The reason is kept for good and everybody who reads the Run sees it, so one with a
/// secret of the org is refused, after the passkey, and nothing keeps or repeats it.
/// Kills: a reason that is not compared; the value in the answer or in an event.
#[tokio::test]
async fn a_reason_that_holds_a_secret_is_kept_nowhere() {
    let Some(mut w) = world(true).await else {
        return;
    };
    let body = json!({ "logs": true, "reason": format!("it printed {SECRET} twice") });
    let (st, b) = w.h.cookie("POST", PATH, Some(body.clone()), &w.ada).await;
    assert_step_up(st, &b, "action");
    assert!(!b.to_string().contains(SECRET), "{b}");
    let (st, b) = w.ask(body).await;
    assert_eq!(st, StatusCode::BAD_REQUEST, "{b}");
    assert!(b.to_string().contains("secret of the org"), "{b}");
    assert!(!b.to_string().contains(SECRET), "{b}");
    w.assert_nothing_recorded("the reason holds a secret").await;
    let told = format!(
        "SELECT (SELECT count(*) FROM org_security_events e WHERE e::text LIKE '%{SECRET}%')
              + (SELECT count(*) FROM webauthn_challenges c WHERE c::text LIKE '%{SECRET}%')"
    );
    assert_eq!(w.count(&told).await, 0);
}

/// Kills: a switch the handler does not read.
#[tokio::test]
async fn a_server_with_the_switch_off_deletes_nothing_early() {
    let Some(mut w) = world(false).await else {
        return;
    };
    let (st, b) = w.ask(logs_and_artifacts()).await;
    assert_eq!(st, StatusCode::FORBIDDEN, "{b}");
    assert!(b.to_string().contains("SCARAB_RUN_FILE_DELETION"), "{b}");
    w.assert_nothing_recorded("switched off").await;
}

/// While a deletion is not finished the Run does not go on, whoever asks: the API says
/// so, and a server that does not know of deletions is stopped by the database. After
/// it, the log of a Rerun's Attempt is stored, read and kept by every later pass.
/// Kills: a Rerun, Retry, pin or second deletion during it; a finished deletion that
/// closes or deletes what came after it.
#[tokio::test]
async fn a_run_goes_on_only_after_its_deletion_and_keeps_what_it_stores_then() {
    let Some(mut w) = world(true).await else {
        return;
    };
    let (st, b) = w.ask(json!({ "logs": true, "reason": "a token" })).await;
    assert_eq!(st, StatusCode::ACCEPTED, "{b}");
    for uri in [
        "/v1/runs/r1/steps/build/rerun",
        "/v1/runs/r1/steps/build/retry",
        "/v1/runs/r1/snapshots-pin",
        PATH,
    ] {
        let body = (uri == PATH).then(logs_and_artifacts);
        let (st, b) = w.h.cookie("POST", uri, body, &w.ada).await;
        assert_eq!(st, StatusCode::CONFLICT, "{uri}: {b}");
    }
    for change in ["status = 'running'", "snapshots_pinned_at = 1"] {
        let older = sqlx::query(&format!("UPDATE runs SET {change} WHERE id = 'r1'"))
            .execute(&w.tdb.pool)
            .await;
        let code = older.unwrap_err().into_database_error().unwrap();
        assert_eq!(
            code.code().as_deref(),
            Some("SC409"),
            "an older server: {change}"
        );
    }
    let run = RunId("r1".into());
    let (ended, on) = (RunStatus::Succeeded, RunStatus::Running);
    let raced = w.pg.record_transition(&run, ended, on).await;
    assert!(
        matches!(raced, Err(DbError::RunFilesBeingDeleted)),
        "{raced:?}"
    );

    assert_eq!(w.pass().await, 0);
    w.later(16).await;
    assert_eq!(w.pass().await, 1);

    w.run("UPDATE runs SET status = 'running' WHERE id = 'r1'")
        .await;
    w.attempt("a2").await;
    w.run("UPDATE runs SET status = 'succeeded' WHERE id = 'r1'")
        .await;
    for _ in 0..2 {
        w.later(16).await;
        assert_eq!(w.pass().await, 0);
    }
    assert_eq!(w.keys("logs/r1/build/a2/").await, 1);
    let of = |attempt: &str| format!("{}?attempt={attempt}", LOG_READS[1]);
    assert_eq!(w.get(&of("a2")).await, StatusCode::OK);
    assert_eq!(w.get(&of("a1")).await, StatusCode::GONE);
}

/// A server stops between the begin of a delete and its listing. Another one finishes
/// the deletion, the Run is rerun, and its new Attempt stores a log and an artifact.
/// Then the first goes on and lists them: it deletes neither.
/// Kills: a pass that deletes what it listed without asking again whether the deletion
/// goes on. It is the one guard of these files.
#[tokio::test]
async fn a_pass_that_slept_deletes_nothing_of_a_later_rerun() {
    for (kind, kept) in [
        ("logs", "logs/r1/build/a2/0"),
        ("artifacts", "artifacts/r1/again"),
    ] {
        let Some(mut w) = world(true).await else {
            return;
        };
        let (st, b) = w.ask(json!({ kind: true, "reason": "a token" })).await;
        assert_eq!(st, StatusCode::ACCEPTED, "{b}");
        let (was_asked, go) = w.bucket.hold_next_listing();
        let meanwhile = async {
            was_asked.await.unwrap();
            w.pass().await;
            w.later(16).await;
            assert_eq!(w.pass().await, 1, "{kind}: the other server finishes it");
            w.run("UPDATE runs SET status = 'running' WHERE id = 'r1'")
                .await;
            w.attempt("a2").await;
            let again = "artifacts/r1/again";
            w.bucket.put(again, b"again".to_vec()).await.unwrap();
            w.run("UPDATE runs SET status = 'succeeded' WHERE id = 'r1'")
                .await;
            go.send(()).unwrap();
        };
        let (slept, ()) = tokio::join!(w.pass(), meanwhile);
        assert_eq!(slept, 0, "{kind}");
        assert_eq!(w.keys(kept).await, 1, "{kind}: the bytes");
        let log = format!("{}?attempt=a2", LOG_READS[1]);
        assert_eq!(w.get(&log).await, StatusCode::OK, "{kind}: the log is read");
    }
}

/// A pass whose deletes fail finishes nothing and the next one goes on. It is finished
/// only when a listing finds nothing, 15 minutes after the first delete, so an object
/// that a slow server stored meanwhile goes too. The Run's record stays as it was.
/// Kills: finished without a listing, or at once; a failed delete counted as done; a
/// second event; a row of the Run changed or deleted.
#[tokio::test]
async fn a_deletion_is_finished_when_a_listing_finds_nothing() {
    let Some(mut w) = world(true).await else {
        return;
    };
    let record = w.record().await;
    let (st, b) = w.ask(logs_and_artifacts()).await;
    assert_eq!(st, StatusCode::ACCEPTED, "{b}");

    w.bucket.down.store(true, Ordering::SeqCst);
    w.later(16).await;
    assert_eq!(w.pass().await, 0);
    w.later(16).await;
    assert_eq!(w.pass().await, 0, "the objects are still there");
    w.bucket.down.store(false, Ordering::SeqCst);
    assert_eq!(
        w.pass().await,
        0,
        "deletes, and looks again at the next pass"
    );
    assert_eq!(w.keys("logs/r1/").await + w.keys("artifacts/r1/").await, 0);

    let late = "artifacts/r1/late";
    w.bucket.put(late, b"late".to_vec()).await.unwrap();
    assert_eq!(w.pass().await, 0);
    assert_eq!(w.keys(late).await, 0);
    assert!(w.h.events("run.files.deletion_finished").await.is_empty());

    assert_eq!(w.pass().await, 1);
    assert_eq!(w.pass().await, 0);
    let (_, b) = w.h.cookie("GET", PATH, None, &w.ada).await;
    assert!(b[0]["finished_at"].is_i64(), "{b}");
    let counts = |kind: &str| {
        let kinds = b[0]["kinds"].as_array().unwrap();
        let k = kinds.iter().find(|k| k["kind"] == kind).unwrap();
        (k["objects"].as_u64().unwrap(), k["bytes"].as_u64().unwrap())
    };
    let size = log_body().len() as u64;
    assert_eq!(counts("logs"), (2, 2 * size), "{b}");
    assert_eq!(counts("artifacts"), (2, 10), "{b}");
    let events = w.h.events("run.files.deletion_finished").await;
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].caller, "server:retention");
    assert_eq!(w.record().await, record);
}

/// A server that died after it asked the bucket to delete, and a fresh deletion: no
/// kind is finished within 15 minutes of its first delete, by the database's clock: a
/// cancelled Step Pod has 10 to store a file. Kills: the wait.
#[tokio::test]
async fn an_empty_listing_soon_after_the_first_delete_finishes_nothing() {
    let Some(mut w) = world(true).await else {
        return;
    };
    let (st, b) = w.ask(logs_and_artifacts()).await;
    assert_eq!(st, StatusCode::ACCEPTED, "{b}");
    w.pass().await;
    w.later(14).await;
    assert_eq!(w.pass().await, 0);
    w.later(2).await;
    assert_eq!(w.pass().await, 1);
}

/// The ledger of a unit holds the forge tokens that are still to be revoked, and goes
/// with its log. Kills: a log deleted before its tokens are revoked.
#[tokio::test]
async fn logs_wait_until_the_tokens_of_every_step_are_revoked() {
    let Some(mut w) = world(true).await else {
        return;
    };
    w.run(
        "INSERT INTO log_units (run_id, step_id, attempt_id) VALUES ('r1', 'build', 'a1')
         ON CONFLICT (run_id, step_id, attempt_id) DO UPDATE SET purged = false",
    )
    .await;
    let (st, b) = w.ask(logs_and_artifacts()).await;
    assert_eq!(st, StatusCode::ACCEPTED, "{b}");
    w.pass().await;
    assert_eq!(w.keys("logs/r1/").await, 2);
    assert_eq!(w.keys("artifacts/r1/").await, 0, "only the logs wait");
    assert_eq!(w.count("SELECT count(*) FROM log_units").await, 2);
    assert_eq!(w.get(LOG_READS[1]).await, StatusCode::GONE);

    w.run("UPDATE log_units SET purged = true").await;
    w.pass().await;
    assert_eq!(w.keys("logs/r1/").await, 0);
}

/// Two servers list the same objects, as one of them lost the lease: each object is
/// counted once. Kills: counts added up by each pass.
#[tokio::test]
async fn an_object_that_two_passes_find_is_counted_once() {
    let Some(mut w) = world(true).await else {
        return;
    };
    let (st, b) = w
        .ask(json!({ "artifacts": true, "reason": "a token" }))
        .await;
    assert_eq!(st, StatusCode::ACCEPTED, "{b}");
    w.bucket.down.store(true, Ordering::SeqCst);
    for _ in 0..2 {
        w.pass().await;
    }
    w.bucket.down.store(false, Ordering::SeqCst);
    w.later(16).await;
    w.pass().await;
    assert_eq!(w.pass().await, 1);
    let (_, k) = w.shown("artifacts").await;
    assert_eq!((&k["objects"], &k["bytes"]), (&json!(1), &json!(6)), "{k}");
}

/// Six Runs of acme and one of globex need the one stored output of r1. The Admin sees
/// that it stays, five Runs of the own org by number, and that there are more. Without
/// the row that says the edges are whole, nothing is claimed.
/// Kills: a Run of another org named; "nobody needs it" while the edges are rebuilt.
#[tokio::test]
async fn the_preview_names_runs_of_the_org_that_need_an_output() {
    let Some(w) = world(true).await else {
        return;
    };
    w.run(
        "INSERT INTO runs (id, status, ir_version, event_schema_version, created_at,
                           updated_at, tenant_org, tenant_project, run_number)
         SELECT 'n' || i, 'succeeded', 1, 1, 0, 0,
                CASE WHEN i = 1 THEN 'globex' ELSE 'acme' END, 'web', i
         FROM generate_series(1, 7) i;
         INSERT INTO depot_drain_records
             (fence_key, run, step, attempt, version, posted_at, record)
         SELECT 'f-' || id, id, 'build', 'a1', 1, 0, '{}' FROM runs;
         INSERT INTO depot_fence_borrows (borrower_fence, owner_fence, run, created_at)
         SELECT 'f-' || id, 'f-r1', id, 0 FROM runs WHERE id <> 'r1';",
    )
    .await;
    let uri = format!("{PATH}/preview");
    let preview = || w.h.cookie("GET", &uri, None, &w.ada);
    let (st, b) = preview().await;
    assert_eq!(st, StatusCode::OK, "{b}");
    assert!(b.get("refused").is_none(), "{b}");
    assert_eq!(b["outputs_needed"], 1, "{b}");
    assert_eq!(b["needed_by"].as_array().unwrap().len(), 5, "{b}");
    assert!(!b["needed_by"].to_string().contains("n1"), "{b}");
    assert_eq!(b["needed_by_more"], true, "{b}");

    assert!(b["outputs_finished_about"].is_i64(), "{b}");
    w.run("UPDATE runs SET status = 'running' WHERE id <> 'r1'")
        .await;
    let (_, b) = preview().await;
    assert!(
        b.get("outputs_finished_about").is_none(),
        "they go on, so nobody can tell: {b}"
    );

    w.run("DELETE FROM depot_fence_borrows").await;
    let (_, b) = preview().await;
    assert!(b.get("outputs_needed").is_none(), "not known: {b}");
    assert!(b.get("outputs_finished_about").is_none(), "{b}");
    assert_eq!(b["needed_by_more"], true, "{b}");
    let (st, b) = w.h.cookie("POST", PATH, Some(outputs()), &w.ada).await;
    assert_eq!(st, StatusCode::SERVICE_UNAVAILABLE, "{b}");
    w.assert_nothing_recorded("nobody knows what stays").await;
}

/// The outputs of r1 wait for the Depot, and one of them for Run `n`: the record says
/// so, and the person who asks is told before the passkey. They are finished when the
/// Depot has no row, no token of the Run is good any more, and a listing finds nothing:
/// not before, whichever of the three is missing. The count says what there was, each
/// object once, the pack of a failed Attempt with it. Then the Run knows no root.
/// Kills: finished while the Depot has a row; finished on its rows alone; finished
/// although a token of the Run is good; the pack without a record forgotten; a Rerun
/// that reads the root from the Depot's disk.
#[tokio::test]
async fn outputs_are_finished_when_nobody_needs_them_and_a_listing_finds_none() {
    let Some(mut w) = world(true).await else {
        return;
    };
    w.in_the_depot().await;
    let own = drain_fence_key("r1", "build", "a1");
    w.run(&format!(
        "INSERT INTO runs (id, status, ir_version, event_schema_version, created_at,
                           updated_at, tenant_org, tenant_project, run_number)
         VALUES ('n', 'succeeded', 1, 1, 0, 0, 'acme', 'web', 7);
         INSERT INTO depot_drain_records
             (fence_key, run, step, attempt, version, posted_at, record)
         VALUES ('f-n', 'n', 'build', 'a1', 1, 0, '{{}}');
         INSERT INTO depot_fence_borrows (borrower_fence, owner_fence, run, created_at)
         VALUES ('f-n', '{own}', 'n', 0);"
    ))
    .await;
    let (_, b) = w.h.cookie("POST", PATH, Some(outputs()), &w.ada).await;
    assert!(
        b["summary"].to_string().contains("run #7 still needs"),
        "{b}"
    );
    let (st, b) = w.ask(outputs()).await;
    assert_eq!(st, StatusCode::ACCEPTED, "{b}");

    w.pass().await;
    let (_, k) = w.shown("outputs").await;
    assert_eq!((&k["kept"], &k["objects"]), (&json!(1), &json!(2)), "{k}");
    assert_eq!(
        k["needed_by"],
        json!([{ "id": "n", "repository": "web", "number": 7 }]),
        "{k}"
    );
    let (_, k) = w.shown("uploaded_files").await;
    assert_eq!((&k["kept"], &k["needed_by"]), (&json!(0), &json!([])));
    w.days_later(3).await;
    w.pass().await;
    assert!(w.shown("outputs").await.1.get("finished_at").is_none());

    assert_eq!(w.the_depot_expires().await, 1, "its uploaded file alone");
    w.run("DELETE FROM depot_drain_records WHERE run = 'n'")
        .await;
    assert_eq!(w.the_depot_expires().await, 1);
    w.later(61).await;
    w.pass().await;
    let (_, k) = w.shown("outputs").await;
    assert!(k.get("finished_at").is_none(), "the packs are there: {k}");
    assert_eq!(k["kept"], 0, "{k}");

    w.the_depot_reclaims().await;
    w.pass().await;
    let (_, k) = w.shown("outputs").await;
    assert!(k.get("finished_at").is_none(), "one listing an hour: {k}");
    w.later(61).await;
    w.days_later(-3).await;
    w.pass().await;
    let (_, k) = w.shown("outputs").await;
    assert!(k.get("finished_at").is_none(), "a token is good: {k}");

    w.days_later(3).await;
    assert_eq!(w.pass().await, 1);
    let (_, k) = w.shown("outputs").await;
    assert_eq!((&k["objects"], &k["bytes"]), (&json!(2), &json!(8)), "{k}");
    let roots = "SELECT count(*) FROM step_runs
                 WHERE output_snapshot IS NOT NULL OR output_identity IS NULL";
    assert_eq!(w.count(roots).await, 0);
    let working = "SELECT count(*) FROM run_file_deletion_objects";
    assert_eq!(w.count(working).await, 0);
    for uri in OUTPUT_READS {
        assert_eq!(w.get(uri).await, StatusCode::GONE, "{uri}");
    }
}

/// With the outputs go the secrets typed for the Run, the file as it was staged for it,
/// and the Caches with what it saved, also those that a later Run saved again and one
/// that is saved after the request. A Cache of another Run stays, and so does a staged
/// file the Run never took. Afterwards a Rerun is refused: its file is gone.
/// Kills: a secret value left in the row; a staged file that another Run can claim
/// deleted; a Cache of another Run forgotten, or one with the content of this Run
/// restored later; one that a Run made anew long after the request forgotten in every
/// pass; a Rerun that starts with the file from the Depot's disk.
#[tokio::test]
async fn with_the_outputs_go_the_secrets_staged_files_and_caches_of_the_run() {
    let Some(mut w) = world(true).await else {
        return;
    };
    w.in_the_depot().await;
    w.run(
        "INSERT INTO run_secret_inputs (run_id, name, shown, sealed, created_at)
         VALUES ('r1', 'token', '{}', '\\x0102', 0);
         INSERT INTO uploads (id, org, project, object_key, sha256, size, filename, uploader,
                              signed_in_via, created_at, expires_at, claimed_by_run)
         SELECT 'u' || i, 'acme', 'web', 'uploads/u' || i, 'x', 5, 'a.txt', 'ada', 'session',
                0, 0, 'r1'
         FROM generate_series(1, 2) i;
         UPDATE run_file_inputs SET upload_id = 'u1' WHERE run_id = 'r1';
         UPDATE runs SET project = 'acme/web' WHERE id = 'r1';
         INSERT INTO cache_entries
             (project, key, dir, tree_root, saved_at, run_id, step_id, attempt)
         VALUES ('acme/web', 'deps-1', '/d', 'root', 0, 'r1', 'build', 'a1'),
                ('acme/web', 'deps-2', '/d', 'root', 0, 'r2', 'build', 'a1'),
                ('acme/web', 'deps-3', '/d', 'saved', 0, 'r2', 'build', 'a1');
         UPDATE depot_drain_records SET record = '{\"cache_roots\": {\"/d\": \"saved\"}}'
         WHERE attempt = 'a1';",
    )
    .await;
    for key in ["uploads/u1", "uploads/u2"] {
        w.bucket.put(key, b"hello".to_vec()).await.unwrap();
    }
    let preview = format!("{PATH}/preview");
    let (_, b) = w.h.cookie("GET", &preview, None, &w.ada).await;
    assert_eq!(b["caches"], 2, "{b}");
    assert_eq!(
        (&b["uploaded_files"], &b["secret_inputs"]),
        (&json!(1), &json!(1))
    );
    let (st, b) = w.ask(outputs()).await;
    assert_eq!(st, StatusCode::ACCEPTED, "{b}");
    let caches = "SELECT count(*) FROM cache_entries";
    assert_eq!(w.count(caches).await, 1, "at once");
    let mine = "SELECT count(*) FROM cache_entries WHERE run_id = 'r1'";
    assert_eq!(w.count(mine).await, 0);
    w.run(
        "INSERT INTO cache_entries (project, key, dir, tree_root, saved_at, run_id, step_id, attempt)
         VALUES ('acme/web', 'deps-1', '/d', 'late', 0, 'r1', 'build', 'a1')",
    )
    .await;

    w.pass().await;
    assert_eq!(w.count(mine).await, 0, "one saved after the request");
    let again = "INSERT INTO cache_entries
             (project, key, dir, tree_root, saved_at, run_id, step_id, attempt)
         VALUES ('acme/web', 'deps-3', '/d', 'saved', 0, 'r2', 'build', 'a1')";
    w.run(again).await;
    w.pass().await;
    assert_eq!(w.count(caches).await, 1, "by a Run that had restored it");
    w.run(
        "INSERT INTO runs (id, status, ir_version, event_schema_version, created_at,
                           updated_at, tenant_org, tenant_project, run_number)
         SELECT 'r2', 'succeeded', 1, 1, requested_at + 3600001, 0, 'acme', 'web', 2
         FROM run_file_deletions",
    )
    .await;
    w.run(again).await;
    w.pass().await;
    assert_eq!(w.count(caches).await, 2, "by a Run that made it anew");
    let sealed = "SELECT count(*) FROM run_secret_inputs WHERE sealed IS NOT NULL";
    assert_eq!(w.count(sealed).await, 0);
    let (_, k) = w.shown("secret_inputs").await;
    assert_eq!(
        (&k["state"], &k["objects"]),
        (&json!("finished"), &json!(1))
    );
    assert_eq!(
        (w.keys("uploads/u1").await, w.keys("uploads/u2").await),
        (0, 1)
    );
    w.days_later(3).await;
    assert_eq!(w.the_depot_expires().await, 2);
    w.the_depot_reclaims().await;
    w.later(61).await;
    assert_eq!(w.pass().await, 1);

    let rerun = "/v1/runs/r1/steps/build/rerun";
    let (st, b) = w.h.cookie("POST", rerun, None, &w.ada).await;
    assert_eq!(st, StatusCode::CONFLICT, "{b}");
    assert_eq!(b["code"], "file_expired", "{b}");
}

/// A server that hung stores an artifact of a covered Attempt after the deletion was
/// finished, and the Run has gone on since. The look an hour later deletes that one and
/// no other, once.
/// Kills: no second look; one that deletes by the Run, so the artifact of the later
/// Attempt goes too.
#[tokio::test]
async fn an_artifact_stored_after_the_end_is_deleted_an_hour_later() {
    let Some(mut w) = world(true).await else {
        return;
    };
    let (st, b) = w
        .ask(json!({ "artifacts": true, "reason": "a token" }))
        .await;
    assert_eq!(st, StatusCode::ACCEPTED, "{b}");
    w.pass().await;
    w.later(16).await;
    assert_eq!(w.pass().await, 1);

    let of = |a: &str| scarab_executor_k8s::artifact_prefix("r1", "build", a);
    let (late, again) = (format!("{}late", of("a1")), format!("{}again", of("a2")));
    for key in [&late, &again] {
        w.bucket.put(key, b"file".to_vec()).await.unwrap();
    }
    w.pass().await;
    assert_eq!(w.keys(&late).await, 1, "not before the hour is over");
    w.run("UPDATE run_file_deletion_rechecks SET due_at = due_at - 3600000")
        .await;
    w.pass().await;
    assert_eq!((w.keys(&late).await, w.keys(&again).await), (0, 1));
    assert_eq!(w.shown("artifacts").await.0["late_artifacts"], 1);
    w.bucket.put(&late, b"file".to_vec()).await.unwrap();
    w.pass().await;
    assert_eq!(w.keys(&late).await, 1, "one look");
}
