//! [`WorkspaceClient`]: the HTTP client for the workspace service, and its
//! [`Cas`] and [`ContentSource`] implementations.

use std::os::unix::fs::PermissionsExt;
use std::sync::Arc;

use async_trait::async_trait;
use futures::stream::StreamExt;
use scarab_storage::content::{ContentSource, FlatManifest};
use scarab_storage::{
    BlobHash, Cas, ChunkSource, ChunkedRead, Snapshot, StorageError, TreeEntry, TreeHash,
};
use serde::{Deserialize, Serialize};

use crate::canonical::{canonical_tree, hash_hex};
use crate::drain::{
    drain_fence_key, DrainPostOutcome, DrainRecord, IngestReport, DRAIN_STATE_INCOMPLETE_CODE,
};
use crate::labels::{CacheSaveRoute, Label, LabelPlan, DURABILITY_HEADER};
use crate::limits::{
    busy_retry_delay, put_timeout, HttpTuning, CONCURRENCY, DEFAULT_TRANSFER_BYTE_BUDGET,
    HAVE_CHUNK,
};
use crate::local_fs::{
    apply_metadata, io_err, read_blob_source, safe_join, write_entry, BlobSource,
};
use crate::scan::{closure_of, durable_label_plan, scan_dir, subtree_root_of, ScanTreeCas};

/// The drain's [`LabelPlan`] plus the Cache's home (git-bug 12e2f6b): which
/// label each hash carries, and which Depot each PUT goes to.
struct CacheRouter<'h> {
    plan: LabelPlan,
    /// The home replica and every hash under a present cache dir. `None` =
    /// no home (replica count 1, the feed path, or no cache dir present).
    home: Option<(&'h WorkspaceClient, std::collections::HashSet<String>)>,
    /// Why the home was given up on, once it was. Sticky: one unreachable
    /// home must not cost every remaining PUT a connect timeout.
    failed: std::sync::Mutex<Option<String>>,
}

impl<'h> CacheRouter<'h> {
    fn new(
        plan: LabelPlan,
        home: Option<(&'h WorkspaceClient, std::collections::HashSet<String>)>,
    ) -> Self {
        Self {
            plan,
            home,
            failed: std::sync::Mutex::new(None),
        }
    }

    fn label_of(&self, hash: &str) -> Option<Label> {
        match self.plan.label_of(hash) {
            Some(Label::CacheOnly)
                if self
                    .home
                    .as_ref()
                    .is_some_and(|(_, set)| set.contains(hash)) =>
            {
                Some(Label::CacheDir)
            }
            other => other,
        }
    }

    /// The live home, unless it has been given up on.
    fn home(&self) -> Option<&'h WorkspaceClient> {
        let failed = self.failed.lock().unwrap_or_else(|p| p.into_inner());
        if failed.is_some() {
            return None;
        }
        self.home.as_ref().map(|(client, _)| *client)
    }

    fn give_up(&self, why: String) {
        let mut failed = self.failed.lock().unwrap_or_else(|p| p.into_inner());
        failed.get_or_insert(why);
    }

    /// The home's warm-tier misses among the cache-dir blobs, or `None` when
    /// there is no home or it cannot answer (then the caller dedups those
    /// blobs against the service's answer, and they go through the service).
    async fn home_missing_warm(
        &self,
        blobs: &[String],
    ) -> Option<std::collections::HashSet<String>> {
        let home = self.home()?;
        let ours: Vec<String> = blobs
            .iter()
            .filter(|h| self.label_of(h) == Some(Label::CacheDir))
            .cloned()
            .collect();
        match home.missing_hashes(&ours, &[]).await {
            Ok(report) => Some(report.warm),
            Err(e) => {
                self.give_up(format!("/have: {e}"));
                None
            }
        }
    }

    /// PUT one object where its label sends it. A cache-dir PUT the home
    /// refuses or cannot take goes through the service instead, and every
    /// later one follows it there. `reload` produces the bytes a second time
    /// for that fallback, so a blob is never held twice in memory (the
    /// transfer byte budget charges it once).
    async fn put<F, Fut>(
        &self,
        service: &WorkspaceClient,
        kind: &str,
        hash: &str,
        data: Vec<u8>,
        reload: F,
    ) -> Result<(), StorageError>
    where
        F: FnOnce() -> Fut,
        Fut: std::future::Future<Output = Result<Vec<u8>, StorageError>>,
    {
        let label = self.label_of(hash);
        if label == Some(Label::CacheDir) {
            if let Some(home) = self.home() {
                match home.put_bytes(kind, hash, data, label).await {
                    Ok(()) => return Ok(()),
                    Err(e) => self.give_up(format!("PUT {kind}/{hash}: {e}")),
                }
                return service.put_bytes(kind, hash, reload().await?, label).await;
            }
        }
        service.put_bytes(kind, hash, data, label).await
    }

    fn route(&self) -> CacheSaveRoute {
        if self.home.is_none() {
            return CacheSaveRoute::Service;
        }
        match self
            .failed
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
        {
            Some(why) => CacheSaveRoute::FellBack(why),
            None => CacheSaveRoute::Home,
        }
    }
}

/// Where a request's workspace token comes from.
///
/// Two shapes because there are two kinds of client and they have opposite
/// lifetimes:
///
/// - a **Step Pod** gets one token, minted for its fence with an `exp` past its
///   own deadline, delivered as a tmpfs file. It is [`Fixed`](TokenSource::Fixed)
///   and it outlives every request the Pod will make;
/// - the **control plane** is a process that runs for weeks and mints tokens for
///   *itself* (`Scope::Browse`). A fixed token there would be either a
///   credential that expires mid-life — 401s appearing a day after a deploy, from
///   nothing the operator changed — or a permanent bearer credential, which is
///   the exact wart ADR-0061 refused to inherit from the results token. So it
///   supplies a [`Minted`](TokenSource::Minted) closure instead and gets a
///   short-lived token per request.
#[derive(Clone)]
enum TokenSource {
    Fixed(String),
    /// Called once per request. Minting is an HMAC over ~40 bytes, i.e. free
    /// next to the round trip it authenticates, so there is no cache and
    /// therefore no staleness window.
    Minted(Arc<dyn Fn() -> String + Send + Sync>),
}

impl TokenSource {
    fn get(&self) -> String {
        match self {
            TokenSource::Fixed(t) => t.clone(),
            TokenSource::Minted(f) => f(),
        }
    }
}

/// What [`WorkspaceClient`] writes before the text of a request that got no
/// HTTP answer (connect refused, DNS, a reset, a timeout).
const UNREACHABLE: &str = "workspace service unreachable";

/// Whether `err` says the workspace service (the Data Depot) itself was
/// unavailable when a [`WorkspaceClient`] talked to it: the request got no
/// HTTP answer (connect refused, DNS, a reset, a timeout), or the service
/// answered 5xx, 429 or 408. A local fault (a full or read-only disk while
/// writing the workspace), a hash mismatch or a malformed answer is not:
/// waiting for the Depot to come back cannot heal those (GH 298).
pub fn depot_unavailable(err: &StorageError) -> bool {
    match err {
        StorageError::Backend(m) => m.starts_with(UNREACHABLE),
        StorageError::Status { status, .. } => matches!(status, 500..=599 | 429 | 408),
        _ => false,
    }
}

/// Whether `err` is the Data Depot saying its warm tier is out of space
/// ([`crate::DEPOT_WARM_FULL_STATUS`], git-bug 6daae1d). Also
/// [`depot_unavailable`]: it is a 5xx, and the warm sweep may free space.
pub fn depot_warm_full(err: &StorageError) -> bool {
    matches!(err, StorageError::Status { status, .. } if *status == crate::DEPOT_WARM_FULL_STATUS)
}

/// A client of one workspace service.
pub struct WorkspaceClient {
    http: reqwest::Client,
    base: String,
    /// The workspace token, presented on every request. Inside a Pod it is read
    /// from the tmpfs file the executor mounts, never from an env var value; in
    /// the control plane it is minted per request (see [`TokenSource`]).
    token: TokenSource,
    /// Label every [`Cas`] PUT (`put_blob`/`put_tree`) `cache-only` explicitly
    /// (see [`Self::cache_only_cas`]). Off by default: the fenced in-Pod
    /// writers that come through the `Cas` impl (the drain's prune-minted
    /// parents via [`MemoCas`]) ride the Depot's fenced absent-header default,
    /// which is `durable` — the correct promise for them.
    cas_cache_only: bool,
    /// Cap on ingest-upload bytes held in memory at once — see
    /// [`TRANSFER_BYTE_BUDGET_ENV`]. Default [`DEFAULT_TRANSFER_BYTE_BUDGET`].
    transfer_byte_budget: u64,
    /// Wait out a busy Depot on each PUT — see [`Self::with_busy_wait`].
    /// Off by default.
    busy_wait: bool,
}

#[derive(Serialize)]
struct HaveRequest<'a> {
    blobs: &'a [String],
    trees: &'a [String],
}

#[derive(Deserialize)]
struct HaveResponse {
    #[serde(default)]
    missing_blobs: Vec<String>,
    #[serde(default)]
    missing_trees: Vec<String>,
    /// Additive (ADR-0067 part 4, OQ4): what the WARM tier lacks.
    /// `None` = a pre-slice-4 Depot, whose `missing_blobs`/`missing_trees`
    /// WERE the warm answer — the fallback below restores exactly that.
    #[serde(default)]
    missing_warm: Option<Vec<String>>,
}

/// What one batched `/have` sweep learned (ADR-0067 part 4):
/// `durable_blobs`/`durable_trees` are the DURABLE-set misses (the pack
/// index does not hold them — a durable upload must happen whatever warm
/// holds), `warm` is the warm-tier misses (what cache-only dedup keys on).
struct MissingReport {
    durable_blobs: Vec<String>,
    durable_trees: Vec<String>,
    warm: std::collections::HashSet<String>,
}

impl WorkspaceClient {
    /// A client for `base` (e.g. `http://scarab-workspace`) presenting `token`,
    /// with the default (in-Pod) [`HttpTuning`].
    pub fn new(base: impl Into<String>, token: impl Into<String>) -> Self {
        Self::with_http(base, token, HttpTuning::default())
    }

    /// [`Self::new`] with explicit [`HttpTuning`] (ticket e140121).
    pub fn with_http(
        base: impl Into<String>,
        token: impl Into<String>,
        tuning: HttpTuning,
    ) -> Self {
        Self::with_source(base, TokenSource::Fixed(token.into()), tuning)
    }

    /// A client that **mints a fresh token per request**.
    ///
    /// The control plane's constructor. `mint` is called on every request and
    /// must return a complete wire-form token; the caller owns the scope, the
    /// TTL and the HMAC secret, because this crate deliberately does not depend
    /// on the token codec (which lives in `scarab-executor-k8s`, beside the
    /// executor that also mints Pod tokens — one codec, one place).
    ///
    /// This is what keeps a long-lived process from holding a long-lived bearer
    /// credential: see [`TokenSource`].
    pub fn with_minted_token(
        base: impl Into<String>,
        mint: impl Fn() -> String + Send + Sync + 'static,
    ) -> Self {
        Self::with_source(
            base,
            TokenSource::Minted(Arc::new(mint)),
            HttpTuning::default(),
        )
    }

    /// [`Self::with_minted_token`] with explicit [`HttpTuning`] (ticket
    /// e140121) — the control plane's constructor, where failing FAST is the
    /// feature: its `TieredCas` warm reads fall through to cold on `Backend`,
    /// so a tight connect/read-idle turns a Depot outage into a cold-tier
    /// read instead of a stall.
    pub fn with_minted_token_tuned(
        base: impl Into<String>,
        mint: impl Fn() -> String + Send + Sync + 'static,
        tuning: HttpTuning,
    ) -> Self {
        Self::with_source(base, TokenSource::Minted(Arc::new(mint)), tuning)
    }

    fn with_source(base: impl Into<String>, token: TokenSource, tuning: HttpTuning) -> Self {
        Self {
            http: reqwest::Client::builder()
                .connect_timeout(tuning.connect)
                .read_timeout(tuning.read_idle)
                .build()
                // Same failure surface as the `reqwest::Client::new()` this
                // replaces (it panics on the identical builder error).
                .expect("reqwest client"),
            base: base.into().trim_end_matches('/').to_string(),
            token,
            cas_cache_only: false,
            transfer_byte_budget: DEFAULT_TRANSFER_BYTE_BUDGET,
            busy_wait: false,
        }
    }

    /// Cap ingest-upload bytes held in memory at once (default
    /// [`DEFAULT_TRANSFER_BYTE_BUDGET`]). Zero is treated as 1 — a zero budget
    /// could admit nothing and would deadlock the first transfer.
    pub fn with_transfer_byte_budget(mut self, bytes: u64) -> Self {
        self.transfer_byte_budget = bytes.max(1);
        self
    }

    /// Wait out a busy Depot on each PUT, instead of failing the PUT.
    ///
    /// A Depot replica whose blob PUT budget stays full for a few seconds
    /// answers 503 with `Retry-After`. That is load, not an outage. With this
    /// on, such a PUT sleeps for the `Retry-After` (held between 0.5 s and
    /// 10 s) and is sent again, until [`put_timeout`] for its size has passed
    /// since the first try. Then, and for any other failure, the PUT fails as
    /// it does without this. The last try keeps its own [`put_timeout`], so
    /// one PUT takes at most about twice that.
    ///
    /// For the in-Pod drain (`scarab-wsfetch drain`), whose only other
    /// recourse is to restart its whole ingest inside its outage window. Off
    /// by default: the control plane's callers keep their own policy (its
    /// `TieredCas` wants a fast failure, its Run file store retries under its
    /// own time bound).
    pub fn with_busy_wait(mut self) -> Self {
        self.busy_wait = true;
        self
    }

    /// A twin of this client whose [`Cas`] PUTs (`put_blob`/`put_tree`) carry
    /// an explicit `cache-only` durability label (ADR-0067 part 6).
    ///
    /// This is the control plane's warm leg: its `TieredCas` warm writes and
    /// read backfills treat the Depot as a CACHE — the durable copy is the
    /// cold leg's own direct object-store write — and these PUTs are
    /// fenceless (Browse token), so no pack could ever make them durable on
    /// the Depot anyway. Labelling them explicitly states that intent on the
    /// wire instead of leaning on the Depot's fenceless absent-header default.
    pub fn cache_only_cas(&self) -> Self {
        Self {
            http: self.http.clone(),
            base: self.base.clone(),
            token: self.token.clone(),
            cas_cache_only: true,
            transfer_byte_budget: self.transfer_byte_budget,
            busy_wait: self.busy_wait,
        }
    }

    /// A client whose token is read from the file the executor mounted — the
    /// tmpfs Secret at
    /// [`workspace_token_path`](../scarab_executor_k8s/workspace_token/fn.workspace_token_path.html).
    /// The token never travels in env or argv, so this is the normal
    /// constructor inside a Pod.
    pub fn from_token_file(
        base: impl Into<String>,
        path: impl AsRef<std::path::Path>,
    ) -> Result<Self, StorageError> {
        let token = std::fs::read_to_string(path.as_ref())
            .map_err(|e| StorageError::Backend(format!("cannot read workspace token: {e}")))?;
        Ok(Self::new(base, token.trim()))
    }

    fn url(&self, path: &str) -> String {
        format!("{}{}", self.base, path)
    }

    fn request(&self, method: reqwest::Method, path: &str) -> reqwest::RequestBuilder {
        self.http
            .request(method, self.url(path))
            .header(scarab_storage_workspace_token_header(), self.token.get())
    }

    /// Turn a transport failure into a `Backend` error, never into a `NotFound`.
    ///
    /// The distinction matters: `NotFound` means "the store does not have this",
    /// and `TieredCas` treats it as a signal to fall through to the next tier. A
    /// connection refused that reported `NotFound` would make an unreachable
    /// service look like an empty one.
    fn transport(e: reqwest::Error) -> StorageError {
        StorageError::Backend(format!("{UNREACHABLE}: {e}"))
    }

    async fn status_error(resp: reqwest::Response) -> StorageError {
        let status = resp.status();
        let body = resp.text().await.unwrap_or_default();
        if status == reqwest::StatusCode::NOT_FOUND {
            return StorageError::NotFound;
        }
        // 401/403 are their own class (ticket e140121): retrying with the
        // same token cannot heal a denial, so callers must be able to stop
        // waiting without string-sniffing a `Backend` message (401 and 503
        // used to be indistinguishable here).
        if status == reqwest::StatusCode::UNAUTHORIZED || status == reqwest::StatusCode::FORBIDDEN {
            return StorageError::Denied(format!("workspace service {status}: {body}"));
        }
        // Everything else keeps its status on the error (e140121 review fix):
        // retry policy needs to split 5xx/429/408 (server weather, worth
        // waiting out) from the other 4xx (a request the service will refuse
        // identically forever — skew or a bug, never weather). `Backend`
        // stays the transport-only error: no HTTP answer at all.
        StorageError::Status {
            status: status.as_u16(),
            body,
        }
    }

    /// Which of these the service does not have — durable-set answers plus
    /// the warm-tier answer (see [`MissingReport`]). Chunked; the service
    /// caps a batch and a client that ignored that would just get a 400.
    ///
    /// Against a Depot that predates `missing_warm` (rolling-skew window)
    /// the warm set falls back to that Depot's `missing_blobs`/`missing_trees`
    /// — which under the old contract WERE the warm answer, so both dedup
    /// keys degrade to exactly the pre-slice-4 behaviour.
    async fn missing_hashes(
        &self,
        blobs: &[String],
        trees: &[String],
    ) -> Result<MissingReport, StorageError> {
        let mut report = MissingReport {
            durable_blobs: Vec::new(),
            durable_trees: Vec::new(),
            warm: std::collections::HashSet::new(),
        };
        for blob_chunk in blobs.chunks(HAVE_CHUNK.max(1)) {
            let resp = self
                .request(reqwest::Method::POST, "/v1/cas/have")
                .json(&HaveRequest {
                    blobs: blob_chunk,
                    trees: &[],
                })
                .send()
                .await
                .map_err(Self::transport)?;
            if !resp.status().is_success() {
                return Err(Self::status_error(resp).await);
            }
            let body: HaveResponse = resp.json().await.map_err(Self::transport)?;
            match body.missing_warm {
                Some(warm) => report.warm.extend(warm),
                None => report.warm.extend(body.missing_blobs.iter().cloned()),
            }
            report.durable_blobs.extend(body.missing_blobs);
        }
        for tree_chunk in trees.chunks(HAVE_CHUNK.max(1)) {
            let resp = self
                .request(reqwest::Method::POST, "/v1/cas/have")
                .json(&HaveRequest {
                    blobs: &[],
                    trees: tree_chunk,
                })
                .send()
                .await
                .map_err(Self::transport)?;
            if !resp.status().is_success() {
                return Err(Self::status_error(resp).await);
            }
            let body: HaveResponse = resp.json().await.map_err(Self::transport)?;
            match body.missing_warm {
                Some(warm) => report.warm.extend(warm),
                None => report.warm.extend(body.missing_trees.iter().cloned()),
            }
            report.durable_trees.extend(body.missing_trees);
        }
        Ok(report)
    }

    /// Make `blobs` (hash, byte length) durable under this client's fence:
    /// each one the pack index does not hold is streamed from the Depot back
    /// into it through this client, so it seals into this drain's packs. For
    /// blobs a drain publishes without having them on its volume (the
    /// inherited-path graft, ADR 0096 §4): the Depot commits a drain record
    /// only when every published blob is durable, and an upstream root fed in
    /// by the control plane is cache-only.
    ///
    /// Streamed, one blob at a time, so the copy holds no blob in memory and
    /// stays inside the transfer byte budget whatever the blob's size (a file
    /// input path can shadow a large tracked file). The GET's bytes are not
    /// hashed here: the Depot hashes the PUT body and refuses one that does
    /// not match its address.
    pub(crate) async fn make_durable(&self, blobs: &[(String, u64)]) -> Result<(), StorageError> {
        if blobs.is_empty() {
            return Ok(());
        }
        let hashes: Vec<String> = blobs.iter().map(|(hash, _)| hash.clone()).collect();
        let missing = self.missing_hashes(&hashes, &[]).await?.durable_blobs;
        for (hash, size) in blobs.iter().filter(|(hash, _)| missing.contains(hash)) {
            // A busy Depot's 503 is answered before the body is read, but the
            // GET's stream is spent with the try, so each try reads it again.
            self.send_put(*size, move || self.durable_copy_request(hash, *size))
                .await?;
        }
        Ok(())
    }

    /// The PUT that copies blob `hash` (`size` bytes) from the Depot back into
    /// it under this client's fence, its body streamed from a GET of the blob.
    async fn durable_copy_request(
        &self,
        hash: &str,
        size: u64,
    ) -> Result<reqwest::RequestBuilder, StorageError> {
        let path = format!("/v1/cas/blobs/{hash}");
        let got = self
            .request(reqwest::Method::GET, &path)
            .send()
            .await
            .map_err(Self::transport)?;
        if !got.status().is_success() {
            return Err(Self::status_error(got).await);
        }
        // The streamed body has no length of its own, and the Depot
        // budgets a blob PUT by its Content-Length (a PUT with none takes
        // the whole budget), so the size is sent. hyper then writes a
        // length-delimited body: a stream that ends short fails the PUT
        // ("not eof"), one that runs long is cut at the length and the
        // Depot's hash check refuses it, and `put_timeout` bounds both.
        let mut put = self
            .request(reqwest::Method::PUT, &path)
            .timeout(put_timeout(size))
            .header(reqwest::header::CONTENT_LENGTH, size)
            .body(reqwest::Body::wrap_stream(got.bytes_stream()));
        if let Some(label) = self.cas_put_label() {
            put = put.header(DURABILITY_HEADER, label.as_str());
        }
        Ok(put)
    }

    /// Send a PUT of `size` bytes that `request` builds, once per try. A try
    /// is repeated only for a busy Depot when [`Self::with_busy_wait`] is on
    /// (the rule is [`busy_retry_delay`]'s); every other answer that is not a
    /// success is the error, as one try would give it.
    async fn send_put<F, Fut>(&self, size: u64, mut request: F) -> Result<(), StorageError>
    where
        F: FnMut() -> Fut,
        Fut: std::future::Future<Output = Result<reqwest::RequestBuilder, StorageError>>,
    {
        let started = std::time::Instant::now();
        loop {
            let resp = request().await?.send().await.map_err(Self::transport)?;
            if resp.status().is_success() {
                return Ok(());
            }
            let wait = if self.busy_wait {
                let retry_after = resp
                    .headers()
                    .get(reqwest::header::RETRY_AFTER)
                    .and_then(|v| v.to_str().ok());
                busy_retry_delay(
                    resp.status().as_u16(),
                    retry_after,
                    started.elapsed(),
                    put_timeout(size),
                )
            } else {
                None
            };
            let Some(wait) = wait else {
                return Err(Self::status_error(resp).await);
            };
            tracing::info!(
                url = %resp.url(),
                wait_ms = wait.as_millis() as u64,
                "the Data Depot is busy, sending the PUT again"
            );
            // Not read: the refusal is short, but nothing bounds what a
            // server sends, and dropping it only costs this connection.
            drop(resp);
            tokio::time::sleep(wait).await;
        }
    }

    /// The label this client's [`Cas`] PUTs carry: `Some(CacheOnly)` for a
    /// [`cache_only_cas`](Self::cache_only_cas) twin, otherwise `None` (no
    /// header — the Depot defaults a fenced PUT to `durable` and a fenceless
    /// one to `cache-only`).
    fn cas_put_label(&self) -> Option<Label> {
        if self.cas_cache_only {
            Some(Label::CacheOnly)
        } else {
            None
        }
    }

    /// `PUT` raw bytes under a hash the caller already computed, optionally
    /// labelled for durability (ADR-0067 part 6). `None` sends no header —
    /// the Depot's default is then fence-dependent: `durable` for a fenced
    /// PUT (old `scarab-wsfetch` compat), `cache-only` for a fenceless one
    /// (old control-plane compat).
    async fn put_bytes(
        &self,
        kind: &str,
        hash: &str,
        data: Vec<u8>,
        label: Option<Label>,
    ) -> Result<(), StorageError> {
        let size = data.len() as u64;
        let mut req = self
            .request(reqwest::Method::PUT, &format!("/v1/cas/{kind}/{hash}"))
            // A stalled upload is invisible to `read_timeout` (nothing is
            // being read while the body sends), so every PUT carries a
            // size-derived TOTAL bound (ticket e140121 F4). GETs keep
            // connect + read-idle only — their liveness is the read.
            .timeout(put_timeout(size))
            .body(data);
        if let Some(label) = label {
            req = req.header(DURABILITY_HEADER, label.as_str());
        }
        // Each try sends a copy of this request. A byte body copies without
        // copying the bytes, so a blob is held once however many tries it
        // takes (the transfer byte budget charges it once).
        let template = req.build().map_err(Self::transport)?;
        self.send_put(size, move || {
            let next = template
                .try_clone()
                .map(|r| reqwest::RequestBuilder::from_parts(self.http.clone(), r))
                .ok_or_else(|| {
                    StorageError::Backend("a PUT with a byte body could not be copied".into())
                });
            async move { next }
        })
        .await
    }

    /// Publish the in-Pod drain's outcome — `POST /v1/drains` (stage-1 drain).
    ///
    /// The Depot is the rendezvous: the helper posts this record LAST, after
    /// every byte it names is already in warm, and the control plane reads it
    /// back with [`drain_record`](Self::drain_record) instead of trusting an
    /// exec's exit code. The fence comes from the token's claims alone — there
    /// is deliberately nothing in the path or body to mismatch.
    ///
    /// Any non-2xx is an error here, including the Depot's 409 (a success
    /// record already exists for this fence — a stale retry must never
    /// overwrite a newer good one) and its 422 (the record names an address
    /// the fence's ledger or warm tier cannot back). The caller's move on
    /// failure is exit 12; classification is record-first on the control
    /// plane, so the exit code is only a hint.
    pub async fn post_drain_record(&self, rec: &DrainRecord) -> Result<(), StorageError> {
        match self.post_drain_record_classified(rec).await? {
            DrainPostOutcome::Posted | DrainPostOutcome::AlreadyPosted => Ok(()),
            DrainPostOutcome::StateIncomplete(detail) => Err(StorageError::Backend(format!(
                "workspace service 422 ({DRAIN_STATE_INCOMPLETE_CODE}): {detail}"
            ))),
        }
    }

    /// [`post_drain_record`](Self::post_drain_record), distinguishing the ONE
    /// refusal a drain may retry in-process (git-bug afb13c2): the Depot's
    /// durable-presence gate answers 422 with a machine-readable
    /// `{"code": "drain_state_incomplete", ...}` body when members of the
    /// published closure are not yet in the shared pack index — on a
    /// scattered drain they can sit in another replica's open tail pack for
    /// up to that replica's idle linger. Keyed on the `code` field only,
    /// NEVER on prose: every other 422 (ledger, closure) names a contract
    /// violation retrying cannot fix, and stays an error here.
    pub async fn post_drain_record_classified(
        &self,
        rec: &DrainRecord,
    ) -> Result<DrainPostOutcome, StorageError> {
        let resp = self
            .request(reqwest::Method::POST, "/v1/drains")
            .json(rec)
            .send()
            .await
            .map_err(Self::transport)?;
        let status = resp.status();
        if status.is_success() {
            return Ok(DrainPostOutcome::Posted);
        }
        // 409 = a success record already stands under this fence — and the
        // fence key includes `{run, step, attempt}`, so it can only be THIS
        // attempt's own record: a POST whose 2xx response was lost (a Depot
        // restart mid-response, a dropped connection) retries into 409. The
        // record is deposited, which is the entire job — so this is success
        // for exit-code honesty (ticket e140121 F5: classification is
        // record-first on the same poll, so this saves no re-drive; it stops
        // the helper reporting failure for a drain that succeeded). The
        // fenced token cannot GET the record back (`require_browse`), so
        // compare-and-confirm is not available in-Pod; 409-as-success is the
        // correct affordance. The write-once property is untouched — the
        // Depot still refused the overwrite.
        if status == reqwest::StatusCode::CONFLICT {
            return Ok(DrainPostOutcome::AlreadyPosted);
        }
        if status == reqwest::StatusCode::UNPROCESSABLE_ENTITY {
            let body = resp.text().await.unwrap_or_default();
            if let Ok(v) = serde_json::from_str::<serde_json::Value>(&body) {
                if v.get("code").and_then(|c| c.as_str()) == Some(DRAIN_STATE_INCOMPLETE_CODE) {
                    let detail = v
                        .get("detail")
                        .and_then(|d| d.as_str())
                        .unwrap_or("(no detail)")
                        .to_string();
                    return Ok(DrainPostOutcome::StateIncomplete(detail));
                }
            }
            return Err(StorageError::Backend(format!(
                "workspace service {status}: {body}"
            )));
        }
        Err(Self::status_error(resp).await)
    }

    /// Read one fence's drain record — `GET /v1/drains/{fence_key}`, where the
    /// key is [`drain_fence_key`] over the fence coordinates.
    ///
    /// The key, never path segments: a step id may contain `/` (every
    /// invoke-namespaced step is `{prefix}/{id}`, `scarab-pipeline`), so
    /// `/v1/drains/{run}/{step}/{attempt}` would produce 4+ segments, match no
    /// route, and turn an existing record into a permanent 404.
    ///
    /// The control plane's half of the rendezvous (the route wants
    /// `Scope::Browse`; this fn just presents whatever token the client holds).
    /// `Ok(None)` is the Depot's 404 — no drain has recorded anything for this
    /// fence — and it is an answer, not an error: the CP's classification
    /// treats "no record" differently from "cannot ask".
    pub async fn drain_record(
        &self,
        run: &str,
        step: &str,
        attempt: &str,
    ) -> Result<Option<DrainRecord>, StorageError> {
        let key = drain_fence_key(run, step, attempt);
        let resp = self
            .request(reqwest::Method::GET, &format!("/v1/drains/{key}"))
            .send()
            .await
            .map_err(Self::transport)?;
        if resp.status() == reqwest::StatusCode::NOT_FOUND {
            return Ok(None);
        }
        if !resp.status().is_success() {
            return Err(Self::status_error(resp).await);
        }
        resp.json()
            .await
            .map(Some)
            .map_err(|e| StorageError::Backend(format!("malformed drain record: {e}")))
    }

    /// [`Cas::ingest`] with the receipts — the drain helper's ingest.
    ///
    /// Additive over `ingest` (which now delegates here): same scan, same
    /// batched `/have`, same warm-only PUTs, same root. What it adds:
    ///
    /// - the scan's **canonical tree bytes**, children before parents — the
    ///   exact bytes whose hashes address the snapshot. [`MemoCas`] serves
    ///   `tree_entries` read-backs from these, so the in-Pod prune+identity walk
    ///   costs zero HTTP tree GETs;
    /// - the tallies a [`DrainRecord`] carries. `have_hits` counts the distinct
    ///   hashes (blobs and trees) the Depot already had — the dedup that made
    ///   the batched `/have` worth building.
    ///
    /// Errors are the same class as `ingest`'s, and an `EACCES`/`EPERM` during
    /// the walk is a hard error from `scan_dir`, never a silent skip — the
    /// scan's `read_dir`/`read`/`metadata` failures all propagate.
    pub async fn ingest_report(&self, path: &str) -> Result<IngestReport, StorageError> {
        self.ingest_report_inner(path, None, &[], None).await
    }

    /// [`ingest_report`](Self::ingest_report) for the **drain**: every scan
    /// tree is `PUT` unconditionally — the tree-level `/have` dedup is
    /// deliberately skipped (blob dedup is kept exactly as is).
    ///
    /// Why: the Depot appends a fence's write ledger ONLY on an actual
    /// `PUT /v1/cas/trees/{hash}` — never on a `/have` hit, because a
    /// `/have`-ledger would let a probe launder foreign hashes into the ledger
    /// and defeat the exfiltration protection. A dedup-skipped unchanged
    /// sub-tree would therefore never enter this fence's ledger, and the
    /// drain-record closure validation would 422 on every incremental
    /// workspace. Trees are small and a PUT requires the bytes, which is what
    /// preserves the security argument. `have_hits` consequently counts
    /// **blobs only** here — the tree question is never asked.
    ///
    /// `outputs` is the Step's declared trim (ADR-0067 part 6): the pod
    /// computes the pruned closure **locally, before uploading a byte** — the
    /// scan already produced every tree, so the prune costs zero HTTP — and
    /// labels the closure's blobs and trees `durable`, the scratch remainder
    /// `cache-only`. Empty = the whole closure publishes, all durable. The
    /// prune-minted parent trees themselves are PUT later by the caller's
    /// real prune walk (over [`MemoCas`]) and ride the durable default.
    ///
    /// `cache_dirs` are the Step's declared cache directories (ADR-0065 s1):
    /// each present dir's subtree root is surfaced in
    /// [`IngestReport::cache_roots`] (the scan computed every subtree hash
    /// bottom-up anyway), and a cache dir is **scratch even when `outputs:`
    /// is empty** — the labels are then the closure of the root with the
    /// cache dirs excluded, so evictable content never consumes pack rows. A
    /// cached dir flows via the cache, not via the workspace; pipeline
    /// validation refuses outputs ∩ cache overlap, so the declared-outputs
    /// prune already excludes them and needs no second pass.
    pub async fn drain_ingest_report(
        &self,
        path: &str,
        outputs: &[String],
        cache_dirs: &[String],
    ) -> Result<IngestReport, StorageError> {
        self.ingest_report_inner(path, Some(outputs), cache_dirs, None)
            .await
    }

    /// [`drain_ingest_report`](Self::drain_ingest_report) with the Cache's
    /// **home** Depot replica (git-bug 12e2f6b): the blobs and trees under the
    /// declared cache dirs go to `home` (deduplicated against the home's warm
    /// tier); everything else goes through `self` exactly as before. The
    /// executor picks the home from the cache key, so a later restore of the
    /// same key asks the same replica and finds the whole tree there.
    ///
    /// A home that cannot be reached is not an error: from the first failed
    /// request on, the remaining cache-dir content goes through `self`, and
    /// [`IngestReport::cache_route`] says so. The save is then a later miss,
    /// never a failed Step. Content a PUT to `self` also needs (a blob that is
    /// both under a cache dir and in the published closure) stays `durable`
    /// and goes through `self`.
    pub async fn drain_ingest_report_with_cache_home(
        &self,
        path: &str,
        outputs: &[String],
        cache_dirs: &[String],
        home: &WorkspaceClient,
    ) -> Result<IngestReport, StorageError> {
        self.ingest_report_inner(path, Some(outputs), cache_dirs, Some(home))
            .await
    }

    /// `drain`: `None` = the feed-path ingest (tree `/have` dedup, no labels);
    /// `Some(outputs)` = the drain (unconditional tree PUTs, durability labels
    /// from the local prune of `outputs`, cache dirs excluded — see
    /// [`drain_ingest_report`](Self::drain_ingest_report)).
    async fn ingest_report_inner(
        &self,
        path: &str,
        drain: Option<&[String]>,
        cache_dirs: &[String],
        cache_home: Option<&WorkspaceClient>,
    ) -> Result<IngestReport, StorageError> {
        let scan = scan_dir(std::path::Path::new(path))?;
        let dedup_trees = drain.is_none();
        let plan = match drain {
            None => LabelPlan::Unlabelled,
            Some(outputs) if outputs.is_empty() && cache_dirs.is_empty() => LabelPlan::AllDurable,
            // Declared outputs, or cache dirs: durable = the closure of the
            // root the drain publishes (ADR-0065 s1, ADR-0067 part 6) — a
            // local walk, zero HTTP; the minted parents are PUT later by the
            // caller's real `published_root` over [`MemoCas`].
            Some(outputs) => durable_label_plan(&scan, outputs, cache_dirs).await?,
        };
        // Each declared cache dir's subtree root, read straight off the scan
        // (ADR-0065 s1). Only PRESENT dirs report — a dir the step never
        // created simply saves nothing.
        let mut cache_roots: std::collections::BTreeMap<String, String> =
            std::collections::BTreeMap::new();
        if drain.is_some() && !cache_dirs.is_empty() {
            let memo = ScanTreeCas::new(&scan);
            for dir in cache_dirs {
                if let Some(sub) = subtree_root_of(&memo, &scan.root, dir)? {
                    cache_roots.insert(dir.clone(), sub);
                }
            }
        }

        // The cache-dir content and its home (git-bug 12e2f6b): every hash
        // under a present cache dir, scratch-labelled, goes to the home.
        let router = CacheRouter::new(
            plan,
            match cache_home {
                Some(home) if !cache_roots.is_empty() => {
                    let memo = ScanTreeCas::new(&scan);
                    let mut set = std::collections::HashSet::new();
                    for root in cache_roots.values() {
                        set.extend(closure_of(&memo, root.clone())?);
                    }
                    Some((home, set))
                }
                _ => None,
            },
        );
        let plan = &router;

        // One question for every blob, then upload only the misses — keyed on
        // the answer that matches each blob's PROMISE (ADR-0067 part 4):
        // durable-labelled (and unlabelled, the durable default) blobs dedup
        // against the durable pack index — a blob warm holds but no pack does
        // is NOT durable, and skipping its upload would post a record nothing
        // backs; cache-only scratch dedups against warm, the only tier it
        // ever lives in.
        let blob_hashes: Vec<String> = scan.blobs.keys().cloned().collect();
        let missing = self.missing_hashes(&blob_hashes, &[]).await?;
        let durable_missing: std::collections::HashSet<&str> =
            missing.durable_blobs.iter().map(String::as_str).collect();
        // Cache-dir blobs dedup against the HOME's warm tier — the tier the
        // restore will read. A home that cannot answer is the fallback.
        let home_missing = plan.home_missing_warm(&blob_hashes).await;
        let must_upload = |hash: &String| match plan.label_of(hash) {
            // `None` is the FEED-path ingest: a warm-seeding operation whose
            // PUTs open no pack (nothing durable can come of re-uploading),
            // so it deduplicates against warm — the tier it actually serves.
            Some(Label::CacheOnly) | None => missing.warm.contains(hash),
            Some(Label::CacheDir) => match &home_missing {
                Some(home) => home.contains(hash),
                None => missing.warm.contains(hash),
            },
            Some(Label::Durable) => durable_missing.contains(hash.as_str()),
        };
        let uploads: Vec<(String, BlobSource)> = blob_hashes
            .iter()
            .filter(|hash| must_upload(hash))
            .filter_map(|hash| scan.blobs.get(hash).cloned().map(|src| (hash.clone(), src)))
            .collect();
        let blob_hits = (blob_hashes.len() - uploads.len()) as u64;
        let blobs_uploaded = uploads.len() as u64;
        let plan = &plan;
        // Bytes in flight are BOUNDED, not just transfer count (ticket 16a7768
        // item 1): `CONCURRENCY` alone left the peak at 16 × largest blob.
        // Each transfer charges `min(len, budget)` against this semaphore
        // BEFORE reading and holds it through the PUT; a blob bigger than the
        // whole budget clamps to all of it, so it runs alone rather than
        // deadlocking (its memory is then bounded by its own size — the
        // disclosed residual on `read_blob_source`). Budget ≤ u32::MAX because
        // `acquire_many` takes a u32; 4 GiB of in-flight uploads is beyond any
        // sane setting anyway.
        let budget = self.transfer_byte_budget.clamp(1, u64::from(u32::MAX));
        let gate = tokio::sync::Semaphore::new(budget as usize);
        let gate = &gate;
        let results: Vec<Result<u64, StorageError>> = futures::stream::iter(uploads)
            .map(|(hash, source)| async move {
                let charge = source.len().min(budget) as u32;
                let _permit = gate.acquire_many(charge).await.map_err(|_| {
                    StorageError::Backend("upload byte-budget semaphore closed".into())
                })?;
                let data = read_blob_source(&source).await?;
                let len = data.len() as u64;
                plan.put(self, "blobs", &hash, data, || read_blob_source(&source))
                    .await?;
                Ok(len)
            })
            .buffer_unordered(CONCURRENCY)
            .collect()
            .await;
        let mut bytes_uploaded = 0u64;
        for result in results {
            bytes_uploaded += result?;
        }

        // Trees are already canonicalised bottom-up by the scan, so the root
        // hash is known before a single byte is uploaded. In drain mode
        // (`dedup_trees == false`) every tree is PUT whether or not warm has
        // it: only a PUT reaches the fence's write ledger, and the drain
        // record's closure validation reads that ledger.
        let tree_hits = if dedup_trees {
            let tree_hashes: Vec<String> = scan.trees.iter().map(|(h, _)| h.clone()).collect();
            // The feed-path ingest is warm seeding (see `must_upload` above),
            // so its tree dedup keys on the warm answer.
            let report = self.missing_hashes(&[], &tree_hashes).await?;
            let missing_trees: Vec<String> = tree_hashes
                .iter()
                .filter(|h| report.warm.contains(*h))
                .cloned()
                .collect();
            for (hash, bytes) in &scan.trees {
                if missing_trees.iter().any(|m| m == hash) {
                    plan.put(self, "trees", hash, bytes.clone(), || async {
                        Ok(bytes.clone())
                    })
                    .await?;
                }
            }
            (tree_hashes.len() - missing_trees.len()) as u64
        } else {
            for (hash, bytes) in &scan.trees {
                plan.put(self, "trees", hash, bytes.clone(), || async {
                    Ok(bytes.clone())
                })
                .await?;
            }
            0
        };
        let tree_bytes: u64 = scan.trees.iter().map(|(_, b)| b.len() as u64).sum();
        Ok(IngestReport {
            snapshot: Snapshot {
                root: TreeHash(scan.root),
                identity: Some(TreeHash(scan.identity)),
            },
            trees: scan.trees,
            files: scan.files,
            tree_bytes,
            blobs_uploaded,
            bytes_uploaded,
            have_hits: blob_hits + tree_hits,
            cache_roots,
            cache_route: router.route(),
        })
    }

    /// The whole subtree under `root`, in one call.
    pub async fn flat(&self, root: &TreeHash) -> Result<FlatManifest, StorageError> {
        let resp = self
            .request(
                reqwest::Method::GET,
                &format!("/v1/cas/trees/{}/flat", root.0),
            )
            .send()
            .await
            .map_err(Self::transport)?;
        if !resp.status().is_success() {
            return Err(Self::status_error(resp).await);
        }
        resp.json()
            .await
            .map_err(|e| StorageError::Backend(format!("malformed flat manifest: {e}")))
    }

    /// Apply an already-fetched [`FlatManifest`] onto `path` — the write half
    /// of [`materialize`](scarab_storage::Cas::materialize), split out (ticket
    /// 2e1a458) so the fan-in pre-pass in `scarab-wsfetch` can fetch every
    /// root's manifest ONCE (fold/classify collisions across them) and then
    /// materialize from those same manifests, never paying a second `/flat`
    /// per root. Same fidelity contract as `materialize`: restores mode,
    /// mtime, symlinks and empty directories, and overlays into an existing
    /// directory (merge-in-order, ADR-0007).
    pub async fn materialize_flat(
        &self,
        manifest: &FlatManifest,
        path: &str,
    ) -> Result<(), StorageError> {
        let root = std::path::PathBuf::from(path);
        std::fs::create_dir_all(&root).map_err(io_err)?;

        // Directories first, parents before children (the manifest guarantees
        // that order). Their mode and mtime are applied at the END, because
        // creating a child bumps a parent's mtime and a restrictive mode applied
        // now would lock this very walk out of its own subtree — so what to
        // restore is decided here and carried to the deferred pass below.
        let mut deferred: Vec<(std::path::PathBuf, Option<u32>, Option<i64>)> =
            Vec::with_capacity(manifest.dirs.len());
        for dir in &manifest.dirs {
            let target = safe_join(&root, &dir.path)?;
            // Read BEFORE the create, so a directory an earlier input left
            // read-only is seen as it was rather than as `create_dir_all` finds
            // it. Same order as `S3Storage::materialize`.
            let pre = std::fs::metadata(&target)
                .ok()
                .map(|m| m.permissions().mode() & 0o7777);
            std::fs::create_dir_all(&target).map_err(io_err)?;
            let mut restore = dir.mode.map(|m| m & 0o7777);
            // Widen for the walk if an earlier input left it read-only.
            if let Some(cur) = pre {
                if cur & 0o700 != 0o700 {
                    std::fs::set_permissions(&target, std::fs::Permissions::from_mode(cur | 0o700))
                        .map_err(io_err)?;
                    // With no recorded mode, put back exactly what was there.
                    // Without this the widening is permanent and a pre-metadata
                    // tree (`FlatDir::mode == None`, a live wire shape) silently
                    // leaves every restrictive directory at `0o700`.
                    restore = restore.or(Some(cur));
                }
            }
            deferred.push((target, restore, dir.mtime_ms));
        }

        // Files, in parallel. This is the leg s0 measured as dominant.
        //
        // The filesystem work goes through `spawn_blocking`: `std::fs` calls
        // inside a `buffer_unordered` would park the runtime's worker threads,
        // and at 50 000 files that turns "concurrent" back into "sequential with
        // extra steps" — the exact property this is here to provide.
        // Downloads whole-buffer each blob, so bytes in flight are bounded by
        // the transfer byte budget exactly as the ingest leg's uploads are
        // (ticket 16a7768 item 1): each entry charges `min(size, budget)` —
        // the manifest carries sizes — before its GET and holds the charge
        // through the write. Without this the peak was 16 × largest blob,
        // inside a fetch container that now carries a memory limit.
        let budget = self.transfer_byte_budget.clamp(1, u64::from(u32::MAX));
        let gate = tokio::sync::Semaphore::new(budget as usize);
        let gate = &gate;
        let results: Vec<Result<(), StorageError>> =
            futures::stream::iter(manifest.entries.iter().cloned())
                .map(|entry| {
                    let root = root.clone();
                    async move {
                        let charge = entry.size.min(budget) as u32;
                        let _permit = gate.acquire_many(charge).await.map_err(|_| {
                            StorageError::Backend("transfer byte-budget semaphore closed".into())
                        })?;
                        let data = self.get_blob(&entry.blob).await?;
                        tokio::task::spawn_blocking(move || write_entry(&root, &entry, &data))
                            .await
                            .map_err(|e| StorageError::Backend(e.to_string()))?
                    }
                })
                .buffer_unordered(CONCURRENCY)
                .collect()
                .await;
        for result in results {
            result?;
        }

        // Now the directory metadata, deepest first, for the reason above. A
        // descendant always sorts after its ancestor, so descending order is
        // deepest-first regardless of what order the service listed them in.
        deferred.sort_by(|a, b| b.0.cmp(&a.0));
        for (target, mode, mtime_ms) in deferred {
            apply_metadata(&target, mode, mtime_ms)?;
        }
        Ok(())
    }
}

/// The header name, as a `&'static str`.
///
/// Duplicated from `scarab_executor_k8s::workspace_token` rather than imported,
/// because this crate must not depend on the *kubernetes executor* to speak
/// HTTP — the node driver will use this client and has no business linking
/// `kube`. Two `const`s naming the same wire string is the lesser evil; the
/// acceptance test drives the client against the real service, so a divergence
/// fails immediately rather than in production.
const fn scarab_storage_workspace_token_header() -> &'static str {
    "x-scarab-workspace-token"
}

/// A response body as a [`ChunkSource`].
struct ResponseChunks(reqwest::Response);

#[async_trait]
impl ChunkSource for ResponseChunks {
    async fn next_chunk(&mut self) -> Result<Option<Vec<u8>>, StorageError> {
        match self.0.chunk().await.map_err(WorkspaceClient::transport)? {
            Some(chunk) => Ok(Some(chunk.into())),
            None => Ok(None),
        }
    }
}

#[async_trait]
impl Cas for WorkspaceClient {
    async fn put_blob(&self, data: &[u8]) -> Result<BlobHash, StorageError> {
        let hash = hash_hex(data);
        self.put_bytes("blobs", &hash, data.to_vec(), self.cas_put_label())
            .await?;
        Ok(BlobHash(hash))
    }

    async fn get_blob(&self, hash: &BlobHash) -> Result<Vec<u8>, StorageError> {
        let resp = self
            .request(reqwest::Method::GET, &format!("/v1/cas/blobs/{}", hash.0))
            .send()
            .await
            .map_err(Self::transport)?;
        if !resp.status().is_success() {
            return Err(Self::status_error(resp).await);
        }
        let bytes = resp.bytes().await.map_err(Self::transport)?.to_vec();
        // Integrity: what came back must hash to the address we asked for. The
        // service checks this on the way in; checking it again on the way out
        // costs one hash and covers everything between the two.
        if hash_hex(&bytes) != hash.0 {
            return Err(StorageError::HashMismatch);
        }
        Ok(bytes)
    }

    /// The blob's body as the service sends it, chunk by chunk, checked
    /// against the address as [`get_blob`](Cas::get_blob) checks it. The
    /// length is the response's `Content-Length`. A chunk that does not come
    /// within the client's read timeout ends the read with an error.
    async fn open_blob(&self, hash: &BlobHash) -> Result<ChunkedRead, StorageError> {
        let resp = self
            .request(reqwest::Method::GET, &format!("/v1/cas/blobs/{}", hash.0))
            .send()
            .await
            .map_err(Self::transport)?;
        if !resp.status().is_success() {
            return Err(Self::status_error(resp).await);
        }
        let len = resp.content_length();
        Ok(ChunkedRead::new(len, Box::new(ResponseChunks(resp))).verified(&hash.0, None))
    }

    async fn put_tree(&self, entries: Vec<TreeEntry>) -> Result<TreeHash, StorageError> {
        let (hash, bytes) = canonical_tree(entries)?;
        // Default (unlabelled): the one FENCED writer that comes through here
        // is the drain's prune minting its narrower parents via [`MemoCas`],
        // and those ARE the published closure — the Depot's fenced
        // absent-header default (`durable`) is the correct label, not an
        // accident. A `cache_only_cas` twin (the control plane's fenceless
        // warm leg) labels explicitly instead.
        self.put_bytes("trees", &hash.0, bytes, self.cas_put_label())
            .await?;
        Ok(hash)
    }

    async fn tree_entries(&self, hash: &TreeHash) -> Result<Vec<TreeEntry>, StorageError> {
        let resp = self
            .request(reqwest::Method::GET, &format!("/v1/cas/trees/{}", hash.0))
            .send()
            .await
            .map_err(Self::transport)?;
        if !resp.status().is_success() {
            return Err(Self::status_error(resp).await);
        }
        let bytes = resp.bytes().await.map_err(Self::transport)?;
        if hash_hex(&bytes) != hash.0 {
            // The service is supposed to return the bytes it stored, verbatim.
            // If this fires, something between the two re-serialised a tree and
            // every tree hash in that deployment is suspect.
            return Err(StorageError::HashMismatch);
        }
        serde_json::from_slice(&bytes).map_err(|e| StorageError::Backend(e.to_string()))
    }

    /// Materialize a snapshot into `path` — **one** `/flat` call plus parallel
    /// blob downloads, not a per-directory walk.
    ///
    /// Restores mode, mtime, symlinks and empty directories, and overlays into an
    /// existing directory the same way `S3Storage::materialize` does
    /// (merge-in-order, ADR-0007): a later input must be able to replace a
    /// read-only file or a symlink an earlier one left behind.
    async fn materialize(&self, tree: &TreeHash, path: &str) -> Result<(), StorageError> {
        let manifest = self.flat(tree).await?;
        self.materialize_flat(&manifest, path).await
    }

    /// Snapshot `path` into the service.
    ///
    /// Hashes locally, asks `POST /v1/cas/have` what is missing, and uploads only
    /// that — in parallel. Content-addressed dedup then saves *time*, which s0
    /// found the current implementation does not: `put_if_absent` pays a `head`
    /// round-trip per file whether or not the content is new, so a fully-deduped
    /// re-ingest measured no faster than a cold one. One batched question
    /// replaces N round-trips.
    ///
    /// Delegates to [`ingest_report`](WorkspaceClient::ingest_report) — one
    /// scan, one upload path; this port method just drops the receipts.
    async fn ingest(&self, path: &str) -> Result<Snapshot, StorageError> {
        Ok(self.ingest_report(path).await?.snapshot)
    }
}

#[async_trait]
impl ContentSource for WorkspaceClient {
    async fn missing(
        &self,
        blobs: &[BlobHash],
        trees: &[TreeHash],
    ) -> Result<(Vec<BlobHash>, Vec<TreeHash>), StorageError> {
        let blob_ids: Vec<String> = blobs.iter().map(|b| b.0.clone()).collect();
        let tree_ids: Vec<String> = trees.iter().map(|t| t.0.clone()).collect();
        // The DURABLE-set answer (ADR-0067 part 4): "missing" is what a caller
        // acts on by uploading or fetching, and the durable index is the set
        // whose misses are the unrecoverable direction to get wrong.
        let report = self.missing_hashes(&blob_ids, &tree_ids).await?;
        Ok((
            report.durable_blobs.into_iter().map(BlobHash).collect(),
            report.durable_trees.into_iter().map(TreeHash).collect(),
        ))
    }

    async fn blob_size(&self, hash: &BlobHash) -> Result<u64, StorageError> {
        let resp = self
            .request(reqwest::Method::HEAD, &format!("/v1/cas/blobs/{}", hash.0))
            .send()
            .await
            .map_err(Self::transport)?;
        if !resp.status().is_success() {
            return Err(Self::status_error(resp).await);
        }
        // Read the header, not `Response::content_length()`: for a HEAD reqwest
        // reports the (empty) body length, so the convenience accessor answers 0
        // for every blob — which would make every `getattr` report a zero-byte
        // file, and a lazy mount would then read nothing at all.
        resp.headers()
            .get(reqwest::header::CONTENT_LENGTH)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.parse::<u64>().ok())
            .ok_or_else(|| {
                StorageError::Backend("workspace service HEAD returned no content-length".into())
            })
    }

    async fn read_range(
        &self,
        hash: &BlobHash,
        offset: u64,
        len: u32,
    ) -> Result<Vec<u8>, StorageError> {
        if len == 0 {
            return Ok(Vec::new());
        }
        let last = offset + u64::from(len) - 1;
        let resp = self
            .request(reqwest::Method::GET, &format!("/v1/cas/blobs/{}", hash.0))
            .header(reqwest::header::RANGE, format!("bytes={offset}-{last}"))
            .send()
            .await
            .map_err(Self::transport)?;
        // 416 is "past the end", which for a range read is an empty short read
        // at end-of-blob, not an error.
        if resp.status() == reqwest::StatusCode::RANGE_NOT_SATISFIABLE {
            return Ok(Vec::new());
        }
        if !resp.status().is_success() {
            return Err(Self::status_error(resp).await);
        }
        // A 200 here means the service ignored the Range header and sent the
        // whole blob. Slice rather than return too much — the contract says a
        // short read is legal only at end-of-blob, never a LONG one.
        let whole = resp.status() == reqwest::StatusCode::OK;
        let bytes = resp.bytes().await.map_err(Self::transport)?.to_vec();
        if whole {
            let start = (offset as usize).min(bytes.len());
            let end = (start + len as usize).min(bytes.len());
            return Ok(bytes[start..end].to_vec());
        }
        Ok(bytes)
    }

    async fn flatten(&self, root: &TreeHash) -> Result<FlatManifest, StorageError> {
        self.flat(root).await
    }
}

/// The client behind both ports at once, for a composition root that wants to
/// hand one instance to a `Cas` consumer and a `ContentSource` consumer.
pub fn shared(client: WorkspaceClient) -> (Arc<dyn Cas>, Arc<dyn ContentSource>) {
    let shared = Arc::new(client);
    (shared.clone(), shared)
}
