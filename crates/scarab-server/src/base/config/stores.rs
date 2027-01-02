//! Where step data lives and moves: the object store, the results-egress
//! sidecar and the workspace service (Depot) settings.

use crate::base::config::error::ConfigError;

/// The default inode floor: the sweep keeps at least this percentage of the
/// warm filesystem's inodes free (`SCARAB_WORKSPACE_WARM_MIN_FREE_INODES_PERCENT`).
///
/// 10% mirrors the byte budget's 10% headroom. On the chart's default 20Gi
/// ext4 volume (1,310,720 inodes) it is 131,072 inodes; the install in
/// git-bug 6daae1d wrote about 890K new tree objects a day, roughly 620 a
/// minute, so the floor is hours of writes while the sweep runs every minute.
pub const DEFAULT_WARM_MIN_FREE_INODES_PERCENT: u8 = 10;

/// S3/MinIO object-store settings (selected by `SCARAB_S3_BUCKET`).
#[derive(Debug, Clone)]
pub struct S3Config {
    pub bucket: String,
    /// Empty = real AWS (the SDK default endpoint).
    pub endpoint: String,
    pub region: String,
    /// `(access_key, secret_key)`. `None` = AWS's ambient credential chain
    /// (IRSA web identity, EKS Pod Identity, instance role, `AWS_*` keys).
    pub static_keys: Option<(String, String)>,
}

/// Which object store backs logs/artifacts.
#[derive(Debug, Clone)]
pub enum StoreConfig {
    /// S3/MinIO — the dev harness and production.
    S3(S3Config),
    /// A local directory — zero-dependency dev.
    LocalDir(String),
}

/// Results-egress sidecar wiring (ADR-0042); present only when
/// `SCARAB_RESULTS_TOKEN_SECRET` is set.
#[derive(Debug, Clone)]
pub struct ResultsEgressConfig {
    /// Shared HMAC secret: mints the sidecar's fence token and verifies it at
    /// the ingest endpoint.
    pub token_secret: Vec<u8>,
    /// Base URL the sidecar posts results to.
    pub api_url: String,
    /// The sidecar container image.
    pub sidecar_image: String,
}

/// Workspace service wiring (ADR-0061), present when
/// `SCARAB_WORKSPACE_TOKEN_SECRET` is set. Mirrors [`ResultsEgressConfig`]:
/// one shared HMAC secret both mints the token a Step Pod carries and verifies
/// it at the service.
///
/// **Vocabulary**: this configures access to **Workspace Snapshots** — the
/// immutable content-addressed trees that flow along DAG edges — never to a
/// **Workspace**, which is the mutable pod-local filesystem a Step executes in
/// (CONTEXT.md §4.2). The knob names keep the service's name; the data they
/// point at is snapshots.
#[derive(Debug, Clone)]
pub struct WorkspaceServiceConfig {
    /// Shared HMAC secret for the workspace token (ADR-0061). Deliberately NOT
    /// the results-egress secret: that one carries no verb and never expires,
    /// and sharing it would let the workspace service forge step results.
    pub token_secret: Vec<u8>,
    /// Base URL of the workspace service: a Step Pod's helpers dial it
    /// (injected into the fetcher and the in-Pod drain), and so does this
    /// process's Depot client (drain-record reads, the warm CAS leg).
    pub url: String,
    /// The **warm tier's** directory: the persistent volume the service holds
    /// its content-addressed store on. Only meaningful for `--role workspace`.
    pub data_dir: String,
    /// The **fetcher** image a Step Pod's init container runs to pull its input
    /// snapshots from the service (ADR-0061 s3-feed). Digest-pin in production,
    /// as a library pins its images.
    ///
    /// ⚠ A temporally-ordered stepping stone, not the design: it is *eager*, and
    /// the CSI/FUSE node driver replaces it — at which point this knob, the image
    /// and `WorkspaceFetch` all disappear together (git-bug 0628369).
    pub fetcher_image: String,
    /// Warm-tier space bound in bytes (git-bug cba7165): over it the Depot's
    /// LRU sweep evicts back to its low-water mark. `None` = 90% of the warm
    /// volume's `statvfs` capacity, resolved at boot — the right default on a
    /// dedicated PVC and **effectively unbounded on a shared disk**, so dev
    /// modes set an explicit value. Only meaningful for `--role workspace`.
    pub warm_budget_bytes: Option<u64>,
    /// The share of the warm filesystem's inodes the Depot's sweep keeps free
    /// (git-bug 6daae1d), in percent: under it the sweep evicts too, even
    /// with bytes under budget. Default 10; `0` turns the inode floor off. A
    /// filesystem that reports no inode table (`f_files == 0`) has no floor
    /// whatever this says. Only meaningful for `--role workspace`.
    pub warm_min_free_inodes_percent: u8,
    /// Requests==limits CPU (millicpu) for BOTH wsfetch helper containers —
    /// the fetch init container and the egress hold/drain sidecar (ticket
    /// 16a7768 item 1). `None` = axis unset, and the executor gives the
    /// helpers a 50m CPU request with no limit (git-bug e8b5967). Default
    /// unset: a CPU limit throttles the drain's hashing and the 5-minute
    /// drain clock is already the liveness bound.
    pub helper_cpu_millis: Option<u32>,
    /// Requests==limits memory (MiB) for both wsfetch helper containers.
    /// **Default unset** (e140121 review fix: a defaulted-on 512Mi limit was
    /// a behavior change that could OOM-loop a workspace holding one
    /// file over 512Mi). When set it also derives the helper's
    /// transfer byte budget (HALF the limit —
    /// `SCARAB_WORKSPACE_TRANSFER_BUDGET_BYTES`), so the k8s limit and the
    /// client's in-flight byte cap move on one knob. Unset, the client's own
    /// 256 MiB default budget bounds transfer memory. Residual, disclosed: the
    /// helper whole-reads each file, so a single workspace file approaching
    /// the limit needs it raised. `None` (= env unset or `0`) = no derived
    /// budget, and the executor's defaults: a 64 MiB request and a 4096 MiB
    /// limit (git-bug e8b5967, set high for the single-large-file case above).
    pub helper_memory_mib: Option<u32>,
    /// Blob-read authorization mode (`SCARAB_DEPOT_BLOB_AUTHZ`, ticket
    /// 52ef3aa). Unset = [`BlobAuthzMode::default`]. Only meaningful for
    /// `--role workspace`.
    pub blob_authz: BlobAuthzMode,
    /// Each Cache's home Depot replica (git-bug 12e2f6b), from
    /// `SCARAB_WORKSPACE_REPLICAS` and `SCARAB_WORKSPACE_HOME_URL_TEMPLATE`.
    /// `None` at one replica or with no template: caches use [`url`](Self::url)
    /// like everything else.
    pub cache_home: Option<scarab_executor_k8s::cache_home::CacheHome>,
}

/// Blob-read authorization mode on the Depot (`SCARAB_DEPOT_BLOB_AUTHZ`,
/// ticket 52ef3aa): whether a blob GET/HEAD/Range needs only a valid token, or
/// one whose roots reach the blob (a per-token allowlist of the blob closure
/// of the token's `roots` claim).
///
/// `Enforce` is the shipped default since git-bug 0543d7c: without it a Step
/// that knows a content hash reads another Org's file. `Log` computes the
/// IDENTICAL allowlist — same `/flat` piggyback population, same fallback
/// closure walk — and only the deny site differs (a counter and a sampled warn
/// instead of a 403), so an operator who meets a refusal can switch to it and
/// see which reads are affected
/// (`scarab_depot_blob_authz_would_deny_total`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum BlobAuthzMode {
    /// Authenticated-only blob reads — the pre-ticket behavior. No allowlist
    /// work at all (no population, no walks, no counters).
    Off,
    /// Compute the allowlist and count/log would-denies; never refuse.
    Log,
    /// Refuse (403) a blob read outside the token's roots closure.
    #[default]
    Enforce,
}

impl BlobAuthzMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Log => "log",
            Self::Enforce => "enforce",
        }
    }

    pub(super) fn parse(s: &str) -> Option<Self> {
        match s {
            "off" => Some(Self::Off),
            "log" => Some(Self::Log),
            "enforce" => Some(Self::Enforce),
            _ => None,
        }
    }
}

/// What the server does with the Depot's packs once they are past their
/// retention (`SCARAB_DEPOT_EXPIRY`, chart `retention.depotExpiry`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum DepotExpiry {
    /// Delete what no record needs any more.
    #[default]
    On,
    /// Delete nothing, and log once an hour what [`Self::On`] could delete.
    Report,
    /// Delete nothing and count nothing.
    Off,
}

impl DepotExpiry {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::On => "on",
            Self::Report => "report",
            Self::Off => "off",
        }
    }

    /// Unset or blank is the default. Any other unknown word is refused: a
    /// typo in `off` must not delete.
    pub(crate) fn from_env(env: &impl Fn(&str) -> Option<String>) -> Result<Self, ConfigError> {
        let raw = env("SCARAB_DEPOT_EXPIRY").unwrap_or_default();
        match raw.trim() {
            "" => Ok(Self::default()),
            "on" => Ok(Self::On),
            "report" => Ok(Self::Report),
            "off" => Ok(Self::Off),
            other => Err(ConfigError::InvalidDepotExpiry(other.to_string())),
        }
    }
}

/// The most stored outputs one expiry pass deletes, unless
/// `SCARAB_DEPOT_EXPIRY_BATCH` says another number.
const DEPOT_EXPIRY_BATCH: u32 = 100;

/// Unset or blank is the default. 0 is refused: `report` and `off` say that.
pub(super) fn depot_expiry_batch(
    env: &impl Fn(&str) -> Option<String>,
) -> Result<u32, ConfigError> {
    let raw = env("SCARAB_DEPOT_EXPIRY_BATCH").unwrap_or_default();
    match raw.trim() {
        "" => Ok(DEPOT_EXPIRY_BATCH),
        batch => batch
            .parse()
            .ok()
            .filter(|n| (1..=1000).contains(n))
            .ok_or_else(|| ConfigError::InvalidDepotExpiryBatch(batch.to_string())),
    }
}

/// The default of `SCARAB_RETENTION_RUN_DAYS`: a year, and the time an audit of
/// that year takes to start.
pub const DEFAULT_RUN_RETENTION_DAYS: u32 = 400;

/// What the server does about Runs that ended a while ago
/// (`SCARAB_RUN_EXPIRY`, chart `retention.runExpiry`). It deletes none.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum RunExpiry {
    /// Count them once a day and log what the count says.
    #[default]
    Report,
    /// Count nothing.
    Off,
}

impl RunExpiry {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Report => "report",
            Self::Off => "off",
        }
    }

    /// Unset or blank is the default. `on` has a message of its own: who sets it
    /// expects a deletion.
    pub(crate) fn from_env(env: &impl Fn(&str) -> Option<String>) -> Result<Self, ConfigError> {
        let raw = env("SCARAB_RUN_EXPIRY").unwrap_or_default();
        match raw.trim() {
            "" => Ok(Self::default()),
            "report" => Ok(Self::Report),
            "off" => Ok(Self::Off),
            "on" => Err(ConfigError::RunExpiryCannotDelete),
            other => Err(ConfigError::InvalidRunExpiry(other.to_string())),
        }
    }
}

/// `SCARAB_RUN_FILE_DELETION`: whether an admin can delete the files of one Run
/// before their period is over. Unset or blank is on. Another word than `on` and
/// `off` is refused: a typo in `off` must not delete.
pub(super) fn run_file_deletion(
    env: &impl Fn(&str) -> Option<String>,
) -> Result<bool, ConfigError> {
    let raw = env("SCARAB_RUN_FILE_DELETION").unwrap_or_default();
    match raw.trim() {
        "" | "on" => Ok(true),
        "off" => Ok(false),
        other => Err(ConfigError::InvalidRunFileDeletion(other.to_string())),
    }
}

/// `SCARAB_RETENTION_RUN_DAYS`; unset or blank is the default.
pub(super) fn run_retention_days(
    env: &impl Fn(&str) -> Option<String>,
) -> Result<u32, ConfigError> {
    let raw = env("SCARAB_RETENTION_RUN_DAYS").unwrap_or_default();
    match raw.trim() {
        "" => Ok(DEFAULT_RUN_RETENTION_DAYS),
        days => days
            .parse()
            .ok()
            .filter(|d| *d >= 1)
            .ok_or_else(|| ConfigError::InvalidRunRetention(days.to_string())),
    }
}

/// The Depot cache home (git-bug 12e2f6b): the replica count and the
/// per-replica URL template the chart renders. Unset count = 1. A template
/// without `{ordinal}` refuses the boot: it would send every Cache to one
/// literal address.
pub(super) fn cache_home_from_env(
    env: &impl Fn(&str) -> Option<String>,
) -> Result<Option<scarab_executor_k8s::cache_home::CacheHome>, ConfigError> {
    use scarab_executor_k8s::cache_home::{CacheHome, ORDINAL_PLACEHOLDER};
    let replicas = match env("SCARAB_WORKSPACE_REPLICAS").filter(|v| !v.trim().is_empty()) {
        Some(raw) => raw
            .trim()
            .parse::<u32>()
            .ok()
            .filter(|n| *n > 0)
            .ok_or_else(|| {
                ConfigError::InvalidWorkspaceCacheHome(format!("SCARAB_WORKSPACE_REPLICAS={raw:?}"))
            })?,
        None => 1,
    };
    let Some(template) = env("SCARAB_WORKSPACE_HOME_URL_TEMPLATE").filter(|v| !v.is_empty()) else {
        return Ok(None);
    };
    if !template.contains(ORDINAL_PLACEHOLDER) {
        return Err(ConfigError::InvalidWorkspaceCacheHome(format!(
            "SCARAB_WORKSPACE_HOME_URL_TEMPLATE={template:?} has no {ORDINAL_PLACEHOLDER}"
        )));
    }
    Ok(CacheHome::new(replicas, template))
}

/// One axis of the wsfetch helper resources: unset/blank = `default`,
/// `0` = `None` as well (the executor's default for the axis applies), a
/// positive integer = that value.
/// Garbage returns the raw value for the error message.
pub(super) fn helper_axis(
    raw: Option<String>,
    default: Option<u32>,
) -> Result<Option<u32>, String> {
    match raw.filter(|v| !v.trim().is_empty()) {
        None => Ok(default),
        Some(v) => match v.trim().parse::<u32>() {
            Ok(0) => Ok(None),
            Ok(n) => Ok(Some(n)),
            Err(_) => Err(v),
        },
    }
}
