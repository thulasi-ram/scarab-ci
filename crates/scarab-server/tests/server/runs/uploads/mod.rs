//! `POST /v1/repos/{org}/{repo}/uploads` (ADR-0096 §3) through the real
//! router and guard: who may upload, what is refused before the body is
//! read, the cap, the per-person and per-replica slots, the per-person cap
//! on unclaimed Uploads, and the sweep; a dispatch that names an Upload
//! (`dispatch`) and the download of a Run's file (`download`).
//!
//! Hermetic: the in-memory stores, an in-memory object store and a
//! `FakeClock`. A request's body is a stream the test controls: one that
//! records being polled shows a refusal happened before the body was read,
//! and one that waits for the test holds an upload in progress.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::task::Poll;

use axum::body::{Body, Bytes};
use axum::http::Request;
use tokio::sync::{mpsc, oneshot};

use scarab_engine::Timestamp;
use scarab_forge::{ForgeConnection, ForgeConnectionStore, ForgeKind, RepoRef};
use scarab_identity::{ApiTokenStore, PrincipalToken, PrincipalTokenKind, Role, Scope};
use scarab_server::state::UploadLimits;
use scarab_testkit::{InMemoryDb, InMemoryObjectStore};

use crate::step_up_harness::*;

mod dispatch;
pub(crate) mod download;
mod limits;
mod reuse;
mod router;
mod sweep;

const DAY: i64 = 24 * 60 * 60 * 1000;

/// The upload URI of `acme/web` (registered as `Web`) for `filename`, plus
/// `extra` query text.
fn uri(filename: &str, extra: &str) -> String {
    format!("/v1/repos/acme/web/uploads?filename={filename}{extra}")
}

/// The forge registry: `acme/Web` bound through a Forgejo connection.
pub(crate) async fn registry() -> Arc<InMemoryDb> {
    let registry = Arc::new(InMemoryDb::new());
    registry
        .put_connection(&ForgeConnection {
            id: "fj".into(),
            kind: ForgeKind::Forgejo,
            base_url: "https://forgejo.example".into(),
            credential_ref: "fj-token".into(),
            org: None,
            installation_id: None,
            account_id: None,
            account_login: None,
        })
        .await
        .unwrap();
    registry
        .upsert_repo_binding(
            "fj",
            &RepoRef {
                owner: "acme".into(),
                name: "Web".into(),
            },
            "acme",
            "Web",
        )
        .await
        .unwrap();
    registry
}

struct World {
    h: Harness,
    store: Arc<InMemoryObjectStore>,
    registry: Arc<InMemoryDb>,
}

/// The harness with the registry, an object store and `limits`; wes a
/// Member of `acme`, rita a Viewer.
async fn world(limits: UploadLimits) -> World {
    let registry = registry().await;
    let store = Arc::new(InMemoryObjectStore::new());
    let (r, s) = (registry.clone(), store.clone());
    let h = harness_with(move |st| {
        st.with_forge_connections(r)
            .with_artifact_store(s)
            .with_upload_limits(limits)
    });
    h.grant("wes", Scope::Org("acme".into()), Role::Member)
        .await;
    h.grant("rita", Scope::Org("acme".into()), Role::Viewer)
        .await;
    World { h, store, registry }
}

impl World {
    /// How many Upload objects are stored.
    async fn objects(&self) -> usize {
        use scarab_storage::ObjectStore;
        self.store.list_objects("uploads/").await.unwrap().len()
    }

    /// How many unclaimed Uploads `who` holds now.
    async fn rows_of(&self, who: &str) -> u64 {
        use scarab_engine::stores::UploadStore;
        self.h
            .db
            .unclaimed_uploads_of(who, Timestamp(self.h.now().await))
            .await
            .unwrap()
            .count
    }
}

/// An object store whose every put fails, counting the deletes it is
/// asked for.
#[derive(Default)]
struct FailingPut {
    deletes: std::sync::atomic::AtomicUsize,
}

impl FailingPut {
    fn deletes(&self) -> usize {
        self.deletes.load(Ordering::SeqCst)
    }
}

#[async_trait::async_trait]
impl scarab_storage::ObjectStore for FailingPut {
    async fn get(&self, _key: &str) -> Result<Vec<u8>, scarab_storage::StorageError> {
        Err(scarab_storage::StorageError::NotFound)
    }
    async fn put(&self, _key: &str, _data: Vec<u8>) -> Result<(), scarab_storage::StorageError> {
        Err(scarab_storage::StorageError::Backend(
            "the bucket is down".into(),
        ))
    }
    async fn delete(&self, _key: &str) -> Result<(), scarab_storage::StorageError> {
        self.deletes.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }
    async fn list_objects(
        &self,
        _prefix: &str,
    ) -> Result<Vec<scarab_storage::StoredObject>, scarab_storage::StorageError> {
        Ok(Vec::new())
    }
}

/// How a request authenticates.
enum Auth<'a> {
    Nobody,
    Cookie(&'a Sess),
    /// The session cookie without its CSRF header.
    CookieWithoutCsrf(&'a Sess),
    Bearer(&'a str),
}

fn upload_req(uri: &str, auth: Auth<'_>, body: Body) -> Request<Body> {
    let mut b = Request::builder()
        .method("POST")
        .uri(uri)
        .header("content-type", "application/octet-stream");
    b = match auth {
        Auth::Nobody => b,
        Auth::Cookie(s) => b
            .header("cookie", format!("scarab_session={}", s.id))
            .header("x-csrf-token", &s.csrf),
        Auth::CookieWithoutCsrf(s) => b.header("cookie", format!("scarab_session={}", s.id)),
        Auth::Bearer(t) => b.header("authorization", format!("Bearer {t}")),
    };
    b.body(body).unwrap()
}

/// A body that records being polled and holds nothing.
fn tripwire_body() -> (Body, Arc<AtomicBool>) {
    let polled = Arc::new(AtomicBool::new(false));
    let flag = polled.clone();
    let stream = futures::stream::poll_fn(move |_| {
        flag.store(true, Ordering::SeqCst);
        Poll::Ready(None::<Result<Bytes, std::io::Error>>)
    });
    (Body::from_stream(stream), polled)
}

/// A body that says when it is first polled (the handler holds a slot and
/// reads), then yields what the test sends and ends when the sender drops.
fn gated_body() -> (
    Body,
    oneshot::Receiver<()>,
    mpsc::Sender<Result<Bytes, std::io::Error>>,
) {
    let (first_poll, polled) = oneshot::channel();
    let mut first_poll = Some(first_poll);
    let (tx, mut rx) = mpsc::channel(1);
    let stream = futures::stream::poll_fn(move |cx| {
        if let Some(signal) = first_poll.take() {
            let _ = signal.send(());
        }
        rx.poll_recv(cx)
    });
    (Body::from_stream(stream), polled, tx)
}

/// `owner`'s token `id` at `acme` (Member ceiling), of `kind`, limited to
/// `operations` when given. Returns its plaintext.
async fn token(
    h: &Harness,
    owner: &str,
    id: &str,
    kind: PrincipalTokenKind,
    operations: Option<&[&str]>,
) -> String {
    let plaintext = format!("scarab_pat_{id}_0123456789abcdef0123456789abcdef");
    let now = h.now().await;
    let record = PrincipalToken {
        id: id.into(),
        name: format!("ci-{id}"),
        owner_subject: owner.into(),
        scope: Scope::Org("acme".into()),
        role: Role::Member,
        expires_at: now + 30 * DAY,
        created_by: owner.into(),
        created_at: now,
        last_used_at: None,
        use_count: 0,
        revoked_at: None,
        kind,
        operations: operations.map(|list| list.iter().map(|o| o.to_string()).collect()),
        audience: (kind == PrincipalTokenKind::Oauth).then(|| format!("{PUBLIC_URL}/mcp")),
        oauth_client: None,
    };
    h.tokens
        .put(&record, &record.stored_hash(&plaintext))
        .await
        .unwrap();
    plaintext
}
