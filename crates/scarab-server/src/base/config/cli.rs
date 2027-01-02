//! The command line: the role a process runs, the executor, the flags clap
//! merges with their env counterparts, and the admin subcommands.

use clap::{Parser, Subcommand, ValueEnum};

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
/// database credentials or writes the server's own key files.
#[derive(Debug, Clone, PartialEq, Eq, Subcommand)]
pub enum ServerCommand {
    /// Operator break-glass commands (ADR-0073 §10).
    Admin {
        #[command(subcommand)]
        command: AdminCommand,
    },
    /// The configuration, compared with a running install (ADR-0101).
    Config {
        #[command(subcommand)]
        command: ConfigCommand,
    },
    /// The Data Depot's stored Step outputs.
    Depot {
        #[command(subcommand)]
        command: DepotCommand,
    },
    /// Cloud identity signing keys (ADR-0090).
    Identity {
        #[command(subcommand)]
        command: IdentityCommand,
    },
}

/// `scarab-server config <command>`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Subcommand)]
pub enum ConfigCommand {
    /// Say what a server started with this configuration would do to the
    /// Environments, Policies and forge connections the configuration owns,
    /// and fail (exit 1) with one line for each thing that would keep it
    /// from starting, or that it would undo.
    ///
    /// Reads SCARAB_ORG_SETTINGS[_FILE], SCARAB_CONNECTIONS[_FILE],
    /// SCARAB_DEPOT_EXPIRY and `--database-url` / `SCARAB_DATABASE_URL`, and
    /// nothing else a server needs. Writes nothing, never migrates, and takes no lock a running
    /// server waits for. With no database URL, a database it cannot reach,
    /// or one of a version too old to compare, it reads the configuration
    /// only, says so, and passes, unless `--must-compare` is given. The Helm
    /// chart runs it before an upgrade.
    Check {
        /// Fail when nothing could be compared. `helm upgrade` sets it: a
        /// server runs already, so there is a database.
        #[arg(long)]
        must_compare: bool,
    },
}

/// `scarab-server depot <command>`.
#[derive(Debug, Clone, PartialEq, Eq, Subcommand)]
pub enum DepotCommand {
    /// Read the stored Step outputs back and say whether everything a living
    /// record needs has a good copy that stays when expiry deletes what is
    /// past its retention. Run it before SCARAB_DEPOT_EXPIRY goes from
    /// `report` to `on`.
    ///
    /// Reads the database and the bucket and writes to neither; safe beside a
    /// running server. Takes the server's own configuration: the chart runs it
    /// as a Job (`depotVerify.enabled`). Exit 0: all of it was read and is
    /// good. Exit 1: damage, one line for each member without a good copy that
    /// stays. Exit 2: something could not be checked. Exit 3: nothing bad in
    /// what was read, but --limit or --after left records out.
    Verify {
        /// Go on after this record: a key that an earlier check printed.
        #[arg(long, value_name = "KEY")]
        after: Option<String>,
        /// Look at no more than this many records, in the order of their keys.
        /// 0 only says how much there is to read.
        #[arg(long, value_name = "RECORDS")]
        limit: Option<u64>,
        /// The most megabytes a second to read from the bucket.
        #[arg(long, value_name = "MB", default_value_t = 50,
              value_parser = clap::value_parser!(u32).range(1..))]
        max_mbps: u32,
    },
    /// Make the table that says which stored output needs which other one
    /// (`depot_fence_borrows`) small again, on an install that ran a version
    /// before 0.28.1, and then exact. A repair to run once, which a later
    /// release removes. On a database first made by 0.29.0 or later it does
    /// nothing.
    ///
    /// `--mode trim` removes only rows that repeat what others say, so expiry
    /// deletes neither more nor less. `--mode trim-report` comes first: it
    /// changes nothing and prints the rows and bytes now and after, what the
    /// read wrote to the WAL, and whether an older Scarab is connected. `trim`
    /// then replaces the table in one transaction, for which it locks it for a
    /// moment. It refuses what it cannot be sure of. The chart runs it as a Job
    /// (`depotRepairRecords.mode`). Exit 0: done. Exit 1:
    /// the result was wrong and not used. Exit 2: refused, or it could not
    /// finish.
    ///
    /// `--mode exact` then gives each record rows to what it needs and to
    /// nothing else, so that old outputs can expire. For that it reads the
    /// stored outputs back, as `depot verify` does, and takes the server's own
    /// configuration. `--mode exact-report` changes nothing and says how much
    /// could expire then. Exit 1 of `exact`: some records could not be changed;
    /// do not set SCARAB_DEPOT_EXPIRY to `on`. Exit 2: nothing was written.
    RepairRecords {
        #[arg(long, value_enum, default_value_t = RepairMode::Off)]
        mode: RepairMode,
        /// You know that every server and Depot Pod runs this version, and that
        /// the sessions `trim-report` could not name are something else.
        #[arg(long)]
        servers_checked: bool,
        /// Free disk of the volume with `pg_wal`, in megabytes, or of the one
        /// with the data if that is less. `trim` and `exact` need it: Postgres
        /// does not tell.
        #[arg(long, value_name = "MB",
              value_parser = clap::value_parser!(u64).range(..=1_000_000_000))]
        free_disk_mb: Option<u64>,
        /// End when the database has written so many megabytes of WAL during
        /// the read. Everything the database writes counts.
        #[arg(long, value_name = "MB", default_value_t = 512,
              value_parser = clap::value_parser!(u64).range(1..=1_000_000_000))]
        max_wal_mb: u64,
        /// The most megabytes a second `exact-report` and `exact` read from the
        /// bucket.
        #[arg(long, value_name = "MB", default_value_t = 50,
              value_parser = clap::value_parser!(u32).range(1..))]
        max_mbps: u32,
    },
}

/// What `scarab-server depot repair-records` does.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, ValueEnum)]
pub enum RepairMode {
    /// Nothing.
    #[default]
    Off,
    /// Read, compute and say what `trim` would do. Changes nothing.
    TrimReport,
    /// Remove the rows that only repeat others.
    Trim,
    /// Read the stored outputs and say what `exact` would do. Changes nothing.
    ExactReport,
    /// Write the rows that each record needs.
    Exact,
}

/// `scarab-server identity <command>`.
#[derive(Debug, Clone, PartialEq, Eq, Subcommand)]
pub enum IdentityCommand {
    /// Write a new set of cloud identity signing keys into <DIR>: an RSA
    /// token key (`token-key.pem`), a P-256 CA key (`ca-key.pem`) and the
    /// CA's certificate (`ca.pem`, 10 years), each mode 0600. Needs no
    /// database. Refuses to replace a file that exists: clouds trust these
    /// keys, and a new set means changing every cloud's trust.
    Keygen {
        /// The directory to write into; created if missing.
        dir: String,
        /// The install's name, in the CA certificate's subject
        /// (`Scarab cloud identity CA <NAME>`), so a cloud's trust anchor
        /// says which Scarab it is.
        #[arg(long)]
        name: String,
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
    /// Diagnoses and their Repairs (git-bug 38f1443), directly in the
    /// database. Needs only `--database-url` / `SCARAB_DATABASE_URL`; never
    /// migrates.
    Repair {
        #[command(subcommand)]
        command: RepairCommand,
    },
    /// End every session, API token, service account token and connected app,
    /// for use after the database was restored from a backup: what was ended
    /// since the backup works again. Needs only `--database-url` /
    /// `SCARAB_DATABASE_URL`; never migrates. Recorded in the
    /// OrgSecurityEventLog as `access.operator_ended` with the counts, this
    /// host, OS user and reason, in the same transaction. Ends no role,
    /// passkey or service account, and removes no person: people can sign in
    /// again.
    EndAccess {
        /// End only this kind. Without it, all four.
        #[arg(long, value_enum)]
        only: Option<EndAccessOnly>,
        /// Why — recorded with what ended.
        #[arg(long)]
        reason: String,
        /// Print how many would end, and change nothing.
        #[arg(long)]
        dry_run: bool,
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

/// One kind of access `scarab-server admin end-access` can end on its own.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum EndAccessOnly {
    /// Sessions, in a browser or on the command line.
    Sessions,
    /// People's API tokens, those made for an agent included.
    ApiTokens,
    /// The tokens of service accounts.
    ServiceAccountTokens,
    /// Connected apps, with their tokens.
    ConnectedApps,
}

/// `scarab-server admin repair <command>`.
#[derive(Debug, Clone, PartialEq, Eq, Subcommand)]
pub enum RepairCommand {
    /// List the open Diagnoses, one per line: id, org, kind, state and what
    /// was found.
    List {
        /// Only this Org's.
        #[arg(long)]
        org: Option<String>,
        /// Also the latest closed ones (repaired or cleared).
        #[arg(long)]
        all: bool,
    },
    /// Apply Diagnosis <ID>'s Repair. For a repository created again on the
    /// forge, the new repository takes over the Project (its secrets,
    /// grants, role bindings and history stay); refused (exit 3) when the
    /// Diagnosis is closed, the Project no longer records the old id, or
    /// the new repository is another Project's or another account's; does
    /// not read the forge. For a move to another connection, the Project is
    /// bound through the new connection; the forge is read through it first
    /// with the server's own configuration and secret store (run it where
    /// the server runs, with `SCARAB_PUBLIC_URL` set), and refused (exit 3)
    /// when it does not confirm the move or cannot be read. Recorded in the OrgSecurityEventLog as
    /// `repair.applied` with this host, OS user and reason, in the same
    /// transaction.
    Apply {
        /// The Diagnosis's id (`dg_…`, from `list`).
        id: String,
        /// Why — recorded with the Repair.
        #[arg(long)]
        reason: Option<String>,
        /// Apply it even when the new repository's owner cannot be compared
        /// with the connection's account (either is unknown). Recorded with
        /// the Repair; the new id never counts as proof of the account.
        #[arg(long)]
        owner_unchecked: bool,
        /// For a move: apply it without reading the forge. The Project's
        /// reach through the new connection is marked unproven, shown on
        /// its Settings tab and in the record, until the hourly repository
        /// check proves it. Until then a Forgejo repository's events are
        /// lost: only the old connection's webhook is on it.
        #[arg(long)]
        forge_unchecked: bool,
    },
}
