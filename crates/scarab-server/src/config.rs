//! Validated boot configuration — the ONE documented place for every
//! `SCARAB_*` knob the server process reads (ADR-0048).
//!
//! The composition root parses the CLI (clap merges flags with their env
//! counterparts), then [`Config::resolve`] reads the remaining env-only knobs
//! and validates the whole picture **before anything binds or connects**.
//! Motto: fail fast, fail early — an unsafe or pointless configuration stops
//! the process at boot with a clear message, never a silent facade.
//!
//! ## Knob inventory
//!
//! | Knob | Where | Meaning |
//! |------|-------|---------|
//! | `SCARAB_ROLE` | CLI `--role` | which slice(s) this process runs |
//! | `SCARAB_ADDR` | CLI `--addr` | bind address |
//! | `SCARAB_DATABASE_URL` | CLI `--database-url` | Postgres URL — **mandatory for every role**, the `workspace` data plane included (ADR-0067 part 2: it connects for derived rows, never migrates) |
//! | `SCARAB_OBJECT_DIR` | CLI `--object-dir` | local object-store directory — **explicit only** (tests/dev); no silent default since ADR-0067 part 1 |
//! | `SCARAB_NAMESPACE` | CLI `--namespace` | k8s namespace for step Pods |
//! | `SCARAB_EXECUTOR` | CLI `--executor` | `k8s` (prod) or `local` (dev/CLI) |
//! | `SCARAB_S3_BUCKET` | env | selects S3/MinIO object store when set |
//! | `SCARAB_S3_ENDPOINT` | env | S3 endpoint (empty = AWS) |
//! | `SCARAB_S3_REGION` | env | S3 region (default `us-east-1`) |
//! | `SCARAB_S3_ACCESS_KEY` | env | S3 access key; unset with the secret key = AWS ambient credentials (IRSA, Pod Identity, instance role) |
//! | `SCARAB_S3_SECRET_KEY` | env | S3 secret key; set both or neither |
//! | `SCARAB_CAS_CONCURRENCY` | env | in-flight object-store round-trips per workspace-CAS leg (ADR-0061 s2); default 32. The legs are latency-bound, so this is a *floor* for remote storage — raise it when the store is far away, lower it when blobs are large, because peak memory is roughly `concurrency × largest blob` |
//! | `SCARAB_RESULTS_TOKEN_SECRET` | env | enables results-egress sidecar + ingest (ADR-0042) |
//! | `SCARAB_RESULTS_API_URL` | env | base URL the sidecar posts results to |
//! | `SCARAB_SIDECAR_IMAGE` | env | results-egress sidecar image |
//! | `SCARAB_WORKSPACE_TOKEN_SECRET` | env | enables the workspace service + the token Step Pods present to it (ADR-0061). **Required** under `--role workspace`; deliberately a DIFFERENT secret from `SCARAB_RESULTS_TOKEN_SECRET` |
//! | `SCARAB_WORKSPACE_URL` | env | base URL of the workspace service; default `http://scarab-workspace` |
//! | `SCARAB_WORKSPACE_DATA_DIR` | env | the workspace service's **warm tier** directory (its persistent volume); default `./.scarab/workspace-cas`. Only read under `--role workspace` |
//! | `SCARAB_WORKSPACE_WARM_BUDGET_BYTES` | env | warm-tier space bound (git-bug cba7165): over it the Depot's LRU sweep evicts. Unset = 90% of the warm volume's `statvfs` capacity — right on a dedicated PVC, **effectively unbounded on a shared disk** (a dev machine), which is why `deploy/kind/values.yaml` sets one explicitly. Only meaningful under `--role workspace` |
//! | `SCARAB_DEPOT_BLOB_AUTHZ` | env | blob-read authorization mode on the Depot (ticket 52ef3aa): `off` (authenticated-only, the pre-ticket behavior), `log` (compute the roots-closure allowlist, count and sample-log would-denies, never refuse), `enforce` (403 outside the token's roots closure). Default `log` for one release; flip to `enforce` after `scarab_depot_blob_authz_would_deny_total` stays zero over a representative window. Only meaningful under `--role workspace` |
//! | `SCARAB_WORKSPACE_REPLICAS` | env | the Depot StatefulSet's replica count (git-bug 12e2f6b); default 1. Above 1, with the template below, the executor gives each Step Pod its Cache's home replica |
//! | `SCARAB_WORKSPACE_HOME_URL_TEMPLATE` | env | one Depot replica's URL with `{ordinal}` for its StatefulSet ordinal, e.g. `http://scarab-workspace-{ordinal}.scarab.svc` (git-bug 12e2f6b). Cache saves and restores go to the replica chosen from the cache key; everything else keeps `SCARAB_WORKSPACE_URL`. Unset = caches use `SCARAB_WORKSPACE_URL` |
//! | `SCARAB_WSFETCH_IMAGE` | env | the workspace **helper** image every workspace Step Pod carries (ADR-0061): the fetch init container (s3-feed) AND the egress hold/drain sidecar (`scarab-wsfetch hold` / the in-Pod `drain` the control plane execs); default `ghcr.io/thulasi-ram/scarab-wsfetch:edge`. ADR-0062 stage 2 replaces only the **eager-fetch** role; the egress role survives it — the old "dies with the node driver" note (git-bug 0628369) applied to the fetch role alone and is closed as superseded |
//! | `SCARAB_WSFETCH_CPU_MILLIS` | env | requests==limits CPU (millicpu) for BOTH wsfetch helper containers (ticket 16a7768). Unset (or `0`), the helpers get a 50m CPU request and no CPU limit (git-bug e8b5967): a CPU limit throttles the drain's hashing |
//! | `SCARAB_WSFETCH_MEMORY_MIB` | env | requests==limits memory (MiB) for both wsfetch helper containers. Unset (or `0`), the helpers get a 64 MiB request and a 4096 MiB limit (git-bug e8b5967), set high because a lower default could OOM-loop a workspace holding one large file, and no derived budget: the wsfetch binary's own 256 MiB budget bounds transfer memory. When set it also derives the helper's transfer byte budget (half the limit, `SCARAB_WORKSPACE_TRANSFER_BUDGET_BYTES` on the containers) so the limit and the in-flight cap move on one knob. The helper whole-reads each file: a single workspace file approaching the limit needs it raised |
//! | `SCARAB_GITHUB_WEBHOOK_SECRET` | env | HMAC secret for `/webhooks/github` |
//! | `SCARAB_FORGEJO_WEBHOOK_SECRET` | env | HMAC secret for `/webhooks/forgejo` (ADR-0046 — each forge endpoint binds its own secret) |
//! | `SCARAB_GATE_TOKEN_SECRET` | env | enables external-gate release tokens (ADR-0034) |
//! | `SCARAB_OIDC_ISSUER` | env | enables the OIDC issuer (keyless federation, ADR-0015) |
//! | `SCARAB_OIDC_SIGNING_KEY_FILE` | env | PKCS#8 RSA PEM the issuer signs with — **required** when the issuer is enabled (persistent across restarts/replicas) |
//! | `SCARAB_OIDC_AUDIENCE` | env | `aud` of minted per-run tokens (ADR-0015); default `scarab` |
//! | `SCARAB_OIDC_TOKEN_MAX_TTL_SECS` | env | the longest a step OIDC token lives; a token lives for its step's timeout, at most this long, and this long for a step with no timeout. Default 3600, from 60 to 43200 (12h, the longest AWS session) |
//! | `SCARAB_OIDC_PUBLIC_KEYS` | env | further RSA public keys (SPKI PEM blocks) the JWKS lists beside the signing key: the previous and the next key of a key change. Never signed with |
//! | `SCARAB_MASTER_KEYS` | env | comma-separated base64 32-byte KEKs for envelope encryption; **first = active writer**, the rest decrypt-only (rotation, git-bug f37463a). Authoritative when set |
//! | `SCARAB_MASTER_KEY` | env | legacy single KEK ≡ a one-key list (ADR-0014) — one of the two is **required** unless `SCARAB_DEV_INSECURE=1`. When both are set the list wins; a legacy key that is not a list member refuses to boot |
//! | `SCARAB_DEV_INSECURE` | env | `1`/`true`: downgrade the **security** hard-fails (KEK, auth) to loud boot warnings — dev only, never relaxes the Postgres requirement |
//! | `SCARAB_STEP_UP` | env | step-up confirmation (ADR-0073). Unset/blank or `enforce` = **enforce** (production: crown-jewel operations need a passkey confirmation); any other value refuses boot — there is no `off` or `log` mode. Under `SCARAB_DEV_INSECURE=1` it is off unless explicitly `enforce` (local passkey testing). Enforce with OAuth login needs an `https` (or loopback) `SCARAB_PUBLIC_URL` |
//! | `SCARAB_OAUTH_SERVER` | env | the OAuth authorization server for plugin endpoints (ADR-0086 §7): `on` or `off` (default `off`). Off, every OAuth route and every plugin endpoint answers 404; any other value refuses boot |
//! | `SCARAB_OAUTH_REFRESH_KEY` | env | the key refresh secrets are an HMAC under; required when `SCARAB_OAUTH_SERVER=on`, at least 32 bytes, the same on every replica. Changing it ends every connected app's refresh |
//! | `SCARAB_STEP_TIMEOUT_SECS` | env | global default step deadline (ADR-0047); default 3600 (1h), per-step overridable via `timeout:` |
//! | `SCARAB_DRIVER_STALL_CUTOFF_SECS` | env | seconds a scheduler driver cycle may go without progress before it is cut off and the next starts (git-bug afa9f07); default 60, from 30 to 3600 |
//! | `SCARAB_DRIVER_STALLED_AFTER_SECS` | env | seconds the scheduler driver may go without progress before `/livez` fails, so Kubernetes restarts the Pod; default 90 (or the cutoff plus 30 when that is more), at least the cutoff plus 30, at most 3600 |
//! | `SCARAB_LOG_AUTOMATA_BUDGET_MIB` | env | MiB of log redaction tables (ADR-0082 §3) the server keeps built at once; a log read that does not fit waits for another to end. Default 128, from 16 to 65536 |
//! | `SCARAB_PROJECT_RUN_CAP` | env | how many of one project's Runs may be `Running` at once; the rest wait `Pending` (ADR-0011). Unset or `0` = no cap (default). A Run waiting on a gate is not counted |
//! | `SCARAB_PUBLIC_URL` | env | Scarab's public base URL — the run deep-link every forge status carries (ADR-0046); default `http://localhost:8080` (dev) |
//! | `SCARAB_UI_URL` | env | the URL people open the web UI at, when it is not `SCARAB_PUBLIC_URL` (a staging stack whose public hostname serves only `/webhooks/`). Three things are built from it: the OAuth callback (`{ui_url}/v1/auth/callback`), the passkey (WebAuthn) origin, and the step-up confirmation link. Webhook URLs and forge status links stay on `SCARAB_PUBLIC_URL`. Default `SCARAB_PUBLIC_URL`. An `http(s)` URL with no query or fragment; with step-up enforced it must be `https` or loopback `http`. Browsers refuse passkeys on an IP literal, so a local one is `http://localhost:<port>` |
//! | `SCARAB_PLACEMENT_CONFIG_FILE` | env | path to the operator placement config (ADR-0055): cluster baseline + PlacementProfile registry (YAML/JSON, gitops-managed); a bad path/parse is a boot failure |
//! | `SCARAB_GITHUB_APP_ID` | env | GitHub App id (ADR-0046): when set, GitHub connections authenticate in **App mode** (their credential secret is the App PEM); absent = token mode (dev) |
//! | `SCARAB_OAUTH_CLIENT_ID` … `_CLIENT_SECRET`, `_AUTHORIZE_URL`, `_TOKEN_URL`, `_USERINFO_URL` | env | OAuth/OIDC login provider (ADR-0049): all five together enable real authn (GitHub, Forgejo, or any OIDC issuer); a partial set refuses boot |
//! | `SCARAB_OAUTH_SCOPES` | env | space-separated scopes for the authorize redirect (optional; e.g. `read:user` for GitHub, `openid profile email` for OIDC) |
//! | `SCARAB_OAUTH_ISSUER` | env | **optional** — the provider's OIDC issuer (`iss`), e.g. `https://dex.example`. Set it for a real OIDC issuer (Dex/Keycloak/Google): the `id_token` is then verified (JWKS via `{issuer}/.well-known/openid-configuration`, `iss`/`aud`/`exp`/`nonce`) and its claims are the identity; an invalid one fails the login. Unset = plain OAuth2 (GitHub/Forgejo): no `id_token` is trusted, userinfo is the identity. Setting it *without* the five above is partial config and refuses boot |
//! | `SCARAB_RETENTION_LOG_DAYS` | env | terminal runs' log TTL in days (ADR-0050); default 30 — metadata is retained regardless |
//! | `SCARAB_RETENTION_ARTIFACT_DAYS` | env | terminal runs' artifact TTL in days (ADR-0052); default 90 |
//! | `SCARAB_RETENTION_WORKSPACE_DAYS` | env | terminal runs' workspace-CAS reachability TTL in days (ADR-0050 mark-sweep); default 14 — non-terminal runs always reachable |
//! | `SCARAB_RETENTION_PACK_DAYS` | env | terminal runs' Depot pack TTL in days (git-bug 6499fb1, ADR-0065/0067); default = the workspace TTL, and must be ≥ it (packs back Workspace Snapshots) |
//! | `SCARAB_RETENTION_WEBHOOK_DELIVERY_DAYS` | env | how long a webhook delivery and the outcomes it recorded are kept, in days (ADR-0083 §8); default 30, at least 7 (GitHub redelivers up to 3 days back, and a redelivery of a pruned delivery creates its Runs again) |
//! | `SCARAB_RETENTION_STEP_POD_MINUTES` | env | how long after a Run finishes its step Pods, and a shared service's Service and NetworkPolicy, stay in the step namespace, in minutes (git-bug 986542a); default 60. The k8s executor only; a Pod whose Run this database does not know is never deleted |
//! | `SCARAB_RETENTION_CONFIG_FILE` | env | path to the operator retention config (ADR-0065 s2): the named RetentionProfile registry, TTL-only (YAML/JSON, gitops-managed); a bad path/parse/validation is a boot failure |
//! | `SCARAB_OAUTH_OWNERS` | env | comma-separated entries granted `Owner` at login (bootstrap until scoped RBAC, ADR-0049 C2); everyone else logs in as `Viewer`. An entry matches a **Principal id** (`alice` from the legacy provider, `github:alice` from a named one) **or** `<provider>:<email>` when THAT provider asserts `email_verified`. A bare email is accepted only with a single provider (ADR-0069) — unverified/absent verification never grants `Owner` |
//! | `SCARAB_OAUTH_PROVIDER_ID` / `_PROVIDER_NAME` / `_FORGE_URL` | env | the legacy single provider's id (default `default`; it mints the pre-ADR-0069 bare ids), its login-button label, and the forge it IS (equal to that forge's connection `base_url`, e.g. `https://api.github.com`) so a forge import resolves through it (ADR-0069) |
//! | `SCARAB_OAUTH_PROVIDERS` / `_FILE` | env | further login providers as a YAML/JSON list (ADR-0069): `{id, name, client_id, client_secret \| client_secret_env, authorize_url, token_url, userinfo_url, issuer?, scopes?, forge_url?, unqualified_ids?}`. Ids are `[a-z0-9-]+` and prefix the Principal ids they mint. Duplicate ids, two `unqualified_ids`, or two providers on one `forge_url` refuse boot. Inline wins over `_FILE` |
//! | `SCARAB_CONNECTIONS` | env | the declarative `connections:` block inline (YAML/JSON, ADR-0060 part D): config-owned forge connections, provisioned at boot and read-only in the UI. Wins over `_FILE` |
//! | `SCARAB_CONNECTIONS_FILE` | env | path to a file holding the same `connections:` block (the GitOps shape: a ConfigMap mount). A bad path/parse/validation is a boot failure |
//! | `SCARAB_PLUGINS` | env | `on`/`off` (default `off`): the plugin runtime (ADR-0072) — the CredentialBroker listener and plugin installs. The registry, the kill switch and the read views work either way; anything else refuses boot |
//! | `SCARAB_BROKER_ADDR` | env | the CredentialBroker's own listener (ADR-0072 §11), separate from the API so plugins never reach the public surface; default `0.0.0.0:8090`. Only bound with `SCARAB_PLUGINS=on` |
//! | `SCARAB_PLUGIN_NAMESPACE` | env | the one shared namespace Plugins run in (ADR-0072 §9); default `scarab-plugins`. A broker caller's ServiceAccount must be in it. Never `SCARAB_NAMESPACE`, `default` or `kube-*` (refused at boot) |
//! | `SCARAB_PLUGIN_BROKER_URL` | env | the broker URL the runtime injects into every Plugin Pod (`SCARAB_BROKER_URL`); default `http://scarab-broker:8090`. Plugins have no DNS, so a host NAME is resolved by the runtime every pass and injected as an IP |
//! | `SCARAB_PLUGIN_OWNER` | env | which Scarab release this is, `<release namespace>.<release name>` (a label value): stamped on the plugin namespace (`scarab.io/plugin-runtime-owner`) and on everything the runtime creates. The runtime refuses a namespace stamped for another release, or not stamped. Unset = the runtime refuses its baseline and no Plugin runs. The chart sets it |
//! | `SCARAB_PLUGIN_BROKER_PEER` | env | how the `plugin-egress` and `plugin-endpoint-ingress` NetworkPolicies name the broker (the server): `pods:<namespace>:<k=v,…>` or `cidr:<ip>/<prefix>` (at most a /24). A `cidr:` peer admits every address in that block to a plugin's endpoint port. Unset = the runtime refuses its baseline and no Plugin runs |
//! | `SCARAB_PLUGIN_PROBE_IMAGE` | env | the isolation-probe and per-Pod self-check image (ADR-0072 §9); default `busybox:1.36.1` pinned by digest. Pin an override by digest too |
//! | `SCARAB_PLUGIN_PLACEMENT` | env | JSON `{"tolerations": [...], "nodeSelector": {...}}`: put on every plugin Pod and every isolation-probe Pod, for clusters whose nodes are all tainted (git-bug 1b8202c). Unset = none. An unknown key, top-level or in a toleration, refuses boot |
//! | `SCARAB_DEV_PLUGIN_TOKENS` | env | **dev only, needs `SCARAB_DEV_INSECURE`**: `<installation-id>=<token>,…` static broker tokens standing in for TokenReview (slice d2). Loud at boot |
//! | `SCARAB_DEV_PLUGIN_ALLOW_TAG` | env | **dev only, needs `SCARAB_DEV_INSECURE`**: `1` lets any plugin install name a tag instead of a digest (kind/colima images have no repo digest). Loud at boot |
//!
//! Step-runtime env is injected *into* step containers (or their init/sidecar
//! containers) by the executors and is **not** boot configuration — this table
//! does not cover it. Today that is `SCARAB_RUN`/`SCARAB_STEP`/`SCARAB_ATTEMPT`,
//! `SCARAB_RESULTS*`, `SCARAB_PARAM_*`, and the ADR-0061 workspace-fetch set
//! (`SCARAB_WORKSPACE_TOKEN_FILE`, `SCARAB_WORKSPACE_URL`,
//! `SCARAB_SNAPSHOT_ROOTS`, `SCARAB_WORKSPACE_TARGET`) — note that
//! `SCARAB_WORKSPACE_URL` appears in BOTH lists: the same value is boot config
//! for this process and injected env for a Step Pod's fetcher.
//! `SCARAB_SERVER`/`SCARAB_TOKEN` belong to `scarab` (the CLI client).

use base64::Engine;
use clap::{Parser, Subcommand, ValueEnum};
use serde::Deserialize;

/// Which slice(s) of Scarab this process should run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum Role {
    /// Run every role in one process (default; ideal for dev).
    Converged,
    /// Serve the public/control-plane HTTP API only.
    Api,
    /// Run the durable scheduler / reconciler loop only.
    Scheduler,
    /// Run the step executor / worker only.
    Executor,
    /// Ingest and normalize inbound forge webhooks only.
    Webhook,
    /// Serve the **workspace service** (ADR-0061): a warm content-addressed
    /// store on a persistent volume, in front of the cold object-storage
    /// archive. A **data-plane** role — it shares this binary (one image, so
    /// server↔service version skew is structurally impossible under one Helm
    /// release) but not the durable core.
    Workspace,
}

impl Role {
    /// Roles that serve the CredentialBroker's listener when plugins are on
    /// (ADR-0072 §11): the ones that serve the API. The broker is part of
    /// the control plane's front door, not of the scheduler or executor.
    pub fn serves_broker(self) -> bool {
        matches!(self, Role::Converged | Role::Api)
    }

    /// Roles that drive the scheduler + executor background loop.
    pub fn runs_driver(self) -> bool {
        matches!(self, Role::Converged | Role::Scheduler | Role::Executor)
    }

    /// Roles that **own** the durable core: the migration path, the secrets
    /// store, the KEK.
    ///
    /// The workspace service (ADR-0061) is a **data-plane** component: it
    /// decrypts nothing, and running `migrate()` from N per-failure-domain
    /// replicas would be actively dangerous. Since ADR-0067 part 2 it DOES
    /// connect to the same Postgres — for derived, rebuildable rows only
    /// (drain records, write ledgers), which is why `SCARAB_DATABASE_URL` is
    /// now mandatory for **every** role (see [`Config::resolve`]) and this
    /// predicate no longer gates it. What it still scopes is exactly what the
    /// workspace role must not have: the KEK, and the migration path.
    ///
    /// This is a **narrow carve-out, not a weakening**: every other role still
    /// refuses to boot without a KEK, and there is still no API-only mode.
    pub fn needs_durable_core(self) -> bool {
        !matches!(self, Role::Workspace)
    }
}

/// Which execution backend the driver uses.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum ExecutorKind {
    /// Kubernetes: one Pod per step (production; ADR-0005).
    K8s,
    /// Local host processes — a dev/CLI backend for laptop runs without a
    /// cluster (ADR-0036). Never a production deployment mode.
    Local,
}

/// The full CLI/env surface of the server binary. clap merges each flag with
/// its `SCARAB_*` env counterpart; env-only knobs are read in
/// [`Config::resolve`].
#[derive(Debug, Parser)]
#[command(name = "scarab-server", about = "Scarab durable CI — server process")]
pub struct Cli {
    /// The role this process runs as.
    #[arg(long, value_enum, env = "SCARAB_ROLE", default_value_t = Role::Converged)]
    pub role: Role,

    /// Validate configuration, print the startup report, and exit WITHOUT
    /// connecting or binding — a smoke check for images/CI that must not hang.
    /// Fails (non-zero) on invalid configuration, like a real boot would.
    #[arg(long)]
    pub dry_run: bool,

    /// Deprecated no-op: serving is the default. Kept so existing scripts and
    /// muscle memory (`--serve`) keep working.
    #[arg(long, hide = true)]
    pub serve: bool,

    /// Address to bind. Override per-environment via `SCARAB_ADDR` (e.g. a dev
    /// `.env.local` sets `127.0.0.1:8899`).
    #[arg(long, env = "SCARAB_ADDR", default_value = "0.0.0.0:8080")]
    pub addr: String,

    /// Postgres connection URL. Mandatory for every serving role (ADR-0048):
    /// Postgres is the durable core and the coordination bus — there is no
    /// API-only mode. `--emit-openapi` is the only DB-free path.
    #[arg(long, env = "SCARAB_DATABASE_URL", global = true)]
    pub database_url: Option<String>,

    /// Local directory backing the object store (logs/artifacts) — a bucket
    /// stand-in for tests and dev loops. EXPLICIT ONLY (ADR-0067 part 1): the
    /// object store is a hard requirement, so there is no silent `./.scarab/
    /// objects` fallback any more — set `SCARAB_S3_BUCKET` or pass this.
    #[arg(long, env = "SCARAB_OBJECT_DIR")]
    pub object_dir: Option<String>,

    /// Kubernetes namespace the executor launches step Pods into.
    #[arg(long, env = "SCARAB_NAMESPACE", default_value = "scarab")]
    pub namespace: String,

    /// Execution backend for the driver. `k8s` (default, production) or `local`
    /// (host processes — a cluster-free dev/CLI loop, ADR-0036).
    #[arg(long, value_enum, env = "SCARAB_EXECUTOR", default_value_t = ExecutorKind::K8s)]
    pub executor: ExecutorKind,

    /// Write the generated OpenAPI document to this path and exit (client
    /// codegen / CI spec check). Never connects to Postgres or serves.
    #[arg(long, value_name = "PATH")]
    pub emit_openapi: Option<String>,

    /// An operator command instead of serving. Each runs against the
    /// database directly and exits; none is reachable over HTTP or from the
    /// `scarab` CLI.
    #[command(subcommand)]
    pub command: Option<ServerCommand>,
}

/// `scarab-server <command>`: operator tooling that needs the server's own
/// database credentials.
#[derive(Debug, Clone, PartialEq, Eq, Subcommand)]
pub enum ServerCommand {
    /// Operator break-glass commands (ADR-0073 §10).
    Admin {
        #[command(subcommand)]
        command: AdminCommand,
    },
}

/// `scarab-server admin <command>`.
#[derive(Debug, Clone, PartialEq, Eq, Subcommand)]
pub enum AdminCommand {
    /// Grant a principal a role in an Org, directly in the database, for
    /// seeding a fresh install (the first members of a staging stack).
    /// Needs only `--database-url` / `SCARAB_DATABASE_URL`; never migrates.
    /// The principal must exist (it signed in once, or a forge import
    /// created it); exit 3 when it does not.
    ///
    /// Sets the role exactly: a higher role is lowered, a revoked binding is
    /// restored, and a role a forge import gave becomes a native binding. A
    /// principal that already holds the role as a native binding is left as
    /// it is and nothing is recorded. With `--if-absent`, nothing is written
    /// when the principal has any binding in the Org (a revoked one
    /// included), so a seed script run again leaves an Owner's changes
    /// alone. A grant is a native binding, recorded in the
    /// OrgSecurityEventLog as `binding.operator_grant` with this host, OS
    /// user and reason, in the same transaction.
    Grant {
        /// The Org.
        #[arg(long)]
        org: String,
        /// The principal id, e.g. `github:alice` (a merged id is followed
        /// to its Principal).
        #[arg(long)]
        subject: String,
        /// viewer, member, admin or owner.
        #[arg(long)]
        role: String,
        /// Write only when the principal has no binding in the Org at all
        /// (at the Org or a Project, revoked included); otherwise print what
        /// is there and exit 0.
        #[arg(long)]
        if_absent: bool,
        /// Why — recorded with the grant.
        #[arg(long)]
        reason: Option<String>,
    },
    /// Remove EVERY passkey of a principal and revoke its standing
    /// step-ups, for when no Owner can step up to reset them. Needs only
    /// `--database-url` / `SCARAB_DATABASE_URL`; never migrates (refuses a
    /// schema older than the security event log). Recorded in the
    /// OrgSecurityEventLog as `passkey.break_glass_reset` with this host,
    /// OS user and reason. The principal's next passkey needs a fresh
    /// browser login.
    ResetPasskeys {
        /// The principal id (a merged id is followed to its Principal).
        #[arg(long)]
        principal: String,
        /// Why — recorded with the reset.
        #[arg(long)]
        reason: Option<String>,
    },
}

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
    /// Requests==limits CPU (millicpu) for BOTH wsfetch helper containers —
    /// the fetch init container and the egress hold/drain sidecar (ticket
    /// 16a7768 item 1). `None` = axis unset, and the executor gives the
    /// helpers a 50m CPU request with no limit (git-bug e8b5967). Default
    /// unset: a CPU limit throttles the drain's hashing and the 5-minute
    /// drain clock is already the liveness bound.
    pub helper_cpu_millis: Option<u32>,
    /// Requests==limits memory (MiB) for both wsfetch helper containers.
    /// **Default unset** (e140121 review fix: a defaulted-on 512Mi limit was
    /// a behavior change that could OOM-loop a workspace holding a single
    /// >512Mi file). When set it also derives the helper's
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
    /// 52ef3aa). Default [`BlobAuthzMode::Log`] — see the enum docs for the
    /// flip-to-enforce criterion. Only meaningful for `--role workspace`.
    pub blob_authz: BlobAuthzMode,
    /// Each Cache's home Depot replica (git-bug 12e2f6b), from
    /// `SCARAB_WORKSPACE_REPLICAS` and `SCARAB_WORKSPACE_HOME_URL_TEMPLATE`.
    /// `None` at one replica or with no template: caches use [`url`](Self::url)
    /// like everything else.
    pub cache_home: Option<scarab_executor_k8s::cache_home::CacheHome>,
}

/// Blob-read authorization mode on the Depot (`SCARAB_DEPOT_BLOB_AUTHZ`,
/// ticket 52ef3aa) — the rollout knob for moving blob GET/HEAD/Range from
/// fence-*authenticated* to fence-*authorized* (a per-token allowlist of the
/// blob closure of the token's `roots` claim).
///
/// `Log` is the shipped default: it computes the IDENTICAL allowlist —
/// same `/flat` piggyback population, same fallback closure walk — and only
/// the deny site differs (a counter and a sampled warn instead of a 403), so
/// an operator flips to `Enforce` on evidence
/// (`scarab_depot_blob_authz_would_deny_total` flat at zero over a
/// representative window), not on faith.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BlobAuthzMode {
    /// Authenticated-only blob reads — the pre-ticket behavior. No allowlist
    /// work at all (no population, no walks, no counters).
    Off,
    /// Compute the allowlist and count/log would-denies; never refuse.
    Log,
    /// Refuse (403) a blob read outside the token's roots closure.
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

    fn parse(s: &str) -> Option<Self> {
        match s {
            "off" => Some(Self::Off),
            "log" => Some(Self::Log),
            "enforce" => Some(Self::Enforce),
            _ => None,
        }
    }
}

/// The Depot cache home (git-bug 12e2f6b): the replica count and the
/// per-replica URL template the chart renders. Unset count = 1. A template
/// without `{ordinal}` refuses the boot: it would send every Cache to one
/// literal address.
fn cache_home_from_env(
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
fn helper_axis(raw: Option<String>, default: Option<u32>) -> Result<Option<u32>, String> {
    match raw.filter(|v| !v.trim().is_empty()) {
        None => Ok(default),
        Some(v) => match v.trim().parse::<u32>() {
            Ok(0) => Ok(None),
            Ok(n) => Ok(Some(n)),
            Err(_) => Err(v),
        },
    }
}

// Defaults and limits of settings read below. Config owns them; the
// modules that use a setting read them from here.

/// How long a finished Run's leftover step Pods are kept before the
/// retention sweep deletes them, unless `SCARAB_RETENTION_STEP_POD_MINUTES`
/// says otherwise.
pub const DEFAULT_GRACE_MINUTES: u32 = 60;

/// The default process budget for built log-redaction automata
/// (`SCARAB_LOG_AUTOMATA_BUDGET_MIB`): 128 MiB, a quarter of the
/// chart's default server memory limit (512Mi).
pub const AUTOMATA_BUDGET_BYTES: usize = 128 * 1024 * 1024;

/// How long a driver cycle may go without progress before it is cut off
/// (git-bug afa9f07), unless `SCARAB_DRIVER_STALL_CUTOFF_SECS` says
/// otherwise. Progress is the scheduler asking for its lease (it does for
/// each Run's leader legs) or the cycle entering its next part, so a slow
/// cycle over many Runs is never cut; one stuck on a call that never
/// returns is.
pub const STALL_CUTOFF: std::time::Duration = std::time::Duration::from_secs(60);

/// How long a replica's driver may go without progress before `/livez`
/// fails (git-bug afa9f07), unless `SCARAB_DRIVER_STALLED_AFTER_SECS` says
/// otherwise: three lease TTLs, so a stuck cycle is cut off at
/// [`STALL_CUTOFF`] first, and a driver that is still stuck after that is
/// restarted.
pub const STALLED_AFTER: std::time::Duration = std::time::Duration::from_secs(90);

/// The smallest stall cutoff a setting may ask for: one scheduler lease
/// TTL. A working leader asks for its lease more often than this.
pub const MIN_STALL_CUTOFF_SECS: u64 = 30;

/// How much longer than the stall cutoff `/livez` must wait: one lease TTL,
/// so a cycle that is cut off and starts again is not also restarted.
pub const MIN_STALLED_AFTER_MARGIN_SECS: u64 = 30;

/// The largest either limit may be: an hour.
pub const MAX_DRIVER_LIMIT_SECS: u64 = 3_600;

/// The default cap on a step OIDC token's lifetime (`SCARAB_OIDC_TOKEN_MAX_TTL_SECS`).
/// A token lives as long as its Step may run, so a cloud SDK that reads the
/// token file again later in the step still gets a valid one; there is no
/// refresh.
pub const DEFAULT_OIDC_TOKEN_MAX_TTL_SECS: u32 = 3_600;

/// The highest `SCARAB_OIDC_TOKEN_MAX_TTL_SECS` accepted: 12 hours, the
/// longest session AWS grants. A token that outlives every session it can
/// buy is only a longer window for a stolen copy.
pub const MAX_OIDC_TOKEN_MAX_TTL_SECS: u32 = 12 * 3_600;

/// OIDC issuer settings (selected by `SCARAB_OIDC_ISSUER`). The signing key is
/// mandatory: without a persistent key the JWKS changes every boot and cloud
/// federation silently breaks on restart/replica (ADR-0048).
#[derive(Debug, Clone)]
pub struct OidcConfig {
    /// The public base URL clouds are configured to trust.
    pub issuer_url: String,
    /// Path to the PKCS#8 RSA private-key PEM the issuer signs with.
    pub signing_key_file: String,
    /// The `aud` claim of minted per-run tokens (ADR-0015) — what the cloud's
    /// trust policy is configured to expect. Default `scarab`.
    pub audience: String,
    /// Further RSA public keys (`SCARAB_OIDC_PUBLIC_KEYS`, SPKI PEM blocks one
    /// after the other) the JWKS lists beside the signing key: the previous
    /// and the next key of a key change. The issuer never signs with them.
    pub public_keys_pem: Option<String>,
    /// The longest a step token lives, in seconds
    /// (`SCARAB_OIDC_TOKEN_MAX_TTL_SECS`, default 3600). A token lives for its
    /// Step's timeout, at most this long, and this long when the Step has none.
    pub token_max_ttl_secs: u32,
}

/// A string whose value must never reach a log line. `Debug` prints `***`, so
/// putting one inside a `#[derive(Debug)]` struct (like [`Config`]) cannot leak
/// it into the startup report, a panic message, or a `tracing` field.
#[derive(Clone, PartialEq, Eq)]
pub struct Redacted(String);

impl Redacted {
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }

    /// The material itself. Named so every read site is grep-able.
    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Debug for Redacted {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("***")
    }
}

/// One declaratively-provisioned forge connection (ADR-0060 part D): the
/// `connections:` block is **authoritative** for the connections it declares,
/// which are therefore read-only in the UI.
///
/// A spec is fully resolved: `credential.env` / `credential.file` material is
/// read and checked at boot, so if a `ConnectionSpec` exists its credential is
/// either present in hand or is a `SecretProvider` handle to look up at use-time.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConnectionSpec {
    /// Stable identity — the `forge_connections` primary key. Changing it in
    /// config provisions a *new* connection; it is not a rename.
    pub id: String,
    pub kind: scarab_forge::ForgeKind,
    /// The API base URL the adapter talks to.
    pub base_url: String,
    /// The `_forge`-scoped handle recorded on the connection row. For an
    /// env/file credential there is nothing to look up, so the id doubles as
    /// the handle — the readout then names the *config* as the source.
    pub credential_ref: String,
    /// Deployment-supplied credential material (`credential.env` /
    /// `credential.file`) — the **override** half of the one resolution path
    /// (ADR-0060 part D), generalizing `SCARAB_GITHUB_APP_PEM[_FILE]` from "just
    /// the PEM" to any connection. `None` = resolve `credential_ref` from
    /// `SecretProvider` instead.
    pub credential_material: Option<Redacted>,
    /// Where the credential comes from, for the startup report: `env VAR`,
    /// `file PATH`, or `secret VAR`. Never the value.
    pub credential_source: String,
    /// Repos this connection owns — each binding *is* a Project (ADR-0046), so
    /// declaring repos here is the declarative Project-onboarding path.
    pub repos: Vec<scarab_forge::RepoRef>,
    /// The Org the connection serves (git-bug 19b0a45): `org:`, or the one
    /// owner of its `repos:`. Every declared repo is owned by it.
    pub org: String,
    /// The GitHub App installation the connection mints from and lists
    /// (git-bug 19b0a45): `installation_id:`, or the `<id>` of a
    /// `github-install-<id>` id. In App mode a `kind: github` connection
    /// must have one, or its repository listing would walk every
    /// installation of the App. `None` for every other connection.
    pub installation_id: Option<u64>,
}

/// The `connections:` document, as written in `SCARAB_CONNECTIONS` /
/// `SCARAB_CONNECTIONS_FILE` (or a Helm `scarab.connections` value, which is
/// passed through verbatim).
///
/// `deny_unknown_fields` throughout: a typo in a declarative block that is
/// silently ignored is exactly the "silent facade" ADR-0048 refuses. A misspelled
/// key fails the boot with the field name in the message.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawConnectionsDoc {
    #[serde(default)]
    connections: Vec<RawConnection>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawConnection {
    id: String,
    kind: String,
    base_url: String,
    credential: RawCredential,
    /// `owner/name` coordinates to bind. Org = owner, Project = name — the same
    /// 1:1 mapping the installation webhook and re-sync use, so a config-bound
    /// Project is indistinguishable from a webhook-registered one.
    #[serde(default)]
    repos: Vec<String>,
    /// The Org the connection serves (git-bug 19b0a45). Absent = the one
    /// owner of `repos`; a block with no repos, or repos of several owners,
    /// must name it.
    #[serde(default)]
    org: Option<String>,
    /// The GitHub App installation id (App mode, git-bug 19b0a45). Required
    /// for a `kind: github` connection in App mode unless the id is
    /// `github-install-<id>`.
    #[serde(default)]
    installation_id: Option<u64>,
}

/// Exactly one of the three sources. Two would make "which one wins?" a config
/// question, which is the ambiguity part D exists to remove.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawCredential {
    /// Name of an env var holding the material (an override).
    #[serde(default)]
    env: Option<String>,
    /// Path to a mounted file holding the material (an override).
    #[serde(default)]
    file: Option<String>,
    /// A `SecretProvider` handle under the `_forge` org — no override; the
    /// material is fetched at use-time as it is for a DB-owned connection.
    #[serde(default)]
    secret_ref: Option<String>,
}

/// The default and the floor of `SCARAB_RETENTION_WEBHOOK_DELIVERY_DAYS`
/// (ADR-0083 §8): under GitHub's 3-day redelivery window a Redeliver would
/// find no outcomes and create every Run again; 7 days leaves room for clock
/// and sweep timing.
pub const DEFAULT_WEBHOOK_DELIVERY_RETENTION_DAYS: u32 = 30;
pub const MIN_WEBHOOK_DELIVERY_RETENTION_DAYS: u32 = 7;

/// A validated boot configuration: if a `Config` exists, the process may
/// legitimately start. Construction is the startup gate (ADR-0048).
#[derive(Debug, Clone)]
pub struct Config {
    pub role: Role,
    pub addr: String,
    /// Present for **every** role — construction fails without it, and there
    /// is still no API-only mode. The ADR-0061 workspace carve-out is gone:
    /// ADR-0067 part 2 has the Depot connect to the same Postgres for derived,
    /// rebuildable rows (drain records, write ledgers) — connecting yes,
    /// migrating never. The type carries the guarantee, so no dispatch site
    /// needs an `expect` or a `""` sentinel.
    pub database_url: String,
    pub namespace: String,
    pub executor: ExecutorKind,
    pub store: StoreConfig,
    pub results_egress: Option<ResultsEgressConfig>,
    /// Workspace service wiring (ADR-0061). `None` = no workspace service in
    /// this deployment; `--role workspace` refuses to boot without it.
    pub workspace: Option<WorkspaceServiceConfig>,
    pub github_webhook_secret: Option<Vec<u8>>,
    pub forgejo_webhook_secret: Option<Vec<u8>>,
    pub gate_token_secret: Option<Vec<u8>>,
    pub oidc: Option<OidcConfig>,
    /// The envelope-encryption KEKs (`SCARAB_MASTER_KEYS`, first = active
    /// writer, rest decrypt-only; legacy `SCARAB_MASTER_KEY` ≡ a one-key
    /// list). `None` only under `SCARAB_DEV_INSECURE=1` — the composition
    /// root generates a loud ephemeral key.
    pub master_keys: Option<Vec<[u8; 32]>>,
    /// Non-fatal master-key configuration notes (e.g. a redundant legacy
    /// `SCARAB_MASTER_KEY` naming a non-active list member), surfaced via
    /// [`Config::boot_warnings`]. Fingerprints only, never key material.
    pub master_key_warnings: Vec<String>,
    /// `SCARAB_DEV_INSECURE=1`: the one loud escape hatch, for *security*
    /// hard-fails only (ADR-0048). Never the silent default.
    pub dev_insecure: bool,
    /// Global default step deadline in seconds (ADR-0047): applied when a step
    /// declares no `timeout:`. A default is mandatory — it closes the
    /// "hung Pod wedges the run forever" hole.
    pub step_timeout_secs: u32,
    /// `SCARAB_UNSCHEDULABLE_GRACE_SECS`: how long a k8s step Pod the
    /// scheduler calls Unschedulable stays Pending before it fails (git-bug
    /// 1166c30), so a node pool scaled to zero has time to launch a node.
    /// Default 300; `0` fails such a Pod at once.
    pub unschedulable_grace_secs: u32,
    /// `SCARAB_DRIVER_STALL_CUTOFF_SECS`: how long a scheduler driver cycle
    /// may go without progress before it is cut off and the next starts
    /// (git-bug afa9f07). Default 60, from 30 to 3600.
    pub driver_stall_cutoff_secs: u64,
    /// `SCARAB_DRIVER_STALLED_AFTER_SECS`: how long the driver may go
    /// without progress before `/livez` fails and Kubernetes restarts the
    /// Pod. Default 90; at least the cutoff plus 30, at most 3600.
    pub driver_stalled_after_secs: u64,
    /// `SCARAB_LOG_AUTOMATA_BUDGET_MIB`: the MiB of log redaction automata
    /// (ADR-0082 §3) the process keeps built at once. Default 512, from 16
    /// to 65536.
    pub log_automata_budget_mib: u64,
    /// `SCARAB_PROJECT_RUN_CAP`: the most Runs of one project that may be
    /// `Running` at once (ADR-0011). `None` (unset or `0`) = no cap.
    pub project_run_cap: Option<u32>,
    /// Scarab's public base URL (ADR-0046): the run deep-link every forge
    /// status carries (`{public_url}/<org>/<repo>/runs/{id}`). Dev default
    /// `http://localhost:8080`.
    pub public_url: String,
    /// The URL people open the web UI at (`SCARAB_UI_URL`), no trailing
    /// slash; defaults to [`public_url`](Self::public_url). The OAuth
    /// callback, the passkey origin and the step-up confirmation link are
    /// built from it; webhook URLs and forge status links are not.
    pub ui_url: String,
    /// GitHub App id (ADR-0046). `Some` = App mode (connection credentials
    /// are the App private-key PEM); `None` = token mode (dev).
    pub github_app_id: Option<String>,
    /// GitHub App private-key PEM supplied inline (`SCARAB_GITHUB_APP_PEM`) — a
    /// bootstrap-free / GitOps OVERRIDE of the DB-stored `_forge` credential, so
    /// a fresh DB needs no `reseed.sh` PUT. App mode only; inline wins over file.
    pub github_app_pem: Option<String>,
    /// Path to a mounted file holding the App PEM (`SCARAB_GITHUB_APP_PEM_FILE`).
    /// Read at boot (a bad path is a boot failure, ADR-0048), mirroring the OIDC
    /// signing key. Overridden by `github_app_pem` if both are set.
    pub github_app_pem_file: Option<String>,
    /// `SCARAB_CLONE_IMAGE` was set. Nothing reads it since ADR-0076 §9:
    /// the clone library pins its image, and an org that mirrors it installs
    /// a version that pins the mirror. The startup report says so.
    pub clone_image_ignored: bool,
    /// Path to the operator **placement config** file (ADR-0055): the cluster
    /// baseline (tolerations/nodeSelector/default resources) + the named
    /// PlacementProfile registry, YAML/JSON, gitops-managed. `None` = no baseline
    /// and an empty registry (pre-0055 behavior). Read at boot; a bad path/parse
    /// is a boot failure (ADR-0048), mirroring the OIDC signing key.
    pub placement_config_file: Option<String>,
    /// OAuth/OIDC login providers (ADR-0049 C1, ADR-0069). Non-empty = real
    /// authn wired; empty is only bootable under `SCARAB_DEV_INSECURE=1`. The
    /// legacy single-provider `SCARAB_OAUTH_*` variables, if set, are first.
    pub oauth: Vec<OAuthConfig>,
    /// How long a terminal run's logs are retained, in days (ADR-0050;
    /// ADR-0030 default 30). Run metadata is retained regardless.
    pub retention_log_days: u32,
    /// How long a terminal run's artifacts are retained, in days (ADR-0052;
    /// ADR-0030 default 90).
    pub retention_artifact_days: u32,
    /// How long a TERMINAL run's workspace CAS stays reachable, in days
    /// (ADR-0050 mark-sweep; default 14). Non-terminal runs are always
    /// reachable regardless of age.
    pub retention_workspace_days: u32,
    /// How long a terminal run's Depot PACKS are kept, in days (git-bug
    /// 6499fb1, ADR-0065/0067). Default = `retention_workspace_days`, and
    /// validated `>=` it: packs back Workspace Snapshots, so a shorter pack
    /// TTL would unback durable materialization while roots are still
    /// reachable.
    pub retention_pack_days: u32,
    /// How long after a Run finishes its step Pods stay, in minutes (git-bug
    /// 986542a; default 60). The step Pod sweep deletes them after that.
    pub retention_step_pod_minutes: u32,
    /// How long a webhook delivery and its recorded outcomes are kept, in
    /// days (ADR-0083 §8; default 30, at least
    /// [`MIN_WEBHOOK_DELIVERY_RETENTION_DAYS`]).
    pub retention_webhook_delivery_days: u32,
    /// Path to the operator **retention config** file (ADR-0065 s2): the named
    /// RetentionProfile registry (TTL-only), YAML/JSON, gitops-managed — the
    /// `placement_config_file` shape exactly. `None` = no profiles; every run
    /// ages under the flat `SCARAB_RETENTION_*` TTLs. Read at boot; a bad
    /// path/parse/validation is a boot failure (ADR-0048).
    pub retention_config_file: Option<String>,
    /// In-flight object-store round-trips per workspace-CAS leg (ADR-0061 s2);
    /// default [`scarab_storage_s3::DEFAULT_CAS_CONCURRENCY`].
    ///
    /// Resolved *here* rather than by an ambient `std::env::var` in the adapter,
    /// so it obeys the same three rules as every other knob (ADR-0048): one
    /// documented place, a junk value fails the boot, and the live value appears
    /// in [`Config::startup_report`] where an operator can actually read it.
    pub cas_concurrency: usize,
    /// Config-owned forge connections (ADR-0060 part D), parsed and fully
    /// resolved at boot from `SCARAB_CONNECTIONS[_FILE]`. Empty = every
    /// connection is DB-owned (the pre-0060 world). Each of these is
    /// authoritative over its DB row and read-only in the UI.
    pub connections: Vec<ConnectionSpec>,
    /// The plugin runtime and its CredentialBroker (ADR-0072).
    pub plugins: PluginsConfig,
    /// Step-up confirmation (ADR-0073, `SCARAB_STEP_UP`).
    pub step_up: StepUpMode,
    /// The OAuth authorization server for Plugin endpoints (ADR-0086 §7),
    /// `SCARAB_OAUTH_SERVER=on`. `None`: off, and every OAuth route answers
    /// 404.
    pub oauth_server: Option<OAuthServerConfig>,
}

/// Whether crown-jewel operations need a passkey StepUpConfirmation
/// (ADR-0073 §8). There is no `log` mode and no production `off`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StepUpMode {
    /// Production, and the default.
    Enforce,
    /// Only under `SCARAB_DEV_INSECURE`.
    Off,
}

impl StepUpMode {
    /// Resolve `SCARAB_STEP_UP`. Unset, blank or `enforce` is
    /// [`Enforce`](StepUpMode::Enforce); any other value refuses the boot,
    /// unless `dev_insecure`, which means off unless the value is
    /// explicitly `enforce`.
    pub fn resolve(raw: Option<&str>, dev_insecure: bool) -> Result<Self, ConfigError> {
        let raw = raw.map(str::trim).filter(|v| !v.is_empty());
        let enforce = raw.is_some_and(|v| v.eq_ignore_ascii_case("enforce"));
        match (dev_insecure, raw) {
            (true, _) if enforce => Ok(StepUpMode::Enforce),
            (true, _) => Ok(StepUpMode::Off),
            (false, None) => Ok(StepUpMode::Enforce),
            (false, Some(_)) if enforce => Ok(StepUpMode::Enforce),
            (false, Some(other)) => Err(ConfigError::InvalidStepUpMode(other.to_string())),
        }
    }
}

/// `SCARAB_UI_URL`, or `public_url` when it is unset or blank, without a
/// trailing slash. An explicit value must be an `http(s)` URL a relying
/// party can be built from, with no query or fragment: the OAuth callback
/// is that URL with `/v1/auth/callback` appended.
fn resolve_ui_url(raw: Option<String>, public_url: &str) -> Result<String, ConfigError> {
    let Some(raw) = raw.map(|v| v.trim().to_string()).filter(|v| !v.is_empty()) else {
        return Ok(public_url.trim_end_matches('/').to_string());
    };
    if raw.contains(['?', '#']) {
        return Err(ConfigError::InvalidUiUrl(
            raw,
            "it has a query or fragment".into(),
        ));
    }
    if let Err(e) = scarab_webauthn::RelyingParty::from_public_url(&raw, "Scarab") {
        return Err(ConfigError::InvalidUiUrl(raw, e.to_string()));
    }
    Ok(raw.trim_end_matches('/').to_string())
}

/// Is `public_url` acceptable as the WebAuthn relying party when step-up is
/// enforced: `https`, or plain `http` only on a loopback host.
fn step_up_public_url_ok(public_url: &str) -> bool {
    let Ok(rp) = scarab_webauthn::RelyingParty::from_public_url(public_url, "Scarab") else {
        return false;
    };
    rp.origin().starts_with("https://") || matches!(rp.rp_id(), "localhost" | "127.0.0.1" | "::1")
}

/// The broker listener's default address (ADR-0072 §11).
pub const DEFAULT_BROKER_ADDR: &str = "0.0.0.0:8090";
/// The shared namespace Plugins run in (ADR-0072 §9).
pub const DEFAULT_PLUGIN_NAMESPACE: &str = "scarab-plugins";

/// The plugin runtime's knobs (ADR-0072). Fail-closed: `enabled` is off
/// unless asked for, a junk value refuses boot, and the two dev knobs exist
/// only under `SCARAB_DEV_INSECURE`.
#[derive(Debug, Clone)]
pub struct PluginsConfig {
    /// `SCARAB_PLUGINS=on`: serve the broker and accept installs. Off, the
    /// registry, kill switch and read views still work — an operator who
    /// turned plugins off can still see and clean up what is installed.
    pub enabled: bool,
    /// `SCARAB_BROKER_ADDR`, validated as a socket address.
    pub broker_addr: String,
    pub namespace: String,
    pub broker_url: String,
    /// `pods:<ns>:<k=v,…>` or `cidr:<cidr>`, validated. `None` = unset: the
    /// plugin runtime then refuses its namespace baseline and nothing runs.
    pub broker_peer: Option<String>,
    /// `None` = the runtime's default probe image (busybox).
    pub probe_image: Option<String>,
    /// `SCARAB_PLUGIN_PLACEMENT`, parsed. Empty = none.
    pub placement: scarab_plugin_k8s::PluginPlacement,
    /// `SCARAB_PLUGIN_OWNER`: which Scarab release this is
    /// (`<release namespace>.<release name>`), stamped on the plugin
    /// namespace and on everything the runtime creates. Validated as a
    /// label value. `None` = unset: the runtime refuses its baseline.
    pub owner: Option<String>,
    /// Dev only: accept `<repo>:<tag>` instead of `<repo>@sha256:<digest>`
    /// for any plugin install.
    pub dev_allow_tag: bool,
    /// Dev only: static `(installation id, token)` pairs standing in for
    /// TokenReview.
    pub dev_tokens: Vec<(String, Redacted)>,
    /// `SCARAB_PLUGIN_TRUSTED_PUBLISHERS` (ADR-0086 §8): the image
    /// repositories (`registry/namespace/name`, the registry lowercased) a
    /// `trusted_service` Plugin may run from, compared whole. Empty (the
    /// default): no Plugin with an endpoint can be installed.
    pub trusted_publishers: Vec<String>,
}

impl PluginsConfig {
    /// Resolve the plugin knobs. `dev_insecure` gates the two dev knobs;
    /// `exec_namespace` is `SCARAB_NAMESPACE`, which the plugin namespace
    /// must never be.
    fn resolve(
        env: &impl Fn(&str) -> Option<String>,
        dev_insecure: bool,
        api_addr: &str,
        exec_namespace: &str,
    ) -> Result<Self, ConfigError> {
        let set = |k: &str| {
            env(k)
                .map(|v| v.trim().to_string())
                .filter(|v| !v.is_empty())
        };
        let invalid = |m: String| ConfigError::InvalidPlugins(m);
        let enabled = match set("SCARAB_PLUGINS").as_deref() {
            None | Some("off") => false,
            Some("on") => true,
            Some(other) => {
                return Err(invalid(format!(
                    "SCARAB_PLUGINS must be `on` or `off`, got {other:?}"
                )))
            }
        };
        let broker_addr = set("SCARAB_BROKER_ADDR").unwrap_or_else(|| DEFAULT_BROKER_ADDR.into());
        if broker_addr.parse::<std::net::SocketAddr>().is_err() {
            return Err(invalid(format!(
                "SCARAB_BROKER_ADDR must be an `ip:port` socket address, got {broker_addr:?}"
            )));
        }
        if enabled && listeners_clash(&broker_addr, api_addr) {
            return Err(invalid(format!(
                "SCARAB_BROKER_ADDR ({broker_addr}) is the API's own address; the broker is a \
                 separate listener so plugins never reach the public API (ADR-0072 §11)"
            )));
        }
        let namespace =
            set("SCARAB_PLUGIN_NAMESPACE").unwrap_or_else(|| DEFAULT_PLUGIN_NAMESPACE.into());
        if scarab_plugin::validate_installation_name(&namespace).is_err() {
            return Err(invalid(format!(
                "SCARAB_PLUGIN_NAMESPACE must be a DNS-1123 label, got {namespace:?}"
            )));
        }
        // The runtime applies a default-deny NetworkPolicy selecting EVERY
        // Pod of this namespace (ADR-0072 §9): shared with step Pods it would
        // cut them off — and put PR code beside plugins — and `default` or a
        // `kube-*` namespace is no place for Scarab to create workloads. Only
        // with plugins on: off, nothing is ever created there, and an
        // unrelated deployment should not refuse to boot over it.
        if enabled && namespace == exec_namespace {
            return Err(invalid(format!(
                "SCARAB_PLUGIN_NAMESPACE ({namespace}) is SCARAB_NAMESPACE, where step Pods \
                 run; plugins need a namespace of their own (ADR-0072 §9)"
            )));
        }
        if enabled && (namespace == "default" || namespace.starts_with("kube-")) {
            return Err(invalid(format!(
                "SCARAB_PLUGIN_NAMESPACE ({namespace}) is a namespace Kubernetes owns; plugins \
                 need a namespace of their own (ADR-0072 §9)"
            )));
        }
        let broker_url =
            set("SCARAB_PLUGIN_BROKER_URL").unwrap_or_else(|| "http://scarab-broker:8090".into());
        // The runtime takes it apart to hand Pods the broker by IP; a URL it
        // cannot take apart would refuse every pass, so refuse boot instead.
        if let Err(e) = scarab_plugin_k8s::BrokerUrl::parse(&broker_url) {
            return Err(invalid(format!("SCARAB_PLUGIN_BROKER_URL: {e}")));
        }
        let owner = set("SCARAB_PLUGIN_OWNER");
        if let Some(owner) = &owner {
            if !scarab_plugin_k8s::valid_label_value(owner) {
                return Err(invalid(format!(
                    "SCARAB_PLUGIN_OWNER must be a Kubernetes label value (at most 63 \
                     characters: letters, digits, '-', '_' and '.', starting and ending with a \
                     letter or digit), got {owner:?}"
                )));
            }
        }
        let broker_peer = set("SCARAB_PLUGIN_BROKER_PEER");
        if let Some(peer) = &broker_peer {
            // Parsed in full, not just by prefix: this is the one egress
            // allowance a Plugin gets, so a selector that matches every Pod
            // or a CIDR wider than a broker refuses boot (ADR-0072 §9).
            if let Err(e) = scarab_plugin_k8s::BrokerPeer::parse(peer) {
                return Err(invalid(format!("SCARAB_PLUGIN_BROKER_PEER: {e}")));
            }
        }
        // Parsed here, not per pass: a placement the runtime cannot read
        // would leave every plugin Pod Pending, so refuse boot instead.
        let placement = match set("SCARAB_PLUGIN_PLACEMENT") {
            None => scarab_plugin_k8s::PluginPlacement::default(),
            Some(raw) => scarab_plugin_k8s::PluginPlacement::parse(&raw)
                .map_err(|e| invalid(format!("SCARAB_PLUGIN_PLACEMENT: {e}")))?,
        };
        let dev_allow_tag = match set("SCARAB_DEV_PLUGIN_ALLOW_TAG").as_deref() {
            None | Some("0") | Some("false") => false,
            Some("1") | Some("true") if dev_insecure => true,
            Some("1") | Some("true") => {
                return Err(invalid(
                    "SCARAB_DEV_PLUGIN_ALLOW_TAG needs SCARAB_DEV_INSECURE=1: installing a \
                     plugin by tag is a dev convenience, never a production mode"
                        .into(),
                ))
            }
            Some(other) => {
                return Err(invalid(format!(
                    "SCARAB_DEV_PLUGIN_ALLOW_TAG must be `1` or `0`, got {other:?}"
                )))
            }
        };
        let dev_tokens = match set("SCARAB_DEV_PLUGIN_TOKENS") {
            None => Vec::new(),
            Some(_) if !dev_insecure => {
                return Err(invalid(
                    "SCARAB_DEV_PLUGIN_TOKENS needs SCARAB_DEV_INSECURE=1: static broker \
                     tokens stand in for TokenReview in dev only"
                        .into(),
                ))
            }
            Some(raw) => {
                let mut tokens: Vec<(String, Redacted)> = Vec::new();
                for pair in raw.split(',').map(str::trim).filter(|p| !p.is_empty()) {
                    let (id, token) = pair.split_once('=').ok_or_else(|| {
                        invalid(
                            "SCARAB_DEV_PLUGIN_TOKENS wants `<installation-id>=<token>,…`".into(),
                        )
                    })?;
                    if !scarab_plugin::is_installation_id(id) || token.is_empty() {
                        return Err(invalid(format!(
                            "SCARAB_DEV_PLUGIN_TOKENS: `{id}` must be a 10-hex installation id \
                             with a non-empty token"
                        )));
                    }
                    if tokens.iter().any(|(i, t)| i == id || t.expose() == token) {
                        return Err(invalid(
                            "SCARAB_DEV_PLUGIN_TOKENS repeats an installation id or a token".into(),
                        ));
                    }
                    tokens.push((id.to_string(), Redacted::new(token)));
                }
                tokens
            }
        };
        let trusted_publishers = match set("SCARAB_PLUGIN_TRUSTED_PUBLISHERS") {
            None => Vec::new(),
            Some(raw) => {
                let mut publishers: Vec<String> = Vec::new();
                for entry in raw.split(',').map(str::trim).filter(|e| !e.is_empty()) {
                    let publisher = scarab_plugin::trusted_publisher(entry).ok_or_else(|| {
                        invalid(format!(
                            "SCARAB_PLUGIN_TRUSTED_PUBLISHERS: `{entry}` is not an image \
                             repository `registry/namespace/name` (or `registry/name`) with no tag, digest or \
                             glob"
                        ))
                    })?;
                    if !publishers.contains(&publisher) {
                        publishers.push(publisher);
                    }
                }
                publishers
            }
        };
        Ok(PluginsConfig {
            enabled,
            broker_addr,
            namespace,
            broker_url,
            broker_peer,
            probe_image: set("SCARAB_PLUGIN_PROBE_IMAGE"),
            placement,
            owner,
            dev_allow_tag,
            dev_tokens,
            trusted_publishers,
        })
    }

    /// Off, with every default: what a hand-built [`Config`] (tests) uses.
    pub fn off() -> Self {
        PluginsConfig {
            enabled: false,
            broker_addr: DEFAULT_BROKER_ADDR.into(),
            namespace: DEFAULT_PLUGIN_NAMESPACE.into(),
            broker_url: "http://scarab-broker:8090".into(),
            broker_peer: None,
            probe_image: None,
            placement: scarab_plugin_k8s::PluginPlacement::default(),
            owner: None,
            dev_allow_tag: false,
            dev_tokens: Vec::new(),
            trusted_publishers: Vec::new(),
        }
    }
}

/// Whether the broker's address and the API's would bind the same socket.
/// Compared as socket addresses, not strings: `127.0.0.1:8080` or
/// `[::]:8080` against an API on `0.0.0.0:8080` is the same port on an
/// overlapping address — a wildcard covers every address of its port. An
/// API address that is not `ip:port` falls back to a string compare.
fn listeners_clash(broker_addr: &str, api_addr: &str) -> bool {
    use std::net::SocketAddr;
    match (
        broker_addr.parse::<SocketAddr>(),
        api_addr.parse::<SocketAddr>(),
    ) {
        (Ok(b), Ok(a)) => {
            b.port() == a.port()
                && (b.ip() == a.ip() || b.ip().is_unspecified() || a.ip().is_unspecified())
        }
        _ => broker_addr == api_addr,
    }
}

/// The forge-agnostic OAuth/OIDC login provider (ADR-0049): explicit
/// endpoints work identically for GitHub, Forgejo, and any OIDC issuer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OAuthConfig {
    pub client_id: String,
    pub client_secret: String,
    /// The provider's authorization endpoint the browser is redirected to.
    pub authorize_url: String,
    /// The token endpoint the code is exchanged at.
    pub token_url: String,
    /// The userinfo endpoint the access token is presented to; its `sub` (or
    /// `login`/`id`) becomes the Principal subject.
    pub userinfo_url: String,
    /// The OIDC issuer (`iss`) this provider mints `id_token`s as, if it is one
    /// (`SCARAB_OAUTH_ISSUER`). `Some` = **OIDC mode**: a returned `id_token` is
    /// verified against the issuer's JWKS (found via `{issuer}/.well-known/
    /// openid-configuration`) plus `iss`/`aud`/`exp`/`nonce`, and its claims win
    /// over userinfo; an invalid one fails the login. `None` = plain OAuth2
    /// (GitHub/Forgejo token mode): `id_token` is neither expected nor trusted,
    /// userinfo is the identity.
    pub oidc_issuer: Option<String>,
    /// Space-separated scopes for the authorize redirect (may be empty).
    pub scopes: String,
    /// Entries granted `Owner` at login (bootstrap until scoped RBAC, C2);
    /// everyone else authenticates as `Viewer`. An entry matches the Principal
    /// subject **or** a provider-VERIFIED `email` claim — with a real OIDC
    /// issuer `sub` is an opaque per-client id, so subject-only bootstrap would
    /// mean pasting UUIDs before anyone can administer anything.
    pub owners: Vec<String>,
    /// This provider's stable id (ADR-0069): the prefix of the Principal ids it
    /// mints and the key its identities are stored under. Changing it orphans
    /// every identity already pinned, so it is a deliberate, named knob
    /// (`SCARAB_OAUTH_PROVIDER_ID`, default `default`).
    pub provider_id: String,
    /// Mint ids exactly as before ADR-0069 — the bare `sub` → `login` → `id`
    /// string — so an upgraded deployment's bindings, tokens and approver
    /// entries keep resolving. The single-provider `SCARAB_OAUTH_*` variables
    /// set it; at most one provider may.
    pub unqualified_ids: bool,
    /// What the login page's button says.
    pub name: String,
    /// The forge instance this provider's identities ARE accounts on
    /// (ADR-0069 §5): equal to that forge's `ForgeConnection.base_url`
    /// (`https://api.github.com`, or a Forgejo web host), trailing `/` trimmed.
    /// `None` = not a forge (an OIDC IdP); a forge import can then never be
    /// signed into through it.
    pub forge_url: Option<String>,
}

/// One entry of `SCARAB_OAUTH_PROVIDERS[_FILE]` (ADR-0069 §4), as written.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawOAuthProvider {
    id: String,
    name: Option<String>,
    client_id: String,
    /// The secret inline, or…
    client_secret: Option<String>,
    /// …the name of the env var holding it (how Helm injects a `secretKeyRef`
    /// without the secret ever entering a ConfigMap).
    client_secret_env: Option<String>,
    authorize_url: String,
    token_url: String,
    userinfo_url: String,
    issuer: Option<String>,
    #[serde(default)]
    scopes: String,
    forge_url: Option<String>,
    #[serde(default)]
    unqualified_ids: bool,
}

/// Every configured login provider (ADR-0069 §4): the legacy single-provider
/// `SCARAB_OAUTH_*` set (if any) first, then `SCARAB_OAUTH_PROVIDERS` (inline
/// YAML/JSON list, wins) or `SCARAB_OAUTH_PROVIDERS_FILE`. The install-wide
/// `SCARAB_OAUTH_OWNERS` is attached to each. Refuses what would make one
/// typed string mean two people: duplicate ids, two `unqualified_ids`
/// providers, two providers claiming one forge, or a bare-email owner entry
/// that more than one provider could satisfy.
fn oauth_providers(
    legacy: Option<OAuthConfig>,
    env: &impl Fn(&str) -> Option<String>,
) -> Result<Vec<OAuthConfig>, ConfigError> {
    let bad = |m: String| ConfigError::InvalidOAuthProviders(m);
    let mut out: Vec<OAuthConfig> = legacy.into_iter().collect();

    let raw = match env("SCARAB_OAUTH_PROVIDERS").filter(|v| !v.trim().is_empty()) {
        Some(inline) => Some((inline, "SCARAB_OAUTH_PROVIDERS".to_string())),
        None => match env("SCARAB_OAUTH_PROVIDERS_FILE").filter(|v| !v.is_empty()) {
            Some(path) => Some((
                std::fs::read_to_string(&path).map_err(|e| {
                    bad(format!(
                        "cannot read SCARAB_OAUTH_PROVIDERS_FILE {path}: {e}"
                    ))
                })?,
                format!("SCARAB_OAUTH_PROVIDERS_FILE {path}"),
            )),
            None => None,
        },
    };
    if let Some((raw, source)) = raw {
        // YAML is a superset of JSON, so one parser accepts both shapes.
        let entries: Vec<RawOAuthProvider> =
            serde_yaml::from_str(&raw).map_err(|e| bad(format!("{source}: {e}")))?;
        for e in entries {
            if !is_provider_id(&e.id) {
                return Err(bad(format!(
                    "{source}: provider id `{}` — want lowercase letters, digits and `-`, \
                     and not `plugin` (reserved for PluginPrincipals, ADR-0072 §3)",
                    e.id
                )));
            }
            let client_secret = match (e.client_secret, e.client_secret_env) {
                (Some(s), None) if !s.is_empty() => s,
                (None, Some(var)) => env(&var).filter(|v| !v.is_empty()).ok_or_else(|| {
                    bad(format!(
                        "{source}: provider `{}` names client_secret_env `{var}`, which is unset",
                        e.id
                    ))
                })?,
                _ => {
                    return Err(bad(format!(
                        "{source}: provider `{}` needs exactly one of client_secret / client_secret_env",
                        e.id
                    )))
                }
            };
            out.push(OAuthConfig {
                name: e.name.unwrap_or_else(|| e.id.clone()),
                provider_id: e.id,
                client_id: e.client_id,
                client_secret,
                authorize_url: e.authorize_url,
                token_url: e.token_url,
                userinfo_url: e.userinfo_url,
                oidc_issuer: e.issuer.filter(|v| !v.is_empty()),
                scopes: e.scopes,
                owners: Vec::new(),
                forge_url: e
                    .forge_url
                    .filter(|v| !v.is_empty())
                    .map(|u| u.trim_end_matches('/').to_string()),
                unqualified_ids: e.unqualified_ids,
            });
        }
    }

    for (i, p) in out.iter().enumerate() {
        for q in &out[..i] {
            if q.provider_id == p.provider_id {
                return Err(bad(format!(
                    "provider id `{}` is configured twice",
                    p.provider_id
                )));
            }
            if q.unqualified_ids && p.unqualified_ids {
                return Err(bad(format!(
                    "`{}` and `{}` are both unqualified_ids — two providers minting bare ids \
                     could each produce `alice` for a different person",
                    q.provider_id, p.provider_id
                )));
            }
            if p.forge_url.is_some() && q.forge_url == p.forge_url {
                return Err(bad(format!(
                    "`{}` and `{}` both claim forge_url {} — an imported forge account \
                     must resolve to exactly one provider",
                    q.provider_id,
                    p.provider_id,
                    p.forge_url.as_deref().unwrap_or_default()
                )));
            }
        }
    }

    let owners: Vec<String> = env("SCARAB_OAUTH_OWNERS")
        .unwrap_or_default()
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from)
        .collect();
    if out.len() > 1 {
        if let Some(o) = owners.iter().find(|o| o.contains('@') && !o.contains(':')) {
            return Err(bad(format!(
                "SCARAB_OAUTH_OWNERS entry `{o}` is a bare email, but {} providers are \
                 configured — any of them asserting it verified would mint an Owner. \
                 Qualify it as `<provider>:{o}`",
                out.len()
            )));
        }
    }
    for p in &mut out {
        p.owners = owners.clone();
    }
    Ok(out)
}

/// A configuration the process must refuse to start under, with a message
/// telling the operator exactly what to fix.
#[derive(Debug, Clone, thiserror::Error, PartialEq, Eq)]
pub enum ConfigError {
    #[error(
        "SCARAB_DATABASE_URL is not set. Postgres is mandatory for every serving role \
         (ADR-0048) — there is no API-only mode, and the workspace role needs it too \
         (ADR-0067 part 2: it reads/writes drain records and write ledgers; it never \
         migrates). Start a Postgres (dev: `just stack up`) and set SCARAB_DATABASE_URL; \
         only `--emit-openapi` works without a database. SCARAB_DEV_INSECURE does \
         NOT relax this."
    )]
    MissingDatabaseUrl,

    #[error(
        "SCARAB_MASTER_KEY is not set but the secrets store is enabled (ADR-0048). \
         Without it, secrets would be sealed under a random ephemeral key and become \
         undecryptable after a restart. Set a base64 32-byte key \
         (`head -c 32 /dev/urandom | base64`), or set SCARAB_DEV_INSECURE=1 (dev only) \
         to boot with a loud ephemeral key."
    )]
    MissingMasterKey,

    #[error(
        "SCARAB_MASTER_KEY is set but invalid — want base64 of exactly 32 bytes \
         (`head -c 32 /dev/urandom | base64`). A malformed key is a misconfiguration, \
         not an opt-out, so this fails even under SCARAB_DEV_INSECURE=1."
    )]
    InvalidMasterKey,

    #[error(
        "SCARAB_MASTER_KEYS is set but a member is invalid — want a comma-separated list \
         of base64 32-byte keys (`head -c 32 /dev/urandom | base64`), first = the active \
         writer, the rest decrypt-only. A malformed list is a misconfiguration, not an \
         opt-out, so this fails even under SCARAB_DEV_INSECURE=1."
    )]
    InvalidMasterKeys,

    #[error(
        "SCARAB_MASTER_KEYS contains the same key twice (fingerprint {0}) — a decrypt-only \
         member must be a different key from the active writer; listing the active key \
         again would fake an in-progress rotation."
    )]
    DuplicateMasterKey(String),

    #[error(
        "SCARAB_MASTER_KEY (fingerprint {legacy}) is set but is NOT a member of \
         SCARAB_MASTER_KEYS (configured: [{configured}]) — that is a genuinely ambiguous \
         key posture. The list is authoritative: add the legacy key to it (decrypt-only \
         position) or drop SCARAB_MASTER_KEY."
    )]
    ConflictingMasterKeys { legacy: String, configured: String },

    #[error(
        "only one of SCARAB_S3_ACCESS_KEY / SCARAB_S3_SECRET_KEY is set (ADR-0048). \
         A half key pair would fail at first use, not at boot — set both for static \
         keys, or neither to use AWS's ambient credentials (IRSA, Pod Identity, \
         instance role)."
    )]
    PartialS3Credentials,

    #[error(
        "no object store configured (ADR-0067 part 1: Postgres AND an object \
         store are hard requirements — warm-only is not a deployment mode). Set \
         SCARAB_S3_BUCKET (+ endpoint/credentials) for S3/MinIO, or pass an \
         explicit --object-dir / SCARAB_OBJECT_DIR for a local-directory store \
         (tests/dev). There is no silent ./.scarab/objects fallback any more: a \
         store nobody chose is a store nobody is watching."
    )]
    MissingObjectStore,

    #[error(
        "SCARAB_OIDC_ISSUER is set but SCARAB_OIDC_SIGNING_KEY_FILE is not (ADR-0048). \
         Without a persistent signing key the JWKS changes every boot and cloud OIDC \
         federation silently breaks on restart/replica. Generate one \
         (`openssl genpkey -algorithm RSA -pkeyopt rsa_keygen_bits:2048`) and point \
         SCARAB_OIDC_SIGNING_KEY_FILE at it, or unset SCARAB_OIDC_ISSUER."
    )]
    MissingOidcSigningKey,

    #[error(
        "no authenticator configured (ADR-0048 auth default-deny). A server that can \
         authenticate no one must not pretend to be up. Configure OAuth/OIDC login \
         (SCARAB_OAUTH_CLIENT_ID/CLIENT_SECRET/AUTHORIZE_URL/TOKEN_URL/USERINFO_URL, \
         ADR-0049) or set SCARAB_DEV_INSECURE=1 (dev only — every caller is Owner)."
    )]
    NoAuthenticator,

    #[error(
        "OAuth login is partially configured (ADR-0049) — missing: {0}. All five \
         SCARAB_OAUTH_* endpoints/credentials must be set together (a partial \
         provider would fail at first login, not at boot)."
    )]
    PartialOAuth(String),

    #[error(
        "SCARAB_OAUTH_PROVIDER_ID `{0}` is invalid (ADR-0069) — want lowercase \
         letters, digits and `-`, and not `plugin`. It prefixes every Principal id \
         the provider mints, so it may not carry the `:`/`~` an id is parsed by, \
         nor claim the prefix PluginPrincipals use (ADR-0072 §3)."
    )]
    InvalidProviderId(String),

    #[error("login providers are misconfigured (ADR-0069): {0}")]
    InvalidOAuthProviders(String),

    #[error(
        "SCARAB_STEP_UP=`{0}` is not a mode (ADR-0073). Step-up confirmation is always \
         enforced in production: unset it, or set it to `enforce`. There is no `off` or \
         `log` mode — only SCARAB_DEV_INSECURE=1 (dev only) turns it off."
    )]
    InvalidStepUpMode(String),

    #[error(
        "step-up is enforced (ADR-0073) but the UI URL `{0}` (SCARAB_UI_URL, default \
         SCARAB_PUBLIC_URL) cannot be a WebAuthn relying party: passkeys need an https \
         origin (plain http only on localhost / 127.0.0.1 / ::1). Set SCARAB_UI_URL, or \
         SCARAB_PUBLIC_URL, to the https URL browsers open Scarab at."
    )]
    StepUpNeedsHttpsUiUrl(String),

    #[error(
        "SCARAB_UI_URL `{0}` is not a usable UI URL: {1}. Want the http(s) URL people \
         open the web UI at, with no query or fragment, e.g. https://ci.example.com or \
         http://localhost:8080."
    )]
    InvalidUiUrl(String, String),

    #[error(
        "SCARAB_RETENTION_LOG_DAYS is set but invalid — want a positive integer number \
         of days (terminal runs' log TTL, ADR-0050)."
    )]
    InvalidRetention,

    #[error(
        "SCARAB_RETENTION_PACK_DAYS is set but invalid — want an integer number of days \
         >= the workspace TTL ({0}d, SCARAB_RETENTION_WORKSPACE_DAYS). Packs back \
         Workspace Snapshots (ADR-0065/0067): a shorter pack TTL would unback durable \
         materialization while roots are still reachable."
    )]
    InvalidPackRetention(u32),

    #[error(
        "SCARAB_RETENTION_WEBHOOK_DELIVERY_DAYS is set but invalid — want an integer number \
         of days, at least {MIN_WEBHOOK_DELIVERY_RETENTION_DAYS}. GitHub redelivers a \
         delivery up to 3 days after it was sent, and a redelivery of a delivery already \
         pruned creates its Runs again (ADR-0083 §8)."
    )]
    InvalidWebhookDeliveryRetention,

    #[error(
        "SCARAB_RETENTION_STEP_POD_MINUTES is set but invalid — want a positive integer \
         number of minutes (how long a finished Run's step Pods stay, default 60)."
    )]
    InvalidStepPodRetention,

    #[error(
        "SCARAB_STEP_TIMEOUT_SECS is set but invalid — want a positive integer number \
         of seconds, at most 82800 (23h; the global default step deadline, ADR-0047). \
         The ceiling is the workspace drain token's: it expires at min(timeout + 10min, \
         24h), and a longer default would expire every timeout-less step's drain \
         credential mid-run (ticket 16a7768)."
    )]
    InvalidStepTimeout,

    #[error(
        "SCARAB_OIDC_TOKEN_MAX_TTL_SECS is set but invalid — want a whole number of seconds \
         from 60 to 43200 (12h, the longest session AWS grants for one). It caps how long \
         a step OIDC token lives; default 3600."
    )]
    InvalidOidcTokenMaxTtl,

    #[error(
        "SCARAB_PROJECT_RUN_CAP is set but invalid (got {0:?}) — want a non-negative \
         integer: the most Runs of one project that may be Running at once (ADR-0011); \
         0 or unset means no cap."
    )]
    InvalidProjectRunCap(String),

    #[error(
        "SCARAB_UNSCHEDULABLE_GRACE_SECS is set but invalid (got {0:?}) — want 0 to 1800: \
         the seconds a k8s step Pod the scheduler calls Unschedulable waits for a node \
         before it fails; 0 fails it at once. The engine fails an attempt that has not \
         started 30 minutes after it was claimed, so a longer wait would never be reached."
    )]
    InvalidUnschedulableGrace(String),

    #[error(
        "SCARAB_DRIVER_STALL_CUTOFF_SECS is set but invalid (got {0:?}) — want 30 to 3600: \
         the seconds a scheduler driver cycle may go without progress before it is cut off. \
         Under 30, one scheduler lease TTL, a working cycle could be cut."
    )]
    InvalidDriverStallCutoff(String),

    #[error(
        "SCARAB_DRIVER_STALLED_AFTER_SECS is set but invalid (got {0:?}) — want {1} to 3600: \
         the seconds the scheduler driver may go without progress before /livez fails. It \
         must be at least 30 more than the stall cutoff ({2}s), so a cycle that is cut off \
         and starts again is not also restarted."
    )]
    InvalidDriverStalledAfter(String, u64, u64),

    #[error(
        "SCARAB_LOG_AUTOMATA_BUDGET_MIB is set but invalid (got {0:?}) — want 16 to 65536: \
         the MiB of log redaction tables the server keeps built at once. A step's tables \
         take at most 13 MiB, so under 16 one step at the cap could not be read beside \
         another."
    )]
    InvalidLogAutomataBudget(String),

    #[error(
        "{0} is set but invalid (got {1:?}) — want a non-negative integer: the wsfetch \
         helper resource axes (ticket 16a7768) are millicpu / MiB, applied requests==limits \
         to both helper containers of every workspace Step Pod; 0 opts the axis out."
    )]
    InvalidWsfetchResource(&'static str, String),

    #[error(
        "SCARAB_CAS_CONCURRENCY is set but invalid — want a positive integer number of \
         in-flight object-store round-trips per workspace-CAS leg (ADR-0061 s2; default \
         32). Falling back to the default would silently serve a throughput the \
         operator did not ask for, which is exactly the kind of quiet substitution \
         SCARAB_STEP_TIMEOUT_SECS already refuses."
    )]
    InvalidCasConcurrency,

    #[error(
        "the declarative `connections:` block is invalid (ADR-0060 part D): {0}\n\
         A connection Scarab cannot construct would fail at first webhook, not at boot \
         (ADR-0048), so this refuses to start. Fix SCARAB_CONNECTIONS[_FILE] \
         (Helm: scarab.connections) and redeploy."
    )]
    InvalidConnections(String),

    #[error(
        "--role workspace is set but SCARAB_WORKSPACE_TOKEN_SECRET is not (ADR-0048/0061). \
         The workspace service serves Workspace Snapshots — every byte of every step's \
         inputs — so without a token secret it would serve them to any unauthenticated \
         caller. Set the same secret the control plane mints tokens with, or drop \
         --role workspace. SCARAB_DEV_INSECURE does NOT relax this: it covers missing \
         authenticators, not an open data plane."
    )]
    MissingWorkspaceTokenSecret,

    #[error(
        "SCARAB_WORKSPACE_WARM_BUDGET_BYTES is set but is not a byte count: {0:?}. \
         Give plain bytes (e.g. 17179869184 for 16 GiB), or unset it to accept the \
         default — 90% of the warm volume's capacity (statvfs). A knob that governs \
         eviction must not be guessed at (ADR-0048)."
    )]
    InvalidWorkspaceWarmBudget(String),

    #[error(
        "SCARAB_DEPOT_BLOB_AUTHZ is set but is not a mode: {0:?}. \
         Want `off`, `log`, or `enforce` (ticket 52ef3aa). Guessing here could \
         silently run a LESS enforcing mode than the operator asked for, so a \
         typo refuses the boot (ADR-0048)."
    )]
    InvalidBlobAuthzMode(String),

    #[error(
        "the Depot cache home config is invalid: {0}. SCARAB_WORKSPACE_REPLICAS is the \
         Depot StatefulSet's replica count (a positive integer) and \
         SCARAB_WORKSPACE_HOME_URL_TEMPLATE is one replica's URL with `{{ordinal}}` in \
         place of its ordinal (git-bug 12e2f6b)."
    )]
    InvalidWorkspaceCacheHome(String),

    #[error(
        "the plugin configuration is invalid (ADR-0072): {0}. A plugin runtime Scarab \
         cannot run as configured would fail at the first install or report, not at \
         boot (ADR-0048), so this refuses to start."
    )]
    InvalidPlugins(String),
    #[error(
        "the OAuth authorization server configuration is invalid (ADR-0086 §7): {0}. Refresh \
         secrets are derived with one key every replica shares, so the server refuses to start \
         without it rather than mint secrets another replica cannot check."
    )]
    InvalidOAuthServer(String),
}

/// The OAuth authorization server's settings (ADR-0086 §7).
#[derive(Debug, Clone)]
pub struct OAuthServerConfig {
    /// `SCARAB_OAUTH_REFRESH_KEY`: the HMAC key refresh secrets are derived
    /// with, the same on every replica, at least [`MIN_OAUTH_REFRESH_KEY_BYTES`].
    pub refresh_key: Redacted,
}

/// The shortest refresh key accepted.
pub const MIN_OAUTH_REFRESH_KEY_BYTES: usize = 32;

impl OAuthServerConfig {
    /// `SCARAB_OAUTH_SERVER` (`on` | `off`, default off) and, when on,
    /// `SCARAB_OAUTH_REFRESH_KEY`.
    fn resolve(env: &impl Fn(&str) -> Option<String>) -> Result<Option<Self>, ConfigError> {
        let set = |k: &str| {
            env(k)
                .map(|v| v.trim().to_string())
                .filter(|v| !v.is_empty())
        };
        match set("SCARAB_OAUTH_SERVER").as_deref() {
            None | Some("off") => Ok(None),
            Some("on") => {
                let key = set("SCARAB_OAUTH_REFRESH_KEY").ok_or_else(|| {
                    ConfigError::InvalidOAuthServer(
                        "SCARAB_OAUTH_SERVER=on needs SCARAB_OAUTH_REFRESH_KEY".into(),
                    )
                })?;
                if key.len() < MIN_OAUTH_REFRESH_KEY_BYTES {
                    return Err(ConfigError::InvalidOAuthServer(format!(
                        "SCARAB_OAUTH_REFRESH_KEY must be at least {MIN_OAUTH_REFRESH_KEY_BYTES} \
                         bytes"
                    )));
                }
                Ok(Some(OAuthServerConfig {
                    refresh_key: Redacted::new(&key),
                }))
            }
            Some(other) => Err(ConfigError::InvalidOAuthServer(format!(
                "SCARAB_OAUTH_SERVER must be `on` or `off`, got {other:?}"
            ))),
        }
    }
}

impl Config {
    /// Resolve and validate the boot configuration from the parsed CLI plus the
    /// process environment. The only place the server reads `SCARAB_*` env.
    pub fn resolve(cli: &Cli) -> Result<Self, ConfigError> {
        Self::resolve_from(cli, |key| std::env::var(key).ok())
    }

    /// [`resolve`](Self::resolve) with an injectable environment (tests).
    fn resolve_from(cli: &Cli, env: impl Fn(&str) -> Option<String>) -> Result<Self, ConfigError> {
        // Postgres first: mandatory for EVERY role, and deliberately NOT
        // relaxed by the dev escape hatch (ADR-0048). The ADR-0061 workspace
        // carve-out ended with ADR-0067 part 2 — the Depot now connects to the
        // same database for its derived rows (drain records, write ledgers),
        // so a workspace replica without a URL is misconfigured, not minimal.
        // It still never migrates; that half of the boundary lives in
        // `workspaced::serve`, not here.
        let database_url = match cli.database_url.clone().filter(|u| !u.is_empty()) {
            Some(url) => url,
            None => return Err(ConfigError::MissingDatabaseUrl),
        };

        let dev_insecure = matches!(
            env("SCARAB_DEV_INSECURE").as_deref(),
            Some("1") | Some("true") | Some("TRUE") | Some("True")
        );

        // KEKs (git-bug f37463a): `SCARAB_MASTER_KEYS` is the rotation-aware
        // list (first = active writer, rest decrypt-only) and is AUTHORITATIVE
        // when set; legacy `SCARAB_MASTER_KEY` alone is a one-key list. A
        // *missing* key is downgradable to a loud ephemeral (dev); a
        // *malformed* key is a misconfiguration and always refuses.
        let decode_master = |b64: &str, err: ConfigError| -> Result<[u8; 32], ConfigError> {
            let bytes = base64::engine::general_purpose::STANDARD
                .decode(b64.trim())
                .map_err(|_| err.clone())?;
            bytes.try_into().map_err(|_| err)
        };
        let mut master_key_warnings = Vec::new();
        let list_var = env("SCARAB_MASTER_KEYS").filter(|v| !v.trim().is_empty());
        let legacy_var = env("SCARAB_MASTER_KEY").filter(|v| !v.is_empty());
        let master_keys = match list_var {
            Some(list) => {
                let mut keys: Vec<[u8; 32]> = Vec::new();
                let mut fps: Vec<String> = Vec::new();
                for member in list.split(',') {
                    let member = member.trim();
                    if member.is_empty() {
                        return Err(ConfigError::InvalidMasterKeys);
                    }
                    let key = decode_master(member, ConfigError::InvalidMasterKeys)?;
                    let fp = scarab_secrets_postgres::fingerprint(&key);
                    if fps.contains(&fp) {
                        return Err(ConfigError::DuplicateMasterKey(fp));
                    }
                    keys.push(key);
                    fps.push(fp);
                }
                // Legacy var alongside the list: the LIST is authoritative.
                // A legacy key that is a member is redundant (warn when it is
                // not the active writer — the operator may believe it still
                // writes); a non-member is true ambiguity and refuses.
                if let Some(b64) = legacy_var {
                    let legacy = decode_master(&b64, ConfigError::InvalidMasterKey)?;
                    let legacy_fp = scarab_secrets_postgres::fingerprint(&legacy);
                    match fps.iter().position(|f| *f == legacy_fp) {
                        Some(0) => {}
                        Some(_) => master_key_warnings.push(format!(
                            "⚠ SCARAB_MASTER_KEY (fingerprint {legacy_fp}) names a NON-active \
                             member of SCARAB_MASTER_KEYS — the list is authoritative and its \
                             first key ({}) is the writer; drop SCARAB_MASTER_KEY",
                            fps[0],
                        )),
                        None => {
                            return Err(ConfigError::ConflictingMasterKeys {
                                legacy: legacy_fp,
                                configured: fps.join(", "),
                            })
                        }
                    }
                }
                Some(keys)
            }
            None => match legacy_var {
                Some(b64) => Some(vec![decode_master(&b64, ConfigError::InvalidMasterKey)?]),
                None if dev_insecure => None,
                // Same carve-out, same reason: the workspace service decrypts
                // nothing. It never constructs a `SecretProvider`, so a KEK
                // there would be a key nothing uses.
                None if !cli.role.needs_durable_core() => None,
                None => return Err(ConfigError::MissingMasterKey),
            },
        };

        let store = match env("SCARAB_S3_BUCKET") {
            Some(bucket) => {
                let s3 = S3Config {
                    bucket,
                    endpoint: env("SCARAB_S3_ENDPOINT").unwrap_or_default(),
                    region: env("SCARAB_S3_REGION").unwrap_or_else(|| "us-east-1".into()),
                    // Both keys = static credentials; neither = AWS's ambient
                    // chain. Half a pair is a typo, not a choice: refuse it
                    // regardless of SCARAB_DEV_INSECURE. Empty = unset, as the
                    // chart renders absent keys.
                    static_keys: match (
                        env("SCARAB_S3_ACCESS_KEY").filter(|k| !k.is_empty()),
                        env("SCARAB_S3_SECRET_KEY").filter(|k| !k.is_empty()),
                    ) {
                        (Some(access), Some(secret)) => Some((access, secret)),
                        (None, None) => None,
                        _ => return Err(ConfigError::PartialS3Credentials),
                    },
                };
                StoreConfig::S3(s3)
            }
            // No bucket: a local-dir store is still a valid bucket stand-in
            // (tests, dev loops) but it must be CHOSEN, never defaulted
            // (ADR-0067 part 1). An empty value is "unset", matching how the
            // chart renders absent keys.
            None => match cli.object_dir.as_deref().filter(|d| !d.is_empty()) {
                Some(dir) => StoreConfig::LocalDir(dir.to_string()),
                None => return Err(ConfigError::MissingObjectStore),
            },
        };

        let oidc = match env("SCARAB_OIDC_ISSUER").filter(|v| !v.is_empty()) {
            Some(issuer_url) => Some(OidcConfig {
                issuer_url,
                signing_key_file: env("SCARAB_OIDC_SIGNING_KEY_FILE")
                    .filter(|v| !v.is_empty())
                    .ok_or(ConfigError::MissingOidcSigningKey)?,
                audience: env("SCARAB_OIDC_AUDIENCE")
                    .filter(|v| !v.is_empty())
                    .unwrap_or_else(|| "scarab".into()),
                public_keys_pem: env("SCARAB_OIDC_PUBLIC_KEYS").filter(|v| !v.trim().is_empty()),
                token_max_ttl_secs: match env("SCARAB_OIDC_TOKEN_MAX_TTL_SECS")
                    .filter(|v| !v.trim().is_empty())
                {
                    Some(v) => v
                        .trim()
                        .parse::<u32>()
                        .ok()
                        .filter(|s| (60..=MAX_OIDC_TOKEN_MAX_TTL_SECS).contains(s))
                        .ok_or(ConfigError::InvalidOidcTokenMaxTtl)?,
                    None => DEFAULT_OIDC_TOKEN_MAX_TTL_SECS,
                },
            }),
            None => None,
        };

        // OAuth/OIDC login (ADR-0049 C1). All five knobs or none: a partial
        // provider is a misconfiguration, never silently ignored. The optional
        // `SCARAB_OAUTH_ISSUER` (ADR-0049 amendment) is a *mode* on top of those
        // five, so setting it alone is partial config too — never a silent no-op.
        let oauth_keys = [
            "SCARAB_OAUTH_CLIENT_ID",
            "SCARAB_OAUTH_CLIENT_SECRET",
            "SCARAB_OAUTH_AUTHORIZE_URL",
            "SCARAB_OAUTH_TOKEN_URL",
            "SCARAB_OAUTH_USERINFO_URL",
        ];
        let oauth_vals: Vec<Option<String>> = oauth_keys
            .iter()
            .map(|k| env(k).filter(|v| !v.is_empty()))
            .collect();
        let oauth = if oauth_vals.iter().all(Option::is_some) {
            Some(OAuthConfig {
                client_id: oauth_vals[0].clone().unwrap(),
                client_secret: oauth_vals[1].clone().unwrap(),
                authorize_url: oauth_vals[2].clone().unwrap(),
                token_url: oauth_vals[3].clone().unwrap(),
                userinfo_url: oauth_vals[4].clone().unwrap(),
                // Optional sixth knob, deliberately OUTSIDE the all-five-or-none
                // set: absent = plain OAuth2 (GitHub), present = OIDC mode with
                // id_token verification (ADR-0049 amendment).
                oidc_issuer: env("SCARAB_OAUTH_ISSUER").filter(|v| !v.is_empty()),
                scopes: env("SCARAB_OAUTH_SCOPES").unwrap_or_default(),
                // Filled below: the owners list is install-wide, shared by
                // every provider (ADR-0069 §4).
                owners: Vec::new(),
                provider_id: {
                    let id = env("SCARAB_OAUTH_PROVIDER_ID")
                        .filter(|v| !v.is_empty())
                        .unwrap_or_else(|| "default".into());
                    if !is_provider_id(&id) {
                        return Err(ConfigError::InvalidProviderId(id));
                    }
                    id
                },
                name: env("SCARAB_OAUTH_PROVIDER_NAME")
                    .filter(|v| !v.is_empty())
                    .unwrap_or_else(|| "Sign in".into()),
                forge_url: env("SCARAB_OAUTH_FORGE_URL")
                    .filter(|v| !v.is_empty())
                    .map(|u| u.trim_end_matches('/').to_string()),
                unqualified_ids: true,
            })
        } else if oauth_vals.iter().any(Option::is_some)
            || env("SCARAB_OAUTH_ISSUER")
                .filter(|v| !v.is_empty())
                .is_some()
        {
            let missing: Vec<&str> = oauth_keys
                .iter()
                .zip(&oauth_vals)
                .filter(|(_, v)| v.is_none())
                .map(|(k, _)| *k)
                .collect();
            return Err(ConfigError::PartialOAuth(missing.join(", ")));
        } else {
            None
        };
        let oauth = oauth_providers(oauth, &env)?;

        // Auth default-deny (ADR-0048): a boot that can authenticate no one
        // must not pretend to be up — OAuth login (ADR-0049) or the loud
        // dev escape hatch. Scoped to the roles that serve the human-facing
        // surface: the workspace role's authenticator is the fence-scoped
        // workspace token (SCARAB_WORKSPACE_TOKEN_SECRET — its own refusal
        // below, so this is not "authenticates no one"), it mounts no OAuth
        // login route, and an OAuth config there would configure nothing.
        if oauth.is_empty() && !dev_insecure && !matches!(cli.role, Role::Workspace) {
            return Err(ConfigError::NoAuthenticator);
        }

        let step_timeout_secs = match env("SCARAB_STEP_TIMEOUT_SECS").filter(|v| !v.is_empty()) {
            Some(v) => v
                .parse::<u32>()
                .ok()
                // Same ceiling pipeline validation puts on a per-step
                // `timeout:` (ticket 16a7768 item 3): this default feeds the
                // SAME token-expiry math (`workspace_token::expiry_for`) for
                // steps that declare no timeout, and a default past 23h would
                // silently expire every such step's drain credential.
                .filter(|s| (1..=scarab_pipeline::MAX_STEP_TIMEOUT_SECS).contains(s))
                .ok_or(ConfigError::InvalidStepTimeout)?,
            None => 3_600,
        };

        let unschedulable_grace_secs =
            match env("SCARAB_UNSCHEDULABLE_GRACE_SECS").filter(|v| !v.trim().is_empty()) {
                Some(v) => v
                    .trim()
                    .parse::<u32>()
                    .ok()
                    .filter(|s| *s <= scarab_engine::scheduler::PROVISIONING_DEADLINE_SECS)
                    .ok_or(ConfigError::InvalidUnschedulableGrace(v))?,
                None => scarab_executor_k8s::DEFAULT_UNSCHEDULABLE_GRACE_SECS,
            };

        let driver_stall_cutoff_secs =
            match env("SCARAB_DRIVER_STALL_CUTOFF_SECS").filter(|v| !v.trim().is_empty()) {
                Some(v) => v
                    .trim()
                    .parse::<u64>()
                    .ok()
                    .filter(|s| (MIN_STALL_CUTOFF_SECS..=MAX_DRIVER_LIMIT_SECS).contains(s))
                    .ok_or(ConfigError::InvalidDriverStallCutoff(v))?,
                None => STALL_CUTOFF.as_secs(),
            };
        let min_stalled_after = driver_stall_cutoff_secs + MIN_STALLED_AFTER_MARGIN_SECS;
        let driver_stalled_after_secs =
            match env("SCARAB_DRIVER_STALLED_AFTER_SECS").filter(|v| !v.trim().is_empty()) {
                Some(v) => v
                    .trim()
                    .parse::<u64>()
                    .ok()
                    .filter(|s| (min_stalled_after..=MAX_DRIVER_LIMIT_SECS).contains(s))
                    .ok_or(ConfigError::InvalidDriverStalledAfter(
                        v,
                        min_stalled_after,
                        driver_stall_cutoff_secs,
                    ))?,
                // A raised cutoff raises the default with it.
                None => STALLED_AFTER.as_secs().max(min_stalled_after),
            };

        let log_automata_budget_mib =
            match env("SCARAB_LOG_AUTOMATA_BUDGET_MIB").filter(|v| !v.trim().is_empty()) {
                Some(v) => v
                    .trim()
                    .parse::<u64>()
                    .ok()
                    .filter(|m| (16..=65536).contains(m))
                    .ok_or(ConfigError::InvalidLogAutomataBudget(v))?,
                None => (AUTOMATA_BUDGET_BYTES / (1024 * 1024)) as u64,
            };
        let project_run_cap = match env("SCARAB_PROJECT_RUN_CAP").filter(|v| !v.trim().is_empty()) {
            Some(v) => match v.trim().parse::<u32>() {
                Ok(0) => None,
                Ok(n) => Some(n),
                Err(_) => return Err(ConfigError::InvalidProjectRunCap(v)),
            },
            None => None,
        };

        // ADR-0061 s2's CAS-leg parallelism. Read here, not in the adapter: an
        // ambient env read there could neither fail the boot nor be reported.
        let cas_concurrency =
            match env(scarab_storage_s3::CAS_CONCURRENCY_ENV).filter(|v| !v.trim().is_empty()) {
                Some(v) => v
                    .trim()
                    .parse::<usize>()
                    .ok()
                    .filter(|n| *n > 0)
                    .ok_or(ConfigError::InvalidCasConcurrency)?,
                None => scarab_storage_s3::DEFAULT_CAS_CONCURRENCY,
            };

        // Declarative connections (ADR-0060 part D). Parsed, validated AND
        // credential-resolved here: the whole point of the block is that a boot
        // either has working config-owned connections or refuses.
        let connections = connections_from_env(&env)?;

        // Workspace service (ADR-0061). Selected by its token secret, mirroring
        // the results-egress knob. `--role workspace` without one would serve
        // Workspace Snapshots to any unauthenticated caller, so that
        // combination refuses the boot rather than starting an open service.
        let workspace_url = env("SCARAB_WORKSPACE_URL")
            .filter(|v| !v.is_empty())
            .unwrap_or_else(|| "http://scarab-workspace".into());
        let workspace = match env("SCARAB_WORKSPACE_TOKEN_SECRET").filter(|v| !v.is_empty()) {
            Some(secret) => Some(WorkspaceServiceConfig {
                token_secret: secret.into_bytes(),
                url: workspace_url,
                data_dir: env("SCARAB_WORKSPACE_DATA_DIR")
                    .filter(|v| !v.is_empty())
                    // Dev default beside the object dir; the chart sets
                    // /var/lib/scarab/cas on the PV.
                    .unwrap_or_else(|| "./.scarab/workspace-cas".into()),
                fetcher_image: env("SCARAB_WSFETCH_IMAGE")
                    .filter(|v| !v.is_empty())
                    .unwrap_or_else(|| scarab_executor_k8s::DEFAULT_WSFETCH_IMAGE.to_string()),
                warm_budget_bytes: match env("SCARAB_WORKSPACE_WARM_BUDGET_BYTES")
                    .filter(|v| !v.is_empty())
                {
                    Some(raw) => Some(
                        raw.trim()
                            .parse::<u64>()
                            .map_err(|_| ConfigError::InvalidWorkspaceWarmBudget(raw.clone()))?,
                    ),
                    None => None,
                },
                // Helper container resources (ticket 16a7768 item 1),
                // requests==limits on both wsfetch containers when set. Unset
                // (or `0`), the executor applies its defaults (git-bug
                // e8b5967: 50m CPU request, 64 MiB request, 4096 MiB limit)
                // and sets no derived budget env; the wsfetch binary's own
                // 256 MiB transfer budget applies.
                helper_cpu_millis: helper_axis(env("SCARAB_WSFETCH_CPU_MILLIS"), None).map_err(
                    |raw| ConfigError::InvalidWsfetchResource("SCARAB_WSFETCH_CPU_MILLIS", raw),
                )?,
                helper_memory_mib: helper_axis(env("SCARAB_WSFETCH_MEMORY_MIB"), None).map_err(
                    |raw| ConfigError::InvalidWsfetchResource("SCARAB_WSFETCH_MEMORY_MIB", raw),
                )?,
                // Blob-read authorization (ticket 52ef3aa). Unset/blank = the
                // rollout default (`log`); garbage refuses the boot rather
                // than silently running a *less* enforcing mode than asked.
                blob_authz: match env("SCARAB_DEPOT_BLOB_AUTHZ")
                    .map(|v| v.trim().to_string())
                    .filter(|v| !v.is_empty())
                {
                    None => BlobAuthzMode::Log,
                    Some(raw) => {
                        BlobAuthzMode::parse(&raw).ok_or(ConfigError::InvalidBlobAuthzMode(raw))?
                    }
                },
                cache_home: cache_home_from_env(&env)?,
            }),
            None if matches!(cli.role, Role::Workspace) => {
                return Err(ConfigError::MissingWorkspaceTokenSecret)
            }
            None => None,
        };

        let results_egress = env("SCARAB_RESULTS_TOKEN_SECRET").map(|secret| ResultsEgressConfig {
            token_secret: secret.into_bytes(),
            api_url: env("SCARAB_RESULTS_API_URL").unwrap_or_else(|| "http://scarab-server".into()),
            sidecar_image: env("SCARAB_SIDECAR_IMAGE")
                .filter(|v| !v.is_empty())
                .unwrap_or_else(|| "ghcr.io/thulasi-ram/scarab-results-sidecar:edge".into()),
        });

        // Hoisted: the pack-retention default and floor below need the value.
        let retention_workspace_days =
            match env("SCARAB_RETENTION_WORKSPACE_DAYS").filter(|v| !v.is_empty()) {
                Some(v) => v
                    .parse::<u32>()
                    .ok()
                    .filter(|d| *d > 0)
                    .ok_or(ConfigError::InvalidRetention)?,
                None => 14,
            };

        let plugins = PluginsConfig::resolve(&env, dev_insecure, &cli.addr, &cli.namespace)?;

        let public_url = env("SCARAB_PUBLIC_URL")
            .filter(|v| !v.is_empty())
            .unwrap_or_else(|| "http://localhost:8080".into());
        let ui_url = resolve_ui_url(env("SCARAB_UI_URL"), &public_url)?;
        // Step-up (ADR-0073 §8): enforce unless the dev escape hatch says
        // otherwise; a typo or an `off` refuses the boot.
        let step_up = StepUpMode::resolve(env("SCARAB_STEP_UP").as_deref(), dev_insecure)?;
        // Passkeys are bound to the UI URL's origin: with login wired, an
        // origin browsers will not run WebAuthn on would make every crown
        // jewel unconfirmable.
        if step_up == StepUpMode::Enforce
            && !oauth.is_empty()
            && !matches!(cli.role, Role::Workspace)
            && !step_up_public_url_ok(&ui_url)
        {
            return Err(ConfigError::StepUpNeedsHttpsUiUrl(ui_url));
        }

        Ok(Config {
            role: cli.role,
            addr: cli.addr.clone(),
            database_url,
            namespace: cli.namespace.clone(),
            executor: cli.executor,
            store,
            results_egress,
            workspace,
            github_webhook_secret: env("SCARAB_GITHUB_WEBHOOK_SECRET").map(String::into_bytes),
            forgejo_webhook_secret: env("SCARAB_FORGEJO_WEBHOOK_SECRET").map(String::into_bytes),
            gate_token_secret: env("SCARAB_GATE_TOKEN_SECRET").map(String::into_bytes),
            oidc,
            master_keys,
            master_key_warnings,
            dev_insecure,
            step_timeout_secs,
            unschedulable_grace_secs,
            driver_stall_cutoff_secs,
            driver_stalled_after_secs,
            log_automata_budget_mib,
            project_run_cap,
            public_url,
            ui_url,
            github_app_id: env("SCARAB_GITHUB_APP_ID").filter(|v| !v.is_empty()),
            github_app_pem: env("SCARAB_GITHUB_APP_PEM").filter(|v| !v.is_empty()),
            github_app_pem_file: env("SCARAB_GITHUB_APP_PEM_FILE").filter(|v| !v.is_empty()),
            clone_image_ignored: env("SCARAB_CLONE_IMAGE").is_some_and(|v| !v.is_empty()),
            placement_config_file: env("SCARAB_PLACEMENT_CONFIG_FILE").filter(|v| !v.is_empty()),
            oauth,
            retention_log_days: match env("SCARAB_RETENTION_LOG_DAYS").filter(|v| !v.is_empty()) {
                Some(v) => v
                    .parse::<u32>()
                    .ok()
                    .filter(|d| *d > 0)
                    .ok_or(ConfigError::InvalidRetention)?,
                None => 30,
            },
            retention_artifact_days: match env("SCARAB_RETENTION_ARTIFACT_DAYS")
                .filter(|v| !v.is_empty())
            {
                Some(v) => v
                    .parse::<u32>()
                    .ok()
                    .filter(|d| *d > 0)
                    .ok_or(ConfigError::InvalidRetention)?,
                None => 90,
            },
            retention_workspace_days,
            retention_pack_days: match env("SCARAB_RETENTION_PACK_DAYS").filter(|v| !v.is_empty()) {
                Some(v) => v
                    .parse::<u32>()
                    .ok()
                    .filter(|d| *d >= retention_workspace_days)
                    .ok_or(ConfigError::InvalidPackRetention(retention_workspace_days))?,
                // Packs back workspace snapshots: the workspace TTL is the
                // correct floor and the default.
                None => retention_workspace_days,
            },
            retention_step_pod_minutes: match env("SCARAB_RETENTION_STEP_POD_MINUTES")
                .filter(|v| !v.is_empty())
            {
                Some(v) => v
                    .parse::<u32>()
                    .ok()
                    .filter(|m| *m > 0)
                    .ok_or(ConfigError::InvalidStepPodRetention)?,
                None => DEFAULT_GRACE_MINUTES,
            },
            retention_webhook_delivery_days: match env("SCARAB_RETENTION_WEBHOOK_DELIVERY_DAYS")
                .filter(|v| !v.is_empty())
            {
                Some(v) => v
                    .parse::<u32>()
                    .ok()
                    .filter(|d| *d >= MIN_WEBHOOK_DELIVERY_RETENTION_DAYS)
                    .ok_or(ConfigError::InvalidWebhookDeliveryRetention)?,
                None => DEFAULT_WEBHOOK_DELIVERY_RETENTION_DAYS,
            },
            retention_config_file: env("SCARAB_RETENTION_CONFIG_FILE").filter(|v| !v.is_empty()),
            cas_concurrency,
            connections,
            plugins,
            step_up,
            oauth_server: OAuthServerConfig::resolve(&env)?,
        })
    }

    /// The loud boot warnings the dev escape hatch trades hard-fails for
    /// (ADR-0048): insecure is opt-in and screaming, never silent.
    pub fn boot_warnings(&self) -> Vec<String> {
        let mut warnings = self.master_key_warnings.clone();
        if !self.plugins.dev_tokens.is_empty() {
            warnings.push(format!(
                "⚠ DEV PLUGIN TOKENS — {} static broker token(s) stand in for TokenReview; \
                 anyone holding one reports as that installation (SCARAB_DEV_PLUGIN_TOKENS, \
                 dev only)",
                self.plugins.dev_tokens.len()
            ));
        }
        if self.plugins.dev_allow_tag {
            warnings.push(
                "⚠ PLUGIN TAG INSTALLS — plugins may be installed by TAG, so what \
                 was approved can change under the same name (SCARAB_DEV_PLUGIN_ALLOW_TAG, \
                 dev only)"
                    .to_string(),
            );
        }
        if self.dev_insecure && self.step_up == StepUpMode::Off {
            warnings.push(
                "⚠ STEP-UP OFF — crown-jewel operations need no passkey confirmation \
                 (SCARAB_DEV_INSECURE=1, dev only; SCARAB_STEP_UP=enforce opts back in)"
                    .to_string(),
            );
        }
        if self.step_up == StepUpMode::Enforce
            && self.oauth.is_empty()
            && !matches!(self.role, Role::Workspace)
        {
            warnings.push(
                "⚠ STEP-UP INACTIVE — SCARAB_STEP_UP=enforce but no login is configured, so \
                 there is no human to confirm anything (SCARAB_DEV_INSECURE=1, dev only)"
                    .to_string(),
            );
        }
        if self.dev_insecure {
            warnings.push(
                "⚠ AUTH DISABLED — no authenticator; ALL callers are treated as Owner \
                 (SCARAB_DEV_INSECURE=1, dev only)"
                    .to_string(),
            );
            if self.master_keys.is_none() {
                warnings.push(
                    "⚠ EPHEMERAL SECRET KEY — SCARAB_MASTER_KEY unset; secrets written this \
                     boot CANNOT be decrypted after a restart (SCARAB_DEV_INSECURE=1, dev only)"
                        .to_string(),
                );
            }
        }
        warnings
    }

    /// The startup report's step-up line (ADR-0073 §8).
    pub fn step_up_report(&self) -> String {
        match (self.role, self.step_up) {
            (Role::Workspace, _) => "step-up: n/a (workspace role)".to_string(),
            (_, StepUpMode::Off) => "step-up: OFF — SCARAB_DEV_INSECURE".to_string(),
            (_, StepUpMode::Enforce) if self.oauth.is_empty() => {
                "step-up: INACTIVE — SCARAB_STEP_UP=enforce but no login is configured \
                 (SCARAB_DEV_INSECURE)"
                    .to_string()
            }
            (_, StepUpMode::Enforce) => {
                match scarab_webauthn::RelyingParty::from_public_url(&self.ui_url, "Scarab") {
                    Ok(rp) => format!(
                        "step-up: enforced (ADR-0073; rpId={}, origin={})",
                        rp.rp_id(),
                        rp.origin()
                    ),
                    Err(e) => format!("step-up: enforced (ADR-0073; {e})"),
                }
            }
        }
    }

    /// The startup report (ADR-0048): one line per subsystem, enabled/disabled,
    /// logged on boot so the operational posture is legible on line one.
    /// Degraded states discovered while wiring (e.g. no cluster reachable) are
    /// logged by the composition root as they occur.
    pub fn startup_report(&self) -> Vec<String> {
        let store = match &self.store {
            StoreConfig::S3(s3) => {
                let creds = if s3.static_keys.is_some() {
                    "static"
                } else {
                    "ambient"
                };
                if s3.endpoint.is_empty() {
                    format!("s3 bucket={} region={} creds={creds}", s3.bucket, s3.region)
                } else {
                    format!(
                        "s3 bucket={} endpoint={} creds={creds}",
                        s3.bucket, s3.endpoint
                    )
                }
            }
            StoreConfig::LocalDir(dir) => format!("local dir={dir}"),
        };
        let on_off = |enabled: bool| if enabled { "enabled" } else { "disabled" };
        vec![
            format!("role: {:?}", self.role),
            format!("addr: {}", self.addr),
            match self.role {
                Role::Workspace => format!(
                    "database: {} (connects, never migrates — ADR-0067 part 2)",
                    redact_url(&self.database_url)
                ),
                _ => format!(
                    "database: {} (mandatory, ADR-0048)",
                    redact_url(&self.database_url)
                ),
            },
            format!("object store: {store}"),
            format!(
                "cas leg concurrency: {} in-flight round-trips{} (ADR-0061 s2; \
                 peak memory ≈ concurrency × largest blob)",
                self.cas_concurrency,
                if self.cas_concurrency == scarab_storage_s3::DEFAULT_CAS_CONCURRENCY {
                    " (default)"
                } else {
                    " (SCARAB_CAS_CONCURRENCY)"
                },
            ),
            format!(
                "executor: {:?} (namespace={}, driver {})",
                self.executor,
                self.namespace,
                if self.role.runs_driver() {
                    "on"
                } else {
                    "off — role does not drive"
                },
            ),
            format!(
                "step timeout default: {}s (ADR-0047; per-step `timeout:` overrides)",
                self.step_timeout_secs,
            ),
            format!(
                "unschedulable grace: {}s (a k8s step Pod waits this long for a node)",
                self.unschedulable_grace_secs,
            ),
            format!(
                "driver limits: a cycle with no progress for {}s is cut off; /livez fails \
                 after {}s",
                self.driver_stall_cutoff_secs, self.driver_stalled_after_secs,
            ),
            format!(
                "log redaction tables: at most {} MiB built at once",
                self.log_automata_budget_mib
            ),
            format!("public url: {} (run deep-links, ADR-0046)", self.public_url),
            if self.ui_url == self.public_url.trim_end_matches('/') {
                "ui url: the public url (login callback, passkeys, confirmation links)".to_string()
            } else {
                format!(
                    "ui url: {} (login callback, passkeys, confirmation links)",
                    self.ui_url
                )
            },
            self.step_up_report(),
            if self.clone_image_ignored {
                "SCARAB_CLONE_IMAGE is set and not read: checkouts run the image \
                 `lib:scarab-ci::source::clone` pins; to use a mirror, install a library version \
                 that pins the mirror's image (ADR-0076 §9)"
                    .to_string()
            } else {
                "checkout: `lib:scarab-ci::source::clone` (ADR-0076 §9)".to_string()
            },
            format!(
                "forge: registry-routed; github auth {} (ADR-0046)",
                match &self.github_app_id {
                    Some(id) => format!("App mode (app id {id})"),
                    None => "token mode (dev; set SCARAB_GITHUB_APP_ID for App auth)".into(),
                },
            ),
            format!(
                "secrets store: enabled (envelope encryption, ADR-0014; KEK {})",
                match &self.master_keys {
                    Some(keys) => {
                        let fps: Vec<String> =
                            keys.iter().map(scarab_secrets_postgres::fingerprint).collect();
                        format!(
                            "active={} decrypt-only=[{}] (rotation, f37463a)",
                            fps[0],
                            fps[1..].join(", "),
                        )
                    }
                    None => "EPHEMERAL".to_string(),
                },
            ),
            format!(
                "auth: {}",
                match (self.oauth.as_slice(), self.dev_insecure) {
                    ([], true) =>
                        "DISABLED — SCARAB_DEV_INSECURE (all callers are Owner)".to_string(),
                    ([], false) => "enabled".to_string(),
                    (providers, _) => format!(
                        "OAuth/OIDC login enabled — {} ({} owner(s), ADR-0049/0069)",
                        providers
                            .iter()
                            .map(|o| format!("{}={}", o.provider_id, o.authorize_url))
                            .collect::<Vec<_>>()
                            .join(", "),
                        providers[0].owners.len(),
                    ),
                },
            ),
            format!(
                "results egress: {} (ADR-0042)",
                on_off(self.results_egress.is_some())
            ),
            match (&self.workspace, self.role) {
                (Some(ws), Role::Workspace) => format!(
                    "workspace service: SERVING (ADR-0061; warm tier {}, cold = object store above)",
                    ws.data_dir,
                ),
                (Some(ws), _) => format!("workspace service: client at {} (ADR-0061)", ws.url),
                (None, _) => "workspace service: disabled (ADR-0061)".to_string(),
            },
            format!(
                "github webhook: {}",
                on_off(self.github_webhook_secret.is_some())
            ),
            format!(
                "forgejo webhook: {}",
                on_off(self.forgejo_webhook_secret.is_some())
            ),
            format!(
                "gate release tokens: {}",
                on_off(self.gate_token_secret.is_some())
            ),
            match &self.oidc {
                Some(o) => format!(
                    "oidc issuer: {} (signing key: {}; token max ttl: {}s; further public keys: {})",
                    o.issuer_url,
                    o.signing_key_file,
                    o.token_max_ttl_secs,
                    o.public_keys_pem
                        .as_deref()
                        .map_or(0, |pem| pem.matches("-----BEGIN ").count()),
                ),
                None => "oidc issuer: disabled".to_string(),
            },
            if self.plugins.enabled {
                format!(
                    "plugins: ON (ADR-0072) — broker {}, namespace {}; \
                     token verification: {}; installs: {}; pod placement: {}",
                    if self.role.serves_broker() {
                        format!("on {}", self.plugins.broker_addr)
                    } else {
                        "not served by this role (api/converged only)".to_string()
                    },
                    self.plugins.namespace,
                    if self.plugins.dev_tokens.is_empty() {
                        format!(
                            "TokenReview once a cluster is reachable (else every broker call \
                             is refused); broker peer {}",
                            self.plugins.broker_peer.as_deref().unwrap_or(
                                "UNSET — the runtime refuses its namespace and no plugin runs"
                            )
                        )
                    } else {
                        format!(
                            "DEV static tokens for {} installation(s)",
                            self.plugins.dev_tokens.len()
                        )
                    },
                    if self.plugins.dev_allow_tag {
                        "reviewed manifest, digest or DEV tag"
                    } else {
                        "reviewed manifest, digest-pinned only"
                    },
                    {
                        let p = &self.plugins.placement;
                        if p.tolerations.is_empty() && p.node_selector.is_empty() {
                            "none (SCARAB_PLUGIN_PLACEMENT)".to_string()
                        } else {
                            format!(
                                "{} toleration(s), nodeSelector {{{}}}",
                                p.tolerations.len(),
                                p.node_selector
                                    .iter()
                                    .map(|(k, v)| format!("{k}={v}"))
                                    .collect::<Vec<_>>()
                                    .join(", ")
                            )
                        }
                    },
                )
            } else {
                "plugins: off (SCARAB_PLUGINS; the registry and kill switch still work)"
                    .to_string()
            },
        ]
        .into_iter()
        // Declarative connections (ADR-0060 part D): the report names each one
        // and where its credential comes from — never the material — so
        // "which connections does config own?" is answerable from line one.
        .chain(std::iter::once(format!(
            "config-owned connections: {} (ADR-0060 part D; authoritative, read-only in the UI)",
            if self.connections.is_empty() {
                "none".to_string()
            } else {
                self.connections.len().to_string()
            },
        )))
        .chain(self.connections.iter().map(|c| {
            format!(
                "  connection {}: {} {} (credential: {}) → {} repo(s)",
                c.id,
                c.kind.as_str(),
                c.base_url,
                c.credential_source,
                c.repos.len(),
            )
        }))
        .collect()
    }
}

/// Read, parse, validate and credential-resolve the declarative `connections:`
/// block (ADR-0060 part D).
///
/// Inline `SCARAB_CONNECTIONS` wins over `SCARAB_CONNECTIONS_FILE`, mirroring
/// `SCARAB_GITHUB_APP_PEM` vs `..._FILE` — the precedent this generalizes.
/// Every failure mode is a boot refusal (ADR-0048): an unreadable file, a parse
/// error, an unknown field, an invalid entry, or credential material the
/// deployment promised (`env:`/`file:`) but did not deliver.
///
/// Public with an injectable environment so the block can be exercised end-to-end
/// (YAML → specs → registry → API) without mutating the process environment.
pub fn connections_from_env(
    env: &impl Fn(&str) -> Option<String>,
) -> Result<Vec<ConnectionSpec>, ConfigError> {
    let (raw, source) = match env("SCARAB_CONNECTIONS").filter(|v| !v.trim().is_empty()) {
        Some(inline) => (inline, "SCARAB_CONNECTIONS".to_string()),
        None => match env("SCARAB_CONNECTIONS_FILE").filter(|v| !v.is_empty()) {
            Some(path) => {
                let raw = std::fs::read_to_string(&path).map_err(|e| {
                    ConfigError::InvalidConnections(format!(
                        "cannot read SCARAB_CONNECTIONS_FILE {path}: {e}"
                    ))
                })?;
                (raw, format!("SCARAB_CONNECTIONS_FILE {path}"))
            }
            None => return Ok(Vec::new()),
        },
    };

    // YAML is a superset of JSON, so one parser accepts both shapes.
    let doc: RawConnectionsDoc = serde_yaml::from_str(&raw)
        .map_err(|e| ConfigError::InvalidConnections(format!("{source}: {e}")))?;

    let mut out: Vec<ConnectionSpec> = Vec::with_capacity(doc.connections.len());
    for raw_conn in doc.connections {
        let app_mode = env("SCARAB_GITHUB_APP_ID").is_some_and(|v| !v.is_empty());
        let spec = resolve_connection(raw_conn, env, app_mode)
            .map_err(|e| ConfigError::InvalidConnections(format!("{source}: {e}")))?;
        // Duplicate ids would race each other into the same row on every boot,
        // with the last one silently winning.
        if out.iter().any(|s| s.id == spec.id) {
            return Err(ConfigError::InvalidConnections(format!(
                "{source}: connection id `{}` is declared twice",
                spec.id
            )));
        }
        out.push(spec);
    }
    Ok(out)
}

/// Validate one raw entry into a fully-resolved [`ConnectionSpec`]. Errors are
/// plain messages; the caller prefixes the source.
fn resolve_connection(
    raw: RawConnection,
    env: &impl Fn(&str) -> Option<String>,
    github_app_mode: bool,
) -> Result<ConnectionSpec, String> {
    let id = raw.id.trim().to_string();
    if id.is_empty() {
        return Err("a connection needs a non-empty `id`".into());
    }
    // The id is a durable primary key that also appears in URLs and log fields.
    if id.chars().any(|c| c.is_whitespace()) {
        return Err(format!("connection id `{id}` must not contain whitespace"));
    }
    let kind = scarab_forge::ForgeKind::from_str_token(raw.kind.trim()).ok_or_else(|| {
        format!(
            "connection `{id}`: unknown kind `{}` — want `github` or `forgejo` \
             (a kind selects the adapter crate, ADR-0046)",
            raw.kind
        )
    })?;
    let base_url = raw.base_url.trim().trim_end_matches('/').to_string();
    if !(base_url.starts_with("http://") || base_url.starts_with("https://")) {
        return Err(format!(
            "connection `{id}`: base_url `{base_url}` must be an absolute http(s) URL"
        ));
    }

    // Exactly one credential source. Zero means the connection can never
    // authenticate; more than one reintroduces a precedence question.
    let declared: Vec<&str> = [
        raw.credential.env.as_ref().map(|_| "env"),
        raw.credential.file.as_ref().map(|_| "file"),
        raw.credential.secret_ref.as_ref().map(|_| "secret_ref"),
    ]
    .into_iter()
    .flatten()
    .collect();
    if declared.len() != 1 {
        return Err(format!(
            "connection `{id}`: credential must declare exactly one of \
             `env` / `file` / `secret_ref` (found {})",
            if declared.is_empty() {
                "none".to_string()
            } else {
                declared.join(" + ")
            }
        ));
    }

    let (credential_ref, credential_material, credential_source) = match (
        raw.credential.env,
        raw.credential.file,
        raw.credential.secret_ref,
    ) {
        // env-override: the deployment supplies the material directly. An empty
        // or absent var is a broken promise, so it refuses the boot rather than
        // authenticating with "" at first use.
        (Some(var), _, _) => {
            let var = var.trim().to_string();
            let material = env(&var).filter(|v| !v.trim().is_empty()).ok_or_else(|| {
                format!(
                    "connection `{id}`: credential env var `{var}` is not set (or empty). \
                     The config promises this connection's credential comes from the \
                     environment; booting without it would fail at the first webhook."
                )
            })?;
            (
                id.clone(),
                Some(Redacted::new(material)),
                format!("env {var}"),
            )
        }
        // file-override: same contract, mounted-file shape (external-secrets /
        // sealed-secrets / SOPS), mirroring SCARAB_GITHUB_APP_PEM_FILE.
        (None, Some(path), _) => {
            let path = path.trim().to_string();
            let material = std::fs::read_to_string(&path).map_err(|e| {
                format!("connection `{id}`: cannot read credential file {path}: {e}")
            })?;
            if material.trim().is_empty() {
                return Err(format!(
                    "connection `{id}`: credential file {path} is empty"
                ));
            }
            (
                id.clone(),
                Some(Redacted::new(material)),
                format!("file {path}"),
            )
        }
        // No override: a `SecretProvider` handle, resolved at use-time exactly
        // as a DB-owned connection's is. Deliberately NOT a boot failure when
        // absent — the running server is the only way to PUT it, so refusing
        // here would deadlock a fresh database. The startup audit reports it
        // DEGRADED instead.
        (None, None, Some(secret_ref)) => {
            let secret_ref = secret_ref.trim().to_string();
            if secret_ref.is_empty() {
                return Err(format!("connection `{id}`: credential secret_ref is empty"));
            }
            let source = format!("secret {secret_ref}");
            (secret_ref, None, source)
        }
        (None, None, None) => unreachable!("guarded by the exactly-one check above"),
    };

    let mut repos = Vec::with_capacity(raw.repos.len());
    for entry in &raw.repos {
        let entry = entry.trim();
        let (owner, name) = entry.split_once('/').ok_or_else(|| {
            format!("connection `{id}`: repo `{entry}` must be written `owner/name`")
        })?;
        if owner.is_empty() || name.is_empty() || name.contains('/') {
            return Err(format!(
                "connection `{id}`: repo `{entry}` must be written `owner/name`"
            ));
        }
        repos.push(scarab_forge::RepoRef {
            owner: owner.to_string(),
            name: name.to_string(),
        });
    }

    // The Org it serves: declared, or the one owner of its repos. A repo of
    // another owner would bind outside that Org (git-bug 19b0a45).
    let org = match raw.org.as_deref().map(str::trim) {
        Some("") => return Err(format!("connection `{id}`: `org` is empty")),
        Some(org) => org.to_string(),
        None => {
            let owners: std::collections::BTreeSet<&str> =
                repos.iter().map(|r| r.owner.as_str()).collect();
            match owners.len() {
                1 => owners.into_iter().next().unwrap_or_default().to_string(),
                0 => {
                    return Err(format!(
                        "connection `{id}`: set `org`, the org this connection serves \
                         (it declares no repos to take it from)"
                    ))
                }
                _ => {
                    return Err(format!(
                        "connection `{id}`: its repos have several owners ({}); a connection \
                         serves one org, so split it or set `org`",
                        owners.into_iter().collect::<Vec<_>>().join(", ")
                    ))
                }
            }
        }
    };
    // The API's rule for an org name, so config cannot make an Org the API
    // would refuse.
    if let Some(problem) = crate::base::orgs::org_name_problem(&org) {
        return Err(format!("connection `{id}`: {problem}"));
    }
    if let Some(other) = repos.iter().find(|r| r.owner != org) {
        return Err(format!(
            "connection `{id}` serves org `{org}`, but repo `{}/{}` is owned by `{}`; every \
             repo of a connection is owned by its org",
            other.owner, other.name, other.owner
        ));
    }

    // The installation it is (git-bug 19b0a45). Unpinned, an App-mode
    // GitHub connection would list every installation's repositories, other
    // accounts' included, so App mode needs one.
    let named = scarab_forge::installation_id_of(&id);
    let installation_id = match (kind, raw.installation_id, named) {
        (scarab_forge::ForgeKind::GitHub, Some(declared), Some(named)) if declared != named => {
            return Err(format!(
                "connection `{id}`: `installation_id: {declared}` is not the installation \
                 its id names ({named})"
            ))
        }
        (scarab_forge::ForgeKind::GitHub, declared, named) => declared.or(named),
        (_, Some(_), _) => {
            return Err(format!(
                "connection `{id}`: `installation_id` is for `kind: github` connections only"
            ))
        }
        (_, None, _) => None,
    };
    if github_app_mode && kind == scarab_forge::ForgeKind::GitHub && installation_id.is_none() {
        return Err(format!(
            "connection `{id}`: set `installation_id`, the GitHub App installation this \
             connection is (SCARAB_GITHUB_APP_ID is set, so GitHub connections use the App). \
             Without it the connection would list every installation's repositories"
        ));
    }

    Ok(ConnectionSpec {
        id,
        kind,
        base_url,
        credential_ref,
        credential_material,
        credential_source,
        repos,
        org,
        installation_id,
    })
}

/// Redact the password in a connection URL for logging
/// (`postgres://user:***@host/db`).
/// A login provider id (ADR-0069): `[a-z0-9-]+`, and never `plugin`: a
/// provider mints Principal ids `<provider>:<login>`, and `plugin:<name>` is
/// a PluginPrincipal's (ADR-0072 §3) — a provider by that id could mint a
/// human id indistinguishable from an installation's.
fn is_provider_id(id: &str) -> bool {
    id != "plugin"
        && !id.is_empty()
        && id
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
}

fn redact_url(url: &str) -> String {
    let Some((scheme, rest)) = url.split_once("://") else {
        return url.to_string();
    };
    let Some((userinfo, host)) = rest.split_once('@') else {
        return url.to_string();
    };
    match userinfo.split_once(':') {
        Some((user, _pw)) => format!("{scheme}://{user}:***@{host}"),
        None => url.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// ADR-0083 §8: webhook deliveries are kept 30 days by default; 7 is the
    /// floor and is accepted; 6 refuses to start, naming the floor.
    #[test]
    fn webhook_delivery_retention_defaults_to_30_and_refuses_under_7() {
        let url = Some("postgres://localhost/scarab");
        let c = Config::resolve_from(&cli(url), dev_env(&[])).unwrap();
        assert_eq!(c.retention_webhook_delivery_days, 30);
        let c = Config::resolve_from(
            &cli(url),
            dev_env(&[("SCARAB_RETENTION_WEBHOOK_DELIVERY_DAYS", "7")]),
        )
        .unwrap();
        assert_eq!(c.retention_webhook_delivery_days, 7);
        for bad in ["6", "0", "seven"] {
            let err = Config::resolve_from(
                &cli(url),
                dev_env(match bad {
                    "6" => &[("SCARAB_RETENTION_WEBHOOK_DELIVERY_DAYS", "6")],
                    "0" => &[("SCARAB_RETENTION_WEBHOOK_DELIVERY_DAYS", "0")],
                    _ => &[("SCARAB_RETENTION_WEBHOOK_DELIVERY_DAYS", "seven")],
                }),
            )
            .unwrap_err();
            assert!(
                matches!(err, ConfigError::InvalidWebhookDeliveryRetention),
                "{bad}: {err}"
            );
            assert!(err.to_string().contains("at least 7"), "{err}");
        }
    }

    fn cli(database_url: Option<&str>) -> Cli {
        Cli {
            role: Role::Converged,
            dry_run: false,
            serve: false,
            addr: "0.0.0.0:8080".into(),
            database_url: database_url.map(String::from),
            object_dir: Some("./.scarab/objects".into()),
            namespace: "scarab".into(),
            executor: ExecutorKind::K8s,
            emit_openapi: None,
            command: None,
        }
    }

    fn no_env(_: &str) -> Option<String> {
        None
    }

    /// A valid base64 32-byte master key for tests.
    fn key_b64() -> String {
        base64::engine::general_purpose::STANDARD.encode([7u8; 32])
    }

    /// Env with the security knobs satisfied (master key set, dev flag off →
    /// still refuses on auth until ADR-0049; use `dev_env` to boot).
    fn dev_env(extra: &'static [(&'static str, &'static str)]) -> impl Fn(&str) -> Option<String> {
        move |k: &str| {
            if k == "SCARAB_DEV_INSECURE" {
                return Some("1".to_string());
            }
            extra
                .iter()
                .find(|(key, _)| *key == k)
                .map(|(_, v)| v.to_string())
        }
    }

    /// git-bug afa9f07: the driver limits default to 60s/90s, follow a
    /// raised cutoff, and refuse values that would cut working cycles or
    /// restart a cycle that was just cut off.
    #[test]
    fn driver_limits_default_and_refuse_unsafe_values() {
        let url = Some("postgres://localhost/scarab");
        let c = Config::resolve_from(&cli(url), dev_env(&[])).unwrap();
        assert_eq!(
            (c.driver_stall_cutoff_secs, c.driver_stalled_after_secs),
            (60, 90)
        );
        let c = Config::resolve_from(
            &cli(url),
            dev_env(&[("SCARAB_DRIVER_STALL_CUTOFF_SECS", "120")]),
        )
        .unwrap();
        assert_eq!(
            (c.driver_stall_cutoff_secs, c.driver_stalled_after_secs),
            (120, 150)
        );
        let c = Config::resolve_from(
            &cli(url),
            dev_env(&[
                ("SCARAB_DRIVER_STALL_CUTOFF_SECS", "30"),
                ("SCARAB_DRIVER_STALLED_AFTER_SECS", "600"),
            ]),
        )
        .unwrap();
        assert_eq!(
            (c.driver_stall_cutoff_secs, c.driver_stalled_after_secs),
            (30, 600)
        );

        for bad in ["29", "0", "3601", "soon"] {
            let env: &'static [(&str, &str)] =
                Box::leak(Box::new([("SCARAB_DRIVER_STALL_CUTOFF_SECS", bad)]));
            let err = Config::resolve_from(&cli(url), dev_env(env)).unwrap_err();
            assert_eq!(err, ConfigError::InvalidDriverStallCutoff(bad.into()));
        }
        let err = Config::resolve_from(
            &cli(url),
            dev_env(&[("SCARAB_DRIVER_STALLED_AFTER_SECS", "89")]),
        )
        .unwrap_err();
        assert_eq!(
            err,
            ConfigError::InvalidDriverStalledAfter("89".into(), 90, 60)
        );
        assert!(err.to_string().contains("at least 30 more"), "{err}");
    }

    /// `SCARAB_LOG_AUTOMATA_BUDGET_MIB`: default 128, a set value, and the
    /// bounds. Kills: the setting ignored; no lower bound.
    #[test]
    fn the_log_automata_budget_is_a_setting() {
        let url = Some("postgres://localhost/scarab");
        let c = Config::resolve_from(&cli(url), dev_env(&[])).unwrap();
        assert_eq!(c.log_automata_budget_mib, 128);
        let c = Config::resolve_from(
            &cli(url),
            dev_env(&[("SCARAB_LOG_AUTOMATA_BUDGET_MIB", "2048")]),
        )
        .unwrap();
        assert_eq!(c.log_automata_budget_mib, 2048);
        for bad in ["15", "0", "65537", "lots"] {
            let env: &'static [(&str, &str)] =
                Box::leak(Box::new([("SCARAB_LOG_AUTOMATA_BUDGET_MIB", bad)]));
            let err = Config::resolve_from(&cli(url), dev_env(env)).unwrap_err();
            assert_eq!(err, ConfigError::InvalidLogAutomataBudget(bad.into()));
        }
    }

    #[test]
    fn missing_database_url_refuses_to_boot() {
        let err = Config::resolve_from(&cli(None), no_env).unwrap_err();
        assert_eq!(err, ConfigError::MissingDatabaseUrl);
        // The operator-facing message says what to fix and names the carve-out.
        let msg = err.to_string();
        assert!(msg.contains("SCARAB_DATABASE_URL"), "{msg}");
        assert!(msg.contains("--emit-openapi"), "{msg}");
    }

    #[test]
    fn empty_database_url_also_refuses() {
        let err = Config::resolve_from(&cli(Some("")), no_env).unwrap_err();
        assert_eq!(err, ConfigError::MissingDatabaseUrl);
    }

    #[test]
    fn dev_insecure_does_not_relax_the_database_requirement() {
        let err = Config::resolve_from(&cli(None), dev_env(&[])).unwrap_err();
        assert_eq!(err, ConfigError::MissingDatabaseUrl);
    }

    /// ADR-0067 part 2: the workspace role now REQUIRES Postgres (it reads and
    /// writes the drain-record and write-ledger rows), while the KEK carve-out
    /// survives — the role still decrypts nothing. The env here deliberately
    /// does NOT set `SCARAB_DEV_INSECURE`, so a missing master key passing is
    /// the carve-out itself, not the dev escape hatch.
    #[test]
    fn the_workspace_role_requires_postgres_but_not_a_kek() {
        let mut no_db = cli(None);
        no_db.role = Role::Workspace;
        let ws_env =
            |k: &str| (k == "SCARAB_WORKSPACE_TOKEN_SECRET").then(|| "ws-secret".to_string());
        assert_eq!(
            Config::resolve_from(&no_db, ws_env).unwrap_err(),
            ConfigError::MissingDatabaseUrl,
            "ADR-0067 part 2: a Depot without Postgres is misconfigured"
        );

        let mut cli = cli(Some("postgres://scarab:pw@db/scarab"));
        cli.role = Role::Workspace;
        let config = Config::resolve_from(&cli, ws_env)
            .expect("the data-plane role needs Postgres but no KEK");
        assert_eq!(config.database_url, "postgres://scarab:pw@db/scarab");
        assert!(config.master_keys.is_none());
        assert_eq!(
            config.workspace.as_ref().map(|w| w.token_secret.clone()),
            Some(b"ws-secret".to_vec())
        );
        // And the report states the narrowed boundary out loud.
        assert!(config
            .startup_report()
            .iter()
            .any(|l| l.contains("never migrates")));
    }

    /// Every role requires Postgres — the workspace role included since
    /// ADR-0067 part 2. If `Api` ever passes without one, the ADR-0048
    /// "no API-only mode" rule has been quietly repealed.
    #[test]
    fn every_role_requires_postgres() {
        for role in [
            Role::Converged,
            Role::Api,
            Role::Scheduler,
            Role::Executor,
            Role::Webhook,
            Role::Workspace,
        ] {
            let mut cli = cli(None);
            cli.role = role;
            assert_eq!(
                Config::resolve_from(&cli, dev_env(&[])).unwrap_err(),
                ConfigError::MissingDatabaseUrl,
                "{role:?} must require Postgres"
            );
        }
    }

    /// A workspace service with no token secret would serve every step's inputs
    /// to anyone who can reach the port. That is not a dev convenience.
    #[test]
    fn the_workspace_role_refuses_to_boot_without_a_token_secret() {
        let mut cli = cli(Some("postgres://l/scarab"));
        cli.role = Role::Workspace;
        assert_eq!(
            Config::resolve_from(&cli, dev_env(&[])).unwrap_err(),
            ConfigError::MissingWorkspaceTokenSecret,
        );
    }

    /// The workspace token secret is NOT the results-egress secret: sharing one
    /// would turn a results-write credential into a content read+write
    /// credential and let the workspace service forge step results.
    #[test]
    fn the_workspace_and_results_secrets_are_separate_knobs() {
        let config = Config::resolve_from(
            &cli(Some("postgres://l/scarab")),
            dev_env(&[("SCARAB_RESULTS_TOKEN_SECRET", "results-secret")]),
        )
        .unwrap();
        assert!(config.results_egress.is_some());
        assert!(
            config.workspace.is_none(),
            "the results secret must not enable the workspace service"
        );
    }

    #[test]
    fn missing_master_key_refuses_without_the_dev_flag() {
        let err = Config::resolve_from(&cli(Some("postgres://l/scarab")), no_env).unwrap_err();
        assert_eq!(err, ConfigError::MissingMasterKey);
    }

    #[test]
    fn missing_master_key_boots_ephemeral_under_dev_insecure_with_loud_warnings() {
        let cfg = Config::resolve_from(&cli(Some("postgres://l/scarab")), dev_env(&[])).unwrap();
        assert!(cfg.master_keys.is_none());
        let warnings = cfg.boot_warnings().join("\n");
        assert!(warnings.contains("AUTH DISABLED"), "{warnings}");
        assert!(warnings.contains("EPHEMERAL SECRET KEY"), "{warnings}");
    }

    #[test]
    fn github_app_pem_env_and_file_populate_for_bootstrap_free_auth() {
        // enh 245a99c: the App PEM can be supplied at boot (inline or via a
        // mounted file), so a fresh DB / GitOps deploy needs no reseed PUT.
        let cfg = Config::resolve_from(
            &cli(Some("postgres://l/scarab")),
            dev_env(&[
                ("SCARAB_GITHUB_APP_ID", "12345"),
                (
                    "SCARAB_GITHUB_APP_PEM",
                    "-----BEGIN RSA PRIVATE KEY-----\nk\n-----END RSA PRIVATE KEY-----",
                ),
                ("SCARAB_GITHUB_APP_PEM_FILE", "/etc/scarab/app.pem"),
            ]),
        )
        .unwrap();
        assert_eq!(cfg.github_app_id.as_deref(), Some("12345"));
        assert!(cfg
            .github_app_pem
            .as_deref()
            .unwrap()
            .contains("BEGIN RSA PRIVATE KEY"));
        assert_eq!(
            cfg.github_app_pem_file.as_deref(),
            Some("/etc/scarab/app.pem")
        );
    }

    #[test]
    fn github_app_pem_is_absent_by_default() {
        let cfg = Config::resolve_from(&cli(Some("postgres://l/scarab")), dev_env(&[])).unwrap();
        assert!(cfg.github_app_pem.is_none());
        assert!(cfg.github_app_pem_file.is_none());
    }

    /// The wsfetch helper resource envs are unset by default (e140121 review
    /// fix on ticket 16a7768): unset, the config carries `None` and the
    /// executor applies its own defaults (git-bug e8b5967: requests, a 4096Mi
    /// memory limit, no CPU limit) and no derived budget env. A defaulted 512Mi
    /// limit was rejected because it could OOM-loop any workspace holding one
    /// file above it. The wsfetch binary's own 256 MiB transfer budget is
    /// client-side and unconditional. Setting the env applies that value;
    /// `0` is the same as unset; garbage refuses.
    #[test]
    fn wsfetch_helper_resources_are_unset_in_config_by_default() {
        let ws = |extra: &'static [(&'static str, &'static str)]| {
            let mut base = vec![("SCARAB_WORKSPACE_TOKEN_SECRET", "s3cret")];
            base.extend_from_slice(extra);
            let leaked: &'static [(&'static str, &'static str)] =
                Box::leak(base.into_boxed_slice());
            Config::resolve_from(&cli(Some("postgres://l/scarab")), dev_env(leaked))
                .unwrap()
                .workspace
                .unwrap()
        };
        let unset = ws(&[]);
        assert_eq!(
            unset.helper_memory_mib, None,
            "unset: the executor's default memory applies"
        );
        assert_eq!(
            unset.helper_cpu_millis, None,
            "unset: the executor's default cpu request applies"
        );

        let set = ws(&[
            ("SCARAB_WSFETCH_MEMORY_MIB", "512"),
            ("SCARAB_WSFETCH_CPU_MILLIS", "0"),
        ]);
        assert_eq!(set.helper_memory_mib, Some(512), "the operator's value");
        assert_eq!(set.helper_cpu_millis, None, "0 = explicitly unset");

        let err = Config::resolve_from(
            &cli(Some("postgres://l/scarab")),
            dev_env(&[
                ("SCARAB_WORKSPACE_TOKEN_SECRET", "s3cret"),
                ("SCARAB_WSFETCH_MEMORY_MIB", "lots"),
            ]),
        )
        .unwrap_err();
        assert!(
            err.to_string().contains("SCARAB_WSFETCH_MEMORY_MIB"),
            "{err}"
        );
    }

    /// The blob-authz rollout knob (ticket 52ef3aa): unset defaults to `log`
    /// (compute-but-never-refuse, the safe rollout mode), each spelled mode
    /// parses, and garbage refuses the boot — a typo must not silently run a
    /// LESS enforcing mode than the operator asked for.
    #[test]
    fn blob_authz_defaults_to_log_and_garbage_refuses() {
        let ws = |extra: &'static [(&'static str, &'static str)]| {
            let mut base = vec![("SCARAB_WORKSPACE_TOKEN_SECRET", "s3cret")];
            base.extend_from_slice(extra);
            let leaked: &'static [(&'static str, &'static str)] =
                Box::leak(base.into_boxed_slice());
            Config::resolve_from(&cli(Some("postgres://l/scarab")), dev_env(leaked))
                .unwrap()
                .workspace
                .unwrap()
        };
        assert_eq!(
            ws(&[]).blob_authz,
            BlobAuthzMode::Log,
            "the rollout default"
        );
        assert_eq!(
            ws(&[("SCARAB_DEPOT_BLOB_AUTHZ", "off")]).blob_authz,
            BlobAuthzMode::Off
        );
        assert_eq!(
            ws(&[("SCARAB_DEPOT_BLOB_AUTHZ", "enforce")]).blob_authz,
            BlobAuthzMode::Enforce
        );

        let err = Config::resolve_from(
            &cli(Some("postgres://l/scarab")),
            dev_env(&[
                ("SCARAB_WORKSPACE_TOKEN_SECRET", "s3cret"),
                ("SCARAB_DEPOT_BLOB_AUTHZ", "yes"),
            ]),
        )
        .unwrap_err();
        assert_eq!(err, ConfigError::InvalidBlobAuthzMode("yes".into()));
    }

    #[test]
    fn invalid_master_key_refuses_even_under_dev_insecure() {
        let env = |k: &str| match k {
            "SCARAB_DEV_INSECURE" => Some("1".to_string()),
            "SCARAB_MASTER_KEY" => Some("not-base64!!".to_string()),
            _ => None,
        };
        let err = Config::resolve_from(&cli(Some("postgres://l/scarab")), env).unwrap_err();
        assert_eq!(err, ConfigError::InvalidMasterKey);

        // Right length prefix but wrong byte count also refuses.
        let short = base64::engine::general_purpose::STANDARD.encode([1u8; 16]);
        let env = move |k: &str| match k {
            "SCARAB_DEV_INSECURE" => Some("1".to_string()),
            "SCARAB_MASTER_KEY" => Some(short.clone()),
            _ => None,
        };
        let err = Config::resolve_from(&cli(Some("postgres://l/scarab")), env).unwrap_err();
        assert_eq!(err, ConfigError::InvalidMasterKey);
    }

    // --- master-key rotation config (git-bug f37463a) -----------------------

    fn b64_key(byte: u8) -> String {
        base64::engine::general_purpose::STANDARD.encode([byte; 32])
    }

    fn fp(byte: u8) -> String {
        scarab_secrets_postgres::fingerprint(&[byte; 32])
    }

    /// Env: dev-insecure on, plus computed (owned) master-key vars.
    /// git-bug 12e2f6b: one replica (the default) or no template = no cache
    /// home; a template without `{ordinal}` or a garbled count refuses the
    /// boot rather than routing every Cache to one address.
    #[test]
    fn the_cache_home_needs_replicas_and_an_ordinal_template() {
        let t = "http://scarab-workspace-{ordinal}.ns.svc".to_string();
        let home = |pairs: Vec<(&'static str, String)>| cache_home_from_env(&key_env(pairs));
        assert_eq!(home(vec![]).unwrap(), None);
        assert_eq!(
            home(vec![("SCARAB_WORKSPACE_HOME_URL_TEMPLATE", t.clone())]).unwrap(),
            None
        );
        assert_eq!(
            home(vec![("SCARAB_WORKSPACE_REPLICAS", "3".into())]).unwrap(),
            None
        );
        let got = home(vec![
            ("SCARAB_WORKSPACE_REPLICAS", "3".into()),
            ("SCARAB_WORKSPACE_HOME_URL_TEMPLATE", t.clone()),
        ])
        .unwrap()
        .expect("three replicas and a template route caches");
        assert_eq!(got.replicas, 3);
        assert!(home(vec![
            ("SCARAB_WORKSPACE_REPLICAS", "3".into()),
            (
                "SCARAB_WORKSPACE_HOME_URL_TEMPLATE",
                "http://one.ns.svc".into()
            ),
        ])
        .is_err());
        assert!(home(vec![("SCARAB_WORKSPACE_REPLICAS", "two".into())]).is_err());
        assert!(home(vec![("SCARAB_WORKSPACE_REPLICAS", "0".into())]).is_err());
    }

    fn key_env(pairs: Vec<(&'static str, String)>) -> impl Fn(&str) -> Option<String> {
        move |k: &str| {
            if k == "SCARAB_DEV_INSECURE" {
                return Some("1".to_string());
            }
            pairs
                .iter()
                .find(|(key, _)| *key == k)
                .map(|(_, v)| v.clone())
        }
    }

    #[test]
    fn master_keys_list_parses_with_the_first_member_active() {
        let env = key_env(vec![(
            "SCARAB_MASTER_KEYS",
            format!("{}, {}", b64_key(2), b64_key(1)),
        )]);
        let cfg = Config::resolve_from(&cli(Some("postgres://l/scarab")), env).unwrap();
        assert_eq!(cfg.master_keys, Some(vec![[2u8; 32], [1u8; 32]]));
        assert!(cfg.master_key_warnings.is_empty());
        // The startup report names both fingerprints, active first.
        let report = cfg.startup_report().join("\n");
        assert!(
            report.contains(&format!("active={} decrypt-only=[{}]", fp(2), fp(1))),
            "{report}"
        );
    }

    #[test]
    fn master_keys_rejects_malformed_or_empty_members_even_under_dev_insecure() {
        for list in ["not-base64!!", &format!("{},", b64_key(1)), ",", " , "] {
            let env = key_env(vec![("SCARAB_MASTER_KEYS", list.to_string())]);
            let got = Config::resolve_from(&cli(Some("postgres://l/scarab")), env);
            // A fully-empty value is "unset" (dev boots ephemeral); a list
            // with a malformed/empty MEMBER refuses.
            if list.trim().is_empty() {
                continue;
            }
            assert_eq!(
                got.unwrap_err(),
                ConfigError::InvalidMasterKeys,
                "list={list:?}"
            );
        }
    }

    /// The active key listed again as a "decrypt-only" member is a duplicate:
    /// refused by fingerprint, so a fake in-progress rotation cannot boot.
    #[test]
    fn master_keys_rejects_duplicate_members_including_the_active_key_relisted() {
        let env = key_env(vec![(
            "SCARAB_MASTER_KEYS",
            format!("{},{},{}", b64_key(1), b64_key(2), b64_key(1)),
        )]);
        let err = Config::resolve_from(&cli(Some("postgres://l/scarab")), env).unwrap_err();
        assert_eq!(err, ConfigError::DuplicateMasterKey(fp(1)));
        let msg = err.to_string();
        assert!(msg.contains(&fp(1)), "{msg}");
        assert!(
            !msg.contains(&b64_key(1)),
            "no key material in errors: {msg}"
        );
    }

    /// Both vars, legacy names a NON-active member: the list is authoritative,
    /// boot proceeds with the list's first key as the writer, and the operator
    /// is told to drop the legacy var.
    #[test]
    fn legacy_var_naming_a_nonactive_member_boots_with_a_warning() {
        let env = key_env(vec![
            (
                "SCARAB_MASTER_KEYS",
                format!("{},{}", b64_key(2), b64_key(1)),
            ),
            ("SCARAB_MASTER_KEY", b64_key(1)),
        ]);
        let cfg = Config::resolve_from(&cli(Some("postgres://l/scarab")), env).unwrap();
        assert_eq!(cfg.master_keys, Some(vec![[2u8; 32], [1u8; 32]]));
        let warnings = cfg.boot_warnings().join("\n");
        assert!(warnings.contains("drop SCARAB_MASTER_KEY"), "{warnings}");
        assert!(warnings.contains(&fp(1)), "{warnings}");
        assert!(
            warnings.contains(&fp(2)),
            "names the actual writer: {warnings}"
        );
    }

    /// Both vars, legacy names the ACTIVE member: harmless redundancy, no warn.
    #[test]
    fn legacy_var_naming_the_active_member_is_silent() {
        let env = key_env(vec![
            (
                "SCARAB_MASTER_KEYS",
                format!("{},{}", b64_key(2), b64_key(1)),
            ),
            ("SCARAB_MASTER_KEY", b64_key(2)),
        ]);
        let cfg = Config::resolve_from(&cli(Some("postgres://l/scarab")), env).unwrap();
        assert_eq!(cfg.master_keys, Some(vec![[2u8; 32], [1u8; 32]]));
        assert!(cfg.master_key_warnings.is_empty());
    }

    /// Both vars, legacy key NOT a list member: true ambiguity — hard refusal
    /// naming BOTH fingerprints (and never key material).
    #[test]
    fn legacy_var_outside_the_list_refuses_naming_both_fingerprints() {
        let env = key_env(vec![
            (
                "SCARAB_MASTER_KEYS",
                format!("{},{}", b64_key(2), b64_key(1)),
            ),
            ("SCARAB_MASTER_KEY", b64_key(3)),
        ]);
        let err = Config::resolve_from(&cli(Some("postgres://l/scarab")), env).unwrap_err();
        assert_eq!(
            err,
            ConfigError::ConflictingMasterKeys {
                legacy: fp(3),
                configured: format!("{}, {}", fp(2), fp(1)),
            }
        );
        let msg = err.to_string();
        assert!(
            msg.contains(&fp(3)) && msg.contains(&fp(2)) && msg.contains(&fp(1)),
            "{msg}"
        );
        assert!(
            !msg.contains(&b64_key(3)),
            "no key material in errors: {msg}"
        );
    }

    /// The single legacy var still works: it is a one-key list.
    #[test]
    fn legacy_single_var_is_a_one_key_list() {
        let env = key_env(vec![("SCARAB_MASTER_KEY", b64_key(7))]);
        let cfg = Config::resolve_from(&cli(Some("postgres://l/scarab")), env).unwrap();
        assert_eq!(cfg.master_keys, Some(vec![[7u8; 32]]));
        let report = cfg.startup_report().join("\n");
        assert!(
            report.contains(&format!("active={} decrypt-only=[]", fp(7))),
            "{report}"
        );
    }

    #[test]
    fn no_authenticator_and_no_dev_flag_refuses_to_boot() {
        let k = key_b64();
        let env = move |key: &str| (key == "SCARAB_MASTER_KEY").then(|| k.clone());
        let err = Config::resolve_from(&cli(Some("postgres://l/scarab")), env).unwrap_err();
        assert_eq!(err, ConfigError::NoAuthenticator);
    }

    #[test]
    fn s3_bucket_with_half_a_key_pair_refuses_even_under_dev_insecure() {
        let env = dev_env(&[
            ("SCARAB_S3_BUCKET", "scarab-logs"),
            ("SCARAB_S3_ACCESS_KEY", "k"),
            ("SCARAB_S3_SECRET_KEY", ""),
        ]);
        let err = Config::resolve_from(&cli(Some("postgres://l/scarab")), env).unwrap_err();
        assert_eq!(err, ConfigError::PartialS3Credentials);
    }

    #[test]
    fn s3_bucket_without_keys_uses_ambient_aws_credentials() {
        let env = dev_env(&[("SCARAB_S3_BUCKET", "scarab-logs")]);
        let cfg = Config::resolve_from(&cli(Some("postgres://l/scarab")), env).unwrap();
        match &cfg.store {
            StoreConfig::S3(s3) => assert_eq!(s3.static_keys, None),
            other => panic!("expected S3 store, got {other:?}"),
        }
        let report = cfg.startup_report().join("\n");
        assert!(report.contains("creds=ambient"), "{report}");
    }

    #[test]
    fn oidc_issuer_without_signing_key_refuses() {
        let env = dev_env(&[("SCARAB_OIDC_ISSUER", "https://scarab.example")]);
        let err = Config::resolve_from(&cli(Some("postgres://l/scarab")), env).unwrap_err();
        assert_eq!(err, ConfigError::MissingOidcSigningKey);

        let env = dev_env(&[
            ("SCARAB_OIDC_ISSUER", "https://scarab.example"),
            ("SCARAB_OIDC_SIGNING_KEY_FILE", "/etc/scarab/oidc.pem"),
        ]);
        let cfg = Config::resolve_from(&cli(Some("postgres://l/scarab")), env).unwrap();
        let oidc = cfg.oidc.expect("oidc enabled");
        assert_eq!(oidc.signing_key_file, "/etc/scarab/oidc.pem");
    }

    #[test]
    fn an_explicit_object_dir_resolves_to_a_local_store_and_no_optional_features() {
        // `cli()` passes --object-dir explicitly; that is the ONLY way a
        // LocalDir store exists since ADR-0067 part 1.
        let cfg =
            Config::resolve_from(&cli(Some("postgres://u:pw@localhost/scarab")), dev_env(&[]))
                .unwrap();
        assert!(matches!(cfg.store, StoreConfig::LocalDir(ref d) if d == "./.scarab/objects"));
        assert!(cfg.results_egress.is_none());
        assert!(cfg.github_webhook_secret.is_none());
        assert!(cfg.gate_token_secret.is_none());
        assert!(cfg.oidc.is_none());
    }

    /// ADR-0067 part 1: the object store is a hard requirement. No bucket and
    /// no explicit local dir is a refusal at the gate — never a silent
    /// `./.scarab/objects` that nobody chose.
    #[test]
    fn no_bucket_and_no_object_dir_refuses_the_boot() {
        let mut c = cli(Some("postgres://u:pw@localhost/scarab"));
        c.object_dir = None;
        let err = Config::resolve_from(&c, dev_env(&[])).unwrap_err();
        assert_eq!(err, ConfigError::MissingObjectStore);

        // An empty value is "unset", matching how the chart renders absent
        // keys — not a LocalDir("") that fails at first use.
        c.object_dir = Some(String::new());
        let err = Config::resolve_from(&c, dev_env(&[])).unwrap_err();
        assert_eq!(err, ConfigError::MissingObjectStore);
    }

    /// `SCARAB_CAS_CONCURRENCY` (ADR-0061 s2) is a real knob, not an ambient env
    /// read in the adapter: it defaults, it is reported, and — the part that was
    /// wrong — a junk value FAILS THE BOOT instead of silently substituting 32.
    /// An operator who typos this knob is asking for a specific throughput; the
    /// old fallback answered "sure" and served a different one.
    #[test]
    fn cas_concurrency_defaults_is_reported_and_refuses_junk() {
        let base = cli(Some("postgres://l/scarab"));

        let cfg = Config::resolve_from(&base, dev_env(&[])).unwrap();
        assert_eq!(
            cfg.cas_concurrency,
            scarab_storage_s3::DEFAULT_CAS_CONCURRENCY
        );
        // Reported, so the live value is answerable from the boot log alone.
        let report = cfg.startup_report().join("\n");
        assert!(
            report.contains("cas leg concurrency: 32 in-flight round-trips (default)"),
            "the default must be in the startup report: {report}"
        );

        let cfg = Config::resolve_from(&base, dev_env(&[("SCARAB_CAS_CONCURRENCY", " 96 ")]))
            .expect("a padded integer is still an integer");
        assert_eq!(cfg.cas_concurrency, 96);
        assert!(cfg
            .startup_report()
            .join("\n")
            .contains("cas leg concurrency: 96 in-flight round-trips (SCARAB_CAS_CONCURRENCY)"));

        // Empty is "unset" (a Helm `casConcurrency: ""` renders no key, but an
        // explicit empty env var must not be a boot failure either).
        assert_eq!(
            Config::resolve_from(&base, dev_env(&[("SCARAB_CAS_CONCURRENCY", "")]))
                .unwrap()
                .cas_concurrency,
            scarab_storage_s3::DEFAULT_CAS_CONCURRENCY
        );

        // Junk and zero both refuse. Zero especially: `with_concurrency` clamps
        // it to 1, i.e. the serial behaviour ADR-0061 s2 exists to remove — a
        // 30× slowdown is not a reasonable reading of a typo.
        for vars in [
            &[("SCARAB_CAS_CONCURRENCY", "nonsense")] as &'static [(&str, &str)],
            &[("SCARAB_CAS_CONCURRENCY", "0")],
            &[("SCARAB_CAS_CONCURRENCY", "-4")],
            &[("SCARAB_CAS_CONCURRENCY", "32.5")],
        ] {
            let bad = vars[0].1;
            let err = Config::resolve_from(&base, dev_env(vars))
                .expect_err("junk CAS concurrency must refuse the boot");
            assert!(
                matches!(err, ConfigError::InvalidCasConcurrency),
                "{bad:?} gave {err:?}"
            );
        }
    }

    #[test]
    fn s3_bucket_selects_s3_store() {
        let env = dev_env(&[
            ("SCARAB_S3_BUCKET", "scarab-logs"),
            ("SCARAB_S3_ENDPOINT", "http://127.0.0.1:9000"),
            ("SCARAB_S3_ACCESS_KEY", "k"),
            ("SCARAB_S3_SECRET_KEY", "s"),
        ]);
        let cfg = Config::resolve_from(&cli(Some("postgres://l/scarab")), env).unwrap();
        match cfg.store {
            StoreConfig::S3(s3) => {
                assert_eq!(s3.bucket, "scarab-logs");
                assert_eq!(s3.endpoint, "http://127.0.0.1:9000");
                assert_eq!(s3.region, "us-east-1"); // default
                assert_eq!(s3.static_keys, Some(("k".into(), "s".into())));
            }
            other => panic!("expected S3 store, got {other:?}"),
        }
    }

    #[test]
    fn results_egress_needs_only_the_token_secret() {
        let env = dev_env(&[("SCARAB_RESULTS_TOKEN_SECRET", "hmac")]);
        let cfg = Config::resolve_from(&cli(Some("postgres://l/scarab")), env).unwrap();
        let egress = cfg.results_egress.expect("egress enabled");
        assert_eq!(egress.token_secret, b"hmac");
        assert_eq!(egress.api_url, "http://scarab-server"); // default
    }

    #[test]
    fn startup_report_redacts_the_database_password() {
        let cfg = Config::resolve_from(
            &cli(Some("postgres://scarab:hunter2@db:5432/scarab")),
            dev_env(&[]),
        )
        .unwrap();
        let report = cfg.startup_report().join("\n");
        assert!(!report.contains("hunter2"), "{report}");
        assert!(
            report.contains("postgres://scarab:***@db:5432/scarab"),
            "{report}"
        );
        // The insecure posture is visible in the report, not hidden.
        assert!(report.contains("auth: DISABLED"), "{report}");
        assert!(report.contains("KEK EPHEMERAL"), "{report}");
    }

    // --- declarative connections (ADR-0060 part D) --------------------------
    //
    // The block is the IaC half of "a connection has exactly one owner", so its
    // parsing is a *gate*, not a convenience: every one of these cases would
    // otherwise surface as a connection that silently cannot authenticate.

    const FORGEJO_BLOCK: &str = r#"
connections:
  - id: forgejo-main
    kind: forgejo
    org: acme
    base_url: https://git.example.com/
    credential:
      env: FORGEJO_CI_TOKEN
    repos:
      - acme/widgets
      - acme/gadgets
"#;

    #[test]
    fn no_connections_declared_by_default() {
        let cfg = Config::resolve_from(&cli(Some("postgres://l/scarab")), dev_env(&[])).unwrap();
        assert!(cfg.connections.is_empty());
    }

    #[test]
    fn config_declared_connection_resolves_its_credential_from_an_env_var() {
        let cfg = Config::resolve_from(
            &cli(Some("postgres://l/scarab")),
            dev_env(&[
                ("SCARAB_CONNECTIONS", FORGEJO_BLOCK),
                ("FORGEJO_CI_TOKEN", "tok-abc123"),
            ]),
        )
        .unwrap();
        let conn = &cfg.connections[0];
        assert_eq!(conn.id, "forgejo-main");
        assert_eq!(conn.kind, scarab_forge::ForgeKind::Forgejo);
        // The trailing slash is normalized away — the adapter joins paths onto it.
        assert_eq!(conn.base_url, "https://git.example.com");
        // The material is in hand: no SecretProvider round-trip will be needed.
        assert_eq!(
            conn.credential_material.as_ref().map(Redacted::expose),
            Some("tok-abc123")
        );
        assert_eq!(conn.credential_source, "env FORGEJO_CI_TOKEN");
        assert_eq!(
            conn.repos,
            vec![
                scarab_forge::RepoRef {
                    owner: "acme".into(),
                    name: "widgets".into()
                },
                scarab_forge::RepoRef {
                    owner: "acme".into(),
                    name: "gadgets".into()
                },
            ]
        );
    }

    #[test]
    fn credential_material_never_appears_in_debug_or_the_startup_report() {
        let cfg = Config::resolve_from(
            &cli(Some("postgres://l/scarab")),
            dev_env(&[
                ("SCARAB_CONNECTIONS", FORGEJO_BLOCK),
                ("FORGEJO_CI_TOKEN", "tok-abc123"),
            ]),
        )
        .unwrap();
        // `Config` is Debug and gets logged/panicked with; the token must not
        // ride along.
        let debug = format!("{cfg:?}");
        assert!(!debug.contains("tok-abc123"), "{debug}");
        let report = cfg.startup_report().join("\n");
        assert!(!report.contains("tok-abc123"), "{report}");
        // What the operator DOES get: which connections config owns, and where
        // each credential comes from.
        assert!(report.contains("config-owned connections: 1"), "{report}");
        assert!(
            report.contains("connection forgejo-main: forgejo https://git.example.com"),
            "{report}"
        );
        assert!(
            report.contains("credential: env FORGEJO_CI_TOKEN"),
            "{report}"
        );
        assert!(report.contains("2 repo(s)"), "{report}");
    }

    #[test]
    fn a_promised_credential_env_var_that_is_unset_refuses_to_boot() {
        // The whole value of the declarative path is that a deploy either has
        // working connections or does not come up (ADR-0048). Booting with an
        // empty token would fail at the first webhook instead.
        let err = Config::resolve_from(
            &cli(Some("postgres://l/scarab")),
            dev_env(&[("SCARAB_CONNECTIONS", FORGEJO_BLOCK)]),
        )
        .unwrap_err();
        let msg = err.to_string();
        assert!(matches!(err, ConfigError::InvalidConnections(_)), "{msg}");
        assert!(msg.contains("FORGEJO_CI_TOKEN"), "{msg}");
        assert!(msg.contains("forgejo-main"), "{msg}");
    }

    #[test]
    fn an_empty_credential_env_var_is_treated_as_unset() {
        let err = Config::resolve_from(
            &cli(Some("postgres://l/scarab")),
            dev_env(&[
                ("SCARAB_CONNECTIONS", FORGEJO_BLOCK),
                ("FORGEJO_CI_TOKEN", "   "),
            ]),
        )
        .unwrap_err();
        assert!(matches!(err, ConfigError::InvalidConnections(_)), "{err}");
    }

    #[test]
    fn a_secret_ref_credential_carries_no_override_material() {
        // The other half of the one resolution path: no override, so the handle
        // is resolved from SecretProvider at use-time exactly as a DB-owned
        // connection's is. Absence there is DEGRADED, not a boot refusal — only
        // the running server can PUT it.
        let cfg = Config::resolve_from(
            &cli(Some("postgres://l/scarab")),
            dev_env(&[(
                "SCARAB_CONNECTIONS",
                r#"
connections:
  - id: forgejo-main
    kind: forgejo
    org: acme
    base_url: https://git.example.com
    credential:
      secret_ref: forgejo-token
"#,
            )]),
        )
        .unwrap();
        let conn = &cfg.connections[0];
        assert!(conn.credential_material.is_none());
        assert_eq!(conn.credential_ref, "forgejo-token");
        assert_eq!(conn.credential_source, "secret forgejo-token");
    }

    #[test]
    fn a_connection_needs_exactly_one_credential_source() {
        for (block, expect) in [
            (
                r#"
connections:
  - id: c
    kind: forgejo
    org: acme
    base_url: https://git.example.com
    credential: {}
"#,
                "none",
            ),
            (
                r#"
connections:
  - id: c
    kind: forgejo
    org: acme
    base_url: https://git.example.com
    credential:
      env: A
      secret_ref: b
"#,
                "env + secret_ref",
            ),
        ] {
            let env = move |k: &str| match k {
                "SCARAB_DEV_INSECURE" => Some("1".to_string()),
                "SCARAB_CONNECTIONS" => Some(block.to_string()),
                _ => None,
            };
            let err = Config::resolve_from(&cli(Some("postgres://l/scarab")), env).unwrap_err();
            let msg = err.to_string();
            assert!(matches!(err, ConfigError::InvalidConnections(_)), "{msg}");
            assert!(msg.contains(expect), "{msg}");
        }
    }

    #[test]
    fn invalid_entries_refuse_to_boot_with_the_offending_value_named() {
        // Each case is a misconfiguration that would otherwise become a
        // connection that cannot work, or (for the typo) be silently ignored.
        let cases: [(&str, &str); 4] = [
            (
                r#"
connections:
  - id: c
    kind: gitlob
    base_url: https://git.example.com
    credential: { secret_ref: t }
"#,
                "gitlob",
            ),
            (
                r#"
connections:
  - id: c
    kind: forgejo
    org: acme
    base_url: git.example.com
    credential: { secret_ref: t }
"#,
                "absolute http(s) URL",
            ),
            (
                r#"
connections:
  - id: c
    kind: forgejo
    org: acme
    base_url: https://git.example.com
    credential: { secret_ref: t }
    repos: [ widgets ]
"#,
                "owner/name",
            ),
            (
                r#"
connections:
  - id: c
    kind: forgejo
    org: acme
    base_urls: https://git.example.com
    credential: { secret_ref: t }
"#,
                "base_urls",
            ),
        ];
        for (block, expect) in cases {
            let env = move |k: &str| match k {
                "SCARAB_DEV_INSECURE" => Some("1".to_string()),
                "SCARAB_CONNECTIONS" => Some(block.to_string()),
                _ => None,
            };
            let err = Config::resolve_from(&cli(Some("postgres://l/scarab")), env).unwrap_err();
            let msg = err.to_string();
            assert!(matches!(err, ConfigError::InvalidConnections(_)), "{msg}");
            assert!(msg.contains(expect), "want {expect:?} in: {msg}");
        }
    }

    #[test]
    fn a_duplicate_connection_id_refuses_to_boot() {
        // Two entries with one id would race into the same row every boot, last
        // one silently winning — the drift the single-owner rule forbids.
        let err = Config::resolve_from(
            &cli(Some("postgres://l/scarab")),
            dev_env(&[(
                "SCARAB_CONNECTIONS",
                r#"
connections:
  - id: dup
    kind: forgejo
    org: acme
    base_url: https://a.example.com
    credential: { secret_ref: t }
  - id: dup
    kind: forgejo
    org: acme
    base_url: https://b.example.com
    credential: { secret_ref: t }
"#,
            )]),
        )
        .unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("declared twice"), "{msg}");
    }

    /// git-bug 19b0a45: a connection serves one Org. `org:` names it, or
    /// the one owner of its repos does; every declared repo is that Org's.
    #[test]
    fn a_connection_serves_one_org_and_its_repos_are_that_orgs() {
        let resolve = |block: &'static str| {
            let env = move |k: &str| match k {
                "SCARAB_DEV_INSECURE" => Some("1".to_string()),
                "SCARAB_CONNECTIONS" => Some(block.to_string()),
                _ => None,
            };
            Config::resolve_from(&cli(Some("postgres://l/scarab")), env)
        };
        // Absent: taken from the one owner of its repos.
        let cfg = resolve(
            r#"
connections:
  - id: c
    kind: forgejo
    base_url: https://git.example.com
    credential: { secret_ref: t }
    repos: [ initech/tps, initech/memo ]
"#,
        )
        .unwrap();
        assert_eq!(cfg.connections[0].org, "initech");

        for (block, expect) in [
            // A declared repo of another owner.
            (
                r#"
connections:
  - id: c
    kind: forgejo
    org: acme
    base_url: https://git.example.com
    credential: { secret_ref: t }
    repos: [ acme/web, globex/web ]
"#,
                "`globex/web` is owned by `globex`",
            ),
            // Several owners and no `org:` to choose between them.
            (
                r#"
connections:
  - id: c
    kind: forgejo
    base_url: https://git.example.com
    credential: { secret_ref: t }
    repos: [ acme/web, globex/web ]
"#,
                "several owners (acme, globex)",
            ),
            // Nothing to take it from.
            (
                r#"
connections:
  - id: c
    kind: forgejo
    base_url: https://git.example.com
    credential: { secret_ref: t }
"#,
                "set `org`",
            ),
            // One of Scarab's own names.
            (
                r#"
connections:
  - id: c
    kind: forgejo
    org: _forge
    base_url: https://git.example.com
    credential: { secret_ref: t }
"#,
                "reserved org name",
            ),
            // The API's org-name rule applies to config too (git-bug
            // 19b0a45): before, config checked only empty and reserved.
            (
                r#"
connections:
  - id: c
    kind: forgejo
    org: a/b
    base_url: https://git.example.com
    credential: { secret_ref: t }
"#,
                "may not contain `/` or spaces",
            ),
            (
                r#"
connections:
  - id: c
    kind: forgejo
    org: ".."
    base_url: https://git.example.com
    credential: { secret_ref: t }
"#,
                "a URL cannot address it",
            ),
            (
                r#"
connections:
  - id: c
    kind: forgejo
    org: settings
    base_url: https://git.example.com
    credential: { secret_ref: t }
"#,
                "first part of a Scarab web address",
            ),
        ] {
            let err = resolve(block).unwrap_err();
            let msg = err.to_string();
            assert!(matches!(err, ConfigError::InvalidConnections(_)), "{msg}");
            assert!(msg.contains(expect), "want {expect:?} in: {msg}");
        }
    }

    /// git-bug 19b0a45: in App mode a config-declared GitHub connection is
    /// pinned to one installation. `installation_id:` names it, or a
    /// `github-install-<id>` id does; without either the boot is refused,
    /// since the connection would list every installation's repositories.
    /// Token mode needs neither.
    #[test]
    fn an_app_mode_github_connection_names_its_installation() {
        let specs = |block: &'static str, app_mode: bool| {
            connections_from_env(&move |k: &str| match k {
                "SCARAB_CONNECTIONS" => Some(block.to_string()),
                "SCARAB_GITHUB_APP_ID" if app_mode => Some("4323648".to_string()),
                _ => None,
            })
        };
        let unnamed = r#"
connections:
  - id: github-main
    kind: github
    org: acme
    base_url: https://api.github.com
    credential: { secret_ref: github-app }
"#;
        let err = specs(unnamed, true).unwrap_err().to_string();
        assert!(err.contains("set `installation_id`"), "{err}");
        assert_eq!(specs(unnamed, false).unwrap()[0].installation_id, None);

        let declared = r#"
connections:
  - id: github-main
    kind: github
    org: acme
    installation_id: 55
    base_url: https://api.github.com
    credential: { secret_ref: github-app }
"#;
        assert_eq!(specs(declared, true).unwrap()[0].installation_id, Some(55));

        let named = r#"
connections:
  - id: github-install-77
    kind: github
    org: acme
    base_url: https://api.github.com
    credential: { secret_ref: github-app }
"#;
        assert_eq!(specs(named, true).unwrap()[0].installation_id, Some(77));

        let disagree = r#"
connections:
  - id: github-install-77
    kind: github
    org: acme
    installation_id: 5
    base_url: https://api.github.com
    credential: { secret_ref: github-app }
"#;
        let err = specs(disagree, true).unwrap_err().to_string();
        assert!(
            err.contains("is not the installation its id names"),
            "{err}"
        );

        let forgejo = r#"
connections:
  - id: c
    kind: forgejo
    org: acme
    installation_id: 5
    base_url: https://git.example.com
    credential: { secret_ref: t }
"#;
        let err = specs(forgejo, true).unwrap_err().to_string();
        assert!(err.contains("for `kind: github` connections only"), "{err}");
    }

    #[test]
    fn the_block_can_come_from_a_file_and_inline_wins_over_it() {
        let dir = std::env::temp_dir().join(format!("scarab-conn-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("connections.yaml");
        std::fs::write(
            &path,
            r#"
connections:
  - id: from-file
    kind: forgejo
    org: acme
    base_url: https://file.example.com
    credential: { secret_ref: t }
"#,
        )
        .unwrap();
        let path_s = path.to_string_lossy().to_string();

        // File only: parsed (the GitOps shape — a mounted ConfigMap).
        let p = path_s.clone();
        let env = move |k: &str| match k {
            "SCARAB_DEV_INSECURE" => Some("1".to_string()),
            "SCARAB_CONNECTIONS_FILE" => Some(p.clone()),
            _ => None,
        };
        let cfg = Config::resolve_from(&cli(Some("postgres://l/scarab")), env).unwrap();
        assert_eq!(cfg.connections[0].id, "from-file");

        // Inline wins, mirroring SCARAB_GITHUB_APP_PEM vs ..._FILE.
        let p = path_s.clone();
        let env = move |k: &str| match k {
            "SCARAB_DEV_INSECURE" => Some("1".to_string()),
            "SCARAB_CONNECTIONS_FILE" => Some(p.clone()),
            "SCARAB_CONNECTIONS" => Some(
                r#"
connections:
  - id: from-inline
    kind: forgejo
    org: acme
    base_url: https://inline.example.com
    credential: { secret_ref: t }
"#
                .to_string(),
            ),
            _ => None,
        };
        let cfg = Config::resolve_from(&cli(Some("postgres://l/scarab")), env).unwrap();
        assert_eq!(cfg.connections.len(), 1);
        assert_eq!(cfg.connections[0].id, "from-inline");

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn an_unreadable_connections_file_refuses_to_boot() {
        // Mirrors SCARAB_GITHUB_APP_PEM_FILE / the OIDC signing key: a path that
        // does not exist is a misconfiguration, not "no connections".
        let env = dev_env(&[("SCARAB_CONNECTIONS_FILE", "/nope/connections.yaml")]);
        let err = Config::resolve_from(&cli(Some("postgres://l/scarab")), env).unwrap_err();
        let msg = err.to_string();
        assert!(matches!(err, ConfigError::InvalidConnections(_)), "{msg}");
        assert!(msg.contains("/nope/connections.yaml"), "{msg}");
    }

    #[test]
    fn a_file_credential_is_read_at_boot_and_a_bad_path_refuses() {
        let dir = std::env::temp_dir().join(format!("scarab-cred-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("token");
        std::fs::write(&path, "file-token\n").unwrap();
        let block = format!(
            r#"
connections:
  - id: forgejo-main
    kind: forgejo
    org: acme
    base_url: https://git.example.com
    credential:
      file: {}
"#,
            path.to_string_lossy()
        );
        let b = block.clone();
        let env = move |k: &str| match k {
            "SCARAB_DEV_INSECURE" => Some("1".to_string()),
            "SCARAB_CONNECTIONS" => Some(b.clone()),
            _ => None,
        };
        let cfg = Config::resolve_from(&cli(Some("postgres://l/scarab")), env).unwrap();
        assert_eq!(
            cfg.connections[0]
                .credential_material
                .as_ref()
                .map(Redacted::expose),
            Some("file-token\n")
        );

        let env = dev_env(&[(
            "SCARAB_CONNECTIONS",
            r#"
connections:
  - id: forgejo-main
    kind: forgejo
    org: acme
    base_url: https://git.example.com
    credential:
      file: /nope/token
"#,
        )]);
        let err = Config::resolve_from(&cli(Some("postgres://l/scarab")), env).unwrap_err();
        assert!(err.to_string().contains("/nope/token"), "{err}");

        std::fs::remove_dir_all(&dir).ok();
    }

    /// ADR-0049 amendment: `SCARAB_OAUTH_ISSUER` is an optional *mode* on top of
    /// the five-knob provider — with them it turns on id_token verification;
    /// alone it is partial config, never a silent no-op. Owners parse as
    /// subject-or-email entries.
    /// ADR-0069 §4: several providers. The legacy five knobs are the bare-id
    /// provider and come first; `SCARAB_OAUTH_PROVIDERS` adds named ones whose
    /// secret may come from another env var (Helm's `secretKeyRef`). Every
    /// configuration that would let one typed string mean two people is a
    /// boot refusal, not a runtime surprise.
    #[test]
    fn several_login_providers_and_what_refuses_boot() {
        const LEGACY: &[(&str, &str)] = &[
            ("SCARAB_OAUTH_CLIENT_ID", "cid"),
            ("SCARAB_OAUTH_CLIENT_SECRET", "sekret"),
            (
                "SCARAB_OAUTH_AUTHORIZE_URL",
                "https://github.com/login/oauth/authorize",
            ),
            (
                "SCARAB_OAUTH_TOKEN_URL",
                "https://github.com/login/oauth/access_token",
            ),
            ("SCARAB_OAUTH_USERINFO_URL", "https://api.github.com/user"),
            ("SCARAB_OAUTH_FORGE_URL", "https://api.github.com/"),
            ("SCARAB_OAUTH_OWNERS", "alice,okta:ada@example.com"),
            ("OKTA_SECRET", "s3"),
            (
                "SCARAB_OAUTH_PROVIDERS",
                r#"[{"id":"okta","name":"Okta","client_id":"o","client_secret_env":"OKTA_SECRET",
                    "authorize_url":"https://okta.example/authorize","token_url":"https://okta.example/token",
                    "userinfo_url":"https://okta.example/userinfo","issuer":"https://okta.example"}]"#,
            ),
        ];
        let cfg = Config::resolve_from(&cli(Some("postgres://l/scarab")), dev_env(LEGACY)).unwrap();
        let ids: Vec<_> = cfg.oauth.iter().map(|o| o.provider_id.as_str()).collect();
        assert_eq!(ids, ["default", "okta"]);
        assert!(cfg.oauth[0].unqualified_ids && !cfg.oauth[1].unqualified_ids);
        assert_eq!(
            cfg.oauth[0].forge_url.as_deref(),
            Some("https://api.github.com")
        );
        assert_eq!(
            cfg.oauth[1].client_secret, "s3",
            "secret resolved from the named env var"
        );
        assert_eq!(
            cfg.oauth[1].owners, cfg.oauth[0].owners,
            "owners are install-wide"
        );

        const BARE_EMAIL_TWO_PROVIDERS: &[(&str, &str)] = &[
            (
                "SCARAB_OAUTH_PROVIDERS",
                r#"[{"id":"a","client_id":"x","client_secret":"y","authorize_url":"u","token_url":"u","userinfo_url":"u"},
                    {"id":"b","client_id":"x","client_secret":"y","authorize_url":"u","token_url":"u","userinfo_url":"u"}]"#,
            ),
            ("SCARAB_OAUTH_OWNERS", "ada@example.com"),
        ];
        const TWO_UNQUALIFIED: &[(&str, &str)] = &[(
            "SCARAB_OAUTH_PROVIDERS",
            r#"[{"id":"a","client_id":"x","client_secret":"y","authorize_url":"u","token_url":"u","userinfo_url":"u","unqualified_ids":true},
                {"id":"b","client_id":"x","client_secret":"y","authorize_url":"u","token_url":"u","userinfo_url":"u","unqualified_ids":true}]"#,
        )];
        const ONE_FORGE_TWICE: &[(&str, &str)] = &[(
            "SCARAB_OAUTH_PROVIDERS",
            r#"[{"id":"a","client_id":"x","client_secret":"y","authorize_url":"u","token_url":"u","userinfo_url":"u","forge_url":"https://git.example"},
                {"id":"b","client_id":"x","client_secret":"y","authorize_url":"u","token_url":"u","userinfo_url":"u","forge_url":"https://git.example/"}]"#,
        )];
        const DUP_ID: &[(&str, &str)] = &[(
            "SCARAB_OAUTH_PROVIDERS",
            r#"[{"id":"a","client_id":"x","client_secret":"y","authorize_url":"u","token_url":"u","userinfo_url":"u"},
                {"id":"a","client_id":"x","client_secret":"y","authorize_url":"u","token_url":"u","userinfo_url":"u"}]"#,
        )];
        const BAD_ID: &[(&str, &str)] = &[(
            "SCARAB_OAUTH_PROVIDERS",
            r#"[{"id":"Git:Hub","client_id":"x","client_secret":"y","authorize_url":"u","token_url":"u","userinfo_url":"u"}]"#,
        )];
        for (env, needle) in [
            (BARE_EMAIL_TWO_PROVIDERS, "bare email"),
            (TWO_UNQUALIFIED, "both unqualified_ids"),
            (ONE_FORGE_TWICE, "both claim forge_url"),
            (DUP_ID, "configured twice"),
            (BAD_ID, "provider id `Git:Hub`"),
        ] {
            let err = Config::resolve_from(&cli(Some("postgres://l/scarab")), dev_env(env))
                .unwrap_err()
                .to_string();
            assert!(err.contains(needle), "want `{needle}` in: {err}");
        }
    }

    /// A production env: OAuth login + a master key, no dev escape hatch,
    /// plus `extra` (which wins).
    fn prod_env(extra: Vec<(&'static str, String)>) -> impl Fn(&str) -> Option<String> {
        move |k: &str| {
            if let Some((_, v)) = extra.iter().find(|(key, _)| *key == k) {
                return Some(v.clone());
            }
            Some(
                match k {
                    "SCARAB_MASTER_KEY" => key_b64(),
                    "SCARAB_OAUTH_CLIENT_ID" => "cid".into(),
                    "SCARAB_OAUTH_CLIENT_SECRET" => "sekret".into(),
                    "SCARAB_OAUTH_AUTHORIZE_URL" => "https://idp.example/authorize".into(),
                    "SCARAB_OAUTH_TOKEN_URL" => "https://idp.example/token".into(),
                    "SCARAB_OAUTH_USERINFO_URL" => "https://idp.example/userinfo".into(),
                    "SCARAB_PUBLIC_URL" => "https://ci.example.com".into(),
                    _ => return None,
                }
                .to_string(),
            )
        }
    }

    /// ADR-0073 §8: production is `enforce`; there is no other mode.
    #[test]
    fn step_up_is_enforced_unless_dev_insecure_and_nothing_else_boots() {
        let cli = cli(Some("postgres://l/scarab"));
        let resolve = |extra| Config::resolve_from(&cli, prod_env(extra));

        let unset = resolve(vec![]).expect("a production config boots");
        assert_eq!(unset.step_up, StepUpMode::Enforce, "unset = enforce");
        assert_eq!(
            resolve(vec![("SCARAB_STEP_UP", "  ".into())])
                .unwrap()
                .step_up,
            StepUpMode::Enforce,
            "blank = enforce"
        );
        assert_eq!(
            resolve(vec![("SCARAB_STEP_UP", "enforce".into())])
                .unwrap()
                .step_up,
            StepUpMode::Enforce
        );
        for bad in ["off", "log", "false", "0", "enforced"] {
            assert_eq!(
                resolve(vec![("SCARAB_STEP_UP", bad.into())]).unwrap_err(),
                ConfigError::InvalidStepUpMode(bad.into()),
                "{bad}"
            );
        }
        let msg = ConfigError::InvalidStepUpMode("off".into()).to_string();
        assert!(msg.contains("no `off` or `log` mode"), "{msg}");

        // The dev escape hatch implies off — with an explicit opt back in.
        let dev = |v: Option<&str>| StepUpMode::resolve(v, true).unwrap();
        assert_eq!(dev(None), StepUpMode::Off);
        assert_eq!(dev(Some("off")), StepUpMode::Off);
        assert_eq!(dev(Some("log")), StepUpMode::Off);
        assert_eq!(dev(Some("enforce")), StepUpMode::Enforce);
        let devcfg = Config::resolve_from(&cli, dev_env(&[])).unwrap();
        assert_eq!(devcfg.step_up, StepUpMode::Off);
        assert!(devcfg
            .startup_report()
            .contains(&"step-up: OFF — SCARAB_DEV_INSECURE".to_string()));
        assert!(devcfg
            .boot_warnings()
            .iter()
            .any(|w| w.contains("STEP-UP OFF")));
    }

    /// Passkeys are bound to the public URL's origin, which must be https —
    /// or plain http on a loopback host (a dev box opting in).
    #[test]
    fn enforced_step_up_needs_an_https_or_loopback_public_url() {
        let cli = cli(Some("postgres://l/scarab"));
        let with_url = |url: &str| {
            Config::resolve_from(&cli, prod_env(vec![("SCARAB_PUBLIC_URL", url.to_string())]))
        };
        assert_eq!(
            with_url("http://ci.example.com").unwrap_err(),
            ConfigError::StepUpNeedsHttpsUiUrl("http://ci.example.com".into())
        );
        assert!(matches!(
            with_url("ftp://ci.example.com").unwrap_err(),
            ConfigError::StepUpNeedsHttpsUiUrl(_)
        ));
        for ok in [
            "https://ci.example.com",
            "https://ci.example.com:8443/scarab",
            "http://localhost:8080",
            "http://127.0.0.1:8080",
            "http://[::1]:8080",
        ] {
            assert!(with_url(ok).is_ok(), "{ok}");
        }
        let cfg = with_url("https://ci.example.com:8443").unwrap();
        assert!(
            cfg.startup_report().contains(
                &"step-up: enforced (ADR-0073; rpId=ci.example.com, origin=https://ci.example.com:8443)"
                    .to_string()
            ),
            "{:?}",
            cfg.startup_report()
        );
        assert!(!cfg.boot_warnings().iter().any(|w| w.contains("STEP-UP")));
    }

    /// `SCARAB_UI_URL` defaults to the public URL, and an explicit one is
    /// what passkeys bind to: a staging stack whose public hostname serves
    /// only `/webhooks/` signs in on `http://localhost:<port>`.
    #[test]
    fn the_ui_url_defaults_to_the_public_url_and_can_be_set() {
        let cli = cli(Some("postgres://l/scarab"));
        let resolve = |extra| Config::resolve_from(&cli, prod_env(extra));

        let default = resolve(vec![]).unwrap();
        assert_eq!(default.ui_url, "https://ci.example.com");
        let trailing = resolve(vec![(
            "SCARAB_PUBLIC_URL",
            "https://ci.example.com/".into(),
        )])
        .unwrap();
        assert_eq!(
            trailing.ui_url, "https://ci.example.com",
            "no trailing slash"
        );
        assert!(default.startup_report().contains(
            &"ui url: the public url (login callback, passkeys, confirmation links)".to_string()
        ));

        let local = resolve(vec![("SCARAB_UI_URL", "http://localhost:8080/".into())]).unwrap();
        assert_eq!(local.ui_url, "http://localhost:8080");
        assert_eq!(
            local.public_url, "https://ci.example.com",
            "webhooks stay public"
        );
        let report = local.startup_report();
        assert!(
            report.contains(
                &"ui url: http://localhost:8080 (login callback, passkeys, confirmation links)"
                    .to_string()
            ),
            "{report:?}"
        );
        // The passkey origin is the UI URL's, not the public URL's.
        assert!(
            report.contains(
                &"step-up: enforced (ADR-0073; rpId=localhost, origin=http://localhost:8080)"
                    .to_string()
            ),
            "{report:?}"
        );

        // A blank value is unset.
        assert_eq!(
            resolve(vec![("SCARAB_UI_URL", "  ".into())])
                .unwrap()
                .ui_url,
            "https://ci.example.com"
        );
    }

    /// An explicit `SCARAB_UI_URL` must be an http(s) URL with no query or
    /// fragment, and with step-up enforced an https or loopback one — the
    /// public URL being https does not rescue a plain-http UI URL.
    #[test]
    fn a_bad_ui_url_refuses_the_boot() {
        let cli = cli(Some("postgres://l/scarab"));
        let with_ui = |url: &str| {
            Config::resolve_from(&cli, prod_env(vec![("SCARAB_UI_URL", url.to_string())]))
        };
        for bad in [
            "localhost:8080",
            "ftp://ci.example.com",
            "https://user@ci.example.com",
            "https://ci.example.com/?next=/",
            "https://ci.example.com/#x",
        ] {
            assert!(
                matches!(with_ui(bad).unwrap_err(), ConfigError::InvalidUiUrl(ref v, _) if v == bad),
                "{bad}"
            );
        }
        assert_eq!(
            with_ui("http://ci.example.com").unwrap_err(),
            ConfigError::StepUpNeedsHttpsUiUrl("http://ci.example.com".into())
        );
        let msg = ConfigError::StepUpNeedsHttpsUiUrl("http://x".into()).to_string();
        assert!(msg.contains("SCARAB_UI_URL"), "{msg}");
        // Under the dev escape hatch step-up is off, so plain http boots.
        let dev = Config::resolve_from(
            &cli,
            dev_env(&[("SCARAB_UI_URL", "http://ci.example.com:8080")]),
        )
        .unwrap();
        assert_eq!(dev.ui_url, "http://ci.example.com:8080");
    }

    /// Without OAuth and without the dev escape hatch there is no boot at all
    /// (ADR-0048 auth default-deny), so production never reaches the
    /// dev-insecure synthetic Owner with step-up silently unwired.
    #[test]
    fn no_login_means_no_production_boot_so_step_up_cannot_be_bypassed_that_way() {
        let cli = cli(Some("postgres://l/scarab"));
        let env = |k: &str| (k == "SCARAB_MASTER_KEY").then(key_b64);
        assert_eq!(
            Config::resolve_from(&cli, env).unwrap_err(),
            ConfigError::NoAuthenticator
        );
        // A dev box that asked for enforce without login is told it is inert.
        let cfg = Config::resolve_from(&cli, dev_env(&[("SCARAB_STEP_UP", "enforce")])).unwrap();
        assert_eq!(cfg.step_up, StepUpMode::Enforce);
        assert!(cfg
            .boot_warnings()
            .iter()
            .any(|w| w.contains("STEP-UP INACTIVE")));
    }

    #[test]
    fn oauth_issuer_is_optional_but_never_silently_ignored() {
        const FIVE: &[(&str, &str)] = &[
            ("SCARAB_OAUTH_CLIENT_ID", "cid"),
            ("SCARAB_OAUTH_CLIENT_SECRET", "sekret"),
            (
                "SCARAB_OAUTH_AUTHORIZE_URL",
                "https://idp.example/authorize",
            ),
            ("SCARAB_OAUTH_TOKEN_URL", "https://idp.example/token"),
            ("SCARAB_OAUTH_USERINFO_URL", "https://idp.example/userinfo"),
            ("SCARAB_OAUTH_OWNERS", " ada@example.com ,8f3c-opaque "),
        ];
        const WITH_ISSUER: &[(&str, &str)] = &[
            ("SCARAB_OAUTH_CLIENT_ID", "cid"),
            ("SCARAB_OAUTH_CLIENT_SECRET", "sekret"),
            (
                "SCARAB_OAUTH_AUTHORIZE_URL",
                "https://idp.example/authorize",
            ),
            ("SCARAB_OAUTH_TOKEN_URL", "https://idp.example/token"),
            ("SCARAB_OAUTH_USERINFO_URL", "https://idp.example/userinfo"),
            ("SCARAB_OAUTH_ISSUER", "https://dex.example/"),
        ];
        const ISSUER_ONLY: &[(&str, &str)] = &[("SCARAB_OAUTH_ISSUER", "https://dex.example")];

        // Plain OAuth2 (the GitHub shape): no issuer, so no id_token is trusted.
        let cfg = Config::resolve_from(&cli(Some("postgres://l/scarab")), dev_env(FIVE)).unwrap();
        let oauth = cfg.oauth.first().expect("five knobs enable login");
        assert_eq!(oauth.oidc_issuer, None);
        assert_eq!(oauth.owners, vec!["ada@example.com", "8f3c-opaque"]);

        // OIDC mode.
        let cfg =
            Config::resolve_from(&cli(Some("postgres://l/scarab")), dev_env(WITH_ISSUER)).unwrap();
        assert_eq!(
            cfg.oauth[0].oidc_issuer.as_deref(),
            Some("https://dex.example/")
        );

        // The issuer alone cannot quietly do nothing.
        let err = Config::resolve_from(&cli(Some("postgres://l/scarab")), dev_env(ISSUER_ONLY))
            .unwrap_err();
        let msg = err.to_string();
        for key in [
            "SCARAB_OAUTH_CLIENT_ID",
            "SCARAB_OAUTH_CLIENT_SECRET",
            "SCARAB_OAUTH_AUTHORIZE_URL",
            "SCARAB_OAUTH_TOKEN_URL",
            "SCARAB_OAUTH_USERINFO_URL",
        ] {
            assert!(msg.contains(key), "{msg}");
        }
    }

    #[test]
    fn no_warnings_without_the_dev_flag_path() {
        // A dev boot with a persistent key still warns about auth, but not KEK.
        let k = key_b64();
        let env = move |key: &str| match key {
            "SCARAB_DEV_INSECURE" => Some("1".to_string()),
            "SCARAB_MASTER_KEY" => Some(k.clone()),
            _ => None,
        };
        let cfg = Config::resolve_from(&cli(Some("postgres://l/scarab")), env).unwrap();
        let warnings = cfg.boot_warnings().join("\n");
        assert!(warnings.contains("AUTH DISABLED"), "{warnings}");
        assert!(!warnings.contains("EPHEMERAL SECRET KEY"), "{warnings}");
    }

    /// The plugin knobs from a fixed env (ADR-0072), with or without the dev
    /// escape hatch.
    fn plugins_from(
        pairs: &'static [(&'static str, &'static str)],
        dev_insecure: bool,
    ) -> Result<PluginsConfig, ConfigError> {
        let env = |k: &str| {
            pairs
                .iter()
                .find(|(key, _)| *key == k)
                .map(|(_, v)| v.to_string())
        };
        PluginsConfig::resolve(&env, dev_insecure, "0.0.0.0:8080", "scarab")
    }

    #[test]
    fn plugins_are_off_unless_asked_for_and_reported_either_way() {
        let off = plugins_from(&[], false).unwrap();
        assert!(!off.enabled);
        assert_eq!(off.broker_addr, DEFAULT_BROKER_ADDR);
        assert_eq!(off.namespace, DEFAULT_PLUGIN_NAMESPACE);
        assert!(
            plugins_from(&[("SCARAB_PLUGINS", "on")], false)
                .unwrap()
                .enabled
        );

        let cfg = Config::resolve_from(&cli(Some("postgres://l/scarab")), dev_env(&[])).unwrap();
        let report = cfg.startup_report().join("\n");
        assert!(report.contains("plugins: off"), "{report}");
        let cfg = Config::resolve_from(
            &cli(Some("postgres://l/scarab")),
            dev_env(&[("SCARAB_PLUGINS", "on")]),
        )
        .unwrap();
        let report = cfg.startup_report().join("\n");
        assert!(report.contains("plugins: ON"), "{report}");
        assert!(
            report.contains("every broker call is refused"),
            "no verifier is said out loud: {report}"
        );
        assert!(
            report.contains("broker peer UNSET"),
            "a runtime that will refuse its namespace is said out loud: {report}"
        );
    }

    #[test]
    fn junk_plugin_knobs_refuse_boot() {
        for pairs in [
            &[("SCARAB_PLUGINS", "yes")][..],
            &[("SCARAB_BROKER_ADDR", "localhost")],
            &[
                ("SCARAB_PLUGINS", "on"),
                ("SCARAB_BROKER_ADDR", "0.0.0.0:8080"),
            ],
            // The API's port on a narrower or IPv6 address is still its
            // socket: a string compare let these through (red-team F-8).
            &[
                ("SCARAB_PLUGINS", "on"),
                ("SCARAB_BROKER_ADDR", "127.0.0.1:8080"),
            ],
            &[
                ("SCARAB_PLUGINS", "on"),
                ("SCARAB_BROKER_ADDR", "[::]:8080"),
            ],
            &[("SCARAB_PLUGIN_NAMESPACE", "Scarab_Plugins")],
            // A namespace of its own: never the step namespace
            // (SCARAB_NAMESPACE, `scarab` here), never Kubernetes'.
            &[
                ("SCARAB_PLUGINS", "on"),
                ("SCARAB_PLUGIN_NAMESPACE", "scarab"),
            ],
            &[
                ("SCARAB_PLUGINS", "on"),
                ("SCARAB_PLUGIN_NAMESPACE", "default"),
            ],
            &[
                ("SCARAB_PLUGINS", "on"),
                ("SCARAB_PLUGIN_NAMESPACE", "kube-system"),
            ],
            &[("SCARAB_PLUGIN_BROKER_URL", "scarab-broker:8090")],
            &[("SCARAB_PLUGIN_BROKER_URL", "http://user:pw@broker:8090")],
            &[("SCARAB_PLUGIN_BROKER_PEER", "10.0.0.1/32")],
            // The one egress allowance must name the broker, not a network
            // or every Pod of a namespace (ADR-0072 §9).
            &[("SCARAB_PLUGIN_BROKER_PEER", "cidr:0.0.0.0/0")],
            &[("SCARAB_PLUGIN_BROKER_PEER", "pods:scarab:")],
            &[("SCARAB_DEV_PLUGIN_TOKENS", "not-an-id=tok")],
            &[("SCARAB_DEV_PLUGIN_TOKENS", "0123456789=")],
            &[("SCARAB_DEV_PLUGIN_TOKENS", "0123456789=a,abcdefabcd=a")],
            &[("SCARAB_DEV_PLUGIN_ALLOW_TAG", "maybe")],
            // A misspelled toleration field would be dropped and every
            // plugin Pod left Pending (git-bug 1b8202c).
            &[(
                "SCARAB_PLUGIN_PLACEMENT",
                r#"{"tolerations":[{"key":"k","efect":"NoSchedule"}]}"#,
            )],
            &[("SCARAB_PLUGIN_PLACEMENT", "tolerations: []")],
        ] {
            assert!(
                matches!(
                    plugins_from(pairs, true),
                    Err(ConfigError::InvalidPlugins(_))
                ),
                "{pairs:?}"
            );
        }
    }

    #[test]
    fn the_dev_plugin_knobs_exist_only_under_dev_insecure_and_are_loud() {
        for pairs in [
            &[("SCARAB_DEV_PLUGIN_TOKENS", "0123456789=secret")][..],
            &[("SCARAB_DEV_PLUGIN_ALLOW_TAG", "1")],
        ] {
            assert!(
                matches!(
                    plugins_from(pairs, false),
                    Err(ConfigError::InvalidPlugins(_))
                ),
                "{pairs:?}"
            );
        }
        let dev = plugins_from(
            &[
                (
                    "SCARAB_DEV_PLUGIN_TOKENS",
                    "0123456789=secret, abcdefabcd=other",
                ),
                ("SCARAB_DEV_PLUGIN_ALLOW_TAG", "1"),
            ],
            true,
        )
        .unwrap();
        assert!(dev.dev_allow_tag);
        let ids: Vec<&str> = dev.dev_tokens.iter().map(|(id, _)| id.as_str()).collect();
        assert_eq!(ids, vec!["0123456789", "abcdefabcd"]);

        let cfg = Config::resolve_from(
            &cli(Some("postgres://l/scarab")),
            dev_env(&[
                ("SCARAB_DEV_PLUGIN_TOKENS", "0123456789=dev-tok-7f3c9a1e"),
                ("SCARAB_DEV_PLUGIN_ALLOW_TAG", "1"),
            ]),
        )
        .unwrap();
        let warnings = cfg.boot_warnings().join("\n");
        assert!(warnings.contains("DEV PLUGIN TOKENS"), "{warnings}");
        assert!(warnings.contains("PLUGIN TAG INSTALLS"), "{warnings}");
        assert!(
            // A distinctive value: "secret" alone also matches field NAMES
            // such as `github_webhook_secret` in the Debug output.
            !format!("{cfg:?}").contains("dev-tok-7f3c9a1e"),
            "a dev token never reaches Debug output"
        );
    }

    #[test]
    fn listeners_clash_by_socket_not_by_string() {
        for (broker, api) in [
            ("0.0.0.0:8080", "0.0.0.0:8080"),
            ("127.0.0.1:8080", "0.0.0.0:8080"),
            ("0.0.0.0:8080", "127.0.0.1:8080"),
            ("[::]:8080", "0.0.0.0:8080"),
            ("10.0.0.5:8080", "10.0.0.5:8080"),
        ] {
            assert!(listeners_clash(broker, api), "{broker} vs {api}");
        }
        for (broker, api) in [
            ("0.0.0.0:8090", "0.0.0.0:8080"),
            ("127.0.0.1:8080", "10.0.0.5:8080"),
            ("[::1]:8080", "127.0.0.1:8080"),
        ] {
            assert!(!listeners_clash(broker, api), "{broker} vs {api}");
        }
    }

    #[test]
    fn only_the_api_roles_serve_the_broker() {
        assert!(Role::Converged.serves_broker());
        assert!(Role::Api.serves_broker());
        for role in [
            Role::Scheduler,
            Role::Executor,
            Role::Webhook,
            Role::Workspace,
        ] {
            assert!(!role.serves_broker(), "{role:?}");
        }
    }

    #[test]
    fn no_login_provider_may_mint_plugin_principal_ids() {
        assert!(!is_provider_id("plugin"));
        assert!(is_provider_id("plugins"));
    }

    /// ADR-0073 §10: the break-glass is a server-binary subcommand that
    /// needs only the database URL — given before or after the subcommand.
    #[test]
    fn the_break_glass_parses_with_only_a_database_url() {
        let cli = Cli::try_parse_from([
            "scarab-server",
            "admin",
            "reset-passkeys",
            "--principal",
            "github:42",
            "--reason",
            "lost laptop",
            "--database-url",
            "postgres://db/scarab",
        ])
        .unwrap();
        assert_eq!(
            cli.command,
            Some(ServerCommand::Admin {
                command: AdminCommand::ResetPasskeys {
                    principal: "github:42".into(),
                    reason: Some("lost laptop".into()),
                }
            })
        );
        assert_eq!(cli.database_url.as_deref(), Some("postgres://db/scarab"));
        // A principal is mandatory.
        assert!(Cli::try_parse_from(["scarab-server", "admin", "reset-passkeys"]).is_err());
        // No subcommand: serve, as before.
        assert_eq!(
            Cli::try_parse_from(["scarab-server"]).unwrap().command,
            None
        );
    }

    /// `scarab-server admin grant`: org, subject and role are mandatory.
    #[test]
    fn the_operator_grant_parses() {
        let cli = Cli::try_parse_from([
            "scarab-server",
            "admin",
            "grant",
            "--org",
            "acme",
            "--subject",
            "github:alice",
            "--role",
            "member",
            "--reason",
            "staging seed",
        ])
        .unwrap();
        assert_eq!(
            cli.command,
            Some(ServerCommand::Admin {
                command: AdminCommand::Grant {
                    org: "acme".into(),
                    subject: "github:alice".into(),
                    role: "member".into(),
                    if_absent: false,
                    reason: Some("staging seed".into()),
                }
            })
        );
        let seeded = Cli::try_parse_from([
            "scarab-server",
            "admin",
            "grant",
            "--org",
            "acme",
            "--subject",
            "github:alice",
            "--role",
            "member",
            "--if-absent",
        ])
        .unwrap();
        assert!(matches!(
            seeded.command,
            Some(ServerCommand::Admin {
                command: AdminCommand::Grant {
                    if_absent: true,
                    ..
                }
            })
        ));
        for missing in [
            ["--org", "acme", "--subject", "github:alice"],
            ["--org", "acme", "--role", "member"],
            ["--subject", "github:alice", "--role", "member"],
        ] {
            let mut argv = vec!["scarab-server", "admin", "grant"];
            argv.extend(missing);
            assert!(Cli::try_parse_from(argv).is_err(), "{missing:?}");
        }
    }
}
