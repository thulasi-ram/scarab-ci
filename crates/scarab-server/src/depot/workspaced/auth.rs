//! Authentication and tree-read authorization: the workspace token, the
//! fence a write is under, its write ledger, and the hash and address checks.

use crate::depot::workspaced::fence_key;
use std::collections::HashSet;

use axum::extract::FromRequestParts;
use axum::http::request::Parts;
use axum::http::HeaderMap;

use scarab_executor_k8s::workspace_token::{
    self, Fence, Scope, WorkspaceClaims, WorkspaceTokenError, WORKSPACE_TOKEN_HEADER,
};

use crate::depot::workspaced::fence_rows_error;
use crate::depot::workspaced::{now_secs, WorkspaceState, WsError};

// ---------------------------------------------------------------------------
// Authentication
// ---------------------------------------------------------------------------

/// The verified claims of a request's workspace token, as an extractor.
///
/// Every `/v1/cas/*` and `/v1/drains` handler takes this, **before** its body
/// extractor. axum runs a handler's extractors in argument order and polls the
/// body only in the last one, so a request with no token or a bad one gets its
/// 401 before a byte of its body is read. When the check sat on a handler's
/// first line, the `Bytes` or `Json` extractor had already buffered the body
/// (up to 2 GiB on the blob route) for any client that could reach the
/// Service, which every Step Pod can.
pub(super) struct Authenticated(pub(super) WorkspaceClaims);

impl FromRequestParts<WorkspaceState> for Authenticated {
    type Rejection = WsError;

    async fn from_request_parts(
        parts: &mut Parts,
        state: &WorkspaceState,
    ) -> Result<Self, Self::Rejection> {
        authenticate(state, &parts.headers).map(Authenticated)
    }
}

/// Verify the `x-scarab-workspace-token` header. Reached only through
/// [`Authenticated`], so no handler can check the token after reading its
/// body.
///
/// A rejection is logged with the fence when one is legible, because "a Step is
/// getting 401s from the workspace service" is otherwise indistinguishable from
/// "the service is down" in an incident.
fn authenticate(state: &WorkspaceState, headers: &HeaderMap) -> Result<WorkspaceClaims, WsError> {
    let raw = headers
        .get(WORKSPACE_TOKEN_HEADER)
        .and_then(|v| v.to_str().ok())
        .ok_or_else(|| {
            tracing::warn!(
                header = WORKSPACE_TOKEN_HEADER,
                "workspace service: 401 — no workspace token presented"
            );
            WsError::Unauthorized
        })?;
    workspace_token::verify(&state.token_secret, raw, now_secs()).map_err(|e| {
        // The claims are unverified in the failure case, so nothing from the
        // token is logged except which check failed — a forged token must not
        // be able to write arbitrary text into our logs.
        match &e {
            WorkspaceTokenError::Expired { exp, now } => {
                tracing::warn!(exp, now, "workspace service: 401 — workspace token expired")
            }
            other => tracing::warn!(
                reason = %other,
                "workspace service: 401 — workspace token rejected"
            ),
        }
        WsError::Unauthorized
    })
}

/// The fence a token *carries*, as opposed to the placeholder every token has.
///
/// A Step's `Read` token is fenced by construction ([`workspace_token::step_claims`]);
/// the control plane's Browse token holds `-/-/-` and no fence-keyed decision —
/// a ledger append, a drain record's address, the prepare fence comparison —
/// may ever be made from that placeholder.
pub(super) fn fence_claim(claims: &WorkspaceClaims) -> Option<&Fence> {
    match claims.scope {
        Scope::Read => Some(&claims.fence),
        Scope::Browse => None,
    }
}

/// Refuse everything that is a **control-plane** operation to any token that is
/// not the control plane's own scope. Its one user today is the drain-record
/// read (git-bug `212bb13`): a fenced Step token must not read another
/// fence's addresses.
pub(super) fn require_browse(
    claims: &WorkspaceClaims,
    refusal: &'static str,
) -> Result<(), WsError> {
    if matches!(claims.scope, Scope::Browse) {
        return Ok(());
    }
    tracing::warn!(
        run = %claims.fence.run,
        step = %claims.fence.step,
        attempt = %claims.fence.attempt,
        refusal,
        "workspace service: 403 — a fenced token asked for a control-plane operation"
    );
    Err(WsError::ScopeForbidden(refusal))
}

/// This fence's write ledger, read from **Postgres** (`depot_fence_writes`,
/// ADR-0067 part 2) — shared across replicas, deliberately: closure validation
/// must see the fence's writes whichever replica the trees were PUT through,
/// and a Depot restart must not forget them while the fence's drain record is
/// still unconsumed. No rows is an empty ledger; a query failure is the
/// database failing, never a miss (same rule as [`warm_has`]). Every address
/// in a row is normalized bare hex — [`valid_address`] runs at the handler
/// edge, so tagged spellings never reach here.
pub(super) async fn read_ledger(
    state: &WorkspaceState,
    fence: &Fence,
) -> Result<HashSet<String>, WsError> {
    let rows: Vec<String> =
        sqlx::query_scalar("SELECT tree_address FROM depot_fence_writes WHERE fence_key = $1")
            .bind(fence_key(fence))
            .fetch_all(&state.db)
            .await
            .map_err(|e| fence_rows_error("read ledger", e))?;
    Ok(rows.into_iter().collect())
}

/// Append one tree hash to a fence's write ledger. One row per PUT; a
/// duplicate REFRESHES the row's `written_at` rather than being dropped
/// (`ON CONFLICT DO UPDATE`, git-bug ad79c90): the pack reclaimer's staleness
/// bound leans on "any live drain refreshes its fence's ledger", and a
/// re-driven drain re-PUTs every closure tree (identical content included) —
/// with `DO NOTHING` those re-PUTs would leave `written_at` at first-upload
/// time and a long crash-resume chain could look quiet while alive. The cost
/// is one WAL'd row update per duplicate tree PUT, bounded by the drain's own
/// upload volume. A failure fails the PUT — the client's re-PUT is
/// idempotent, and a tree stored without its ledger row would 422 that
/// fence's own drain record later, which is the worse diagnosis.
pub(super) async fn ledger_append(
    state: &WorkspaceState,
    fence: &Fence,
    hash: &str,
) -> Result<(), WsError> {
    sqlx::query(
        "INSERT INTO depot_fence_writes (fence_key, tree_address, written_at) \
         VALUES ($1, $2, $3) ON CONFLICT (fence_key, tree_address) \
         DO UPDATE SET written_at = EXCLUDED.written_at",
    )
    .bind(fence_key(fence))
    .bind(hash)
    .bind(now_secs())
    .execute(&state.db)
    .await
    .map_err(|e| fence_rows_error("append ledger", e))?;
    Ok(())
}

/// Which tree-reading route is asking [`authorize_tree`] — threaded explicitly,
/// because the two routes read *different amounts of content* under one hash and
/// the ledger arm may only vouch for one of them.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum TreeRead {
    /// `GET /v1/cas/trees/{hash}` — the single tree's verbatim bytes.
    Single,
    /// `GET /v1/cas/trees/{hash}/flat` — a server-side walk of everything
    /// reachable from the hash (tiered, with cold fall-through).
    Flat,
}

/// Check an authenticated token may read this tree: the snapshot roots it
/// was minted with, or — for a fenced token, on the **single-tree GET only** —
/// a tree **its own fence wrote** (the write ledger, git-bug `212bb13`: the
/// drain canonicalises trees locally and its residual read-backs are of trees
/// it just PUT, which are in no roots claim because they did not exist at mint
/// time).
///
/// The ledger arm deliberately does NOT authorize `/flat`. `put_tree` appends
/// the ledger without verifying a tree's children exist or are the fence's own
/// — a content address is not a secret, so a fence can PUT a parent naming a
/// FOREIGN tree hash it merely learned. The ledger therefore vouches only for
/// the exact bytes that fence uploaded (the single GET of the ledgered hash),
/// never for a server-side walk of everything reachable from them: `/flat`
/// requires the roots claim or Browse. Both production fenced readers are
/// unaffected — the fetch init container calls `/flat` WITH roots claims, and
/// the drain helper never calls `/flat` (MemoCas plus single GETs).
pub(super) async fn authorize_tree(
    state: &WorkspaceState,
    claims: WorkspaceClaims,
    hash: &str,
    read: TreeRead,
) -> Result<WorkspaceClaims, WsError> {
    if claims.may_read_tree(hash) {
        return Ok(claims);
    }
    if read == TreeRead::Single {
        if let Some(fence) = fence_claim(&claims) {
            if read_ledger(state, fence).await?.contains(hash) {
                return Ok(claims);
            }
        }
    }
    tracing::warn!(
        run = %claims.fence.run,
        step = %claims.fence.step,
        attempt = %claims.fence.attempt,
        tree = %hash,
        flat = read == TreeRead::Flat,
        "workspace service: 403 — tree root is in neither this token's roots claim nor \
         (for a single-tree GET) its fence's write ledger"
    );
    Err(WsError::Forbidden)
}

/// A content hash as it may appear in a URL: exactly 64 lowercase hex chars.
///
/// The **only** thing standing between a URL path segment and this service's
/// filesystem. Axum will not match a `/` inside a single segment, but a hash is
/// also used to build a `PathBuf`, and "the router probably prevents it" is not
/// how a path-traversal guard should read.
pub(super) fn valid_hash(hash: &str) -> Result<(), WsError> {
    if hash.len() == 64
        && hash
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    {
        Ok(())
    } else {
        Err(WsError::BadRequest(
            "hash must be 64 lowercase hex characters".into(),
        ))
    }
}

/// A content address as it may arrive on the wire: [`valid_hash`] hex,
/// optionally algorithm-tagged (`sha256:<hex>`, ADR-0067 part 12).
///
/// Returns the normalized **bare** hex, and that normalization happens once,
/// here, at the handler edge: storage keys (`blobs/<hex>`, `trees/<hex>`),
/// ledger entries and every `PathBuf` below this line stay bare, so a tagged
/// and a bare spelling of one object can never fork into two identities. An
/// unknown tag (`blake3:`) is a 400, fail-closed — never filed under a
/// SHA-256 key its bytes do not hash to.
pub(super) fn valid_address(address: &str) -> Result<String, WsError> {
    let (_algo, hex) =
        scarab_storage::parse_address(address).map_err(|e| WsError::BadRequest(e.to_string()))?;
    valid_hash(hex)?;
    Ok(hex.to_string())
}
