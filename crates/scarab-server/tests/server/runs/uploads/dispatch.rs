//! `POST /v1/repos/{org}/{repo}/dispatch` naming an Upload for a `type:
//! file` input (ADR 0096 §3), through the real router and guard: the file
//! is checked before the Run's first row, claimed after it, stored in the
//! Data Depot under the Run's own fence, and the Run keeps what the file
//! is. A failure after the first row ends the Run Failed and gives the
//! Upload back.
//!
//! The Run store is the in-memory one; the Data Depot is the real
//! `workspaced` router on a real port over Postgres (its fence rows) and a
//! local cold directory. A test that refuses before the copy points the
//! server at a closed port instead, and needs no Postgres. No sleeps: a
//! gate in the staging store or in front of the Depot's blob PUT holds the
//! dispatch where a test needs it.

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;

use axum::body::Body;
use axum::http::StatusCode;
use axum::response::IntoResponse;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tokio::sync::Notify;
use tower::ServiceExt;

use scarab_engine::ports::{SignedInVia, Upload, UploadOwner, UploadTotals};
use scarab_engine::stores::*;
use scarab_engine::{
    Clock, Db, EventPayload, RunId, RunStatus, Scheduler, Timestamp, EVENT_VERSION,
    UNFINISHED_CREATION_BOUND_MS,
};
use scarab_executor_k8s::workspace_token;
use scarab_identity::{PrincipalTokenKind, Role, Scope};
use scarab_policy::policy::Policy;
use scarab_policy::store::{NewPolicy, PolicyScope, PolicyStore};
use scarab_server::run_files::RunFileDepot;
use scarab_server::state::UploadLimits;
use scarab_storage::{Cas, ObjectStore, StorageError, StoredObject, TreeHash, TreeTarget};
use scarab_storage_s3::S3Storage;
use scarab_testkit::{FakeExecutor, FakeForge, InMemoryObjectStore, InMemoryPolicies};
use scarab_workspace_client::{run_file_fence_step, WorkspaceClient, RUN_FILE_FENCE_ATTEMPT};

use super::{registry, token, upload_req, uri, Auth};
use crate::step_up_harness::*;

pub(super) const SECRET: &[u8] = b"dispatch-file-input-secret";
pub(super) const SHA: &str = "1234567890abcdef1234567890abcdef12345678";
/// Nothing listens here: a store against it fails at once.
pub(super) const CLOSED: &str = "http://127.0.0.1:9";

const NOTES: &str = "on: { manual: {} }\ninterface:\n  inputs:\n    - { name: notes, type: file, path: notes/release.md }\nsteps: [{ id: read, image: busybox }]\n";
const SMALL: &str = "on: { manual: {} }\ninterface:\n  inputs:\n    - { name: notes, type: file, path: notes/release.md, max_size: 4 }\nsteps: [{ id: read, image: busybox }]\n";
const WHEN: &str = "on: { manual: {} }\ninterface:\n  inputs:\n    - { name: notes, type: file, path: notes/release.md }\nconcurrency:\n  group: \"g-${{ inputs.notes }}\"\nsteps:\n  - { id: kept, image: busybox, when: \"inputs.notes == 'notes/release.md'\" }\n  - { id: off, image: busybox, when: \"inputs.notes != 'notes/release.md'\" }\n";
const TWO: &str = "on: { manual: {} }\ninterface:\n  inputs:\n    - { name: a, type: file, path: a.md }\n    - { name: b, type: file, path: b.md }\nsteps: [{ id: read, image: busybox }]\n";
/// `notes`, also placed by a library Step at `docs/in.md`.
const PLACED: &str = "on: { manual: {} }\ninterface:\n  inputs:\n    - { name: notes, type: file, path: notes/release.md }\nsteps:\n  - { id: read, image: busybox }\n  - { id: lib, invoke: file:.scarab/lib/doc.yaml, with: { doc: \"${{ inputs.notes }}\" } }\n";
const DOC_LIBRARY: &str = "kind: library\ninterface: { inputs: [{ name: doc, type: file, path: docs/in.md }] }\nsteps: [{ id: s, image: busybox }]\n";

/// The forge: `notes`, `small`, `two`, `when` and `placed` (with its
/// library) at `main`.
pub(super) fn forge() -> FakeForge {
    FakeForge::new()
        .with_file(".scarab/notes.yaml", NOTES)
        .with_file(".scarab/placed.yaml", PLACED)
        .with_file(".scarab/lib/doc.yaml", DOC_LIBRARY)
        .with_file(".scarab/small.yaml", SMALL)
        .with_file(".scarab/two.yaml", TWO)
        .with_file(".scarab/when.yaml", WHEN)
        .with_commit("refs/heads/main", SHA)
}

pub(super) fn sha256(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

/// Holds a call where a test needs it: once armed, the next call (after
/// `skip` more) says it arrived and waits until the test opens the gate.
#[derive(Default)]
struct Gate {
    armed: AtomicBool,
    skip: AtomicUsize,
    reached: Notify,
    open: Notify,
}

impl Gate {
    fn arm(&self) {
        self.arm_after(0);
    }

    /// Let `skip` calls through, then hold the next one.
    fn arm_after(&self, skip: usize) {
        self.skip.store(skip, Ordering::SeqCst);
        self.armed.store(true, Ordering::SeqCst);
    }

    async fn pass(&self) {
        if !self.armed.load(Ordering::SeqCst) {
            return;
        }
        if self
            .skip
            .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1))
            .is_ok()
        {
            return;
        }
        if self.armed.swap(false, Ordering::SeqCst) {
            self.reached.notify_one();
            self.open.notified().await;
        }
    }
}

/// The object store Uploads are staged in, counting reads and holding the
/// next one when its gate is armed.
#[derive(Default)]
struct Staging {
    inner: InMemoryObjectStore,
    gets: AtomicUsize,
    gate: Gate,
}

#[async_trait::async_trait]
impl ObjectStore for Staging {
    async fn get(&self, key: &str) -> Result<Vec<u8>, StorageError> {
        self.gets.fetch_add(1, Ordering::SeqCst);
        self.gate.pass().await;
        self.inner.get(key).await
    }
    async fn put(&self, key: &str, data: Vec<u8>) -> Result<(), StorageError> {
        self.inner.put(key, data).await
    }
    async fn delete(&self, key: &str) -> Result<(), StorageError> {
        self.inner.delete(key).await
    }
    async fn list_objects(&self, prefix: &str) -> Result<Vec<StoredObject>, StorageError> {
        self.inner.list_objects(prefix).await
    }
}

/// The Data Depot on a real port, with a gate in front of its blob PUTs, a
/// count of its `422` answers to drain records, and a switch that answers
/// the next record with the Depot's own retryable 422.
pub(super) struct Depot {
    pub(super) base: String,
    blob_gate: Arc<Gate>,
    incomplete: Arc<AtomicUsize>,
    refuse_next_record: Arc<AtomicBool>,
    _warm: tempfile::TempDir,
    _cold: Arc<tempfile::TempDir>,
    pub(super) pool: sqlx::PgPool,
    db: Option<crate::common::TestDb>,
}

impl Depot {
    /// A Depot over a fresh database, or `None` without a test Postgres.
    pub(super) async fn start() -> Option<Depot> {
        let (tdb, _pg) = crate::common::fresh_pg().await?;
        let pool = tdb.pool.clone();
        let cold = Arc::new(tempfile::tempdir().unwrap());
        Some(Self::over(pool, Some(tdb), cold, None).await)
    }

    /// A second replica: the same database and cold store, its own warm
    /// directory, and `linger` for its tail packs.
    pub(super) async fn replica(&self, linger: Option<std::time::Duration>) -> Depot {
        Self::over(self.pool.clone(), None, self._cold.clone(), linger).await
    }

    async fn over(
        pool: sqlx::PgPool,
        db: Option<crate::common::TestDb>,
        cold: Arc<tempfile::TempDir>,
        linger: Option<std::time::Duration>,
    ) -> Depot {
        let warm = tempfile::tempdir().unwrap();
        let cold_store = Arc::new(S3Storage::local(cold.path()).unwrap());
        let app = scarab_server::workspaced::router_with_pack_linger(
            warm.path(),
            cold_store,
            SECRET.to_vec(),
            pool.clone(),
            linger,
        )
        .unwrap();
        let blob_gate = Arc::new(Gate::default());
        let incomplete = Arc::new(AtomicUsize::new(0));
        let refuse_next_record = Arc::new(AtomicBool::new(false));
        let (gate, count, refuse) = (
            blob_gate.clone(),
            incomplete.clone(),
            refuse_next_record.clone(),
        );
        let app = app.layer(axum::middleware::from_fn(
            move |req: axum::extract::Request, next: axum::middleware::Next| {
                let (gate, count, refuse) = (gate.clone(), count.clone(), refuse.clone());
                async move {
                    if req.method() == axum::http::Method::PUT
                        && req.uri().path().starts_with("/v1/cas/blobs/")
                    {
                        gate.pass().await;
                    }
                    let record = req.method() == axum::http::Method::POST
                        && req.uri().path() == "/v1/drains";
                    if record && refuse.swap(false, Ordering::SeqCst) {
                        // The Depot's own retryable answer: a published blob
                        // not yet in the shared pack index.
                        count.fetch_add(1, Ordering::SeqCst);
                        return (
                            StatusCode::UNPROCESSABLE_ENTITY,
                            axum::Json(json!({
                                "code": scarab_workspace_client::DRAIN_STATE_INCOMPLETE_CODE,
                                "detail": "a member sits in another replica's open tail pack"
                            })),
                        )
                            .into_response();
                    }
                    let resp = next.run(req).await;
                    if record && resp.status() == StatusCode::UNPROCESSABLE_ENTITY {
                        count.fetch_add(1, Ordering::SeqCst);
                    }
                    resp
                }
            },
        ));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        Depot {
            base: format!("http://{addr}"),
            blob_gate,
            incomplete,
            refuse_next_record,
            _warm: warm,
            _cold: cold,
            pool,
            db,
        }
    }

    /// The control plane's `browse` client.
    pub(super) fn browse(&self) -> WorkspaceClient {
        let exp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64
            + 3_600;
        WorkspaceClient::new(
            &self.base,
            workspace_token::mint(SECRET, &workspace_token::browse_claims(exp)),
        )
    }

    /// Two days later, two of the Depot's scans for pack objects without a
    /// row. How many objects they deleted.
    pub(super) async fn scan_orphans(&self) -> u64 {
        let cold = S3Storage::local(self._cold.path()).unwrap();
        sqlx::query("UPDATE depot_fence_writes SET written_at = 0")
            .execute(&self.pool)
            .await
            .unwrap();
        for object in cold.list_objects("packs/").await.unwrap() {
            let old = filetime::FileTime::from_unix_time(1_000_000_000, 0);
            filetime::set_file_mtime(self._cold.path().join(&object.key), old).unwrap();
        }
        let (skip, mut pending) = (Default::default(), Default::default());
        let mut deleted = 0;
        for _ in 0..2 {
            deleted += scarab_server::workspaced::reclaim_orphan_packs_once(
                &self.pool,
                &cold,
                &skip,
                &mut pending,
            )
            .await
            .unwrap()
            .0;
        }
        deleted
    }

    pub(super) async fn cleanup(mut self) {
        if let Some(db) = self.db.take() {
            db.cleanup().await;
        }
    }
}

pub(super) struct World {
    pub(super) h: Harness,
    staging: Arc<Staging>,
}

/// The harness with the forge registry (`acme/Web`), the forge, the
/// staging store and a Data Depot at `depot` (`None`: no Depot), and
/// `limits`. wes and val are Members of `acme`.
async fn world_with(
    depot: Option<&str>,
    limits: UploadLimits,
    policies: Option<Arc<InMemoryPolicies>>,
) -> World {
    world_reading(depot, limits, policies, None).await
}

/// [`world_with`], reading a Run's stored files through `reader`.
pub(super) async fn world_reading(
    depot: Option<&str>,
    limits: UploadLimits,
    policies: Option<Arc<InMemoryPolicies>>,
    reader: Option<Arc<dyn Cas>>,
) -> World {
    let registry = registry().await;
    let staging = Arc::new(Staging::default());
    let s = staging.clone();
    let files = depot.map(|url| Arc::new(RunFileDepot::new(url, SECRET.to_vec())));
    let h = harness_with(move |st| {
        let st = st
            .with_forge_connections(registry)
            .with_artifact_store(s)
            .with_upload_limits(limits)
            .with_forge(Arc::new(forge()))
            .with_run_file_depot(files);
        let st = match reader {
            Some(cas) => st.with_workspace_cas(cas),
            None => st,
        };
        match policies {
            Some(p) => st.with_policies(p),
            None => st,
        }
    });
    for who in ["wes", "val"] {
        h.grant(who, Scope::Org("acme".into()), Role::Member).await;
    }
    World { h, staging }
}

async fn world(depot: Option<&str>) -> World {
    world_with(depot, UploadLimits::default(), None).await
}

impl World {
    /// `who` uploads `bytes` as `notes.md`; the Upload's id.
    pub(super) async fn upload(&self, s: &Sess, bytes: &[u8]) -> String {
        let (st, b) = self
            .h
            .send(upload_req(
                &uri("notes.md", ""),
                Auth::Cookie(s),
                Body::from(bytes.to_vec()),
            ))
            .await;
        assert_eq!(st, StatusCode::CREATED, "{b}");
        b["id"].as_str().expect("an id").to_string()
    }

    /// Store an Upload row as given, and `object` as its staged bytes.
    async fn put_row(&self, row: Upload, object: Option<&[u8]>) {
        if let Some(bytes) = object {
            self.staging
                .inner
                .put(&row.object_key, bytes.to_vec())
                .await
                .unwrap();
        }
        self.h
            .db
            .insert_upload(&row, UploadTotals::UNLIMITED)
            .await
            .unwrap();
    }

    pub(super) async fn upload_row(&self, id: &str) -> Upload {
        self.h.db.upload(id).await.unwrap().expect("the Upload row")
    }

    pub(super) async fn runs(&self) -> usize {
        self.h.db.list_runs(100).await.unwrap().len()
    }
}

/// An Upload row of wes's in `acme/Web` holding `bytes`, unexpired.
fn row(id: &str, bytes: &[u8], now: i64) -> Upload {
    Upload {
        id: id.into(),
        org: "acme".into(),
        project: "Web".into(),
        object_key: format!("uploads/{id}"),
        sha256: sha256(bytes),
        size: bytes.len() as u64,
        filename: "notes.md".into(),
        uploader: "wes".into(),
        signed_in_via: SignedInVia::Session,
        api_token_id: None,
        created_at: Timestamp(now),
        expires_at: Timestamp(now + 60 * 60 * 1000),
        claimed_by_run: None,
    }
}

pub(super) fn dispatch_body(pipeline: &str, params: Value) -> Value {
    json!({ "ref": "refs/heads/main", "pipeline": pipeline, "params": params })
}

async fn dispatch(w: &World, s: &Sess, notes: Value) -> (StatusCode, Value) {
    w.h.cookie(
        "POST",
        "/v1/repos/acme/web/dispatch",
        Some(dispatch_body("notes", json!({ "notes": notes }))),
        s,
    )
    .await
}

/// The Run a post-row failure names: "Run `<id>` failed: …".
fn named_run(body: &Value) -> RunId {
    let text = body["message"].as_str().unwrap_or_default();
    let id = text
        .strip_prefix("Run `")
        .and_then(|rest| rest.split('`').next())
        .unwrap_or_else(|| panic!("no Run named in {body}"));
    RunId(id.to_string())
}

/// The reason a Run's creation failed with, from its event log.
pub(super) async fn creation_failure(db: &dyn Db, run: &RunId) -> String {
    db.events(run)
        .await
        .unwrap()
        .into_iter()
        .find_map(|e| match e.kind {
            EventPayload::RunCreationFailed { reason } => Some(reason),
            _ => None,
        })
        .expect("the creation error is on the event log")
}

/// A Run whose creation failed has nothing to run: no Attempt on any Step.
async fn no_attempts(db: &dyn Db, run: &RunId) {
    for step in db.steps_of_run(run).await.unwrap() {
        assert!(step.attempts.is_empty(), "{:?} has an Attempt", step.step);
    }
}

/// The happy path: the Run is created with its file pinned as what it is,
/// one row naming the tree root, a drain record at the Run's own fence,
/// and the root holding the bytes at the declared path, mode 0644 and no
/// mtime. The staging object is gone and the Upload is the Run's. A second
/// Run of the same bytes gets the same root.
/// Kills: a pinned value that carries the request's object or a path; a
/// root not drained under `(run, "param:notes@notes/release.md", "")`; a
/// file at the wrong path or with an mtime (no dedup); a staging object
/// left behind; a claim not recorded.
#[tokio::test]
async fn a_dispatch_stores_the_file_under_the_runs_fence_and_pins_it() {
    let Some(depot) = Depot::start().await else {
        return;
    };
    let w = world(Some(&depot.base)).await;
    let s = w.h.browser_session(scoped("wes")).await;
    let id = w.upload(&s, b"hello").await;

    let (st, b) = dispatch(&w, &s, json!({ "upload": id })).await;
    assert_eq!(st, StatusCode::CREATED, "{b}");
    let run = RunId(b["id"].as_str().unwrap().to_string());

    let params = w.h.db.run_params(&run).await.unwrap();
    assert_eq!(
        params["notes"],
        json!({ "filename": "notes.md", "size": 5, "sha256": sha256(b"hello") })
    );
    let rows = w.h.db.run_file_roots(&run).await.unwrap();
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(rows[0].param, "notes");
    assert_eq!(rows[0].path, "notes/release.md");
    assert_eq!(rows[0].upload_id.as_deref(), Some(id.as_str()));

    let browse = depot.browse();
    let record = browse
        .drain_record(
            &run.0,
            &run_file_fence_step("notes", "notes/release.md"),
            RUN_FILE_FENCE_ATTEMPT,
        )
        .await
        .unwrap()
        .expect("a drain record at the Run's fence");
    assert_eq!(record.root, rows[0].root);
    assert_eq!(record.error, None);

    let top = browse
        .tree_entries(&TreeHash(rows[0].root.clone()))
        .await
        .unwrap();
    assert_eq!(top.len(), 1, "{top:?}");
    assert_eq!(top[0].name, "notes");
    let TreeTarget::Tree(dir) = &top[0].target else {
        panic!("`notes` is not a directory: {top:?}");
    };
    let leaf = browse.tree_entries(dir).await.unwrap();
    assert_eq!(leaf.len(), 1, "{leaf:?}");
    assert_eq!(leaf[0].name, "release.md");
    assert_eq!(leaf[0].mode, Some(0o644));
    assert_eq!(leaf[0].mtime_ms, None);
    let TreeTarget::Blob(blob) = &leaf[0].target else {
        panic!("`release.md` is not a file: {leaf:?}");
    };
    assert_eq!(browse.get_blob(blob).await.unwrap(), b"hello");

    assert!(w
        .staging
        .inner
        .list_objects("uploads/")
        .await
        .unwrap()
        .is_empty());
    assert_eq!(w.upload_row(&id).await.claimed_by_run, Some(run.clone()));

    let again = w.upload(&s, b"hello").await;
    let (st, b) = dispatch(&w, &s, json!({ "upload": again })).await;
    assert_eq!(st, StatusCode::CREATED, "{b}");
    let second = RunId(b["id"].as_str().unwrap().to_string());
    assert_ne!(second, run);
    assert_eq!(
        w.h.db.run_file_roots(&second).await.unwrap()[0].root,
        rows[0].root,
        "the same file at the same path is the same root"
    );
    depot.cleanup().await;
}

/// Every Upload a dispatch may not use is refused before the Run's first
/// row, and the Upload stays unclaimed. Missing, another person's, another
/// Project's, another org's and expired all answer the same 400 but for the
/// id, so it tells nobody whether another person's id exists. Claimed is
/// 409 naming the Run. An id named twice, a file over `max_size` or over
/// the server's cap, and a staged object missing or changed are 400. A
/// `from_run` naming no Run of the Project is 400, and a text value is 400
/// with what to send.
/// Kills: an owner rule missing a column; an oracle (a distinct answer for
/// someone else's id); a size check on the wrong cap; trusting the row's
/// digest without reading the bytes; any refusal that leaves a Run row.
#[tokio::test]
async fn an_upload_the_dispatch_may_not_use_is_refused_before_any_row() {
    let w = world_with(Some(CLOSED), UploadLimits::with_max_bytes(8), None).await;
    let s = w.h.browser_session(scoped("wes")).await;
    let now = w.h.now().await;
    let bytes: &[u8] = b"hello";

    let not_yours = |id: &str, body: &Value| {
        let text = body.as_str().unwrap_or_default().replace(id, "<id>");
        assert_eq!(
            text,
            "invalid launch parameters:\n  - upload `<id>`: no unexpired Upload of yours in this \
             Project"
        );
    };
    let (st, b) = dispatch(&w, &s, json!({ "upload": "no-such-upload" })).await;
    assert_eq!(st, StatusCode::BAD_REQUEST, "{b}");
    not_yours("no-such-upload", &b);

    let others = [
        (
            "val-s",
            Upload {
                uploader: "val".into(),
                ..row("val-s", bytes, now)
            },
        ),
        (
            "other-project",
            Upload {
                project: "Api".into(),
                ..row("other-project", bytes, now)
            },
        ),
        (
            "other-org",
            Upload {
                org: "globex".into(),
                ..row("other-org", bytes, now)
            },
        ),
        (
            "lapsed",
            Upload {
                expires_at: Timestamp(now),
                ..row("lapsed", bytes, now - 10)
            },
        ),
    ];
    for (id, upload) in others {
        w.put_row(upload, Some(bytes)).await;
        let (st, b) = dispatch(&w, &s, json!({ "upload": id })).await;
        assert_eq!(st, StatusCode::BAD_REQUEST, "{id}: {b}");
        not_yours(id, &b);
        assert_eq!(w.upload_row(id).await.claimed_by_run, None, "{id}");
    }

    // Claimed by another Run: only the uploader learns which.
    w.put_row(row("taken", bytes, now), Some(bytes)).await;
    let other = RunId("r-other".into());
    w.h.db
        .begin_run_creation(&other, 2, EVENT_VERSION, Timestamp(now))
        .await
        .unwrap();
    let owner = UploadOwner {
        uploader: "wes".into(),
        org: "acme".into(),
        project: "Web".into(),
    };
    w.h.db
        .claim_uploads(&["taken".to_string()], &other, &owner, Timestamp(now))
        .await
        .unwrap();
    let (st, b) = dispatch(&w, &s, json!({ "upload": "taken" })).await;
    assert_eq!(st, StatusCode::CONFLICT, "{b}");
    assert!(b.as_str().unwrap().contains("Run `r-other`"), "{b}");

    // One Upload for two inputs.
    w.put_row(row("twice", bytes, now), Some(bytes)).await;
    let (st, b) =
        w.h.cookie(
            "POST",
            "/v1/repos/acme/web/dispatch",
            Some(dispatch_body(
                "two",
                json!({ "a": { "upload": "twice" }, "b": { "upload": "twice" } }),
            )),
            &s,
        )
        .await;
    assert_eq!(st, StatusCode::BAD_REQUEST, "{b}");
    assert!(
        b.as_str().unwrap().contains("more than one file input"),
        "{b}"
    );

    // Over the input's `max_size` (4), and over the server's cap (8) when
    // the input names none.
    w.put_row(row("five", bytes, now), Some(bytes)).await;
    let (st, b) =
        w.h.cookie(
            "POST",
            "/v1/repos/acme/web/dispatch",
            Some(dispatch_body(
                "small",
                json!({ "notes": { "upload": "five" } }),
            )),
            &s,
        )
        .await;
    assert_eq!(st, StatusCode::BAD_REQUEST, "{b}");
    assert!(b.as_str().unwrap().contains("more than the 4"), "{b}");
    let big: &[u8] = b"123456789";
    w.put_row(row("big", big, now), Some(big)).await;
    let (st, b) = dispatch(&w, &s, json!({ "upload": "big" })).await;
    assert_eq!(st, StatusCode::BAD_REQUEST, "{b}");
    assert!(b.as_str().unwrap().contains("more than the 8"), "{b}");

    // The staged object: missing, other bytes of the same length, another
    // length.
    for (id, object) in [
        ("no-object", None),
        ("changed", Some(&b"jello"[..])),
        ("resized", Some(&b"hello!"[..])),
    ] {
        w.put_row(row(id, bytes, now), object).await;
        let (st, b) = dispatch(&w, &s, json!({ "upload": id })).await;
        assert_eq!(st, StatusCode::BAD_REQUEST, "{id}: {b}");
        assert!(
            b.as_str()
                .unwrap()
                .contains("the uploaded file does not match its record; upload it again"),
            "{id}: {b}"
        );
    }

    let (st, b) = dispatch(&w, &s, json!({ "from_run": "r1", "param": "notes" })).await;
    assert_eq!(st, StatusCode::BAD_REQUEST, "{b}");
    assert!(
        b.as_str()
            .unwrap()
            .contains("Run `r1` has no file `notes` in this Project that this Run can reuse"),
        "{b}"
    );
    let (st, b) = dispatch(&w, &s, json!("release.md")).await;
    assert_eq!(st, StatusCode::BAD_REQUEST, "{b}");
    assert!(b.as_str().unwrap().contains("/uploads"), "{b}");

    assert!(
        w.h.db
            .list_runs(100)
            .await
            .unwrap()
            .iter()
            .all(|r| r.run == other),
        "no refusal wrote a Run"
    );
    for id in ["five", "big", "no-object", "changed", "resized", "twice"] {
        assert_eq!(w.upload_row(id).await.claimed_by_run, None, "{id}");
    }
}

/// A server with no Data Depot answers 503 before any row, reading nothing.
/// Kills: a dispatch that writes a Run it then cannot give its file.
#[tokio::test]
async fn without_a_depot_a_dispatch_naming_an_upload_is_503_before_any_row() {
    let w = world(None).await;
    let s = w.h.browser_session(scoped("wes")).await;
    let id = w.upload(&s, b"hello").await;
    let (st, b) = dispatch(&w, &s, json!({ "upload": id })).await;
    assert_eq!(st, StatusCode::SERVICE_UNAVAILABLE, "{b}");
    assert_eq!(w.runs().await, 0);
    assert_eq!(w.staging.gets.load(Ordering::SeqCst), 0);
    assert_eq!(w.upload_row(&id).await.claimed_by_run, None);
}

/// An app (an OAuth token) cannot put an Upload into a Run: refused before
/// the Upload is read, and nothing is written.
/// Kills: a dispatch handler that lets an app's token name a person's
/// Upload.
#[tokio::test]
async fn an_app_cannot_name_an_upload() {
    let w = world(Some(CLOSED)).await;
    let s = w.h.browser_session(scoped("wes")).await;
    let id = w.upload(&s, b"hello").await;
    let app = token(&w.h, "wes", "wes-app", PrincipalTokenKind::Oauth, None).await;
    let (st, b) =
        w.h.bearer(
            "POST",
            "/v1/repos/acme/web/dispatch",
            Some(dispatch_body("notes", json!({ "notes": { "upload": id } }))),
            &app,
        )
        .await;
    // An OAuth token does not authenticate on the core routes at all; a
    // Plugin's handle is refused in the handler (plugin/api.rs).
    assert_eq!(st, StatusCode::UNAUTHORIZED, "{b}");
    assert_eq!(w.runs().await, 0);
    assert_eq!(w.staging.gets.load(Ordering::SeqCst), 0);
    assert_eq!(w.upload_row(&id).await.claimed_by_run, None);
}

/// Another Run takes the Upload after this dispatch checked it and before
/// it claims it: 409 `upload_not_claimed` naming this Run, which is Failed with
/// the reason and never ran, has no file row, and the other Run keeps its
/// claim.
/// Kills: a claim that is not a compare-and-set; a Run left Pending or
/// schedulable after a lost claim; a release that frees the winner's claim.
#[tokio::test]
async fn a_claim_lost_after_the_first_row_fails_the_run_and_keeps_the_winners() {
    let w = world(Some(CLOSED)).await;
    let s = w.h.browser_session(scoped("wes")).await;
    let id = w.upload(&s, b"hello").await;

    w.staging.gate.arm();
    let app = w.h.app.clone();
    let req = cookie_req(
        "POST",
        "/v1/repos/acme/web/dispatch",
        Some(dispatch_body("notes", json!({ "notes": { "upload": id } }))),
        &s,
    );
    let pending = tokio::spawn(async move { app.oneshot(req).await.unwrap() });
    w.staging.gate.reached.notified().await;

    let winner = RunId("r-winner".into());
    let now = Timestamp(w.h.now().await);
    w.h.db
        .begin_run_creation(&winner, 2, EVENT_VERSION, now)
        .await
        .unwrap();
    let owner = UploadOwner {
        uploader: "wes".into(),
        org: "acme".into(),
        project: "Web".into(),
    };
    w.h.db
        .claim_uploads(std::slice::from_ref(&id), &winner, &owner, now)
        .await
        .unwrap();
    w.staging.gate.open.notify_one();

    let resp = pending.await.unwrap();
    assert_eq!(resp.status(), StatusCode::CONFLICT);
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let body: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(body["code"], "upload_not_claimed", "{body}");
    let run = named_run(&body);
    assert_ne!(run, winner);
    assert_eq!(
        w.h.db.run_status(&run).await.unwrap(),
        Some(RunStatus::Failed)
    );
    let reason = creation_failure(w.h.db.as_ref(), &run).await;
    assert!(
        reason.starts_with("the file could not be stored; nothing ran"),
        "{reason}"
    );
    no_attempts(w.h.db.as_ref(), &run).await;
    assert!(w.h.db.run_file_roots(&run).await.unwrap().is_empty());
    assert_eq!(w.upload_row(&id).await.claimed_by_run, Some(winner));
}

/// The Data Depot does not answer: 503 `file_not_stored` naming the Run,
/// which is Failed with the reason and never ran, and the Upload is free
/// again. Neither the answer nor the reason names the Depot's address.
/// Kills: a Depot failure that leaves the Run Pending, or the Upload
/// claimed by a Run that will never use it; an internal address leaked to
/// the caller.
#[tokio::test]
async fn a_depot_that_does_not_answer_fails_the_run_and_frees_the_upload() {
    let w = world(Some(CLOSED)).await;
    let s = w.h.browser_session(scoped("wes")).await;
    let id = w.upload(&s, b"hello").await;

    let (st, b) = dispatch(&w, &s, json!({ "upload": id })).await;
    assert_eq!(st, StatusCode::SERVICE_UNAVAILABLE, "{b}");
    assert_eq!(b["code"], "file_not_stored", "{b}");
    let run = named_run(&b);
    assert_eq!(
        w.h.db.run_status(&run).await.unwrap(),
        Some(RunStatus::Failed)
    );
    let reason = creation_failure(w.h.db.as_ref(), &run).await;
    assert_eq!(
        reason,
        "the file could not be stored; nothing ran: the Data Depot did not store the file"
    );
    assert!(!b.to_string().contains("127.0.0.1"), "{b}");
    no_attempts(w.h.db.as_ref(), &run).await;
    assert_eq!(w.upload_row(&id).await.claimed_by_run, None);
}

/// The staged bytes change after the check and before the copy: the store
/// reads them again, finds they no longer match the Upload, and fails the
/// Run; no file row, and the Upload is free again.
/// Kills: a store that copies bytes it did not check against the record.
#[tokio::test]
async fn bytes_changed_after_the_check_fail_the_run_before_the_copy() {
    let w = world(Some(CLOSED)).await;
    let s = w.h.browser_session(scoped("wes")).await;
    let id = w.upload(&s, b"hello").await;

    // The check's read passes; the store's read is held.
    w.staging.gate.arm_after(1);
    let app = w.h.app.clone();
    let req = cookie_req(
        "POST",
        "/v1/repos/acme/web/dispatch",
        Some(dispatch_body("notes", json!({ "notes": { "upload": id } }))),
        &s,
    );
    let pending = tokio::spawn(async move { app.oneshot(req).await.unwrap() });
    w.staging.gate.reached.notified().await;
    w.staging
        .inner
        .put(&format!("uploads/{id}"), b"jello".to_vec())
        .await
        .unwrap();
    w.staging.gate.open.notify_one();

    let resp = pending.await.unwrap();
    assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let body: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(body["code"], "file_not_stored", "{body}");
    let run = named_run(&body);
    assert_eq!(
        w.h.db.run_status(&run).await.unwrap(),
        Some(RunStatus::Failed)
    );
    let reason = creation_failure(w.h.db.as_ref(), &run).await;
    assert!(reason.contains("no longer matches its record"), "{reason}");
    assert!(w.h.db.run_file_roots(&run).await.unwrap().is_empty());
    assert_eq!(w.upload_row(&id).await.claimed_by_run, None);
}

/// A dispatch held at the Depot's blob PUT, after its claim, then the
/// creation sweep past the creation bound: the Run is Failed while its file
/// is being stored. Answers the held request and the Run.
async fn held_in_the_copy(
    w: &World,
    depot: &Depot,
    s: &Sess,
    id: &str,
) -> (tokio::task::JoinHandle<axum::response::Response>, RunId) {
    depot.blob_gate.arm();
    let app = w.h.app.clone();
    let req = cookie_req(
        "POST",
        "/v1/repos/acme/web/dispatch",
        Some(dispatch_body("notes", json!({ "notes": { "upload": id } }))),
        s,
    );
    let pending = tokio::spawn(async move { app.oneshot(req).await.unwrap() });
    depot.blob_gate.reached.notified().await;
    let runs =
        w.h.db
            .unfinished_creations_before(Timestamp(i64::MAX))
            .await
            .unwrap();
    assert_eq!(runs.len(), 1, "the Run's first row is written: {runs:?}");
    let run = runs[0].clone();
    assert_eq!(w.upload_row(id).await.claimed_by_run, Some(run.clone()));

    w.h.clock.advance(UNFINISHED_CREATION_BOUND_MS + 1);
    let exec = FakeExecutor::new();
    let sched = Scheduler::new(
        w.h.db.as_ref(),
        w.h.clock.as_ref() as &dyn Clock,
        &exec,
        "sched",
    );
    sched.sweep_unfinished_creations().await.unwrap();
    assert_eq!(
        w.h.db.run_status(&run).await.unwrap(),
        Some(RunStatus::Failed)
    );
    (pending, run)
}

/// The creation sweep ends the Run while its file is being stored; the
/// creation then finds it ended (`Ok(false)`) and gives the Upload back.
/// Kills: a release that runs only on an error, so a swept Run keeps its
/// Upload.
#[tokio::test]
async fn a_run_the_sweep_ends_during_the_copy_gives_its_upload_back() {
    let Some(depot) = Depot::start().await else {
        return;
    };
    let w = world(Some(&depot.base)).await;
    let s = w.h.browser_session(scoped("wes")).await;
    let id = w.upload(&s, b"hello").await;

    let (pending, run) = held_in_the_copy(&w, &depot, &s, &id).await;
    depot.blob_gate.open.notify_one();
    let resp = pending.await.unwrap();
    assert_ne!(resp.status(), StatusCode::CREATED);
    assert_eq!(
        w.h.db.run_status(&run).await.unwrap(),
        Some(RunStatus::Failed)
    );
    assert_eq!(w.upload_row(&id).await.claimed_by_run, None);
    depot.cleanup().await;
}

/// The server dies between the claim and the copy: the creation sweep
/// fails the Run, the Upload sweep's release arm frees the claim, and the
/// same Upload then makes a Run.
/// Kills: a claim held for good by a Run that crashed while being created.
#[tokio::test]
async fn a_crash_between_claim_and_copy_is_released_by_the_sweeps() {
    let Some(depot) = Depot::start().await else {
        return;
    };
    let w = world(Some(&depot.base)).await;
    let s = w.h.browser_session(scoped("wes")).await;
    let id = w.upload(&s, b"hello").await;

    let (pending, _run) = held_in_the_copy(&w, &depot, &s, &id).await;
    pending.abort();
    let _ = pending.await;

    let store: Arc<dyn ObjectStore> = w.staging.clone();
    let clock: Arc<dyn Clock> = w.h.clock.clone();
    scarab_server::retention::sweep_uploads(w.h.db.as_ref(), &store, &clock, "replica-a")
        .await
        .unwrap();
    assert_eq!(w.upload_row(&id).await.claimed_by_run, None);

    let (st, b) = dispatch(&w, &s, json!({ "upload": id })).await;
    assert_eq!(st, StatusCode::CREATED, "{b}");
    depot.cleanup().await;
}

/// A dispatch of `notes` naming Upload `id`, with an Idempotency key.
fn keyed_dispatch(s: &Sess, id: &str) -> axum::http::Request<Body> {
    let mut req = cookie_req(
        "POST",
        "/v1/repos/acme/web/dispatch",
        Some(dispatch_body("notes", json!({ "notes": { "upload": id } }))),
        s,
    );
    req.headers_mut()
        .insert("idempotency-key", "release-1.4".parse().unwrap());
    req
}

/// The Data Depot does not answer, twice, for one request with its key: each
/// time a Run is tried and fails, and the Upload is free for the next try.
/// Kills: a key held by the Run that failed, so the resend answers with it;
/// a resend refused because the Upload is used.
#[tokio::test]
async fn a_file_not_stored_leaves_the_key_and_the_upload_for_the_resend() {
    let w = world(Some(CLOSED)).await;
    let s = w.h.browser_session(scoped("wes")).await;
    let id = w.upload(&s, b"hello").await;

    let mut tried = Vec::new();
    for _ in 0..2 {
        let (st, b) = w.h.send(keyed_dispatch(&s, &id)).await;
        assert_eq!(st, StatusCode::SERVICE_UNAVAILABLE, "{b}");
        assert_eq!(b["code"], "file_not_stored", "{b}");
        tried.push(named_run(&b));
    }
    assert_ne!(tried[0], tried[1]);
    assert_eq!(w.upload_row(&id).await.claimed_by_run, None);
}

/// The same request twice at once, held while it reads its Upload until the
/// other one has started the Run and claimed the Upload. Kills: "the Upload is
/// used by another Run" answered to a person whose own request used it.
#[tokio::test]
async fn the_loser_of_two_keyed_dispatches_of_one_upload_gets_the_winners_run() {
    let Some(depot) = Depot::start().await else {
        return;
    };
    // Room for both at once: by default a person has one file dispatch at a time.
    let limits = UploadLimits {
        per_person: 2,
        ..Default::default()
    };
    let w = world_with(Some(&depot.base), limits, None).await;
    let s = w.h.browser_session(scoped("wes")).await;
    let id = w.upload(&s, b"hello").await;

    w.staging.gate.arm();
    let (app, req) = (w.h.app.clone(), keyed_dispatch(&s, &id));
    let pending = tokio::spawn(async move { app.oneshot(req).await.unwrap() });
    w.staging.gate.reached.notified().await;
    let (st, won) = w.h.send(keyed_dispatch(&s, &id)).await;
    assert_eq!(st, StatusCode::CREATED, "{won}");
    w.staging.gate.open.notify_one();

    let resp = pending.await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let lost: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(lost["id"], won["id"]);
    assert_eq!(lost["already_started"], true);
    assert_eq!(w.runs().await, 1);
    depot.cleanup().await;
}

/// `RunFileDepot::store` twice under one fence answers the same root (the
/// second POST finds the record standing), and a store through a second
/// replica succeeds while the same bytes sit in the first replica's open
/// tail pack.
/// Kills: a second store of a fence read as a failure; a store that cannot
/// finish on a multi-replica Depot.
#[tokio::test(flavor = "multi_thread")]
async fn a_store_is_idempotent_per_fence_and_works_across_replicas() {
    let Some(a) = Depot::start().await else {
        return;
    };
    let files = RunFileDepot::new(&a.base, SECRET.to_vec());
    let first = files
        .store("r1", "notes", "notes/release.md", b"hello")
        .await
        .unwrap();
    let again = files
        .store("r1", "notes", "notes/release.md", b"hello")
        .await
        .unwrap();
    assert_eq!(first, again);

    let lingering = a.replica(Some(std::time::Duration::from_secs(2))).await;
    let b = a.replica(Some(std::time::Duration::from_secs(2))).await;
    let exp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64
        + 3_600;
    let writer = WorkspaceClient::new(
        &lingering.base,
        workspace_token::mint(
            SECRET,
            &workspace_token::step_claims(
                workspace_token::Fence {
                    run: "r2".into(),
                    step: "build".into(),
                    attempt: "a1".into(),
                },
                exp,
                Vec::new(),
            ),
        ),
    );
    writer.put_blob(b"shared bytes").await.unwrap();
    // Replica b answers the first record as it does while a member is still
    // in another replica's tail pack; the store retries and succeeds.
    b.refuse_next_record.store(true, Ordering::SeqCst);
    let through_b = RunFileDepot::new(&b.base, SECRET.to_vec())
        .store("r3", "notes", "notes/release.md", b"shared bytes")
        .await
        .unwrap();
    let record = b
        .browse()
        .drain_record(
            "r3",
            &run_file_fence_step("notes", "notes/release.md"),
            RUN_FILE_FENCE_ATTEMPT,
        )
        .await
        .unwrap()
        .expect("the record");
    assert_eq!(record.root, through_b.0);
    assert!(
        b.incomplete.load(Ordering::SeqCst) >= 1,
        "replica b answered drain_state_incomplete and the store retried"
    );
    assert!(!b.refuse_next_record.load(Ordering::SeqCst));
    a.cleanup().await;
}

/// A dispatch's `when:` and concurrency group read a file input as its
/// declared path: the Step whose `when:` compares it to the path is kept,
/// the other is skipped, and the group is stored with the path in it.
/// Kills: a Run created with the pinned object (or nothing) in `when:` and
/// the concurrency key.
#[tokio::test]
async fn when_and_the_concurrency_group_read_a_file_input_as_its_path() {
    let Some(depot) = Depot::start().await else {
        return;
    };
    let w = world(Some(&depot.base)).await;
    let s = w.h.browser_session(scoped("wes")).await;
    let id = w.upload(&s, b"hello").await;

    let (st, b) =
        w.h.cookie(
            "POST",
            "/v1/repos/acme/web/dispatch",
            Some(dispatch_body("when", json!({ "notes": { "upload": id } }))),
            &s,
        )
        .await;
    assert_eq!(st, StatusCode::CREATED, "{b}");
    let run = RunId(b["id"].as_str().unwrap().to_string());
    let steps = w.h.db.steps_of_run(&run).await.unwrap();
    let status = |id: &str| steps.iter().find(|s| s.step.0 == id).unwrap().status;
    assert_ne!(status("kept"), scarab_engine::StepStatus::Skipped);
    assert_eq!(status("off"), scarab_engine::StepStatus::Skipped);
    let (group, _) =
        w.h.db
            .run_concurrency(&run)
            .await
            .unwrap()
            .expect("a concurrency group");
    assert!(group.ends_with(":g-notes/release.md"), "{group}");
    depot.cleanup().await;
}

/// A `run.create` Policy reads `file_inputs` and denies the Run before any
/// row; the Upload stays unclaimed.
/// Kills: Policies consulted without the files, or after the claim.
#[tokio::test]
async fn a_policy_on_file_inputs_denies_before_any_row() {
    let policies = Arc::new(InMemoryPolicies::new());
    policies
        .create(&NewPolicy {
            id: "no-big-files".into(),
            scope: PolicyScope::Org { org: "acme".into() },
            body: Policy::from_json(json!({
                "name": "no-big-files",
                "checkpoint": "run.create",
                "mode": "enforce",
                "rules": [{
                    "when": "file_inputs.exists(f, f.size > 1u)",
                    "effect": "deny",
                    "message": "no files over one byte"
                }]
            }))
            .expect("a valid Policy"),
            author: "admin".into(),
            reason: "test".into(),
            at: 1,
            source: None,
            step_up_ref: None,
        })
        .await
        .unwrap();
    let w = world_with(Some(CLOSED), UploadLimits::default(), Some(policies)).await;
    let s = w.h.browser_session(scoped("wes")).await;
    let id = w.upload(&s, b"hello").await;

    let (st, b) = dispatch(&w, &s, json!({ "upload": id })).await;
    assert_eq!(st, StatusCode::FORBIDDEN, "{b}");
    assert!(b.to_string().contains("no files over one byte"), "{b}");
    assert_eq!(w.runs().await, 0);
    assert_eq!(w.upload_row(&id).await.claimed_by_run, None);
}

/// A file a library Step places at its own path is stored once more, under
/// its own fence: two rows for the one input, each root holding the bytes
/// at its own path and nothing else. The Run page lists the input once, at
/// the Pipeline's path, and the download serves it.
/// Kills: a store that drains one path only (the library Step fails at
/// launch); a root holding both paths (the library Step sees the
/// Pipeline's path); one `file_params` entry per row.
#[tokio::test]
async fn a_library_placement_is_stored_under_its_own_fence() {
    let Some(depot) = Depot::start().await else {
        return;
    };
    let browse = depot.browse();
    let w = world_reading(
        Some(&depot.base),
        UploadLimits::default(),
        None,
        Some(Arc::new(depot.browse()) as Arc<dyn Cas>),
    )
    .await;
    let s = w.h.browser_session(scoped("wes")).await;
    let id = w.upload(&s, b"hello").await;

    let (st, b) =
        w.h.cookie(
            "POST",
            "/v1/repos/acme/web/dispatch",
            Some(dispatch_body(
                "placed",
                json!({ "notes": { "upload": id } }),
            )),
            &s,
        )
        .await;
    assert_eq!(st, StatusCode::CREATED, "{b}");
    let run = RunId(b["id"].as_str().unwrap().to_string());

    let rows = w.h.db.run_file_roots(&run).await.unwrap();
    let placed: Vec<(&str, &str)> = rows
        .iter()
        .map(|r| (r.param.as_str(), r.path.as_str()))
        .collect();
    assert_eq!(
        placed,
        [("notes", "docs/in.md"), ("notes", "notes/release.md")]
    );
    assert_ne!(rows[0].root, rows[1].root, "each path is its own root");
    for row in &rows {
        assert_eq!(row.upload_id.as_deref(), Some(id.as_str()));
        let record = browse
            .drain_record(
                &run.0,
                &run_file_fence_step("notes", &row.path),
                RUN_FILE_FENCE_ATTEMPT,
            )
            .await
            .unwrap()
            .unwrap_or_else(|| panic!("no drain record at the fence of `{}`", row.path));
        assert_eq!(record.root, row.root);
        // Walk the root: one entry per level, down to the file.
        let mut tree = TreeHash(row.root.clone());
        let segments: Vec<&str> = row.path.split('/').collect();
        for (i, segment) in segments.iter().enumerate() {
            let entries = browse.tree_entries(&tree).await.unwrap();
            assert_eq!(entries.len(), 1, "{}: {entries:?}", row.path);
            assert_eq!(entries[0].name, *segment);
            match &entries[0].target {
                TreeTarget::Tree(next) if i + 1 < segments.len() => tree = next.clone(),
                TreeTarget::Blob(blob) if i + 1 == segments.len() => {
                    assert_eq!(browse.get_blob(blob).await.unwrap(), b"hello");
                }
                other => panic!("{}: unexpected {other:?} at `{segment}`", row.path),
            }
        }
    }

    let (st, status) =
        w.h.cookie("GET", &format!("/v1/runs/{}", run.0), None, &s)
            .await;
    assert_eq!(st, StatusCode::OK, "{status}");
    let files = status["file_params"].as_array().expect("file_params");
    assert_eq!(files.len(), 1, "{files:?}");
    assert_eq!(files[0]["name"], "notes");
    assert_eq!(files[0]["path"], "notes/release.md");
    assert_eq!(files[0]["filename"], "notes.md");
    assert_eq!(files[0]["size"], 5);
    assert_eq!(files[0]["sha256"], sha256(b"hello"));
    assert_eq!(files[0]["uploader"], "wes");
    assert!(files[0].get("from_run").is_none(), "{files:?}");

    let resp =
        w.h.app
            .clone()
            .oneshot(cookie_req(
                "GET",
                &format!("/v1/runs/{}/params/notes/file", run.0),
                None,
                &s,
            ))
            .await
            .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    assert_eq!(&bytes[..], b"hello");
    depot.cleanup().await;
}
