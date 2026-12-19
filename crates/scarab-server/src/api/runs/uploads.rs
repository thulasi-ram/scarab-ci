//! `POST /v1/repos/{org}/{repo}/uploads` (ADR-0096 §3): a person sends a
//! file for a later Run's `type: file` input. The server stores it in
//! object storage under `uploads/<id>` and answers the Upload's id, which
//! a dispatch then names. Nothing runs here.
//!
//! Everything that can refuse the request is decided before one byte of the
//! body is read: the caller, its role, the CSRF token of a cookie session
//! and the token's operation list (in [`authorize_scoped_caller`]), that the
//! caller is a person and not an app, the file name, that the Project
//! exists and its repository is reachable, the person's unclaimed Uploads,
//! and a slot on this replica ([`UploadSlots`](crate::state::UploadSlots)).
//! The body is then read into memory, at most the cap, within a total and
//! an idle time limit. The row is stored next, counted against the person's
//! cap in the same step, and then the file in one put; the id is answered
//! only once both are stored. A put that fails deletes the row again.

use axum::body::Body;
use axum::extract::{Path, Query, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::Json;
use futures::StreamExt;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use utoipa::ToSchema;

use scarab_engine::ports::{Inserted, SignedInVia, Upload, UploadTotals, UPLOAD_TTL_MS};
use scarab_engine::{DbError, Timestamp};
use scarab_identity::{Action, PrincipalTokenKind};

use crate::api::runs::create::refuse_unreachable_repo;
use crate::auth::{authorize_scoped_caller, AuthVia, Caller};
use crate::base::error::ApiError;
use crate::state::{AppState, NoSlot};

/// The most characters a file name may have, after
/// [`clean_filename`] removed what it removes.
pub const MAX_FILENAME_CHARS: usize = 255;

/// How long storing the file in object storage may take: 503 after it.
const STORE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(60);

/// How long each clean-up step after a failed store may take: deleting the
/// key, then the row. Past it the step is left to the sweep.
const CLEANUP_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(15);

/// `?filename=<name>[&max_size=<bytes>]`. Another key is 400.
#[derive(Debug, Deserialize, utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
#[serde(deny_unknown_fields)]
pub struct UploadQuery {
    /// The file's name, shown with the Run. Control and bidirectional
    /// formatting characters are removed; empty after that, or longer than
    /// 255 characters, is 400.
    pub filename: String,
    /// The input's `max_size`, when the client knows it: a lower cap than
    /// the server's for this request. The Run checks the input's own
    /// `max_size` again when it takes the file.
    #[serde(default)]
    pub max_size: Option<u64>,
}

/// A stored Upload.
#[derive(Debug, Serialize, ToSchema)]
pub struct UploadResponse {
    /// The Upload's id: what a dispatch names for the file input.
    pub id: String,
    /// The file name as stored.
    pub filename: String,
    /// Bytes.
    pub size: u64,
    /// Lowercase hex SHA-256 of the bytes.
    pub sha256: String,
    /// Unix ms after which an Upload no Run took is deleted.
    pub expires_at: i64,
}

/// Store a file for a later Run's `type: file` input.
#[utoipa::path(
    post,
    path = "/v1/repos/{org}/{repo}/uploads",
    params(
        ("org" = String, Path, description = "the Project's org"),
        ("repo" = String, Path, description = "the Project's name"),
        UploadQuery
    ),
    request_body(
        content = String,
        content_type = "application/octet-stream",
        description = "the file's bytes"
    ),
    responses(
        (status = 201, description = "Stored. It is deleted 24 hours later unless a Run took it", body = UploadResponse),
        (status = 400, description = "no `filename`, a `filename` empty once control, bidirectional and other invisible characters are removed or longer than 255 characters, `max_size` 0, an unknown query key, or a body that ended early"),
        (status = 403, description = "the caller may not write in the Project, a cookie request without its CSRF token, an API token whose operation list does not name `repo.upload`, or an app (an OAuth token or a Plugin): only a person uploads a file"),
        (status = 404, description = "the org has no such Project"),
        (status = 408, description = "the body was not received within 2 minutes, or no bytes arrived for 30 seconds; nothing is stored. JSON `{code: \"upload_timed_out\", message}`"),
        (status = 409, description = "the repository is unreachable: its forge connection no longer covers it, so no Run of it could take the file"),
        (status = 413, description = "the body is larger than the server's cap (`SCARAB_FILE_PARAM_MAX_BYTES`, at most 10 MiB) or the request's `max_size`; nothing is stored. JSON `{code: \"upload_too_large\", message}`"),
        (status = 429, description = "the caller has as many uploads in progress on this server as allowed, or as many unclaimed Uploads, or bytes in them, as allowed; try again later"),
        (status = 503, description = "this server reads as many uploads as it allows at once, has no object storage, or could not store the file within 60 seconds; nothing is kept. Try again later")
    )
)]
pub(crate) async fn upload(
    State(st): State<AppState>,
    Path((org, repo)): Path<(String, String)>,
    Query(q): Query<UploadQuery>,
    headers: HeaderMap,
    body: Body,
) -> Result<(StatusCode, Json<UploadResponse>), ApiError> {
    let scope = scarab_identity::Scope::Project {
        org: org.clone(),
        name: repo.clone(),
    };
    let caller = authorize_scoped_caller(&st, &headers, Action::Write, Some(&scope)).await?;
    let signed_in_via = refuse_apps(&caller)?;
    let Some(store) = st.artifact_store.clone() else {
        return Err(ApiError::Unavailable(
            "this server has no object storage, so it cannot store a file".into(),
        ));
    };
    let filename = clean_filename(&q.filename).map_err(|why| ApiError::BadRequest(why.into()))?;
    if q.max_size == Some(0) {
        return Err(ApiError::BadRequest("`max_size` must be at least 1".into()));
    }
    let project = stored_project(&st, &org, &repo).await?;
    let limits = st.uploads.limits;
    let cap = q
        .max_size
        .map_or(limits.max_bytes, |m| m.min(limits.max_bytes));
    let declared = declared_length(&headers);
    if declared.is_some_and(|n| n > cap) {
        return Err(too_large(cap));
    }

    let uploader = caller.principal.subject.clone();
    let now = st.clock.now().await;
    let held = st.db.unclaimed_uploads_of(&uploader, now).await?;
    if held.count >= limits.unclaimed_count
        || held.bytes + declared.unwrap_or(0) > limits.unclaimed_bytes
    {
        return Err(unclaimed_full(
            limits.unclaimed_count,
            limits.unclaimed_bytes,
        ));
    }
    let _slot = st.uploads.try_take(&uploader).map_err(|no| match no {
        NoSlot::Person(n) => ApiError::TooManyRequests(format!(
            "you have {n} uploads in progress on this server; wait for one to finish"
        )),
        NoSlot::Replica => ApiError::Unavailable(
            "this server is reading as many uploads as it allows; try again shortly".into(),
        ),
    })?;

    let bytes = tokio::time::timeout(
        limits.body_timeout,
        read_capped(body, cap, declared, limits.idle_timeout),
    )
    .await
    .map_err(|_| {
        timed_out(format!(
            "the file was not received within {} seconds",
            limits.body_timeout.as_secs()
        ))
    })??;
    let size = bytes.len() as u64;
    let sha256 = format!("{:x}", Sha256::digest(&bytes));

    // The row first, under the per-person cap, so two uploads at once cannot
    // both pass it; the file second. A handler dropped between the two
    // leaves a row with no object, which counts until the sweep deletes it.
    let id = uuid::Uuid::new_v4().to_string();
    let object_key = format!("uploads/{id}");
    let row = Upload {
        id: id.clone(),
        org,
        project,
        object_key: object_key.clone(),
        sha256: sha256.clone(),
        size,
        filename: filename.clone(),
        uploader,
        signed_in_via,
        api_token_id: match signed_in_via {
            SignedInVia::ApiToken => caller.grant.as_ref().map(|t| t.id.clone()),
            _ => None,
        },
        created_at: now,
        expires_at: Timestamp(now.0 + UPLOAD_TTL_MS),
        claimed_by_run: None,
    };
    let limit = UploadTotals {
        count: limits.unclaimed_count,
        bytes: limits.unclaimed_bytes,
    };
    if st.db.insert_upload(&row, limit).await? == Inserted::OverLimit {
        return Err(unclaimed_full(
            limits.unclaimed_count,
            limits.unclaimed_bytes,
        ));
    }
    let stored = match tokio::time::timeout(STORE_TIMEOUT, store.put(&object_key, bytes)).await {
        Ok(Ok(())) => Ok(()),
        Ok(Err(e)) => Err(format!("could not store the file: {e}")),
        Err(_) => Err(format!(
            "could not store the file within {} seconds",
            STORE_TIMEOUT.as_secs()
        )),
    };
    if let Err(why) = stored {
        // Best effort, each within CLEANUP_TIMEOUT so a slow store does not
        // hold the slot: what is left is the sweep's and the lifecycle rule's.
        match tokio::time::timeout(CLEANUP_TIMEOUT, store.delete(&object_key)).await {
            Ok(Ok(())) => {}
            Ok(Err(e)) => {
                tracing::warn!(key = %object_key, error = %e, "upload: could not delete a file that was not stored")
            }
            Err(_) => {
                tracing::warn!(key = %object_key, "upload: deleting a file that was not stored timed out")
            }
        }
        match tokio::time::timeout(CLEANUP_TIMEOUT, st.db.forget_upload(&id)).await {
            Ok(Ok(())) => {}
            Ok(Err(e)) => {
                tracing::warn!(upload = %id, error = %e, "upload: could not delete the row of a file that was not stored")
            }
            Err(_) => {
                tracing::warn!(upload = %id, "upload: deleting the row of a file that was not stored timed out")
            }
        }
        return Err(ApiError::Unavailable(format!("{why}; nothing is kept")));
    }
    Ok((
        StatusCode::CREATED,
        Json(UploadResponse {
            id,
            filename,
            size,
            sha256,
            expires_at: row.expires_at.0,
        }),
    ))
}

/// How the caller was signed in, or 403 for an app: an OAuth token or a
/// Plugin acting for its caller. PluginApi never serves this route and an
/// OAuth token does not authenticate on the core routes, so this is the
/// second guard.
fn refuse_apps(caller: &Caller) -> Result<SignedInVia, ApiError> {
    let via = signed_in_via(caller);
    if matches!(via, SignedInVia::Oauth | SignedInVia::Plugin) {
        return Err(ApiError::Denied(
            "an app cannot upload a file; an agent can only reuse a Run's file".into(),
        ));
    }
    Ok(via)
}

/// What the `signed_in_via` column records for `caller`.
fn signed_in_via(caller: &Caller) -> SignedInVia {
    if caller.plugin_installation.is_some() {
        return SignedInVia::Plugin;
    }
    match (&caller.grant, caller.via) {
        (Some(token), _) if token.kind == PrincipalTokenKind::Oauth => SignedInVia::Oauth,
        (Some(_), _) => SignedInVia::ApiToken,
        (None, Some(AuthVia::Cookie)) => SignedInVia::Session,
        (None, Some(AuthVia::Bearer)) => SignedInVia::CliSession,
        (None, None) => SignedInVia::DevInsecure,
    }
}

/// The Project `repo` of `org`, spelled as the forge registry stores it, so
/// the Run that claims the Upload compares the same names. 404 when the org
/// has no such Project, or the server has no registry to ask; 409 when its
/// connection no longer reaches the repository, as a dispatch answers.
async fn stored_project(st: &AppState, org: &str, repo: &str) -> Result<String, ApiError> {
    let not_found = || ApiError::NotFoundWith(format!("`{org}` has no project `{repo}`"));
    let Some(connections) = st.connections.as_deref() else {
        return Err(not_found());
    };
    let project = connections
        .project_named(org, repo)
        .await
        .map_err(|e| ApiError::Db(DbError::Other(e.to_string())))?
        .ok_or_else(not_found)?;
    refuse_unreachable_repo(st, org, &project).await?;
    Ok(project)
}

/// The request's `Content-Length`, when it has a readable one.
fn declared_length(headers: &HeaderMap) -> Option<u64> {
    headers
        .get(header::CONTENT_LENGTH)?
        .to_str()
        .ok()?
        .trim()
        .parse()
        .ok()
}

/// Read `body` into memory: 413 at the first chunk past `cap`, 408 when no
/// chunk arrives for `idle`. The buffer is allocated once at `cap` (or the
/// declared length, which the HTTP layer holds the body to), so it never
/// grows by doubling.
async fn read_capped(
    body: Body,
    cap: u64,
    declared: Option<u64>,
    idle: std::time::Duration,
) -> Result<Vec<u8>, ApiError> {
    let reserve = declared.map_or(cap, |n| n.min(cap));
    let mut buf: Vec<u8> = Vec::with_capacity(reserve as usize);
    let mut stream = body.into_data_stream();
    loop {
        let next = tokio::time::timeout(idle, stream.next())
            .await
            .map_err(|_| timed_out(format!("no bytes arrived for {} seconds", idle.as_secs())))?;
        let Some(chunk) = next else {
            break;
        };
        let chunk = chunk.map_err(|e| {
            ApiError::BadRequest(format!(
                "the file's body ended early: {e}; nothing is stored"
            ))
        })?;
        if (buf.len() + chunk.len()) as u64 > cap {
            return Err(too_large(cap));
        }
        buf.extend_from_slice(&chunk);
    }
    Ok(buf)
}

fn timed_out(what: String) -> ApiError {
    ApiError::Coded {
        status: StatusCode::REQUEST_TIMEOUT,
        code: "upload_timed_out",
        message: format!("{what}; nothing is stored"),
    }
}

fn too_large(cap: u64) -> ApiError {
    ApiError::Coded {
        status: StatusCode::PAYLOAD_TOO_LARGE,
        code: "upload_too_large",
        message: format!("the file is larger than {cap} bytes; nothing is stored"),
    }
}

fn unclaimed_full(count: u64, bytes: u64) -> ApiError {
    ApiError::TooManyRequests(format!(
        "you hold as many files no Run has taken as allowed ({count} files, {bytes} bytes \
         together); they are deleted 24 hours after upload"
    ))
}

/// `raw` with the characters a file input's path may not hold removed
/// ([`scarab_pipeline::is_hidden_char`]: controls, bidirectional formatting,
/// zero-width and line and paragraph separators, each of which can make a
/// shown name read differently from its bytes), then trimmed. Err when
/// nothing is left or more than [`MAX_FILENAME_CHARS`] characters are. Path
/// separators stay: the name is only shown, never used as a path.
pub(crate) fn clean_filename(raw: &str) -> Result<String, &'static str> {
    let kept: String = raw
        .chars()
        .filter(|c| !scarab_pipeline::is_hidden_char(*c))
        .collect();
    let name = kept.trim();
    if name.is_empty() {
        return Err("`filename` is empty once control, bidirectional and other invisible characters are removed");
    }
    if name.chars().count() > MAX_FILENAME_CHARS {
        return Err("`filename` is longer than 255 characters");
    }
    Ok(name.to_string())
}

#[cfg(test)]
mod tests {
    use super::{clean_filename, MAX_FILENAME_CHARS};

    /// Kills: a control or bidirectional character kept in a shown name,
    /// a name of only such characters stored as empty, a byte count taken
    /// for the character count (a 255-character name in a script of
    /// multibyte letters refused), or 256 characters let through.
    #[test]
    fn clean_filename_strips_controls_and_counts_characters() {
        assert_eq!(
            clean_filename("  re\u{202E}lease\u{0007}\t.md\u{2066} ").unwrap(),
            "release.md"
        );
        for c in [
            '\u{061C}', '\u{200E}', '\u{200F}', '\u{202A}', '\u{202D}', '\u{2069}', '\u{200B}',
            '\u{2028}', '\u{FEFF}',
        ] {
            assert_eq!(clean_filename(&format!("a{c}b")).unwrap(), "ab", "{c:?}");
        }
        assert_eq!(clean_filename("dir/notes.md").unwrap(), "dir/notes.md");
        assert!(clean_filename("").is_err());
        assert!(clean_filename("\u{202E}\u{0000} \n").is_err());

        let at_limit = "й".repeat(MAX_FILENAME_CHARS);
        assert_eq!(clean_filename(&at_limit).unwrap(), at_limit);
        assert!(clean_filename(&"й".repeat(MAX_FILENAME_CHARS + 1)).is_err());
        assert!(clean_filename(&"a".repeat(MAX_FILENAME_CHARS + 1)).is_err());
    }
}
