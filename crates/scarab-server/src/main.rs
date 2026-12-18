//! # scarab-server — the converged API/worker process binary.
//!
//! One binary, selectable roles (ADR-0016). `converged` runs the API plus the
//! scheduler + executor background loop in a single process — ideal for dev and
//! small installs; the same code scales out by running roles as separate
//! replicas, since Postgres (the outbox) is the coordination bus. This binary is
//! a thin composition root over the [`scarab_server`] library.
//!
//! Boot is fail-closed (ADR-0048): every `SCARAB_*` knob is read and validated
//! by [`scarab_server::config`] before anything connects or binds, and a
//! startup report makes the operational posture legible on line one.

use std::sync::Arc;
use std::time::Duration;

use clap::{Parser, ValueEnum};

use scarab_db_postgres::PostgresDb;
use scarab_engine::{Clock, Db, Executor};
use scarab_executor_k8s::{K8sExecutor, PlacementConfig, ResultsEgress, WorkspaceFetch};
use scarab_executor_local::LocalExecutor;
use scarab_server::config::{Cli, Config, ExecutorKind, Role, StepUpMode, StoreConfig};
use scarab_server::state::health::DriverHealth;
use scarab_server::{
    converged, router, AppState, LogService, SecretInjectingExecutor, SystemClock,
};
use scarab_storage::ObjectStore;
use scarab_storage_s3::S3Storage;

/// Lifetime of the `browse`-scope workspace token this process mints for itself.
///
/// Short, because it is minted per request and never stored: the only thing the
/// window has to cover is one HTTP round trip to the workspace service plus clock
/// skew between the two Pods. Five minutes is generous for both and still means a
/// token captured off the wire is worthless almost immediately — unlike the
/// results token, which never expires at all (ADR-0061 D1.4 names that as one of
/// the three reasons this is a separate credential).
const BROWSE_TOKEN_TTL_SECS: i64 = 300;

/// The CAS sweeper's Depot durable-index probe (ADR-0067), adapting the one
/// [`scarab_workspace_client::WorkspaceClient`] this process holds to the
/// sweeper's [`scarab_server::retention::DepotDurableIndex`] seam (a newtype
/// because both the trait's home and the client are foreign to this bin).
/// Chunked `/have` durable answers per sweep pass; an error deliberately
/// keeps the torn-durability detector ON (see the seam's docs).
struct DepotDurableProbe(Arc<scarab_workspace_client::WorkspaceClient>);

#[async_trait::async_trait]
impl scarab_server::retention::DepotDurableIndex for DepotDurableProbe {
    async fn durable_missing(
        &self,
        blobs: Vec<String>,
        trees: Vec<String>,
    ) -> Result<
        (
            std::collections::HashSet<String>,
            std::collections::HashSet<String>,
        ),
        String,
    > {
        use scarab_storage::content::ContentSource;
        let blob_ids: Vec<scarab_storage::BlobHash> =
            blobs.into_iter().map(scarab_storage::BlobHash).collect();
        let tree_ids: Vec<scarab_storage::TreeHash> =
            trees.into_iter().map(scarab_storage::TreeHash).collect();
        let (mb, mt) = self
            .0
            .missing(&blob_ids, &tree_ids)
            .await
            .map_err(|e| e.to_string())?;
        Ok((
            mb.into_iter().map(|b| b.0).collect(),
            mt.into_iter().map(|t| t.0).collect(),
        ))
    }
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    // Before the runtime starts any thread: a thread takes its malloc arena
    // on its first allocation.
    cap_malloc_arenas();
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?
        .block_on(run())
}

/// Let glibc create at most two malloc arenas, unless the operator set
/// `MALLOC_ARENA_MAX` (or `glibc.malloc.arena_max` in `GLIBC_TUNABLES`).
///
/// glibc's default is 8 per CPU, and each arena keeps the memory freed in it
/// for its own thread's next allocation. A task here moves between the
/// runtime's threads, so a periodic pass that allocates a large working set
/// (the CAS GC mark: every object reachable from every retained workspace)
/// left its peak behind in a different arena each time, and the heap grew by
/// about one working set per pass until the Pod's limit killed it. With two
/// arenas a pass reuses what the last one freed.
#[cfg(all(target_os = "linux", target_env = "gnu"))]
fn cap_malloc_arenas() {
    const ARENAS: libc::c_int = 2;
    let operator_set = std::env::var_os("MALLOC_ARENA_MAX").is_some()
        || std::env::var("GLIBC_TUNABLES").is_ok_and(|t| t.contains("glibc.malloc.arena_max"));
    if !operator_set {
        // SAFETY: mallopt only sets an allocator parameter, and this runs
        // before the process starts a second thread.
        unsafe {
            libc::mallopt(libc::M_ARENA_MAX, ARENAS);
        }
    }
}

/// Other allocators (musl, macOS) have no per-thread arenas to cap.
#[cfg(not(all(target_os = "linux", target_env = "gnu")))]
fn cap_malloc_arenas() {}

async fn run() -> Result<(), Box<dyn std::error::Error>> {
    // Structured logging (ADR-0053): EnvFilter honors RUST_LOG; the JSON
    // formatter is the production default — SCARAB_LOG_FORMAT=text opts into
    // the human-readable dev format.
    {
        use tracing_subscriber::EnvFilter;
        let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
        if std::env::var("SCARAB_LOG_FORMAT").as_deref() == Ok("text") {
            tracing_subscriber::fmt().with_env_filter(filter).init();
        } else {
            tracing_subscriber::fmt()
                .with_env_filter(filter)
                .json()
                .init();
        }
    }

    // rustls 0.23 refuses to pick a process-level default CryptoProvider when
    // more than one backend is linked — and this binary links both: `ring`
    // (sqlx's `tls-rustls-ring`) and `aws-lc-rs` (pulled by object_store). Left
    // unset, the first TLS handshake — the kube client dialing the API server —
    // panics. Install `ring` explicitly (matching sqlx) before any TLS. The
    // Result is Err only if a provider is already installed; ignore it.
    let _ = rustls::crypto::ring::default_provider().install_default();

    let cli = Cli::parse();

    // Spec export: write openapi.json and exit. Runs BEFORE the config gate —
    // this path must stay DB-free (ADR-0048 carve-out for pure tooling).
    if let Some(path) = &cli.emit_openapi {
        std::fs::write(path, scarab_server::openapi_json())?;
        println!("wrote OpenAPI document to {path}");
        return Ok(());
    }

    // Cloud identity signing keys (ADR-0090): write a new set and exit. No
    // database, no configuration: run it once per install, then mount the
    // files and point the SCARAB_CLOUD_IDENTITY_* settings at them.
    if let Some(scarab_server::config::ServerCommand::Identity {
        command: scarab_server::config::IdentityCommand::Keygen { dir, name },
    }) = &cli.command
    {
        match scarab_server::config::generate_cloud_identity_keys(std::path::Path::new(dir), name) {
            Ok(files) => {
                println!(
                    "wrote the cloud identity signing keys (mode 0600):\n\
                     SCARAB_CLOUD_IDENTITY_TOKEN_KEY_FILE={}\n\
                     SCARAB_CLOUD_IDENTITY_CA_FILE={}\n\
                     SCARAB_CLOUD_IDENTITY_CA_KEY_FILE={}\n\
                     Set SCARAB_CLOUD_IDENTITY_ISSUER too, then `scarab identity export` \
                     prints what each cloud is given.",
                    files.token_key.display(),
                    files.ca.display(),
                    files.ca_key.display(),
                );
                return Ok(());
            }
            Err(e) => {
                eprintln!("scarab-server identity keygen: {e}");
                std::process::exit(1);
            }
        }
    }

    // Operator break-glass (ADR-0073 §10): straight at the database, before
    // the config gate — it needs nothing but the database URL, and it never
    // migrates. There is no route for this, and no `scarab` CLI command.
    if let Some(scarab_server::config::ServerCommand::Admin {
        command: scarab_server::config::AdminCommand::ResetPasskeys { principal, reason },
    }) = &cli.command
    {
        let Some(url) = cli.database_url.as_deref() else {
            eprintln!(
                "scarab-server admin reset-passkeys: set --database-url or SCARAB_DATABASE_URL"
            );
            std::process::exit(2);
        };
        let pg = PostgresDb::connect(url).await?;
        let operator = scarab_server::step_up::admin::OperatorInfo::current();
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as i64)
            .unwrap_or_default();
        match scarab_server::step_up::admin::reset_passkeys(
            &pg,
            principal,
            reason.as_deref(),
            &operator,
            now,
        )
        .await
        {
            Ok(done) => {
                println!(
                    "break-glass: removed {} passkey(s) of `{}` and revoked {} standing \
                     step-up confirmation(s); recorded as passkey.break_glass_reset \
                     (host {}, user {}). Their next passkey needs a fresh browser login.",
                    done.removed,
                    done.handle,
                    done.windows_revoked,
                    operator.host,
                    operator.os_user
                );
                return Ok(());
            }
            Err(e) => {
                eprintln!("scarab-server admin reset-passkeys: {e}");
                std::process::exit(1);
            }
        }
    }

    // Operator grant: seed a role binding straight in the database (a fresh
    // install's first members). Same shape as the break-glass above.
    if let Some(scarab_server::config::ServerCommand::Admin {
        command:
            scarab_server::config::AdminCommand::Grant {
                org,
                subject,
                role,
                if_absent,
                reason,
            },
    }) = &cli.command
    {
        let Some(url) = cli.database_url.as_deref() else {
            eprintln!("scarab-server admin grant: set --database-url or SCARAB_DATABASE_URL");
            std::process::exit(2);
        };
        let pg = PostgresDb::connect(url).await?;
        let operator = scarab_server::step_up::admin::OperatorInfo::current();
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as i64)
            .unwrap_or_default();
        match scarab_server::step_up::admin::grant_role(
            &pg,
            org,
            subject,
            role,
            *if_absent,
            reason.as_deref(),
            &operator,
            now,
        )
        .await
        {
            Ok(scarab_server::step_up::admin::OperatorGrant::Unchanged { subject }) => {
                println!("grant: `{subject}` already holds {role} in {org}; nothing changed.");
                return Ok(());
            }
            Ok(scarab_server::step_up::admin::OperatorGrant::Granted { subject, previous }) => {
                let was = match &previous {
                    None => "no role".to_string(),
                    Some(p) => match (&p.role, p.origin.as_str()) {
                        (None, _) => "revoked".to_string(),
                        (Some(r), "import") => format!("{r}, from a forge import"),
                        (Some(r), _) => r.clone(),
                    },
                };
                println!(
                    "grant: `{subject}` now holds {role} in {org} (was {was}); recorded as \
                     binding.operator_grant (host {}, user {}).",
                    operator.host, operator.os_user
                );
                return Ok(());
            }
            Ok(scarab_server::step_up::admin::OperatorGrant::Exists { subject, rows }) => {
                let held: Vec<String> = rows
                    .iter()
                    .map(|r| {
                        let scope = if r.project.is_empty() {
                            org.clone()
                        } else {
                            format!("{org}/{}", r.project)
                        };
                        match &r.role {
                            Some(role) => format!("{role} in {scope} ({})", r.origin),
                            None => format!("revoked in {scope}"),
                        }
                    })
                    .collect();
                println!(
                    "grant: `{subject}` already has a binding in {org}: {}; --if-absent, so \
                     nothing changed.",
                    held.join(", ")
                );
                return Ok(());
            }
            Err(e) => {
                eprintln!("scarab-server admin grant: {e}");
                // 3: the principal has not signed in yet — a caller can
                // tell that apart from a failure and ask them to.
                let code = if e.starts_with(scarab_server::step_up::admin::NO_PRINCIPAL) {
                    3
                } else {
                    1
                };
                std::process::exit(code);
            }
        }
    }

    // Operator Repairs (git-bug 38f1443): list the Diagnoses, or apply one,
    // straight at the database. Same shape as the grant above.
    if let Some(scarab_server::config::ServerCommand::Admin {
        command: scarab_server::config::AdminCommand::Repair { command },
    }) = &cli.command
    {
        std::process::exit(scarab_server::step_up::admin::repair::run(&cli, command).await);
    }

    // The startup gate: refuse to boot on invalid configuration, before any
    // socket binds or connection is made (ADR-0048).
    let config = match Config::resolve(&cli) {
        Ok(config) => config,
        Err(e) => {
            eprintln!("scarab-server: refusing to start: {e}");
            std::process::exit(1);
        }
    };
    for line in config.startup_report() {
        tracing::info!("startup: {line}");
        println!("startup: {line}");
    }
    // The dev escape hatch trades hard-fails for SCREAMING (ADR-0048): insecure
    // is opt-in and loud, never silent.
    for warning in config.boot_warnings() {
        tracing::warn!("{warning}");
        eprintln!("{warning}");
    }

    // Config smoke check: validated and reported; exit without side effects.
    if cli.dry_run {
        println!("(dry run — configuration valid; omit --dry-run to start)");
        return Ok(());
    }

    // ADR-0061: the workspace service is a DATA-plane role. It shares this
    // binary — one image, so server↔service version skew is structurally
    // impossible under one Helm release — but NOT the durable core. Since
    // ADR-0067 part 2 it DOES connect to the same Postgres (for derived,
    // rebuildable rows: drain records, write ledgers — `workspaced::serve`
    // builds its own pool), but it NEVER migrates: the control plane owns
    // every table's DDL, so a Depot rolled ahead of the control plane cannot
    // half-migrate anything. That deployment-ordering property is what the
    // old "never connects" guard was actually defending, and it survives.
    //
    // The early return is deliberately HERE, before anything below it runs.
    // Everything that follows is the durable core's composition root: it
    // migrates Postgres, connects and migrates the secrets store, reads the
    // cloud identity keys, and provisions forge connections — none of which the
    // workspace service has, needs, or may be allowed to do from N per-failure-
    // domain replicas. Do not move this down, and do not restructure the code
    // below it to make the role a branch: a branch is something a future edit
    // can fall through.
    if matches!(config.role, Role::Workspace) {
        return scarab_server::workspaced::serve(&config).await;
    }

    // The config gate guarantees the URL for every role (ADR-0048/ADR-0067),
    // so the type is a `String`, not an `Option` with a dispatch-site expect.
    let database_url = config.database_url.clone();

    // This replica's identity for leases + outbox claims (ADR-0051): MUST be
    // unique per process — identical owners would make every replica believe
    // it holds every lease (leader election + tail dedup would be void).
    // It carries the host name (the Pod name on k8s) so an operator, and the
    // fault tier's harness (ADR-0077 rank 2), can tell which Pod holds a lease
    // or an outbox claim; the uuid keeps it unique across restarts of one Pod.
    let replica_id = match std::env::var("HOSTNAME") {
        Ok(host) if !host.is_empty() => format!("scarab-server-{host}-{}", uuid::Uuid::new_v4()),
        _ => format!("scarab-server-{}", uuid::Uuid::new_v4()),
    };
    tracing::info!(replica_id = %replica_id, "replica identity for leases and outbox claims");

    // Durable store — mandatory, already guaranteed by the config gate.
    let pg = PostgresDb::connect(&database_url).await?;
    pg.migrate().await?;
    // ADR-0080 §6: handles that differ only in case were kept as separate
    // Principals by migration 0093. Say so at every boot until an operator
    // has dealt with them; nothing merges them automatically.
    match pg.case_duplicate_handles().await {
        Ok(groups) => {
            for group in groups {
                tracing::warn!(
                    handles = %group.join(", "),
                    "principals: these handles differ only in case; each is its own \
                     Principal (ADR-0080). Type them exactly in grants and approver lists"
                );
            }
        }
        Err(e) => {
            tracing::warn!(error = %e, "principals: could not check for case-only duplicate handles")
        }
    }
    // Keep a typed handle so the same Postgres adapter can back the `Db` port
    // and every store port it implements (governance, policies, …).
    let pg = Arc::new(pg);
    let db: Arc<dyn Db> = pg.clone();

    // Object store: MinIO/S3 when SCARAB_S3_BUCKET is set (the dev harness /
    // prod), else the EXPLICITLY chosen local directory — the config gate
    // refused to boot without one or the other (ADR-0067 part 1: the object
    // store is a hard requirement, never a silent fallback). One S3Storage backs
    // BOTH ports: the log/artifact ObjectStore and the workspace Cas
    // (ADR-0029/0045).
    // The CAS-leg parallelism comes from validated config (ADR-0061 s2), not from
    // an ambient env read inside the adapter — so `startup_report()` above has
    // already told the operator which value is live.
    let storage = Arc::new(
        match &config.store {
            StoreConfig::S3(s3) => S3Storage::s3(
                s3.bucket.clone(),
                &s3.endpoint,
                &s3.region,
                s3.static_keys
                    .as_ref()
                    .map(|(a, s)| (a.as_str(), s.as_str())),
            )?,
            StoreConfig::LocalDir(dir) => S3Storage::local(dir)?,
        }
        .with_concurrency(config.cas_concurrency),
    );
    let store: Arc<dyn ObjectStore> = storage.clone();
    // The COLD tier: object storage, direct. This is the durable one — ADR-0061's
    // retention table gives it a TTL and calls it "the guarantee users are given".
    let cold_cas: Arc<dyn scarab_storage::Cas> = storage;

    // The Depot client (ADR-0061/0067): ONE client, two jobs. Its
    // `cache_only_cas` twin is the warm tier of the tiered READ handle below;
    // held concretely it is also the executor's drain-rendezvous handle,
    // because reading a fence's drain record back (`drain_record`) is a
    // client capability, not a `Cas` port method.
    //
    // The token is minted **per request**, in `browse` scope, for this process's
    // own use (`workspace_token::browse_claims`). Per-request rather than once at
    // boot because a token has an `exp`: a server that minted one at startup
    // would start 401-ing a day later from nothing anyone changed, and minting
    // one with no meaningful expiry would rebuild the results token's wart that
    // ADR-0061 D1.4 refused to inherit.
    let depot_client: Option<Arc<scarab_workspace_client::WorkspaceClient>> =
        config.workspace.as_ref().map(|ws| {
            use scarab_executor_k8s::workspace_token;
            let secret = ws.token_secret.clone();
            Arc::new(
                scarab_workspace_client::WorkspaceClient::with_minted_token_tuned(
                    ws.url.clone(),
                    move || {
                        let now = std::time::SystemTime::now()
                            .duration_since(std::time::UNIX_EPOCH)
                            .map(|d| d.as_secs() as i64)
                            .unwrap_or(0);
                        workspace_token::mint(
                            &secret,
                            &workspace_token::browse_claims(now + BROWSE_TOKEN_TTL_SECS),
                        )
                    },
                    // Fail FAST (ticket e140121): this client's warm reads sit
                    // under a TieredCas that falls through to the cold tier on
                    // `Backend`, so during a Depot outage a tight bound turns
                    // every warm leg into a quick cold read instead of a
                    // stalled request the whole control plane queues behind.
                    // The in-Pod helpers keep the patient lib defaults.
                    scarab_workspace_client::HttpTuning {
                        connect: std::time::Duration::from_secs(2),
                        read_idle: std::time::Duration::from_secs(10),
                    },
                ),
            )
        });

    // The workspace `Cas` this process hands to Browse, the GC mark walk, the
    // rerun-widening oracle and the debug pod (ADR-0061 D1.6) — and the READ
    // half of the executor's drain.
    //
    // WARM = the workspace service, over HTTP. COLD = the object store above,
    // direct. **This is a read-and-repair handle now, not a write path**
    // (ADR-0064 control-plane half):
    //
    //  * **reads fall through to cold** when the service is unreachable. This
    //    process already holds object-store credentials, so going direct crosses
    //    no trust boundary and creates no second data path for Steps — the
    //    literal reading of "a warm miss is slower, never wrong". Note this is
    //    the OPPOSITE of a Step Pod, which must fail closed: a Pod has no
    //    credentials, by design (ADR-0042).
    //  * **the drain does NOT write through it.** The drain is in-Pod since
    //    git-bug 212bb13: `scarab-wsfetch` ingests /workspace straight to the
    //    Depot under its fenced token, durable bytes stream into the fence's
    //    PACKS as they arrive, and the drain record's index transaction is
    //    the durability gate (ADR-0067 part 4 — the flush RPC and the second
    //    pass it implied are deleted). This process only reads the record
    //    back (`drain_record`) and classifies.
    //  * **stray writes** (`put_blob`/`put_tree` from anything that is not the
    //    drain) keep the old cold-first rule: cold decides success, a warm
    //    failure is a warning plus a counter. The warm leg is the
    //    `cache_only_cas` twin: a fenceless PUT opens no pack and can never
    //    be durable on the Depot, so the cache-only label states on the wire
    //    what was always true — the durable copy is the direct cold write.
    // The rerun-widening oracle's OWN handle (git-bug 4afaa3e amendment F1):
    // same warm + cold legs, but with `WarmReadErrors::Propagate`. The
    // Depot answers presence over its warm cache + pack index, so a warm-leg
    // NotFound is definitive — but a warm-leg ERROR (Depot down, rolling,
    // 500ing) must propagate: falling through would consult only LOOSE cold
    // objects, answer a definitive NotFound for packed content, and launder an
    // outage into "expired" — widening a rerun back to `clone` because of a
    // restart. Propagated, the error reaches `CasSnapshots`' "a transient error
    // is not proof of expiry" guard, which assumes present. The CAS GC reads
    // through this handle too: its mark walk forgets a root it reads as
    // NotFound, so a fall-through read during a Depot outage erased the
    // snapshot of every recorded Step (chaos `depot-down`, 2026-12-12).
    // Propagated, the error aborts the pass instead. Browse keeps the
    // fall-through handle below: for it a stale-but-served answer beats a 404.
    let widening_cas: Option<Arc<dyn scarab_storage::Cas>> = depot_client.as_ref().map(|client| {
        Arc::new(scarab_storage::tiered::TieredCas::new(
            Arc::new(client.cache_only_cas()),
            cold_cas.clone(),
            scarab_storage::tiered::WarmReadErrors::Propagate,
        )) as Arc<dyn scarab_storage::Cas>
    });
    let workspace_cas: Arc<dyn scarab_storage::Cas> = match &depot_client {
        Some(client) => {
            tracing::info!(
                url = %config.workspace.as_ref().map(|ws| ws.url.as_str()).unwrap_or_default(),
                "workspace snapshots: warm = the workspace service (cache-only leg), cold = \
                 the object store, direct (ADR-0061 D1.6 reads fall through to cold; drains \
                 are in-Pod into the Depot's packs — ADR-0067, no flush pass)"
            );
            Arc::new(scarab_storage::tiered::TieredCas::new(
                Arc::new(client.cache_only_cas()),
                cold_cas,
                scarab_storage::tiered::WarmReadErrors::FallThrough,
            ))
        }
        // No service configured: the object store IS the whole store. The
        // executor already refuses to launch a step that inherits a workspace in
        // this state (fail-closed) and its drain writes this handle directly
        // (durable by construction), so this path serves Browse and GC over
        // pre-ADR-0061 snapshots and drain-less dev.
        None => cold_cas,
    };
    let clock: Arc<dyn Clock> = Arc::new(SystemClock);

    // Secrets store (envelope-encrypted, ADR-0014): built up-front — before the
    // driver — so the launch path can resolve and inject env-scoped secrets
    // (ADR-0037). The KEK comes from the validated config; its absence is only
    // possible under SCARAB_DEV_INSECURE, already warned about above.
    let master_keys = match &config.master_keys {
        // First key = active writer, the rest decrypt-only (f37463a). Config
        // already rejected duplicates, so construction cannot fail here.
        Some(keys) => scarab_secrets_postgres::MasterKeySet::new(keys.clone())?,
        // Dev-insecure ephemeral: a one-key set, loud-warned above.
        None => {
            let mut key = [0u8; 32];
            rand::RngCore::fill_bytes(&mut rand::rngs::OsRng, &mut key);
            scarab_secrets_postgres::MasterKeySet::single(key)
        }
    };
    // Kept concrete as well: the same KEK envelope seals pending step-up
    // requests and derives the step-up digest key (ADR-0073 §5).
    // The value ledger seals under the same keys; its rows count toward the
    // rotation metric below.
    let ledger_keys = scarab_secrets_postgres::KeySealer::new(master_keys.clone());
    let mut secrets_under_old_keys = 0;
    let pg_secrets: Arc<scarab_secrets_postgres::PostgresSecrets> = {
        let s =
            scarab_secrets_postgres::PostgresSecrets::connect(&database_url, master_keys).await?;
        s.migrate().await?;
        // Boot rewrap sweep (f37463a): converge every row to the active key,
        // on EVERY core replica — the per-row CAS makes concurrent sweeps
        // safe and the work converges to zero, so no leader lease. A sweep
        // failure never blocks boot: reads still rewrap lazily.
        match s.rewrap_all(config.dev_insecure).await {
            Ok(sum) => {
                tracing::info!(
                    "secrets rewrap sweep: {} rewrapped, {} legacy rows upgraded, \
                     {} lost races, {} unreadable (skipped), {} still under \
                     non-active keys",
                    sum.rewrapped,
                    sum.upgraded_legacy,
                    sum.lost_races,
                    sum.unreadable,
                    sum.remaining,
                );
                secrets_under_old_keys = sum.remaining;
            }
            Err(e) => tracing::warn!(
                "secrets rewrap sweep failed (boot continues; reads rewrap lazily): {e}"
            ),
        }
        Arc::new(s)
    };
    // The log pipeline seals each unit's value ledger under the same master
    // keys, so every replica opens what any replica sealed (git-bug 2d78464).
    let logs = Arc::new(
        LogService::new(store.clone(), db.clone())
            .with_clock(clock.clone())
            .with_sealer(pg_secrets.clone() as Arc<dyn scarab_secrets::Sealer>)
            .with_automata_budget(config.log_automata_budget_mib as usize * 1024 * 1024),
    );
    // Ledger generations under an old key cannot be rewrapped; they live at
    // most a day. Remove an old key only once this metric reads 0 on every
    // replica.
    match scarab_server::logs::ledger_rows_under_nonactive_key(db.as_ref(), &ledger_keys).await {
        Ok(n) => {
            if n > 0 {
                tracing::info!(
                    "{n} log value-ledger generations are still sealed under a non-active \
                     master key; they are purged within a day of their step's end"
                );
            }
            secrets_under_old_keys += n;
        }
        Err(e) => tracing::warn!("counting log value ledgers under non-active keys failed: {e}"),
    }
    scarab_server::metrics::set_secrets_rows_under_nonactive_key(secrets_under_old_keys);
    let secrets: Arc<dyn scarab_secrets::SecretProvider> = pg_secrets.clone();

    // Retention sweeper (ADR-0050): leader-gated, prunes terminal runs' log
    // blobs + index past the class TTL. Non-terminal (incl. gate-suspended)
    // runs are never eligible by construction; metadata is retained.
    if config.role.runs_driver() {
        // The step Pod sweep (git-bug 986542a) needs the step namespace: a
        // kube client of its own, like the debug shell's below. Any other
        // executor leaves no Pods, so the sweep does not run; no reachable
        // cluster means the driver is off too (reported there).
        let step_pods = match config.executor {
            ExecutorKind::K8s => match K8sExecutor::connect(config.namespace.clone()).await {
                Ok(exec) => Some(scarab_server::step_pods::StepPodSweep {
                    cluster: Arc::new(
                        exec.with_buildkit_process_sandbox(config.buildkit_process_sandbox),
                    ),
                    grace_ms: i64::from(config.retention_step_pod_minutes) * 60 * 1000,
                }),
                Err(e) => {
                    tracing::warn!(error = %e, "step pod sweep off: no kubernetes cluster reachable");
                    None
                }
            },
            ExecutorKind::Local => None,
        };
        let step_pod_sweep_on = step_pods.is_some();
        scarab_server::retention::spawn_sweeper(
            db.clone(),
            // The strict handle: a Depot outage aborts a GC pass rather than
            // reading as "every root is missing".
            widening_cas
                .clone()
                .unwrap_or_else(|| workspace_cas.clone()),
            Arc::clone(&store),
            clock.clone(),
            replica_id.clone(),
            scarab_server::retention::RetentionConfig {
                log_ttl_ms: (config.retention_log_days as i64) * 24 * 60 * 60 * 1000,
                artifact_ttl_ms: (config.retention_artifact_days as i64) * 24 * 60 * 60 * 1000,
                webhook_delivery_ttl_ms: (config.retention_webhook_delivery_days as i64)
                    * 24
                    * 60
                    * 60
                    * 1000,
            },
            scarab_server::retention::GcConfig {
                workspace_ttl_ms: (config.retention_workspace_days as i64) * 24 * 60 * 60 * 1000,
                // Never sweep objects younger than a day: protects an
                // in-flight ingest whose root is not yet recorded.
                grace_ms: 24 * 60 * 60 * 1000,
            },
            // The Depot durable-index probe (ADR-0067): durable drains write
            // packs, not loose objects, so the sweep must ask the pack index
            // before alarming a marked object as torn-cold residue. No Depot
            // configured = loose listing alone, status quo (this handle also
            // being how the drain-less shape is detected).
            depot_client.as_ref().map(|c| {
                Arc::new(DepotDurableProbe(c.clone()))
                    as Arc<dyn scarab_server::retention::DepotDurableIndex>
            }),
            // The CredentialBroker journal (ADR-0072 §5): its retention window.
            Some(pg.clone() as Arc<dyn scarab_plugin::PluginStore>),
            // PluginApi's expired handles and its journal (ADR-0086 §4).
            Some(pg.clone() as Arc<dyn scarab_plugin::DelegatedCallStore>),
            // Plugin frame sessions no longer live.
            Some(pg.clone() as Arc<dyn scarab_plugin::PluginFrameSessionStore>),
            // Orphaned PluginConnection credentials (git-bug 4711823).
            Some(secrets.clone()),
            // Step-up rows (ADR-0073): expired challenges and confirmations,
            // settled requests after 30 days. Nothing is deleted from the
            // security event log; the sweep appends `request.failed` to it
            // for a request left executing.
            Some((
                pg.clone() as Arc<dyn scarab_identity::ChallengeStore>,
                pg.clone() as Arc<dyn scarab_identity::StepUpStore>,
                pg.clone() as Arc<dyn scarab_identity::OrgSecurityEventLog>,
            )),
            step_pods,
            // Expired OAuth authorization codes (ADR-0086 §7), when the
            // authorization server is on.
            config
                .oauth_server
                .is_some()
                .then(|| pg.clone() as Arc<dyn scarab_identity::OAuthStore>),
            Some(pg.clone() as Arc<dyn scarab_forge::GithubAppStore>),
            Duration::from_secs(300),
        );
        if step_pod_sweep_on {
            tracing::info!(
                namespace = %config.namespace,
                grace_minutes = config.retention_step_pod_minutes,
                "step pod sweep on (deletes a finished Run's Pods after the grace; \
                 Pods of Runs this database does not know are left alone)"
            );
        }
        tracing::info!(
            "retention sweeper on (logs {}d, workspace CAS {}d mark-sweep; metadata retained, ADR-0050)",
            config.retention_log_days,
            config.retention_workspace_days,
        );

        // Committed-fence expiry (git-bug 6499fb1, ADR-0065/0067): the
        // control plane selects AND executes — pointers only; the Depot's
        // rowless reclaimer collects the bytes a cadence later. On its own
        // small pool (a composition-root concern: `PgDb`'s pool stays
        // private, and the pass holds one connection for the reclaimer's
        // advisory lock plus one per victim transaction), on the sweeper's
        // cadence; cross-replica and cross-pass serialization is the
        // advisory lock itself, so no lease is needed.
        let expiry_pool = sqlx::postgres::PgPoolOptions::new()
            .max_connections(2)
            .connect_lazy(&database_url)
            .map_err(|e| format!("depot expiry pool: {e}"))?;
        // The per-run TTL source (ADR-0065 s2): the operator RetentionProfile
        // registry over the flat env fallbacks. A bad path/parse/validation
        // is a boot failure (ADR-0048), mirroring the placement config.
        let flat_ttls = scarab_server::depot_expiry::ExpiryTtls {
            pack_ttl_secs: (config.retention_pack_days as i64) * 24 * 60 * 60,
            workspace_ttl_secs: (config.retention_workspace_days as i64) * 24 * 60 * 60,
        };
        let retention_registry = match &config.retention_config_file {
            Some(path) => {
                let raw = std::fs::read_to_string(path)
                    .map_err(|e| format!("cannot read SCARAB_RETENTION_CONFIG_FILE {path}: {e}"))?;
                let file: scarab_server::depot_expiry::RetentionConfigFile =
                    serde_yaml::from_str(&raw)
                        .map_err(|e| format!("invalid retention config {path}: {e}"))?;
                scarab_server::depot_expiry::RetentionRegistry::new(file.profiles, flat_ttls)
                    .map_err(|e| format!("invalid retention config {path}: {e}"))?
            }
            None => scarab_server::depot_expiry::RetentionRegistry::flat(flat_ttls),
        };
        scarab_server::depot_expiry::spawn_expiry(
            expiry_pool,
            retention_registry,
            Duration::from_secs(300),
        );
        tracing::info!(
            "depot committed-fence expiry on (packs {}d default, per-run RetentionProfile \
             honoured; pin wins, borrow edges gate, pre-epoch floor — git-bug 6499fb1)",
            config.retention_pack_days,
        );
    }

    // The cloud identity signing keys (ADR-0090): three files, read once
    // here. A file that cannot be read, a weak key or a CA that is not a CA
    // (or whose key is another's) is a boot failure.
    let cloud_identity_signer = match &config.cloud_identity {
        Some(c) => Some(Arc::new(c.load_signer()?)),
        None => None,
    };

    // Operator placement config (ADR-0055): the cluster baseline + named
    // PlacementProfile registry, one gitops-managed file. A bad path/parse is a
    // boot failure (ADR-0048), mirroring the files above. Empty when unset.
    let placement: PlacementConfig = match &config.placement_config_file {
        Some(path) => {
            let raw = std::fs::read_to_string(path)
                .map_err(|e| format!("cannot read SCARAB_PLACEMENT_CONFIG_FILE {path}: {e}"))?;
            serde_yaml::from_str(&raw)
                .map_err(|e| format!("invalid placement config {path}: {e}"))?
        }
        None => PlacementConfig::default(),
    };
    placement
        .validate()
        .map_err(|e| format!("invalid placement config: {e}"))?;
    for warning in placement.warnings() {
        tracing::warn!("{warning}");
    }

    // Declarative connections (ADR-0060 part D): the `connections:` block is
    // ALREADY parsed, validated and credential-resolved by the config gate — so
    // all that remains is applying it to the registry. Config-owned connections
    // are provisioned as real registry rows (so the forge router, the clone-step
    // enricher and webhook resolution need no special case), and a connection
    // declared in config that already exists as a DB-owned row is a single-owner
    // collision that REFUSES the boot rather than picking a winner.
    // The production forge (ADR-0046) and the deployment's credential
    // overrides: the App PEM from env/file OVERRIDES the DB-stored `_forge`
    // credential (enh 245a99c), so a fresh DB (or a GitOps deploy) needs no
    // reseed PUT; a bad `..._FILE` path is a boot failure (ADR-0048).
    let (registry_forge, credential_overrides) =
        scarab_server::forge::router::RegistryForge::from_config(
            &config,
            pg.clone(),
            secrets.clone(),
            pg.clone(),
        )?;
    // The repositories `scarab.connections` binds: their schedules are
    // indexed once the server is up, below.
    let declared_repos = {
        let provisioned = scarab_server::forge::connections_config::provision(
            pg.as_ref(),
            secrets.as_ref(),
            &config.connections,
        )
        .await
        .map_err(|e| format!("refusing to start: {e}"))?;
        if !provisioned.owned.is_empty() {
            let bound: Vec<String> = provisioned
                .bound
                .iter()
                .map(|r| format!("{}/{}", r.owner, r.name))
                .collect();
            tracing::info!(
                connections = ?provisioned.owned,
                bound = ?bound,
                "startup: provisioned config-owned forge connections (ADR-0060 part D)"
            );
        }
        // Ownership released, not deleted: a Project (and its Environments,
        // secrets, RBAC) hangs off a repo binding, so undeclaring a connection
        // hands it back to the UI instead of destroying governance.
        // A config-declared connection moved to another host (flow audit
        // L32): the old host holds its webhook secret, so it gets a new one;
        // the startup move makes it and registers the hooks on the new host.
        for id in &provisioned.rehosted {
            tracing::warn!(
                connection = %id,
                "startup: the connection's base_url changed: its webhook secret is replaced \
                 and its hooks are registered on the new host"
            );
        }
        for (declared, bound) in &provisioned.refused_spellings {
            tracing::warn!(
                declared = %declared,
                enabled = %bound,
                "startup: the `connections:` config declares a repository whose other spelling \
                 is enabled; a repository's name is matched ignoring case, so it is left \
                 unbound. Declare it as it is enabled, or take the other spelling out first"
            );
        }
        for (declared, bound) in &provisioned.declared_elsewhere {
            tracing::warn!(
                declared = %declared,
                bound_through = %bound,
                "startup: the `connections:` config declares a repository that is bound through \
                 another connection of its Org (it was moved); it stays where it is. Take it out \
                 of this connection's `repos:`, or move it back on the Repairs page"
            );
        }
        for rows in &provisioned.twice_bound {
            // How to remove each spelling: a connection made in Settings
            // disables it there; one declared in `scarab.connections`
            // cannot be disabled, and taking a spelling out of `repos:`
            // does not unbind it.
            let how: Vec<String> = rows
                .iter()
                .map(|r| {
                    let (owner, name) = r.repo.split_once('/').unwrap_or((&r.repo, ""));
                    if r.managed_by_config {
                        format!(
                            "{} (connection `{}`, declared in scarab.connections): take it out \
                             of the connection's `repos:`, then DELETE FROM forge_repos WHERE \
                             connection_id = '{}' AND owner = '{owner}' AND name = '{name}'",
                            r.repo, r.connection, r.connection
                        )
                    } else {
                        format!(
                            "{} (connection `{}`): Disable on its Settings tab, or DELETE \
                             /v1/connections/{}/repos/{owner}/{name}",
                            r.repo, r.connection, r.connection
                        )
                    }
                })
                .collect();
            tracing::warn!(
                spellings = %how.join("; "),
                "startup: one repository is enabled under more than one spelling, bound before \
                 a second spelling was refused; they share one Project's overlays, grants and \
                 secrets. Remove each spelling the forge no longer names, as given for it \
                 (\"Two spellings of one repository\" on the Deploy with Helm page)"
            );
        }
        for id in &provisioned.released {
            tracing::warn!(
                connection = %id,
                "startup: connection is no longer declared in config — ownership released \
                 to the database; it is now editable/deletable in Settings"
            );
        }
        provisioned.bound
    };

    // The production forge (ADR-0046): a registry-routed ForgePort — each call
    // resolves its repo through the ForgeConnection registry, constructs the
    // vendor adapter (GitHub App/token, Forgejo token) with credentials
    // fetched at use-time via the one resolution path (deployment override →
    // SecretProvider, ADR-0060 part D), and cached per connection.
    // One instance, two ports: the repo-routed `ForgePort` every run path uses,
    // and the connection-scoped `ForgeAdapters` the ADR-0060 onboarding endpoints
    // need (a connection with nothing bound yet has no repo to route through).
    // They share the adapter cache by construction.
    let registry_forge = Arc::new(registry_forge);
    let forge: Arc<dyn scarab_forge::ForgePort> = registry_forge.clone();
    // Startup validation (ADR-0046): every registered connection's credential
    // must resolve. A credential the DEPLOYMENT supplies (a config-declared
    // `credential.env`/`file`, or the kind-wide App PEM) is already in hand and
    // needs no secret store — the same override table the forge router uses
    // answers that, so the audit and the runtime can never disagree. Anything
    // else must resolve from SecretProvider, and missing material is a loud
    // DEGRADED warning: only the running server can PUT it, so refusing the boot
    // would deadlock a fresh database.
    {
        use scarab_forge::ForgeConnectionStore;
        match pg.list_connections().await {
            Ok(conns) => {
                for conn in conns {
                    if let Err(e) =
                        scarab_server::forge::connections_config::resolve_connection_credential(
                            &credential_overrides,
                            Some(secrets.as_ref()),
                            &conn,
                        )
                        .await
                    {
                        tracing::warn!(
                            connection = %conn.id,
                            credential_ref = %conn.credential_ref,
                            error = %e,
                            "startup: DEGRADED — forge connection credential unavailable"
                        );
                    }
                }
            }
            Err(e) => tracing::warn!(error = %e, "startup: could not list forge connections"),
        }
    }

    // Results egress (ADR-0042): a shared HMAC secret both mints the k8s
    // sidecar's fence token and verifies it at the ingest endpoint.
    let results_egress = config.results_egress.as_ref().map(|egress| ResultsEgress {
        base_url: egress.api_url.clone(),
        token_secret: egress.token_secret.clone(),
        sidecar_image: egress.sidecar_image.clone(),
    });

    // Background scheduler + executor loop. The k8s backend best-effort
    // connects (without a reachable cluster the driver is skipped — a degraded
    // state, reported loudly); the local backend needs nothing but a working
    // host (dev/CLI, ADR-0036).
    let mut driver_handle: Option<tokio::task::JoinHandle<()>> = None;
    let mut ledger_sweep_handle: Option<tokio::task::JoinHandle<()>> = None;
    let mut identity_refresh_handle: Option<tokio::task::JoinHandle<()>> = None;
    let mut attempt_watch_handle: Option<tokio::task::JoinHandle<()>> = None;
    // The Attempts whose step Pod changed (GH 287): the k8s attempt watch
    // records them, the driver's reconcile polls them without waiting out
    // their claim. Empty on the local executor, which has no watch.
    let attempt_wakes = scarab_engine::AttemptWakes::new();
    // The driver's health, shared with `/livez` (git-bug afa9f07).
    let mut driver_health: Option<Arc<DriverHealth>> = None;
    // What the startup check of BuildKit's process sandbox tells org admins
    // (git-bug dfa1b5f): set by the check every replica runs, below.
    let build_sandbox_warning = scarab_server::config::BuildSandboxWarning::default();
    if config.role.runs_driver() {
        let executor: Option<Arc<dyn Executor>> = match config.executor {
            ExecutorKind::Local => {
                tracing::info!("using the local (host-process) executor — dev/CLI backend");
                // What it does not do, said once (git-bug 869e9e3, X3).
                tracing::warn!(
                    "the local executor ignores these step settings: privileged, \
                     add_capabilities, run_as_root, resources, placement_profiles, k8s_overlay, \
                     artifacts, cache, outputs and cloud identities (no token is \
                     delivered); use the k8s executor for a run that needs them"
                );
                Some(Arc::new(
                    LocalExecutor::new().with_default_step_timeout_secs(config.step_timeout_secs),
                ))
            }
            ExecutorKind::K8s => match K8sExecutor::connect(config.namespace.clone()).await {
                Ok(mut exec) => {
                    exec = exec
                        .with_default_step_timeout_secs(config.step_timeout_secs)
                        .with_unschedulable_grace_secs(config.unschedulable_grace_secs)
                        .with_buildkit_process_sandbox(config.buildkit_process_sandbox)
                        .with_credential_server_image(config.credential_server_image.clone())
                        // Workspace flow (ADR-0029/0045): materialize `needs`
                        // into /workspace, snapshot it back after the step.
                        // This is the drain's READ half (tiered, falls through
                        // to cold); the WRITE half is the Depot handle below.
                        .with_workspace_cas(workspace_cas.clone())
                        // Artifact harvest (ADR-0052): /scarab/artifacts →
                        // object blobs + Pod-annotation metadata.
                        .with_artifact_store(store.clone())
                        // Placement (ADR-0055): baseline + PlacementProfile registry.
                        .with_placement(placement.clone());
                    // The workspace service (ADR-0061 s3-feed): a Step with
                    // `needs:` is provisioned by an init container that dials it
                    // directly. Without this the executor REFUSES to launch such a
                    // step (fail-closed) rather than run it against a silently
                    // empty /workspace — the old control-plane exec-tar feed is
                    // deleted, not kept as a fallback.
                    if let Some(ws) = &config.workspace {
                        exec = exec.with_workspace_service(launch_workspace_fetch(ws));
                        // The drain's read-back half (ADR-0067): the Pod's
                        // helper drains straight into packs on the Depot; the
                        // control plane only reads the drain record through
                        // this client — a success record already MEANS durable.
                        if let Some(client) = &depot_client {
                            exec = exec.with_workspace_depot(client.clone());
                        }
                        tracing::info!(
                            url = %ws.url,
                            image = %ws.fetcher_image,
                            "workspace fetcher enabled (ADR-0061 s3-feed; EAGER — the node \
                             driver replaces this)"
                        );
                    } else {
                        tracing::warn!(
                            "no workspace service configured (SCARAB_WORKSPACE_TOKEN_SECRET \
                             unset): steps that inherit a workspace will be REFUSED at launch \
                             (ADR-0061)"
                        );
                    }
                    if let Some(egress) = results_egress.clone() {
                        exec = exec.with_results_egress(egress);
                        tracing::info!("results egress sidecar enabled (ADR-0042)");
                    } else {
                        // Git-bug 869e9e3, RS4.
                        tracing::warn!(
                            "no results egress configured (SCARAB_RESULTS_TOKEN_SECRET unset): \
                             no step's results reach the server, so a step that declares \
                             `results:` fails, and `${{{{ outputs.… }}}}` reads nothing"
                        );
                    }
                    let wakes = attempt_wakes.clone();
                    attempt_watch_handle = exec.spawn_attempt_watch(move |(run, step, attempt)| {
                        wakes.wake(
                            &scarab_engine::RunId(run),
                            &scarab_engine::StepId(step),
                            &scarab_engine::AttemptId(attempt),
                        )
                    });
                    Some(Arc::new(exec) as Arc<dyn Executor>)
                }
                Err(e) => {
                    tracing::warn!(error = %e, "startup: DEGRADED — no kubernetes cluster reachable; driver not started");
                    None
                }
            },
        };
        if let Some(executor) = executor {
            // The executor stack: Forge(SecretInjecting(Ledger(backend))).
            // The ledger layer records each launch's mounted values before
            // the backend writes them (git-bug 2d78464).
            let executor: Arc<dyn Executor> = scarab_server::build_executor_stack(
                executor,
                logs.clone(),
                clock.clone(),
                |ledger| {
                    // Inject env-scoped secrets into deploy-run pods at launch
                    // (ADR-0037).
                    let mut secret_exec = SecretInjectingExecutor::new(
                        ledger,
                        db.clone(),
                        secrets.clone(),
                        logs.clone(),
                    )
                    // ADR-0071 §2: re-admit a deploy step at the point its
                    // Environment's credentials would be used.
                    .with_environment_governance(pg.clone())
                    // ADR-0076 §6: a yanked library version never launches.
                    .with_libraries(pg.clone())
                    // ADR-0075 §3: the `step.admit` decision at each launch,
                    // recorded once per Attempt.
                    .with_policies(pg.clone())
                    // ADR-0080 §3: a recorded approver set compares as ids.
                    .with_identities(pg.clone())
                    // ADR-0090: the cloud identities a Step asks for, decided
                    // again at each launch.
                    .with_cloud_identities(pg.clone(), cloud_identity_signer.clone());
                    // ADR-0090: a `certificate` identity's credential comes
                    // from the plugin that serves it, which runs only with
                    // plugins on.
                    if config.plugins.enabled {
                        secret_exec = secret_exec.with_step_credentials(Arc::new(
                            scarab_server::exec::step_credential::StepCredentialExchanger::new(
                                pg.clone(),
                                pg.clone(),
                                config.plugins.namespace.clone(),
                                clock.clone(),
                            ),
                        ));
                    }
                    // flow audit 0.14.0 L9: at a timer release an approval
                    // counts only while its approver holds Write on the
                    // Project and has not left the org since. With
                    // authentication off every caller is an Owner.
                    if !config.oauth.is_empty() {
                        secret_exec = secret_exec.with_approver_standing(
                            pg.clone(),
                            config
                                .oauth
                                .iter()
                                .flat_map(|p| p.owners.iter().cloned())
                                .collect(),
                            pg.clone(),
                        );
                    }
                    secret_exec
                },
                // Mint a Step's forge credential at each launch and revoke it
                // when its Attempt ends (ADR-0076 §9), from the unit's ledger.
                |with_secrets, ledger_logs| {
                    scarab_server::forge_token::ForgeCredentialExecutor::new(
                        with_secrets,
                        forge.clone(),
                        ledger_logs,
                    )
                    // A `registry_auth` Step's credential (ADR-0018): scoped
                    // REGISTRY_AUTH secret first, forge-derived credential as
                    // fallback.
                    .with_secrets(secrets.clone())
                    // A yanked library Step is refused before its forge
                    // credential or registry auth is asked for (ADR-0076 §6).
                    .with_libraries(db.clone(), pg.clone())
                    // So is a deploy Step whose Environment no longer admits
                    // its Project (ADR-0071 §2).
                    .with_environment_governance(db.clone(), pg.clone())
                    .with_identities(pg.clone())
                },
            );
            // Local host processes finish instantly, so re-poll them quickly; k8s
            // Pods take time, so the default window avoids thundering re-claims.
            // A short window is safe either way — `launch` is idempotent (ADR-0021).
            let visibility_ms = match config.executor {
                ExecutorKind::Local => 1_000,
                ExecutorKind::K8s => 30_000,
            };
            // Forge-status posting (ADR-0046): the registry-routed forge posts
            // Running/Succeeded/Failed commit statuses with run deep-links.
            let health = Arc::new(DriverHealth::with_limits(
                Duration::from_secs(config.driver_stall_cutoff_secs),
                Duration::from_secs(config.driver_stalled_after_secs),
            ));
            driver_health = Some(health.clone());
            // Renew the cloud identity tokens of running Steps at half their
            // life (ADR-0090): a task of its own, so a cluster that does not
            // answer never holds the driver's cycle. Without signing keys no
            // Step holds a token.
            if cloud_identity_signer.is_some() {
                identity_refresh_handle =
                    Some(scarab_server::identity_refresh::spawn_identity_refresher(
                        scarab_server::identity_refresh::IdentityRefresher::new(
                            executor.clone(),
                            db.clone(),
                            logs.clone(),
                            clock.clone(),
                            replica_id.clone(),
                        ),
                        shutdown_signal(),
                    ));
            }
            driver_handle = Some(converged::spawn_driver(
                db.clone(),
                clock.clone(),
                executor,
                // Cache-key resolution at launch (ADR-0065 s1): the same CAS
                // the rerun-widening oracle reads — the STRICT handle (git-bug
                // 4afaa3e amendment F1), so a Depot outage surfaces as an error
                // ("cannot key — disable") rather than falling through to a
                // loose-only cold read that mis-answers for packed content.
                Some(Arc::new(scarab_server::retention::CasSnapshots(
                    widening_cas
                        .clone()
                        .unwrap_or_else(|| workspace_cas.clone()),
                ))),
                Some(forge.clone()),
                // Who rejected a gate, by handle, in a failed Run's status.
                pg.clone(),
                // Feed the log pipeline from the executor's live tail (ADR-0013).
                Some(logs.clone()),
                replica_id.clone(),
                Duration::from_millis(500),
                visibility_ms,
                (config.step_timeout_secs as i64).saturating_mul(1000),
                config.project_run_cap,
                (config.depot_outage_wait_secs as i64).saturating_mul(1000),
                config.public_url.clone(),
                // A k8s server with no results egress takes no results.
                matches!(config.executor, ExecutorKind::Local) || results_egress.is_some(),
                health,
                attempt_wakes.clone(),
            ));
            tracing::info!("converged driver started");
            // Revoke the forge tokens in due value ledgers and purge them
            // (git-bug 2d78464): a task of its own under its own lease, so
            // a forge that does not answer never holds the driver's cycle.
            ledger_sweep_handle = Some(scarab_server::log_tail::spawn_ledger_sweeper(
                logs.clone(),
                db.clone(),
                forge.clone(),
                replica_id.clone(),
                shutdown_signal(),
            ));
        }
    }

    let mut state = AppState::new(db.clone(), clock.clone(), logs)
        // How the outside world reaches this server (SCARAB_PUBLIC_URL).
        // UNCONDITIONAL, and it must stay that way: every webhook Scarab
        // registers posts to `{public_url}/webhooks/{forge}`, so gating this on
        // any other feature (it used to ride on `with_oauth_login`) makes every
        // hook in a login-less deployment point at localhost and die silently.
        .with_public_url(config.public_url.clone())
        // Where people open the UI (SCARAB_UI_URL, default the public URL):
        // the OAuth callback and step-up confirmation links point there.
        .with_ui_url(config.ui_url.clone())
        // The role and executor, for the About page (GET /v1/about).
        .with_server_facts(
            config
                .role
                .to_possible_value()
                .map(|v| v.get_name().to_string())
                .unwrap_or_default(),
            config
                .executor
                .to_possible_value()
                .map(|v| v.get_name().to_string())
                .unwrap_or_default(),
        )
        // Org-level Environment governance (ADR-0071): what admits and governs
        // every Deploy Run. ALWAYS wired here — an unwired store would admit
        // deploys with no rules, which only a hand-built test state may do.
        .with_environment_governance(pg.clone())
        // Stored Policies (ADR-0075), consulted at Run creation.
        .with_policies(pg.clone())
        // Org-installed libraries and yanks (ADR-0076): compiling resolves
        // `lib:` through them.
        .with_libraries(pg.clone())
        // Org-level Environments (ADR-0071): their admin API.
        .with_org_environments(pg.clone())
        // Each org's leak check limits.
        .with_leak_check_limits(pg.clone())
        // Each org's Fork Run approval setting (ADR-0086 §9), which Run
        // creation reads.
        .with_fork_run_approval(pg.clone())
        // Diagnoses and their Repairs (git-bug 38f1443).
        .with_diagnoses(pg.clone())
        // The PluginInstallation registry (ADR-0072). Wired whatever
        // SCARAB_PLUGINS says: it is data — an operator who turned plugins
        // off can still list, kill and uninstall. The policy decides whether
        // installs are accepted.
        .with_plugins(
            pg.clone(),
            scarab_server::plugin::policy::PluginPolicy::from_config(&config.plugins),
        )
        // DelegatedCallerHandles (ADR-0086 §3): minted on the main pool for
        // the requests an endpoint forwards; the broker reads them on its own.
        .with_delegated_calls(pg.clone())
        // Plugin frame sessions: what a framed Plugin page's data calls
        // present.
        .with_frame_sessions(pg.clone())
        // The ForgeConnection registry (ADR-0046): RepoRef→Project resolution,
        // installation auto-registration, webhook replay dedup.
        .with_forge_connections(pg.clone())
        // The acting forge (no more forge=None): webhook-triggered runs read
        // in-repo `.scarab` config through it for real.
        .with_forge(forge.clone())
        // The same wiring, connection-scoped: repo enumeration for the bind
        // pick-list and per-repo webhook registration (ADR-0060).
        .with_forge_adapters(registry_forge.clone())
        // The cron schedule index (git-bug 5d5fc8a): written by pushes to a
        // default branch and by the cron leader below.
        .with_schedules(pg.clone())
        // /v1/secrets management with the secrets store built above (ADR-0014).
        .with_secrets(secrets.clone())
        // Cloud identities (ADR-0090): their admin API.
        .with_cloud_identities(pg.clone())
        // Open step credential exchanges (ADR-0090), which the broker's sign
        // and passthrough routes read.
        .with_step_credential_exchanges(pg.clone())
        // Artifact list/download (ADR-0052), served from the object store.
        .with_artifact_store(store.clone())
        // Read-only workspace browser (ADR-0029): serves a step's output
        // snapshot tree + file bytes for the run detail Inspector.
        .with_workspace_cas(workspace_cas.clone())
        // The cold tier's TIME bound (ADR-0061 s5), from the SAME config value the
        // GC sweeper above runs on — so what the UI promises and what the sweeper
        // enforces cannot drift.
        .with_snapshot_retention_days(config.retention_workspace_days)
        // The same credential-override table the forge router resolves through
        // (ADR-0060 part D), so the Settings health readout reports a
        // config-supplied credential as present rather than MISSING.
        .with_credential_overrides(credential_overrides.clone())
        // The keys a step author's `k8s_overlay` may set: Run admission
        // checks an overlay against the same lists the k8s executor applies.
        .with_author_overlay(placement.author_overlay.clone());
    // The profile registry the k8s executor resolves `placement_profiles`
    // against: Run admission refuses a name it does not hold. Another
    // executor applies no placement, so nothing is checked.
    if matches!(config.executor, ExecutorKind::K8s) {
        state = state.with_placement(placement.clone());
    }
    // Anonymous library fetches from public forges (ADR-0076 §4). A client
    // that cannot be built leaves only installs through a connection.
    match scarab_server::library_fetch::HttpsFetcher::new() {
        Ok(f) => state = state.with_library_fetcher(Arc::new(f)),
        Err(e) => tracing::warn!(error = %e, "anonymous library fetches are off"),
    }
    // Which header the proxy writes the client's address into
    // (SCARAB_CLIENT_IP_HEADER), read from SCARAB_TRUSTED_PROXIES peers only;
    // unset, per-client limits count the peer IP.
    state = state.with_client_addresses(config.client_addresses.clone());
    // Where Plugin frames are served from (SCARAB_PLUGIN_FRAME_ORIGIN); unset,
    // the UI's own origin.
    if let Some(origin) = config.plugins.frame_origin.clone() {
        state = state.with_plugin_frame_origin(origin);
    }
    if let Some(health) = driver_health.clone() {
        state = state.with_driver_health(health);
    }
    // Whether the API server would store a build step's Pod in a user
    // namespace of its own (git-bug dfa1b5f): a dry run off the launch path,
    // with a timeout, once per process on every replica with the k8s
    // executor, whatever its role, so the Org summary an API-only replica
    // serves carries the notice too. Its own kube client and an executor
    // made as the launching one is: the sandbox setting, the step deadline,
    // the placement, the workspace fetch and the results sidecar. It only
    // warns; build steps get the sandbox unless the operator turned it off.
    if matches!(config.executor, ExecutorKind::K8s) {
        let namespace = config.namespace.clone();
        let sandbox = config.buildkit_process_sandbox;
        let step_timeout_secs = config.step_timeout_secs;
        let unschedulable_grace_secs = config.unschedulable_grace_secs;
        let fetch = config.workspace.as_ref().map(launch_workspace_fetch);
        let cas = workspace_cas.clone();
        let placement = placement.clone();
        let egress = results_egress.clone();
        let warning = build_sandbox_warning.clone();
        tokio::spawn(async move {
            let exec = match K8sExecutor::connect(namespace).await {
                Ok(exec) => exec,
                Err(e) => {
                    tracing::warn!(error = %e, "build sandbox: not checked, no kubernetes cluster reachable");
                    return;
                }
            };
            let mut exec = exec
                .with_buildkit_process_sandbox(sandbox)
                .with_default_step_timeout_secs(step_timeout_secs)
                .with_unschedulable_grace_secs(unschedulable_grace_secs)
                .with_workspace_cas(cas)
                .with_placement(placement);
            if let Some(fetch) = fetch {
                exec = exec.with_workspace_service(fetch);
            }
            if let Some(egress) = egress {
                exec = exec.with_results_egress(egress);
            }
            scarab_server::build_sandbox::check_at_startup(&exec, &warning).await;
        });
    }
    state = state.with_build_sandbox_warning(build_sandbox_warning.clone());
    // The rerun-widening oracle's strict handle (git-bug 4afaa3e amendment F1):
    // only exists when a Depot is configured — without one, `workspace_cas` IS
    // the cold store and there is no warm leg to launder an outage through.
    if let Some(cas) = widening_cas.clone() {
        state = state.with_widening_cas(cas);
    }
    // Debug shell (step-attach): only the k8s executor can exec into a running
    // Pod. A dedicated kube client, independent of the runs driver, so a
    // UI-only replica can still serve attach. Absent a cluster it stays off.
    if matches!(config.executor, ExecutorKind::K8s) {
        match K8sExecutor::connect(config.namespace.clone()).await {
            Ok(exec) => {
                // The workspace CAS lets the debug-pod re-materialize a finished
                // step's snapshot. One instance serves both attach and debug-pod.
                // Placement (ADR-0055) applies here too — a debug Pod must schedule
                // on the same tainted nodes as the real step.
                let mut exec = exec
                    .with_buildkit_process_sandbox(config.buildkit_process_sandbox)
                    .with_workspace_cas(workspace_cas.clone())
                    .with_placement(placement.clone());
                // A debug Pod re-materializes its snapshot through the SAME fetcher
                // a real step uses (ADR-0061 s3-feed) — the copy-pasted feed it
                // used to carry is gone (git-bug 64897db). Without a service, a
                // debug Pod *with* a snapshot reports Unavailable; one without a
                // snapshot still opens an empty shell.
                if let Some(ws) = &config.workspace {
                    exec = exec.with_workspace_service(WorkspaceFetch {
                        url: ws.url.clone(),
                        token_secret: ws.token_secret.clone(),
                        fetcher_image: ws.fetcher_image.clone(),
                        helper_resources: scarab_pipeline::Resources {
                            cpu_millis: ws.helper_cpu_millis,
                            memory_mib: ws.helper_memory_mib,
                            ..Default::default()
                        },
                        // A debug Pod restores no Cache.
                        cache_home: None,
                    });
                }
                let exec = Arc::new(exec);
                state = state.with_attacher(exec.clone()).with_debug_launcher(exec);
                tracing::info!("debug shell: step-attach + debug-pod enabled (k8s exec)");
            }
            Err(e) => {
                tracing::warn!(error = %e, "debug shell: attach/debug-pod disabled — no cluster reachable");
            }
        }
    }
    // The GitHub Apps Orgs register (git-bug 0765b19), and the server's own
    // App id their deliveries are told apart from.
    let server_github_app_id = config
        .github_app_id
        .as_deref()
        .and_then(|id| id.trim().parse::<u64>().ok());
    if let Some(id) = server_github_app_id {
        use scarab_forge::GithubAppStore;
        if let Ok(Some(app)) = pg.github_app(id).await {
            tracing::warn!(
                app = id,
                org = %app.org,
                "startup: DEGRADED — SCARAB_GITHUB_APP_ID names a GitHub App org `{}` \
                 registered; its deliveries are verified with SCARAB_GITHUB_WEBHOOK_SECRET, not \
                 with the registration's secret",
                app.org
            );
        }
    }
    state = state
        .with_github_apps(pg.clone())
        .with_server_github_app_id(server_github_app_id);
    if let Some(secret) = config.github_webhook_secret.clone() {
        state = state.with_github_webhook_secret(secret);
    }
    if let Some(secret) = config.forgejo_webhook_secret.clone() {
        state = state.with_forgejo_webhook_secret(secret);
    }
    // Results ingest (ADR-0042): enables POST …/steps/:step/results for the
    // egress sidecar, verified with the same secret that minted its token.
    if let Some(egress) = &config.results_egress {
        state = state.with_results_token_secret(egress.token_secret.clone());
    }
    // External-gate release tokens (ADR-0034): enables POST …/gates/:step/release.
    if let Some(secret) = config.gate_token_secret.clone() {
        state = state.with_gate_token_secret(secret);
    }
    // Real authn (ADR-0049): OAuth/OIDC login + PG-backed sessions. Absent
    // OAuth config the process only booted under SCARAB_DEV_INSECURE (ADR-0048
    // default-deny) — sessions stay unwired and authz is off, loudly.
    if !config.oauth.is_empty() {
        // Someone the forge says left an org loses the roles a forge import
        // seeded there, their place on its Environments' approver lists and
        // their API tokens scoped to it (flow audit 0.14.0 M9).
        let left_org = Arc::new(scarab_server::oauth::LeftOrg::new(pg.clone()));
        // Every sign-in is pinned to a Principal by the provider's immutable id
        // (ADR-0069), so a recycled login can never inherit someone's grants.
        let providers: Vec<_> = config
            .oauth
            .iter()
            .cloned()
            .map(|cfg| {
                Arc::new(
                    scarab_server::oauth::OAuthAuthenticator::new(cfg)
                        .with_identities(pg.clone())
                        // A forge's sign-in records the orgs the person
                        // belongs to there (git-bug 205c39b).
                        .with_forge_org_memberships(pg.clone(), registry_forge.clone())
                        .with_left_org(left_org.clone()),
                )
            })
            .collect();
        // A forge host with more than 5 GitHub org connections has its orgs'
        // members listed in the background instead of asked at each sign-in
        // (git-bug 14e1dd0): one replica, under its own lease.
        if config.role.runs_driver() {
            scarab_server::oauth::OrgMemberListing::new(
                pg.clone(),
                registry_forge.clone(),
                pg.clone(),
                pg.clone(),
                providers
                    .iter()
                    .filter_map(|p| Some((p.provider_id().to_string(), p.forge_url()?.to_string())))
                    .collect(),
                replica_id.clone(),
            )
            .with_left_org(left_org)
            .spawn();
            tracing::info!(
                "org listing: loop started (lease {})",
                scarab_server::oauth::ORG_LISTING_LEASE
            );
        }
        // The port-level authenticator is the DEFAULT sign-in provider (the
        // unqualified one if people sign in with it, else the first that
        // does; config refuses a set with none); every login path that names
        // its provider routes by id instead, and an unnamed login with
        // several providers and no default is refused by `sign_in_provider`.
        let default = providers
            .iter()
            .find(|p| p.unqualified_ids() && p.login())
            .or_else(|| providers.iter().find(|p| p.login()))
            .unwrap_or(&providers[0])
            .clone();
        // Who signed in through a provider that is link-only now: they
        // cannot sign in again until they sign in another way and link it,
        // and what they were issued before still works.
        let link_only: Vec<&str> = providers
            .iter()
            .filter(|p| !p.login())
            .map(|p| p.provider_id())
            .collect();
        if !link_only.is_empty() {
            match pg.principals_holding_only(&link_only).await {
                Ok(n) => tracing::info!(
                    providers = %link_only.join(","),
                    people = n,
                    "login: link-only providers configured; {n} people hold only accounts on \
                     them and cannot sign in until they sign in another way and link them \
                     (their sessions and API tokens are not revoked)"
                ),
                Err(e) => {
                    tracing::warn!(error = %e, "login: could not count people holding only link-only accounts")
                }
            }
        }
        state = state
            .with_auth(default, pg.clone())
            // Admin-typed subjects must name a Principal (ADR-0069 §3).
            .with_identities(pg.clone());
        for login in providers {
            state = state.with_oauth_login(login);
        }
        state = state
            // Scoped RBAC (ADR-0049 C2): per-request role-in-Org/Project from
            // the native bindings in Postgres.
            .with_rbac(pg.clone())
            // Issued API tokens (ADR-0049 amendment): the credential a machine
            // can hold. Gated on the SAME OAuth config as sessions, because a
            // token is a narrowing of a human's authority — with no login there
            // is no minter for it to be bounded by.
            .with_api_tokens(pg.clone())
            // Operations record to the security event log even when
            // step-up is not enforced (the leaked-value check's record and
            // its hourly and daily limits).
            .with_security_events(pg.clone());
        tracing::info!(
            "authn: OAuth/OIDC login + PG sessions + scoped RBAC + issued API tokens wired (ADR-0049)"
        );
        // Step-up confirmation (ADR-0073): with a human to confirm (login
        // wired) and the mode enforce, every crown jewel needs a passkey.
        if config.step_up == StepUpMode::Enforce {
            // Passkeys bind to the origin people open the UI at.
            let rp = scarab_webauthn::RelyingParty::from_public_url(&config.ui_url, "Scarab")
                .map_err(|e| format!("SCARAB_UI_URL: {e}"))?;
            state = state.with_step_up(scarab_server::step_up::StepUpService::new(
                pg.clone(),
                pg.clone(),
                pg.clone(),
                pg.clone(),
                pg_secrets.clone(),
                rp,
            ));
            // "step-up enforced; N admins have no passkey" (ADR-0073 §8):
            // every Admin/Owner binding holder plus the Principals the
            // bootstrap owners entries name, minus those holding a usable
            // passkey. An entry that only matches a verified email is
            // reported on its own line, never counted (git-bug 08d676d).
            let mut admins = pg.admin_subjects().await.unwrap_or_else(|e| {
                tracing::warn!(error = %e, "step-up: could not list admins for the boot count");
                Default::default()
            });
            let entries: Vec<String> = config
                .oauth
                .iter()
                .flat_map(|p| p.owners.iter().cloned())
                .collect();
            let owners = scarab_server::step_up::resolve_owner_entries(
                Some(pg.as_ref() as &dyn scarab_identity::IdentityStore),
                &entries,
            )
            .await;
            admins.extend(owners.principals);
            let admins: Vec<String> = admins.into_iter().collect();
            let without =
                scarab_server::step_up::admins_without_passkey(pg.as_ref(), &admins)
                    .await
                    .unwrap_or_else(|e| {
                        tracing::warn!(error = %e, "step-up: could not read passkeys for the boot count");
                        admins.clone()
                    })
                    .len();
            let line = scarab_server::step_up::step_up_boot_line(without);
            tracing::info!("startup: {line}");
            println!("startup: {line}");
            if let Some(line) =
                scarab_server::step_up::step_up_owner_matchers_line(owners.email_matchers.len())
            {
                tracing::info!("startup: {line}");
                println!("startup: {line}");
            }
        }
    }
    // Fail-closed composition (ADR-0073 §8): outside the dev escape hatch,
    // login wired means step-up wired. Config already refuses every other
    // mode; this catches a future wiring slip — in release builds too.
    scarab_server::step_up::check_step_up_composition(
        config.dev_insecure,
        !config.oauth.is_empty(),
        state.step_up.is_enforced(),
    )?;
    if config.step_up == StepUpMode::Enforce && !state.step_up.is_enforced() {
        tracing::warn!(
            "step-up: SCARAB_STEP_UP=enforce but no login is configured; nothing is enforced"
        );
    }
    // The OAuth authorization server for plugin endpoints (ADR-0086 §7):
    // config refused boot when it is on without its refresh key.
    if let Some(oauth_server) = &config.oauth_server {
        state = state.with_oauth_server(
            pg.clone(),
            oauth_server.refresh_key.expose().as_bytes().to_vec(),
        );
        tracing::info!("OAuth authorization server on (plugin endpoints)");
    }
    if let Some(signer) = cloud_identity_signer {
        state = state.with_cloud_identity_signer(signer);
        tracing::info!("cloud identities on (ADR-0090)");
    }
    // The embedded web UI (ADR-0054): served when the baked dist exists
    // (the production image sets SCARAB_UI_DIR); dev stays API-only.
    let ui_dir = std::env::var("SCARAB_UI_DIR").unwrap_or_else(|_| "/usr/share/scarab/ui".into());
    if std::path::Path::new(&ui_dir).join("index.html").is_file() {
        state = state.with_ui_dir(&ui_dir);
        tracing::info!(dir = %ui_dir, "web UI embedded (same-origin, ADR-0054)");
    }
    // Broker tokens (ADR-0072 §11). Static dev tokens, when configured (the
    // config gate admitted them only under SCARAB_DEV_INSECURE), stand in for
    // TokenReview, for a plugin run as a host process, which has no projected
    // token. Otherwise TokenReview, below, once a cluster is reachable. With
    // neither, every broker call is a 401.
    if !config.plugins.dev_tokens.is_empty() {
        let dev = Arc::new(scarab_server::broker::DevPluginTokens::new(
            config.plugins.namespace.clone(),
            config
                .plugins
                .dev_tokens
                .iter()
                .map(|(id, token)| (id.clone(), token.expose().to_string()))
                .collect(),
        ));
        // A dev token stands for both audiences: a host-process plugin has
        // no projected tokens to tell apart.
        state = state
            .with_plugin_tokens(dev.clone())
            .with_plugin_api_tokens(dev);
    }
    // The plugin runtime (ADR-0072 §9): only with SCARAB_PLUGINS=on, in a
    // role that serves the broker, and with a cluster to run Plugins in. The
    // reconcile loop runs under the `plugin-runtime` lease, so with several
    // api replicas exactly one of them manages the workloads.
    let mut plugin_runtime_handle: Option<tokio::task::JoinHandle<()>> = None;
    if config.plugins.enabled && config.role.serves_broker() {
        match scarab_plugin_k8s::default_client().await {
            Ok(client) => {
                if config.plugins.dev_tokens.is_empty() {
                    state = state
                        .with_plugin_tokens(Arc::new(scarab_plugin_k8s::TokenReviewVerifier::new(
                            client.clone(),
                        )))
                        // The gate API's own verifier (ADR-0076 §7): a broker
                        // token is not taken there, nor an api token here.
                        .with_plugin_api_tokens(Arc::new(
                            scarab_plugin_k8s::TokenReviewVerifier::for_audience(
                                client.clone(),
                                scarab_plugin::API_TOKEN_AUDIENCE,
                            ),
                        ));
                    tracing::info!(
                        "plugin broker tokens: TokenReview (audience {})",
                        scarab_plugin::BROKER_TOKEN_AUDIENCE
                    );
                }
                let broker_port = config
                    .plugins
                    .broker_addr
                    .parse::<std::net::SocketAddr>()
                    .map_err(|e| format!("SCARAB_BROKER_ADDR: {e}"))?
                    .port();
                // Validated at boot (base/config/); `None` = unset, and the
                // runtime then refuses its baseline — loudly, every pass.
                let broker_peer = config
                    .plugins
                    .broker_peer
                    .as_deref()
                    .map(scarab_plugin_k8s::BrokerPeer::parse)
                    .transpose()
                    .map_err(|e| format!("SCARAB_PLUGIN_BROKER_PEER: {e}"))?;
                let runtime = scarab_plugin_k8s::K8sPluginRuntime::new(
                    client,
                    scarab_plugin_k8s::PluginRuntimeConfig {
                        namespace: config.plugins.namespace.clone(),
                        broker_url: config.plugins.broker_url.clone(),
                        broker_peer,
                        broker_port,
                        probe_image: config.plugins.probe_image.clone().unwrap_or_else(|| {
                            scarab_plugin_k8s::probe_protocol::DEFAULT_PROBE_IMAGE.to_string()
                        }),
                        placement: config.plugins.placement.clone(),
                        owner: config.plugins.owner.clone(),
                    },
                );
                plugin_runtime_handle = Some(
                    scarab_server::plugin::runtime::PluginRuntimeLoop::new(
                        db.clone(),
                        pg.clone(),
                        Arc::new(runtime),
                        clock.clone(),
                        replica_id.clone(),
                    )
                    .spawn_until(shutdown_signal()),
                );
                tracing::info!(
                    namespace = %config.plugins.namespace,
                    "plugin runtime: reconcile loop started (lease {})",
                    scarab_server::plugin::runtime::PLUGIN_RUNTIME_LEASE
                );
            }
            Err(e) => {
                tracing::warn!(
                    error = %e,
                    "plugin runtime OFF: no cluster reachable — installations stay pending and \
                     broker tokens can only be dev tokens"
                );
            }
        }
    }
    // The CredentialBroker (ADR-0072 §11): its OWN listener, so a plugin
    // Pod — whose network reaches only this port — never reaches the public
    // API or the UI. Only with SCARAB_PLUGINS=on, and only in a role that
    // serves the API (api, converged): the chart's broker Service selects
    // those Pods, and a scheduler or executor has no business accepting
    // plugin traffic.
    let mut broker_handle: Option<tokio::task::JoinHandle<()>> = None;
    if config.plugins.enabled && config.role.serves_broker() {
        // Its own small pool (red-team F-1): a plugin flood exhausts THIS
        // one — answered 503 — never the pool the API, the engine and an
        // admin's kill switch use.
        let broker_pool = sqlx::postgres::PgPoolOptions::new()
            .max_connections(scarab_server::broker::BROKER_POOL_MAX_CONNECTIONS)
            .acquire_timeout(scarab_server::broker::BROKER_POOL_ACQUIRE_TIMEOUT)
            .connect_lazy(&database_url)
            .map_err(|e| format!("broker pool: {e}"))?;
        // PluginApi (ADR-0086 §4) keeps its handles and journal on the same
        // small pool: a plugin's delegated calls exhaust only it.
        let broker_db = Arc::new(PostgresDb::with_pool(broker_pool));
        let (broker, broker_journal) = scarab_server::broker::router_with_journal(
            state
                .clone()
                .with_broker_plugin_store(broker_db.clone())
                .with_step_credential_exchanges(broker_db.clone())
                .with_delegated_calls(broker_db),
        );
        let listener = tokio::net::TcpListener::bind(&config.plugins.broker_addr).await?;
        println!("broker listening on {}", config.plugins.broker_addr);
        broker_handle = Some(tokio::spawn(async move {
            // Its own drain, bounded: 10s after the signal the broker
            // journal is written (git-bug 4711823) whether or not every
            // connection has closed, and whatever the public API's drain is
            // doing. A watch stream still open then loses only its end row.
            let served = axum::serve(listener, broker).with_graceful_shutdown(shutdown_signal());
            let drain_window = async {
                shutdown_signal().await;
                tokio::time::sleep(Duration::from_secs(10)).await;
            };
            tokio::select! {
                served = served => {
                    if let Err(e) = served {
                        tracing::error!(error = %e, "broker listener failed");
                    }
                }
                _ = drain_window => {}
            }
            if let Some(journal) = broker_journal {
                // Long enough for a read still waiting on its upstream's
                // response head to send its row.
                if !journal.finish(Duration::from_secs(15)).await {
                    tracing::warn!("shutdown: the broker journal was not written within 15s");
                }
            }
        }));
    }
    // API token call counts (git-bug a4cb94f) are counted in memory and
    // written every minute, once more when the shutdown signal arrives, and a
    // last time after the drain. The flusher is told to stop rather than
    // aborted, so a batch it has taken from memory is always written. What
    // arrives during the drain is written only if the drain ends inside the
    // Pod's termination grace period: past it the process is killed, and
    // those calls are lost (the count is approximate by contract).
    let token_uses_state = state.clone();
    let (token_uses_stop, mut token_uses_stopped) = tokio::sync::oneshot::channel::<()>();
    let token_uses_flusher = state.api_tokens.is_some().then(|| {
        let st = state.clone();
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(Duration::from_secs(60));
            let signal = shutdown_signal();
            tokio::pin!(signal);
            let mut signalled = false;
            loop {
                tokio::select! {
                    _ = tick.tick() => {}
                    _ = &mut signal, if !signalled => signalled = true,
                    _ = &mut token_uses_stopped => break,
                }
                // Each flush runs to the end: the stop is only seen between
                // flushes.
                scarab_server::flush_api_token_uses(&st).await;
            }
        })
    });
    // Forgejo hooks still on the shared `/webhooks/forgejo` move to their
    // connection's own endpoint and secret (flow audit A1): under a lease,
    // each replica in turn, and each warns of what is left (flow audit L23).
    scarab_server::forgejo_hook_move::spawn_hook_move(scarab_server::forgejo_hook_move::HookMove {
        db: db.clone(),
        connections: pg.clone(),
        secrets: secrets.clone(),
        adapters: registry_forge.clone(),
        public_url: config.public_url.clone(),
        owner: replica_id.clone(),
        shared_secret_set: config.forgejo_webhook_secret.is_some(),
    });
    // The repository check (git-bug 38f1443, b8000e9): one pass an hour
    // across every replica keeps the Diagnoses of repositories created again
    // on the forge up to date; each start records the Forgejo account of a
    // connection declared in configuration while it is unknown.
    scarab_server::repository_check::RepositoryCheck {
        connections: pg.clone(),
        diagnoses: pg.clone(),
        leases: pg.clone(),
        adapters: registry_forge.clone(),
        clock: state.clock.clone(),
        moves: Some(scarab_server::repository_check::MoveProof {
            secrets: secrets.clone(),
            public_url: config.public_url.clone(),
        }),
    }
    .spawn();
    // `on: cron:` fires (git-bug 5d5fc8a): a leader-gated loop on the
    // replicas that drive Runs, like the retention sweeper.
    if config.role.runs_driver() {
        scarab_server::schedules::CronScheduler::new(state.launch_ports(), replica_id.clone())
            .spawn();
        // The repositories `scarab.connections` binds are bound at each
        // start, never enabled through the API, which indexes the
        // schedules of a repository it enables: index theirs now, one
        // repository at a time, without holding up the start.
        scarab_server::schedules::spawn_declared_repo_index(state.launch_ports(), declared_repos);
        tracing::info!(
            "cron: scheduler loop started (lease {})",
            scarab_server::schedules::CRON_LEASE
        );
        // `on: upstream:` follow-ups (git-bug 149b4db): every driver replica
        // drains `run_finished`; the outbox lease keeps them apart.
        scarab_server::followups::spawn(state.launch_ports(), replica_id.clone());
        tracing::info!("upstream: follow-up loop started");
    }
    // The framed Plugin UI's handle, built once from the settings above: an
    // origin it cannot build frames from refuses to start.
    let state = state
        .seal_plugin_frames()
        .map_err(|e| format!("plugin frames: {e}"))?;
    let deliveries_state = state.clone();
    let app = router(state);

    let listener = tokio::net::TcpListener::bind(&config.addr).await?;
    println!("listening on {}", config.addr);
    // Graceful shutdown (ADR-0053): SIGTERM/ctrl-c stops accepting, drains
    // in-flight connections (incl. SSE), then stops the driver — no torn
    // work on a rollout (safety still rests on crash-idempotency).
    // The peer address reaches the handlers: the Plugin frame routes count
    // requests per client address, the peer's unless SCARAB_CLIENT_IP_HEADER
    // names a header and the peer is a SCARAB_TRUSTED_PROXIES proxy.
    let served = axum::serve(
        listener,
        app.into_make_service_with_connect_info::<std::net::SocketAddr>(),
    )
    .with_graceful_shutdown(shutdown_signal())
    .await;
    // A webhook delivery whose forge stopped waiting runs in a task no
    // connection waits for, with its id already recorded: wait for those
    // (git-bug 23e3a09). 20 s leaves room in the Pod's 30 s grace period
    // (the chart sets no `terminationGracePeriodSeconds`).
    let running =
        scarab_server::drain_webhook_deliveries(&deliveries_state, Duration::from_secs(20)).await;
    if running > 0 {
        tracing::warn!(
            running,
            "shutdown: webhook deliveries still running after 20 s; they are lost"
        );
    } else {
        tracing::info!("shutdown: no webhook delivery running");
    }
    // Whatever serve returned: stop the flusher between flushes, then write
    // what is left.
    let _ = token_uses_stop.send(());
    if let Some(handle) = token_uses_flusher {
        let _ = handle.await;
    }
    scarab_server::flush_api_token_uses(&token_uses_state).await;
    served?;
    if let Some(handle) = broker_handle {
        // It got the same signal and runs its own bounded drain, then writes
        // its journal (git-bug 4711823); wait for that, then stop waiting.
        let _ = tokio::time::timeout(Duration::from_secs(30), handle).await;
    }
    if let Some(handle) = plugin_runtime_handle {
        // It got the same signal and releases its lease (git-bug da0af59).
        let _ = tokio::time::timeout(Duration::from_secs(5), handle).await;
    }
    if let Some(handle) = driver_handle {
        tracing::info!("shutdown: stopping the converged driver");
        handle.abort();
        let _ = handle.await;
    }
    if let Some(handle) = attempt_watch_handle {
        handle.abort();
    }
    if let Some(handle) = identity_refresh_handle {
        let _ = tokio::time::timeout(Duration::from_secs(5), handle).await;
    }
    if let Some(handle) = ledger_sweep_handle {
        // It got the same signal and lets its lease go, so another replica
        // sweeps without waiting out the TTL.
        let _ = tokio::time::timeout(Duration::from_secs(5), handle).await;
    }
    tracing::info!("shutdown complete");
    // The scheduler driver stopped (git-bug afa9f07): the drain above ran,
    // and a non-zero exit tells Kubernetes this was a failure.
    if converged::driver_has_stopped() {
        std::process::exit(1);
    }

    Ok(())
}

/// The workspace fetch a launching executor gives a step Pod (ADR-0061
/// s3-feed): the driver's, and the build sandbox check's, which must send
/// the Pod a launch sends.
fn launch_workspace_fetch(ws: &scarab_server::config::WorkspaceServiceConfig) -> WorkspaceFetch {
    WorkspaceFetch {
        url: ws.url.clone(),
        token_secret: ws.token_secret.clone(),
        fetcher_image: ws.fetcher_image.clone(),
        helper_resources: scarab_pipeline::Resources {
            cpu_millis: ws.helper_cpu_millis,
            memory_mib: ws.helper_memory_mib,
            ..Default::default()
        },
        // Each Cache's home Depot replica (git-bug 12e2f6b).
        cache_home: ws.cache_home.clone(),
    }
}

/// Resolves on SIGTERM (k8s rollout), ctrl-c (dev), or the converged
/// driver stopping (git-bug afa9f07).
async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    #[cfg(unix)]
    let term = async {
        let mut sig = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
            .expect("install SIGTERM handler");
        sig.recv().await;
    };
    #[cfg(not(unix))]
    let term = std::future::pending::<()>();
    tokio::select! {
        _ = ctrl_c => {},
        _ = term => {},
        _ = converged::driver_stopped() => {},
    }
    tracing::info!("shutdown signal received — draining");
}
