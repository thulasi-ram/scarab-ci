//! Uploads (ADR-0096 §3): a file a person sent for a later Run's `type:
//! file` input, held in object storage under `uploads/<id>` until a Run
//! claims it or it expires. The row records who sent it, how they were
//! signed in, its size and its SHA-256; the bytes stay in object storage.

use async_trait::async_trait;

use crate::{DbError, RunId, Timestamp};

/// How long an unclaimed Upload is kept: 24 hours from when it was stored.
pub const UPLOAD_TTL_MS: i64 = 24 * 60 * 60 * 1000;

/// How long past its expiry the sweep leaves an unclaimed Upload: 15
/// minutes, so a Run's claim that checked `expires_at > now` on a replica
/// whose clock is behind never finds its Upload deleted under it.
pub const UPLOAD_SWEEP_GRACE_MS: i64 = 15 * 60 * 1000;

/// How the person who sent an Upload was signed in. Stored as
/// [`as_str`](Self::as_str); the table's CHECK holds the same names.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SignedInVia {
    /// A browser cookie session.
    Session,
    /// A login session presented as a Bearer credential (the CLI).
    CliSession,
    /// An issued API token.
    ApiToken,
    /// An OAuth PrincipalToken granted to an app. Nothing stores one yet:
    /// the endpoint refuses apps.
    Oauth,
    /// A Plugin acting for its caller. Nothing stores one yet.
    Plugin,
    /// The synthetic Owner of a server started with `SCARAB_DEV_INSECURE`
    /// and no login: nobody signed in.
    DevInsecure,
}

impl SignedInVia {
    /// The stored name.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Session => "session",
            Self::CliSession => "cli_session",
            Self::ApiToken => "api_token",
            Self::Oauth => "oauth",
            Self::Plugin => "plugin",
            Self::DevInsecure => "dev_insecure",
        }
    }

    /// The value a stored name reads as; `None` for a name this binary does
    /// not know, which a reader refuses rather than defaults.
    pub fn parse(name: &str) -> Option<Self> {
        match name {
            "session" => Some(Self::Session),
            "cli_session" => Some(Self::CliSession),
            "api_token" => Some(Self::ApiToken),
            "oauth" => Some(Self::Oauth),
            "plugin" => Some(Self::Plugin),
            "dev_insecure" => Some(Self::DevInsecure),
            _ => None,
        }
    }
}

/// One Upload, as stored.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Upload {
    /// A random UUID: the Upload's only handle, never derived from input.
    pub id: String,
    /// The Project's org and name, as the forge registry spells them.
    pub org: String,
    pub project: String,
    /// Where the bytes are in object storage: `uploads/<id>`.
    pub object_key: String,
    /// Lowercase hex SHA-256 of the bytes.
    pub sha256: String,
    pub size: u64,
    /// The name the client sent, control and bidi characters removed. For
    /// display only: nothing derives a path from it.
    pub filename: String,
    /// The sender's Principal id.
    pub uploader: String,
    pub signed_in_via: SignedInVia,
    /// The issued token's id, when [`SignedInVia::ApiToken`].
    pub api_token_id: Option<String>,
    pub created_at: Timestamp,
    pub expires_at: Timestamp,
    /// The Run that took it as a file input; `None` while unclaimed.
    pub claimed_by_run: Option<RunId>,
}

/// What one person holds in unclaimed, unexpired Uploads.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct UploadTotals {
    pub count: u64,
    pub bytes: u64,
}

impl UploadTotals {
    /// No cap: what a caller that counts nothing passes as a limit.
    pub const UNLIMITED: Self = Self {
        count: u64::MAX,
        bytes: u64::MAX,
    };
}

/// What [`UploadStore::insert_upload`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Inserted {
    Stored,
    /// Not stored: the uploader's unclaimed, unexpired Uploads would pass
    /// the limit with it.
    OverLimit,
}

/// The Upload rows.
#[async_trait]
pub trait UploadStore: Send + Sync {
    /// Store a new Upload unless its uploader already holds `limit.count`
    /// unclaimed Uploads that expire after its `created_at`, or those and
    /// it together would hold more than `limit.bytes`. The count and the
    /// insert are one step per uploader: two inserts at once cannot both
    /// pass the limit. Its id is new: a second insert of one id fails.
    async fn insert_upload(
        &self,
        upload: &Upload,
        limit: UploadTotals,
    ) -> Result<Inserted, DbError>;

    /// Delete the unclaimed Upload `id`: one whose file could not be
    /// stored. A claimed Upload is kept. No-op when there is none.
    async fn forget_upload(&self, id: &str) -> Result<(), DbError>;

    /// The Upload `id`, claimed or not; `None` when there is none.
    async fn upload(&self, id: &str) -> Result<Option<Upload>, DbError>;

    /// How many unclaimed Uploads `uploader` holds that expire after `now`,
    /// and their bytes: what the endpoint's per-person cap counts.
    async fn unclaimed_uploads_of(
        &self,
        uploader: &str,
        now: Timestamp,
    ) -> Result<UploadTotals, DbError>;

    /// Delete at most `limit` unclaimed Uploads that expired before
    /// `before` (strictly), and answer them. Row by row atomic: an Upload a
    /// Run claims while this runs is either claimed (and kept) or deleted
    /// (and the claim finds nothing), never deleted after it was claimed.
    async fn take_expired_unclaimed_uploads(
        &self,
        before: Timestamp,
        limit: u32,
    ) -> Result<Vec<Upload>, DbError>;
}
