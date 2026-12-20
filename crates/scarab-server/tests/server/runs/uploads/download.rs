//! `GET /v1/runs/{id}/params/{name}/file` (ADR-0096 §6) through the real
//! router and guard: the bytes come from the Run's own tree root in the
//! Workspace CAS, never from the Upload's staging object; the response is
//! an attachment a browser never renders; a non-reader is refused; a file
//! whose tiers are gone is 410, and one whose bytes differ from the Run's
//! record is 500.
//!
//! Hermetic: the in-memory stores, and a tiered CAS over two in-test
//! tiers, as the control plane reads the Data Depot (warm) and the packs
//! (cold). The Run's rows are written directly, as a dispatch leaves them.

use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use axum::body::Body;
use axum::http::StatusCode;
use axum::response::Response;
use tower::ServiceExt;

use scarab_engine::ports::RunFileRoot;
use scarab_engine::stores::*;
use scarab_engine::{RunId, Timestamp};
use scarab_identity::{PrincipalTokenKind, Role, Scope};
use scarab_server::state::DownloadLimits;
use scarab_storage::tiered::{TieredCas, WarmReadErrors};
use scarab_storage::{
    BlobHash, Cas, ObjectStore, Snapshot, StorageError, TreeEntry, TreeHash, TreeTarget,
};
use scarab_testkit::InMemoryObjectStore;

use crate::step_up_harness::*;

/// One CAS tier: blobs and trees in memory, a way to lose them all, and a
/// way to make every read fail as a store that does not answer.
#[derive(Default)]
pub(super) struct MemTier {
    blobs: Mutex<HashMap<String, Vec<u8>>>,
    trees: Mutex<HashMap<String, Vec<TreeEntry>>>,
    down: Mutex<Option<String>>,
}

impl MemTier {
    /// Lose every object, as an expired fence's packs, or a Depot volume
    /// that no longer holds them.
    pub(super) fn forget_all(&self) {
        self.blobs.lock().unwrap().clear();
        self.trees.lock().unwrap().clear();
    }

    /// Hold `bytes` under the address `hash`, as a store whose copy was
    /// changed after it was written.
    pub(super) fn overwrite(&self, hash: &str, bytes: &[u8]) {
        self.blobs
            .lock()
            .unwrap()
            .insert(hash.to_string(), bytes.to_vec());
    }

    /// Fail every read from now on with `why`.
    pub(super) fn go_down(&self, why: &str) {
        *self.down.lock().unwrap() = Some(why.into());
    }

    fn up(&self) -> Result<(), StorageError> {
        match self.down.lock().unwrap().clone() {
            Some(why) => Err(StorageError::Backend(why)),
            None => Ok(()),
        }
    }
}

#[async_trait]
impl Cas for MemTier {
    async fn put_blob(&self, data: &[u8]) -> Result<BlobHash, StorageError> {
        let k = scarab_storage::sha256_hex(data);
        self.blobs.lock().unwrap().insert(k.clone(), data.to_vec());
        Ok(BlobHash(k))
    }
    async fn get_blob(&self, hash: &BlobHash) -> Result<Vec<u8>, StorageError> {
        self.up()?;
        self.blobs
            .lock()
            .unwrap()
            .get(&hash.0)
            .cloned()
            .ok_or(StorageError::NotFound)
    }
    async fn put_tree(&self, entries: Vec<TreeEntry>) -> Result<TreeHash, StorageError> {
        let k = scarab_storage::sha256_hex(format!("{entries:?}").as_bytes());
        self.trees.lock().unwrap().insert(k.clone(), entries);
        Ok(TreeHash(k))
    }
    async fn tree_entries(&self, hash: &TreeHash) -> Result<Vec<TreeEntry>, StorageError> {
        self.up()?;
        self.trees
            .lock()
            .unwrap()
            .get(&hash.0)
            .cloned()
            .ok_or(StorageError::NotFound)
    }
    async fn materialize(&self, _tree: &TreeHash, _path: &str) -> Result<(), StorageError> {
        unreachable!("the download only reads")
    }
    async fn ingest(&self, _path: &str) -> Result<Snapshot, StorageError> {
        unreachable!("the download only reads")
    }
}

/// The file's bytes, and its name: every character a header must never
/// carry raw (a quote, CR, LF), and non-ASCII.
const BYTES: &[u8] = b"hello\n";
const FILENAME: &str = "a\"\r\nX: y r\u{e9}sum\u{e9}.md";
const PATH: &str = "notes/release.md";

struct World {
    h: Harness,
    warm: Arc<MemTier>,
    cold: Arc<MemTier>,
}

/// [`world_with`] the default limits.
async fn world() -> World {
    world_with(DownloadLimits::default()).await
}

/// wes reads `acme`; eve is signed in and reads nothing. The Workspace CAS
/// is warm over cold; the staging store holds a decoy under the Upload's
/// key, so a handler that read the staging object would serve other bytes.
/// Downloads take the slots `limits` allows; uploads keep the default
/// limits, and `acme/Web` is bound so wes and max can upload to it.
async fn world_with(limits: DownloadLimits) -> World {
    let registry = super::registry().await;
    let warm = Arc::new(MemTier::default());
    let cold = Arc::new(MemTier::default());
    let staging = Arc::new(InMemoryObjectStore::new());
    staging
        .put("uploads/up-1", b"not the Run's file".to_vec())
        .await
        .unwrap();
    let cas: Arc<dyn Cas> = Arc::new(TieredCas::new(
        warm.clone(),
        cold.clone(),
        WarmReadErrors::FallThrough,
    ));
    let h = harness_with(move |st| {
        st.with_workspace_cas(cas)
            .with_artifact_store(staging)
            .with_forge_connections(registry)
            .with_download_limits(limits)
    });
    for who in ["wes", "max"] {
        h.grant(who, Scope::Org("acme".into()), Role::Member).await;
    }
    World { h, warm, cold }
}

/// `{filename, size, sha256}` as a dispatch pins it.
fn pinned(filename: &str, bytes: &[u8]) -> serde_json::Value {
    serde_json::json!({
        "filename": filename,
        "size": bytes.len(),
        "sha256": scarab_storage::sha256_hex(bytes),
    })
}

impl World {
    /// Run `id` of `acme/Web`, declaring the file input `notes` at
    /// [`PATH`] and the string input `env`, with `notes` pinned to
    /// `pin`. With `stored`, its file is in the cold tier and its root row
    /// written, as a dispatch leaves them.
    async fn run(&self, id: &str, pin: serde_json::Value, stored: bool) -> RunId {
        let db = &self.h.db;
        let run = RunId(id.into());
        db.create_run(&run, 1, 1, Timestamp(1)).await.unwrap();
        db.set_run_tenant(&run, "acme", "Web").await.unwrap();
        db.store_run_ir(
            &run,
            &serde_json::json!({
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
        let params: BTreeMap<String, serde_json::Value> = [
            ("notes".to_string(), pin),
            ("env".to_string(), serde_json::json!("prod")),
        ]
        .into();
        db.set_run_params(&run, &params).await.unwrap();
        if stored {
            let root = self.store_file(BYTES).await;
            db.insert_run_file_roots(
                &run,
                &[RunFileRoot {
                    param: "notes".into(),
                    path: PATH.into(),
                    root: root.0,
                    upload_id: Some("up-1".into()),
                    from_run: None,
                }],
                Timestamp(1),
            )
            .await
            .unwrap();
        }
        run
    }

    /// `bytes` at [`PATH`] as a one-file tree in the cold tier; its root.
    async fn store_file(&self, bytes: &[u8]) -> TreeHash {
        let blob = self.cold.put_blob(bytes).await.unwrap();
        let notes = self
            .cold
            .put_tree(vec![TreeEntry::new("release.md", TreeTarget::Blob(blob))])
            .await
            .unwrap();
        self.cold
            .put_tree(vec![TreeEntry::new("notes", TreeTarget::Tree(notes))])
            .await
            .unwrap()
    }

    async fn get(&self, who: &str, run: &RunId, param: &str) -> Response {
        let s = self.h.browser_session(scoped(who)).await;
        let uri = format!("/v1/runs/{}/params/{param}/file", run.0);
        self.h
            .app
            .clone()
            .oneshot(cookie_req("GET", &uri, None, &s))
            .await
            .unwrap()
    }
}

async fn body(resp: Response) -> Vec<u8> {
    axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap()
        .to_vec()
}

fn header<'r>(resp: &'r Response, name: &str) -> &'r str {
    resp.headers()
        .get(name)
        .unwrap_or_else(|| panic!("no {name} header"))
        .to_str()
        .unwrap()
}

/// A reader gets the Run's bytes, from its own root (not the staging
/// object), as an attachment that names the file in ASCII and in UTF-8,
/// with no quote, CR or LF from the name in the header.
/// Kills: bytes read from `uploads/<id>`; a missing nosniff, sandbox CSP or
/// no-store; an inline or sniffable Content-Type; a filename spliced into
/// the header raw (a header injection, or a 500 from an invalid value).
#[tokio::test]
async fn a_reader_downloads_the_runs_file_as_an_attachment() {
    let w = world().await;
    let run = w.run("r1", pinned(FILENAME, BYTES), true).await;

    let resp = w.get("wes", &run, "notes").await;
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(header(&resp, "content-type"), "application/octet-stream");
    assert_eq!(
        header(&resp, "content-disposition"),
        "attachment; filename=\"a___X__y_r_sum_.md\"; \
         filename*=UTF-8''a%22%0D%0AX%3A%20y%20r%C3%A9sum%C3%A9.md"
    );
    assert_eq!(header(&resp, "x-content-type-options"), "nosniff");
    assert_eq!(header(&resp, "content-security-policy"), "sandbox");
    assert_eq!(header(&resp, "cache-control"), "private, no-store");
    assert_eq!(body(resp).await, BYTES);
}

/// A signed-in person who may not read the Run is refused with 403, as
/// every Run read answers; nothing of the file is sent.
/// Kills: a download route that skips the Run's tenant check.
#[tokio::test]
async fn a_non_reader_is_refused() {
    let w = world().await;
    let run = w.run("r1", pinned(FILENAME, BYTES), true).await;

    let resp = w.get("eve", &run, "notes").await;
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);
    assert!(!body(resp).await.windows(BYTES.len()).any(|b| b == BYTES));
}

/// 404 for a name the Run has no file input under: an unknown name, a
/// string input, and a file input whose file was never stored; and for an
/// unknown Run.
/// Kills: a handler that serves any param's value, or treats a missing
/// root row as an empty file.
#[tokio::test]
async fn a_name_with_no_stored_file_is_not_found() {
    let w = world().await;
    let run = w.run("r1", pinned(FILENAME, BYTES), true).await;
    let unstored = w.run("r2", pinned(FILENAME, BYTES), false).await;

    for (run, param) in [(&run, "nope"), (&run, "env"), (&unstored, "notes")] {
        let resp = w.get("wes", run, param).await;
        assert_eq!(resp.status(), StatusCode::NOT_FOUND, "{} {param}", run.0);
    }
    // An unknown Run has no tenant, and wes reads only `acme`.
    let resp = w.get("wes", &RunId("ghost".into()), "notes").await;
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);
}

/// A download holds a read open on the store, so it takes a download
/// slot: with none free for the reader it is refused with 429 before any
/// of the file is read.
/// Kills: a download that skips the per-person slot, so many parallel
/// downloads of a 10 MiB file hold unbounded memory.
#[tokio::test]
async fn a_download_without_a_free_slot_is_refused() {
    let w = world_with(DownloadLimits {
        per_person: 0,
        ..DownloadLimits::default()
    })
    .await;
    let run = w.run("r1", pinned(FILENAME, BYTES), true).await;

    let resp = w.get("wes", &run, "notes").await;
    assert_eq!(resp.status(), StatusCode::TOO_MANY_REQUESTS);
    assert!(!body(resp).await.windows(BYTES.len()).any(|b| b == BYTES));
}

/// Once the file is gone from both tiers (the Run's fences expired), the
/// download says so with 410, not 404 or 500.
/// Kills: every CAS error mapped to 404, so a client cannot tell an
/// expired file from a wrong name.
#[tokio::test]
async fn an_expired_file_is_gone() {
    let w = world().await;
    let run = w.run("r1", pinned(FILENAME, BYTES), true).await;
    // Read once: the tiered CAS copies it into warm.
    assert_eq!(w.get("wes", &run, "notes").await.status(), StatusCode::OK);

    w.warm.forget_all();
    w.cold.forget_all();
    let resp = w.get("wes", &run, "notes").await;
    assert_eq!(resp.status(), StatusCode::GONE);
    let text = String::from_utf8(body(resp).await).unwrap();
    assert!(text.contains("expired"), "{text}");
}

/// Bytes whose SHA-256 is not the one the Run recorded are never served.
/// Kills: a download that trusts the root without checking the bytes
/// against the Run's record.
#[tokio::test]
async fn bytes_that_differ_from_the_record_are_refused() {
    let w = world().await;
    let run = w.run("r1", pinned(FILENAME, b"other bytes\n"), true).await;

    let resp = w.get("wes", &run, "notes").await;
    assert_eq!(resp.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert!(!body(resp).await.windows(BYTES.len()).any(|b| b == BYTES));
}

/// A store that hands out other bytes under the file's address (its copy
/// changed after it was written): the address and length match the Run's
/// record, so the response has started (200), but the body ends with an
/// error in place of its last chunk and the client never gets the whole
/// file.
/// Kills: a streamed download that checks the bytes only before the first
/// byte, or after the last one is sent.
#[tokio::test]
async fn bytes_changed_in_the_store_cut_the_body_short() {
    let w = world().await;
    let run = w.run("r1", pinned(FILENAME, BYTES), true).await;
    w.cold
        .overwrite(&scarab_storage::sha256_hex(BYTES), b"HELLO\n");

    let resp = w.get("wes", &run, "notes").await;
    assert_eq!(resp.status(), StatusCode::OK);
    assert!(axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .is_err());
}

/// The slot lives in the response body: while the first download's body
/// is unread, the reader's next download is refused; once it is read, the
/// next one is served.
/// Kills: a slot dropped when the handler returns, before the client reads
/// the bytes, so stalled readers hold memory no slot counts.
#[tokio::test]
async fn the_body_holds_the_slot_until_it_is_read() {
    let w = world_with(DownloadLimits {
        per_person: 1,
        ..DownloadLimits::default()
    })
    .await;
    let run = w.run("r1", pinned(FILENAME, BYTES), true).await;

    let first = w.get("wes", &run, "notes").await;
    assert_eq!(first.status(), StatusCode::OK);
    assert_eq!(header(&first, "content-length"), BYTES.len().to_string());
    let held = w.get("wes", &run, "notes").await;
    assert_eq!(held.status(), StatusCode::TOO_MANY_REQUESTS);

    assert_eq!(body(first).await, BYTES);
    let next = w.get("wes", &run, "notes").await;
    assert_eq!(next.status(), StatusCode::OK);
    assert_eq!(body(next).await, BYTES);
}

/// Downloads have their own slots: with every download slot of the
/// replica held, another person's download is refused with 503, and the
/// same person's upload is still stored.
/// Kills: downloads sharing the upload slots, so a few people who may only
/// read can make every upload and file dispatch answer 503.
#[tokio::test]
async fn downloads_never_use_up_upload_slots() {
    let w = world_with(DownloadLimits {
        per_person: 1,
        replica: 1,
        ..DownloadLimits::default()
    })
    .await;
    let run = w.run("r1", pinned(FILENAME, BYTES), true).await;

    let held = w.get("wes", &run, "notes").await;
    assert_eq!(held.status(), StatusCode::OK);
    let refused = w.get("max", &run, "notes").await;
    assert_eq!(refused.status(), StatusCode::SERVICE_UNAVAILABLE);

    let max = w.h.browser_session(scoped("max")).await;
    let (status, reply) =
        w.h.send(super::upload_req(
            &super::uri("notes.md", ""),
            super::Auth::Cookie(&max),
            Body::from("from max"),
        ))
        .await;
    assert_eq!(status, StatusCode::CREATED, "{reply}");

    assert_eq!(body(held).await, BYTES);
    assert_eq!(w.get("max", &run, "notes").await.status(), StatusCode::OK);
}

/// A store that does not answer is 503 with a fixed text: the error, which
/// names the Data Depot's address, is logged, never sent.
/// Kills: `StorageError` text in the response body.
#[tokio::test]
async fn a_store_error_is_503_without_the_depot_address() {
    let w = world().await;
    let run = w.run("r1", pinned(FILENAME, BYTES), true).await;
    w.cold.go_down(
        "http://scarab-workspace-0.scarab-workspace.ns.svc:8080/v1/trees: connection refused",
    );

    let resp = w.get("wes", &run, "notes").await;
    assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);
    let text = String::from_utf8(body(resp).await).unwrap();
    for leak in ["scarab-workspace", "8080", "connection refused"] {
        assert!(!text.contains(leak), "{leak} in {text:?}");
    }
}

/// A token limited to `run.read` may follow the Run but not download its
/// file: 403 `operation_not_granted`, and none of the bytes. Naming
/// `run.files.read` downloads it. A token with `run.read` and no
/// `run.files.read` still reuses a Run's file (`reuse.rs`, the
/// "dispatch-and-read" token). Kills: the route on `run.read`; a download
/// that reads the token's role and not its list.
#[tokio::test]
async fn a_token_downloads_a_file_only_with_run_files_read() {
    let w = world().await;
    let run = w.run("r1", pinned(FILENAME, BYTES), true).await;
    let get = |token: String| {
        let uri = format!("/v1/runs/{}/params/notes/file", run.0);
        let app = w.h.app.clone();
        async move {
            app.oneshot(
                axum::http::Request::builder()
                    .uri(uri)
                    .header("authorization", format!("Bearer {token}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap()
        }
    };

    let reads = super::token(
        &w.h,
        "wes",
        "follows-runs",
        PrincipalTokenKind::Issued,
        Some(&["run.read"]),
    )
    .await;
    let resp = get(reads).await;
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);
    let refused = body(resp).await;
    assert!(!refused.windows(BYTES.len()).any(|b| b == BYTES));
    assert!(
        String::from_utf8_lossy(&refused).contains("operation_not_granted"),
        "{}",
        String::from_utf8_lossy(&refused)
    );

    let files = super::token(
        &w.h,
        "wes",
        "reads-files",
        PrincipalTokenKind::Issued,
        Some(&["run.files.read"]),
    )
    .await;
    let resp = get(files).await;
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(body(resp).await, BYTES);
}
