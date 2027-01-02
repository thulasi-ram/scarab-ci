//! A dispatch that reuses an earlier Run's file, `{"from_run": "<run id>",
//! "param": "<input>"}` (ADR 0096 §7), through the real router and guard:
//! what is refused before the Run's first row, the bytes read again before
//! the copy, the new Run's own copy under its own fence, where the file
//! came from, and that the copy outlives its source Run's fences.
//!
//! The refusals read the source Run's file through an in-memory CAS tier
//! and point the server at a closed Depot port, and need no Postgres. The
//! reuse that stores a file runs against the real Depot (`Depot::start`).

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use async_trait::async_trait;
use axum::http::StatusCode;
use serde_json::{json, Value};
use tower::ServiceExt;

use scarab_engine::ports::{RunFileRoot, SignedInVia, Upload, UploadTotals};
use scarab_engine::stores::*;
use scarab_engine::{RunFileKind, RunId, RunPipelineSource, Timestamp};
use scarab_identity::PrincipalTokenKind;
use scarab_policy::policy::Policy;
use scarab_policy::store::{NewPolicy, PolicyScope, PolicyStore};
use scarab_server::depot_expiry::{
    expire_committed_fences_once, ExpiryPass, ExpiryTtls, RetentionRegistry,
};
use scarab_server::state::UploadLimits;
use scarab_storage::{BlobHash, Cas, Snapshot, StorageError, TreeEntry, TreeHash, TreeTarget};
use scarab_testkit::InMemoryPolicies;
use scarab_workspace_client::{run_file_fence_step, RUN_FILE_FENCE_ATTEMPT};

use super::dispatch::{
    creation_failure, dispatch_body, sha256, world_reading, Depot, World, CLOSED,
};
use super::download::MemTier;
use super::token;
use crate::step_up_harness::*;

/// Where the Pipelines `notes` and `small` put their file input `notes`.
const PATH: &str = "notes/release.md";
/// The Pipeline file of `notes`.
const NOTES_FILE: &str = ".scarab/notes.yaml";

/// `{filename, size, sha256}` of `bytes`, as a dispatch pins it.
fn pinned(bytes: &[u8]) -> Value {
    json!({ "filename": "notes.md", "size": bytes.len(), "sha256": sha256(bytes) })
}

/// `bytes` at [`PATH`] as a one-file tree in `cas`; its root.
async fn put_file(cas: &dyn Cas, bytes: &[u8]) -> TreeHash {
    let blob = cas.put_blob(bytes).await.unwrap();
    let notes = cas
        .put_tree(vec![TreeEntry::new("release.md", TreeTarget::Blob(blob))])
        .await
        .unwrap();
    cas.put_tree(vec![TreeEntry::new("notes", TreeTarget::Tree(notes))])
        .await
        .unwrap()
}

/// A Run `id` of `org`/`project` created from `pipeline`, declaring the
/// file input `notes` at [`PATH`] and the string input `env`, with `notes`
/// pinned to `pin`. With `stored`, those bytes are in `cas`, and the root
/// row and the Upload `up-<id>` it came from (wes's) are written, as a
/// dispatch leaves them.
#[allow(clippy::too_many_arguments)] // one seeded Run's facts
async fn seed(
    w: &World,
    cas: &dyn Cas,
    id: &str,
    org: &str,
    project: &str,
    pipeline: &str,
    pin: &[u8],
    stored: Option<&[u8]>,
) -> RunId {
    seed_run(w, cas, id, org, project, pipeline, pin, stored, false).await
}

/// [`seed`], with the Run's creation begun and never finished when
/// `creating`: a Run still being written, or one whose creation failed.
#[allow(clippy::too_many_arguments)] // one seeded Run's facts
async fn seed_run(
    w: &World,
    cas: &dyn Cas,
    id: &str,
    org: &str,
    project: &str,
    pipeline: &str,
    pin: &[u8],
    stored: Option<&[u8]>,
    creating: bool,
) -> RunId {
    let db = &w.h.db;
    let run = RunId(id.into());
    if creating {
        db.begin_run_creation(&run, 1, 1, Timestamp(1))
            .await
            .unwrap();
    } else {
        db.create_run(&run, 1, 1, Timestamp(1)).await.unwrap();
    }
    db.set_run_tenant(&run, org, project).await.unwrap();
    db.store_run_ir(
        &run,
        &json!({
            "ir_version": 1,
            "interface": {"inputs": [
                {"name": "notes", "type": "file", "required": true, "path": PATH},
                {"name": "env", "type": "string", "required": true},
            ]},
            "steps": [],
        }),
    )
    .await
    .unwrap();
    db.set_run_pipeline_source(
        &run,
        &RunPipelineSource {
            path: pipeline.into(),
            source: String::new(),
            sha: None,
        },
    )
    .await
    .unwrap();
    let params: BTreeMap<String, Value> = [
        ("notes".to_string(), pinned(pin)),
        ("env".to_string(), json!("prod")),
    ]
    .into();
    db.set_run_params(&run, &params).await.unwrap();
    if let Some(bytes) = stored {
        let root = put_file(cas, bytes).await;
        let upload = format!("up-{id}");
        db.insert_upload(
            &Upload {
                id: upload.clone(),
                org: org.into(),
                project: project.into(),
                object_key: format!("uploads/{upload}"),
                sha256: sha256(bytes),
                size: bytes.len() as u64,
                filename: "notes.md".into(),
                uploader: "wes".into(),
                signed_in_via: SignedInVia::Session,
                api_token_id: None,
                created_at: Timestamp(1),
                expires_at: Timestamp(2),
                claimed_by_run: None,
            },
            UploadTotals::UNLIMITED,
        )
        .await
        .unwrap();
        db.insert_run_file_roots(
            &run,
            &[RunFileRoot {
                param: "notes".into(),
                path: PATH.into(),
                root: root.0,
                upload_id: Some(upload),
                from_run: None,
            }],
            Timestamp(1),
        )
        .await
        .unwrap();
    }
    run
}

/// The Depot still has the file of a Run whose uploaded files an admin has had
/// deleted, and no Run takes it. One whose logs alone were deleted still gives its
/// file. Kills: a reuse that asks only whether the bytes are there, which stores the
/// file again for another 14 days; one that refuses for any deletion.
#[tokio::test]
async fn a_file_an_admin_deleted_is_not_reused() {
    let tier = Arc::new(MemTier::default());
    let cas = tier.clone() as Arc<dyn Cas>;
    let w = world_reading(Some(CLOSED), UploadLimits::default(), None, Some(cas)).await;
    let s = w.h.browser_session(scoped("wes")).await;
    for (id, kinds) in [
        ("deleted", RunFileKind::ALL.as_slice()),
        ("logs-only", &[RunFileKind::Logs]),
    ] {
        let bytes: &[u8] = b"hello";
        let (cas, stored) = (tier.as_ref(), Some(bytes));
        let run = seed(&w, cas, id, "acme", "Web", NOTES_FILE, bytes, stored).await;
        w.h.db.delete_run_files(&run, kinds);
    }
    let runs = w.runs().await;
    let (st, b) = dispatch_as(&w, &s, "notes", reuse("deleted", "notes")).await;
    assert_eq!(st, StatusCode::GONE, "{b}");
    assert!(b.to_string().contains("an admin deleted"), "{b}");
    assert_eq!(w.runs().await, runs, "no Run was written");
    let (st, b) = dispatch_as(&w, &s, "notes", reuse("logs-only", "notes")).await;
    assert_ne!(st, StatusCode::GONE, "{b}");
}

/// Dispatch `pipeline` as the session's person, its `notes` set to `notes`.
async fn dispatch_as(w: &World, s: &Sess, pipeline: &str, notes: Value) -> (StatusCode, Value) {
    w.h.cookie(
        "POST",
        "/v1/repos/acme/web/dispatch",
        Some(dispatch_body(pipeline, json!({ "notes": notes }))),
        s,
    )
    .await
}

fn reuse(run: &str, param: &str) -> Value {
    json!({ "from_run": run, "param": param })
}

/// The text of a 400 for one file refusal.
fn invalid(text: &str) -> String {
    format!("invalid launch parameters:\n  - {text}")
}

/// Every reuse the dispatch may not make is refused before the Run's first
/// row. A Run that is unknown, in another Project, in another org, or has
/// no stored file of that name, or whose Upload row is gone (so a Policy
/// would read no uploader), or whose creation never finished, gets the same text but for the id and the
/// name, so it tells nothing about other Projects; a Run of this Project
/// spelled in another case is this Project's. A file too large for the
/// input, one whose bytes are not the source Run's record, one the store
/// no longer holds, and a malformed value are 400; a store that does not
/// answer is 503, never "expired"; a token without `run.read` is 403.
/// Kills: a tenant compare on the org only, or not canonical; a distinct
/// answer for another Project (an oracle); a CAS outage reported as
/// "expired; upload again"; the size checked against the source input's
/// limit; the pin trusted without reading the bytes; a value with both
/// `upload` and `from_run` accepted; a reuse by a token that may not read
/// Runs; any refusal that writes a Run.
#[tokio::test]
async fn a_reuse_the_dispatch_may_not_make_is_refused_before_any_row() {
    let tier = Arc::new(MemTier::default());
    let w = world_reading(
        Some(CLOSED),
        UploadLimits::default(),
        None,
        Some(tier.clone() as Arc<dyn Cas>),
    )
    .await;
    let s = w.h.browser_session(scoped("wes")).await;
    let cas: &dyn Cas = tier.as_ref();
    let hello: &[u8] = b"hello";
    seed(
        &w,
        cas,
        "src",
        "acme",
        "Web",
        NOTES_FILE,
        hello,
        Some(hello),
    )
    .await;
    seed(
        &w,
        cas,
        "spelled",
        "ACME",
        "web",
        NOTES_FILE,
        hello,
        Some(hello),
    )
    .await;
    seed(
        &w,
        cas,
        "api-run",
        "acme",
        "Api",
        NOTES_FILE,
        hello,
        Some(hello),
    )
    .await;
    seed(
        &w,
        cas,
        "globex-run",
        "globex",
        "Web",
        NOTES_FILE,
        hello,
        Some(hello),
    )
    .await;
    seed(&w, cas, "unstored", "acme", "Web", NOTES_FILE, hello, None).await;
    seed(
        &w,
        cas,
        "other-pin",
        "acme",
        "Web",
        NOTES_FILE,
        b"jello",
        Some(hello),
    )
    .await;
    // A source whose Upload row is gone: its creation failed after the copy
    // and the sweep took the released Upload.
    seed(
        &w,
        cas,
        "upload-gone",
        "acme",
        "Web",
        NOTES_FILE,
        hello,
        Some(hello),
    )
    .await;
    w.h.db.forget_upload("up-upload-gone").await.unwrap();
    // A source whose creation never finished: its file rows and Upload are
    // written, its claim released (flow audit 0.24.0 L4).
    seed_run(
        &w,
        cas,
        "creating",
        "acme",
        "Web",
        NOTES_FILE,
        hello,
        Some(hello),
        true,
    )
    .await;
    let runs = w.runs().await;

    for (run, param) in [
        ("no-such-run", "notes"),
        ("api-run", "notes"),
        ("globex-run", "notes"),
        ("src", "env"),
        ("src", "nope"),
        ("unstored", "notes"),
        ("upload-gone", "notes"),
        ("creating", "notes"),
    ] {
        let (st, b) = dispatch_as(&w, &s, "notes", reuse(run, param)).await;
        assert_eq!(st, StatusCode::BAD_REQUEST, "{run} {param}: {b}");
        assert_eq!(
            b.as_str().unwrap_or_default(),
            invalid(&format!(
                "`notes`: Run `{run}` has no file `{param}` in this Project that this Run can \
                 reuse"
            )),
            "{run} {param}"
        );
    }

    let (st, b) = dispatch_as(&w, &s, "small", reuse("src", "notes")).await;
    assert_eq!(st, StatusCode::BAD_REQUEST, "{b}");
    assert_eq!(
        b.as_str().unwrap_or_default(),
        invalid("`notes`: the file of Run `src` is 5 bytes, more than the 4 this input takes")
    );

    let (st, b) = dispatch_as(&w, &s, "notes", reuse("other-pin", "notes")).await;
    assert_eq!(st, StatusCode::BAD_REQUEST, "{b}");
    assert_eq!(
        b.as_str().unwrap_or_default(),
        invalid(
            "`notes`: the file of Run `other-pin` does not match its record; upload the file again"
        )
    );

    for value in [
        json!({ "upload": "u1", "from_run": "src", "param": "notes" }),
        json!({ "from_run": "src" }),
    ] {
        let (st, b) = dispatch_as(&w, &s, "notes", value.clone()).await;
        assert_eq!(st, StatusCode::BAD_REQUEST, "{value}: {b}");
        assert!(
            b.as_str()
                .unwrap_or_default()
                .contains("a file input takes `{\"upload\": \"<id>\"}` or `{\"from_run\""),
            "{value}: {b}"
        );
    }

    // A token that may dispatch but not read Runs.
    let no_read = token(
        &w.h,
        "wes",
        "dispatch-only",
        PrincipalTokenKind::Issued,
        Some(&["repo.dispatch"]),
    )
    .await;
    let body = dispatch_body("notes", json!({ "notes": reuse("src", "notes") }));
    let (st, b) =
        w.h.bearer(
            "POST",
            "/v1/repos/acme/web/dispatch",
            Some(body.clone()),
            &no_read,
        )
        .await;
    assert_eq!(st, StatusCode::FORBIDDEN, "{b}");
    assert_eq!(
        b.as_str().unwrap_or_default(),
        "`notes`: this token or Plugin call may not read Runs (`run.read`), so it cannot reuse a Run's file"
    );

    // The store no longer holds the file: expired, for this Project's Run
    // however its tenant is spelled, and for a token that may read Runs
    // (`run.read`, without `run.files.read`: reuse does not need the
    // download's operation).
    tier.forget_all();
    let expired = |run: &str| {
        invalid(&format!(
            "`notes`: the file of Run `{run}` has expired; upload the file again"
        ))
    };
    for run in ["src", "spelled"] {
        let (st, b) = dispatch_as(&w, &s, "notes", reuse(run, "notes")).await;
        assert_eq!(st, StatusCode::BAD_REQUEST, "{run}: {b}");
        assert_eq!(b.as_str().unwrap_or_default(), expired(run));
    }
    let reads = token(
        &w.h,
        "wes",
        "dispatch-and-read",
        PrincipalTokenKind::Issued,
        Some(&["repo.dispatch", "run.read"]),
    )
    .await;
    let (st, b) =
        w.h.bearer("POST", "/v1/repos/acme/web/dispatch", Some(body), &reads)
            .await;
    assert_eq!(st, StatusCode::BAD_REQUEST, "{b}");
    assert_eq!(b.as_str().unwrap_or_default(), expired("src"));

    // The store does not answer: 503, never "expired".
    tier.go_down("the Data Depot is restarting");
    let (st, b) = dispatch_as(&w, &s, "notes", reuse("src", "notes")).await;
    assert_eq!(st, StatusCode::SERVICE_UNAVAILABLE, "{b}");
    assert_eq!(
        b.as_str().unwrap_or_default(),
        "could not read the file of Run `src` now; try again later"
    );

    assert_eq!(w.runs().await, runs, "no refusal wrote a Run");
}

/// A CAS that serves its blobs once: every blob read after the first
/// answers NotFound, as a file whose fences expired between the check and
/// the copy.
struct ServedOnce {
    inner: MemTier,
    blob_reads: AtomicUsize,
}

#[async_trait]
impl Cas for ServedOnce {
    async fn put_blob(&self, data: &[u8]) -> Result<BlobHash, StorageError> {
        self.inner.put_blob(data).await
    }
    async fn get_blob(&self, hash: &BlobHash) -> Result<Vec<u8>, StorageError> {
        if self.blob_reads.fetch_add(1, Ordering::SeqCst) > 0 {
            return Err(StorageError::NotFound);
        }
        self.inner.get_blob(hash).await
    }
    async fn put_tree(&self, entries: Vec<TreeEntry>) -> Result<TreeHash, StorageError> {
        self.inner.put_tree(entries).await
    }
    async fn tree_entries(&self, hash: &TreeHash) -> Result<Vec<TreeEntry>, StorageError> {
        self.inner.tree_entries(hash).await
    }
    async fn materialize(&self, _tree: &TreeHash, _path: &str) -> Result<(), StorageError> {
        unreachable!("a reuse only reads")
    }
    async fn ingest(&self, _path: &str) -> Result<Snapshot, StorageError> {
        unreachable!("a reuse only reads")
    }
}

/// The copy reads the source Run's file again and checks it again: a file
/// gone after the check fails the Run before any byte reaches the Depot,
/// and no row names it.
/// Kills: a store that copies the bytes the check read without reading
/// them again, or stores whatever the second read gave (a check-then-use
/// gap).
#[tokio::test]
async fn a_reused_file_that_changes_after_the_check_fails_the_run_before_the_copy() {
    let cas = Arc::new(ServedOnce {
        inner: MemTier::default(),
        blob_reads: AtomicUsize::new(0),
    });
    let w = world_reading(
        Some(CLOSED),
        UploadLimits::default(),
        None,
        Some(cas.clone() as Arc<dyn Cas>),
    )
    .await;
    let s = w.h.browser_session(scoped("wes")).await;
    let hello: &[u8] = b"hello";
    seed(
        &w,
        cas.as_ref(),
        "src",
        "acme",
        "Web",
        NOTES_FILE,
        hello,
        Some(hello),
    )
    .await;

    let (st, b) = dispatch_as(&w, &s, "notes", reuse("src", "notes")).await;
    assert_eq!(st, StatusCode::SERVICE_UNAVAILABLE, "{b}");
    assert_eq!(b["code"], "file_not_stored", "{b}");
    let text = b["message"].as_str().unwrap_or_default();
    let run = RunId(
        text.strip_prefix("Run `")
            .and_then(|rest| rest.split('`').next())
            .unwrap_or_else(|| panic!("no Run named in {b}"))
            .to_string(),
    );
    // The closed Depot was never asked: its failure has another text.
    assert!(
        text.ends_with("could not read the file of Run `src`"),
        "{b}"
    );
    assert!(creation_failure(w.h.db.as_ref(), &run)
        .await
        .contains("could not read the file of Run `src`"));
    assert!(w.h.db.run_file_roots(&run).await.unwrap().is_empty());
}

/// A Policy reads that a file is reused (`from_run`) and denies it before
/// any row; the same Policy lets an uploaded file through.
/// Kills: Policy facts built for Uploads only, or with `from_run` unset.
#[tokio::test]
async fn a_policy_sees_that_a_file_is_reused() {
    let policies = Arc::new(InMemoryPolicies::new());
    policies
        .create(&NewPolicy {
            id: "no-reuse".into(),
            scope: PolicyScope::Org { org: "acme".into() },
            body: Policy::from_json(json!({
                "name": "no-reuse",
                "checkpoint": "run.create",
                "mode": "enforce",
                "rules": [{
                    "when": "file_inputs.exists(f, has(f.from_run))",
                    "effect": "deny",
                    "message": "upload the file again"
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
    let tier = Arc::new(MemTier::default());
    let w = world_reading(
        Some(CLOSED),
        UploadLimits::default(),
        Some(policies),
        Some(tier.clone() as Arc<dyn Cas>),
    )
    .await;
    let s = w.h.browser_session(scoped("wes")).await;
    let hello: &[u8] = b"hello";
    seed(
        &w,
        tier.as_ref(),
        "src",
        "acme",
        "Web",
        NOTES_FILE,
        hello,
        Some(hello),
    )
    .await;
    let runs = w.runs().await;

    let (st, b) = dispatch_as(&w, &s, "notes", reuse("src", "notes")).await;
    assert_eq!(st, StatusCode::FORBIDDEN, "{b}");
    assert!(b.to_string().contains("upload the file again"), "{b}");
    assert_eq!(w.runs().await, runs);

    // An Upload passes the Policy, and fails only at the closed Depot.
    let id = w.upload(&s, hello).await;
    let (st, b) = dispatch_as(&w, &s, "notes", json!({ "upload": id })).await;
    assert_eq!(st, StatusCode::SERVICE_UNAVAILABLE, "{b}");
    assert_eq!(b["code"], "file_not_stored", "{b}");
}

/// Three Runs over the real Depot: wes uploads `hello` for A; val reuses
/// A's file for B, then B's for C.
struct Chain {
    w: World,
    upload: String,
    a: RunId,
    b: RunId,
    c: RunId,
}

async fn chain(depot: &Depot) -> Chain {
    let w = world_reading(
        Some(&depot.base),
        UploadLimits::default(),
        None,
        Some(Arc::new(depot.browse()) as Arc<dyn Cas>),
    )
    .await;
    let wes = w.h.browser_session(scoped("wes")).await;
    let val = w.h.browser_session(scoped("val")).await;
    let upload = w.upload(&wes, b"hello").await;
    let created = |(st, b): (StatusCode, Value)| {
        assert_eq!(st, StatusCode::CREATED, "{b}");
        RunId(b["id"].as_str().unwrap().to_string())
    };
    let a = created(dispatch_as(&w, &wes, "notes", json!({ "upload": upload })).await);
    let b = created(dispatch_as(&w, &val, "notes", reuse(&a.0, "notes")).await);
    let c = created(dispatch_as(&w, &val, "notes", reuse(&b.0, "notes")).await);
    Chain { w, upload, a, b, c }
}

/// The one row of `run`'s file.
async fn row_of(w: &World, run: &RunId) -> RunFileRoot {
    let rows = w.h.db.run_file_roots(run).await.unwrap();
    assert_eq!(rows.len(), 1, "{rows:?}");
    rows.into_iter().next().unwrap()
}

/// A reused file is stored again under the new Run's own fence: the same
/// root, the original Upload, and the Run it came from. The Run records
/// that Run, and its page names it with its number and the person who
/// uploaded the file first. The Upload stays the first Run's.
/// Kills: a store that claims the copied-forward Upload (B fails with
/// `upload_not_claimed`); the dispatcher recorded as the uploader;
/// `from_run` naming the first Run instead of the direct source; C's file
/// placed under B's fence.
#[tokio::test]
async fn a_reused_file_is_stored_under_the_new_runs_fence_and_records_its_origin() {
    let Some(depot) = Depot::start().await else {
        return;
    };
    let Chain { w, upload, a, b, c } = chain(&depot).await;

    let params = w.h.db.run_params(&c).await.unwrap();
    assert_eq!(
        params["notes"],
        json!({ "filename": "notes.md", "size": 5, "sha256": sha256(b"hello"), "from_run": b.0 })
    );
    let (row_a, row_c) = (row_of(&w, &a).await, row_of(&w, &c).await);
    assert_eq!(row_c.from_run.as_ref(), Some(&b));
    assert_eq!(row_c.upload_id.as_deref(), Some(upload.as_str()));
    assert_eq!(row_c.root, row_a.root, "the same file at the same path");
    let record = depot
        .browse()
        .drain_record(
            &c.0,
            &run_file_fence_step("notes", PATH),
            RUN_FILE_FENCE_ATTEMPT,
        )
        .await
        .unwrap()
        .expect("a drain record at C's own fence");
    assert_eq!(record.root, row_c.root);

    let s = w.h.browser_session(scoped("wes")).await;
    let (st, status) =
        w.h.cookie("GET", &format!("/v1/runs/{}", c.0), None, &s)
            .await;
    assert_eq!(st, StatusCode::OK, "{status}");
    let file = &status["file_params"][0];
    assert_eq!(file["uploader"], "wes");
    assert_eq!(file["from_run"]["id"], b.0.as_str());
    let number = w.h.db.run_number(&b).await.unwrap();
    assert_eq!(
        file["from_run"].get("number").and_then(Value::as_i64),
        number
    );
    assert_eq!(w.upload_row(&upload).await.claimed_by_run, Some(a));
    depot.cleanup().await;
}

/// Insert the `runs` row the Depot's expiry pass reads for `run`: its
/// status, last changed `age_secs` ago. The records its drains left are aged
/// with it: a pass looks only at records posted before the shortest TTL. Call
/// it after the drain.
async fn expiry_run(pool: &sqlx::PgPool, run: &RunId, status: &str, age_secs: i64) {
    let updated_ms = (std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64
        - age_secs)
        * 1000;
    sqlx::query(
        "INSERT INTO runs (id, status, ir_version, event_schema_version, created_at, updated_at) \
         VALUES ($1, $2, 2, 1, $3, $3)",
    )
    .bind(&run.0)
    .bind(status)
    .bind(updated_ms)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query("UPDATE depot_drain_records SET posted_at = LEAST(posted_at, $2) WHERE run = $1")
        .bind(&run.0)
        .bind(updated_ms / 1000)
        .execute(pool)
        .await
        .unwrap();
}

/// The fence `run`'s file was drained under.
async fn fence_of(pool: &sqlx::PgPool, run: &RunId) -> String {
    sqlx::query_scalar("SELECT fence_key FROM depot_drain_records WHERE run = $1")
        .bind(&run.0)
        .fetch_one(pool)
        .await
        .unwrap()
}

async fn count(pool: &sqlx::PgPool, sql: &str, binds: &[&str]) -> i64 {
    let mut q = sqlx::query_scalar::<_, i64>(sql);
    for b in binds {
        q = q.bind(*b);
    }
    q.fetch_one(pool).await.unwrap()
}

/// The reused file outlives the source Runs' fences. The new fence's own
/// packs hold the blob and every tree of its root, so it borrows from nobody:
/// the ended Runs' fences expire, their packs leave the bucket, and the file
/// still reads back from the bucket alone.
/// Kills: a run-file drain that leaves a member out of its own packs and
/// records no owner for it; an expiry held up by a Run that needs nothing of
/// the ended one's.
#[tokio::test]
async fn a_reused_file_outlives_its_source_runs_expiry() {
    let Some(depot) = Depot::start().await else {
        return;
    };
    let Chain { w, a, b, c, .. } = chain(&depot).await;
    let wes = w.h.browser_session(scoped("wes")).await;
    let pool = &depot.pool;
    let fc = fence_of(pool, &c).await;
    let ended = [fence_of(pool, &a).await, fence_of(pool, &b).await];
    assert_eq!(
        count(
            pool,
            "SELECT count(*) FROM depot_fence_borrows WHERE borrower_fence = $1",
            &[fc.as_str()],
        )
        .await,
        0,
        "C's own packs hold all of its file"
    );
    let row_c = row_of(&w, &c).await;
    let browse = depot.browse();
    let top = browse
        .tree_entries(&TreeHash(row_c.root.clone()))
        .await
        .unwrap();
    let TreeTarget::Tree(sub) = top[0].target.clone() else {
        panic!("{top:?}");
    };
    for (kind, hash) in [
        ("blob", sha256(b"hello")),
        ("tree", row_c.root.clone()),
        ("tree", sub.0.clone()),
    ] {
        assert!(
            count(
                pool,
                "SELECT count(*) FROM depot_pack_members m \
                 JOIN depot_packs p ON p.pack_key = m.pack_key \
                 WHERE p.fence_key = $1 AND m.kind = $2 AND m.address LIKE '%' || $3 || '%'",
                &[fc.as_str(), kind, hash.as_str()],
            )
            .await
                > 0,
            "C's own packs hold the {kind} {hash}"
        );
    }

    expiry_run(pool, &a, "succeeded", 3600).await;
    expiry_run(pool, &b, "succeeded", 3600).await;
    expiry_run(pool, &c, "running", 0).await;
    let registry = RetentionRegistry::flat(ExpiryTtls {
        pack_ttl_secs: 1000,
        workspace_ttl_secs: 1000,
    });
    while !matches!(
        expire_committed_fences_once(pool, &registry, 100)
            .await
            .unwrap(),
        ExpiryPass::Ran { .. }
    ) {
        tokio::task::yield_now().await;
    }
    let records = "SELECT count(*) FROM depot_drain_records WHERE fence_key = $1";
    for fence in &ended {
        let left = count(pool, records, &[fence.as_str()]).await;
        assert_eq!(left, 0, "an ended Run's fence expired");
    }
    assert_eq!(count(pool, records, &[fc.as_str()]).await, 1);
    assert!(depot.scan_orphans().await >= 2, "their packs are deleted");

    // A replica with nothing warm reads from the bucket.
    let fresh = depot.replica(None).await;
    let top = fresh
        .browse()
        .tree_entries(&TreeHash(row_c.root.clone()))
        .await
        .unwrap();
    assert!(matches!(&top[0].target, TreeTarget::Tree(t) if t == &sub));
    let hello = BlobHash(sha256(b"hello"));
    assert_eq!(fresh.browse().get_blob(&hello).await.unwrap(), b"hello");

    let resp =
        w.h.app
            .clone()
            .oneshot(cookie_req(
                "GET",
                &format!("/v1/runs/{}/params/notes/file", c.0),
                None,
                &wes,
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
