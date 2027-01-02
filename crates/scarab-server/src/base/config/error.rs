//! Why the boot configuration was refused.

use crate::base::config::MIN_WEBHOOK_DELIVERY_RETENTION_DAYS;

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
        "cloud identities are partially configured (ADR-0090) — missing: {0}. Set \
         SCARAB_CLOUD_IDENTITY_ISSUER, _TOKEN_KEY_FILE, _CA_FILE and _CA_KEY_FILE \
         together (`scarab-server identity keygen <dir>` writes the three files), or \
         none to turn cloud identities off."
    )]
    PartialCloudIdentity(String),

    #[error(
        "SCARAB_CLOUD_IDENTITY_ISSUER {0:?} is not an `https://` URL without spaces. \
         It is every cloud identity token's `iss`; nothing fetches it, so it names the \
         install, e.g. `https://scarab.example.com`."
    )]
    InvalidCloudIdentityIssuer(String),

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
        "login provider `{provider}`: {field} is a plain http:// URL on a host that is not \
         loopback. What sign-in sends through it (the client secret, the authorization code \
         or people's access tokens) would cross the network unencrypted. Use https, or set \
         SCARAB_OAUTH_ALLOW_HTTP=1 for a test install on a network you trust. Plain http is accepted without it on \
         localhost, 127.0.0.0/8 and ::1."
    )]
    OAuthEndpointNotHttps {
        provider: String,
        field: &'static str,
    },

    #[error(
        "login provider `{provider}`: {field} is not an absolute http(s) URL with a host, \
         e.g. https://idp.example/oauth/token."
    )]
    OAuthEndpointNotUrl {
        provider: String,
        field: &'static str,
    },

    #[error(
        "SCARAB_STEP_UP=`{0}` is not a mode (ADR-0073). Step-up confirmation is always \
         enforced in production: unset it, or set it to `enforce`. There is no `off` or \
         `log` mode — only SCARAB_DEV_INSECURE=1 (dev only) turns it off."
    )]
    InvalidStepUpMode(String),

    #[error(
        "SCARAB_SIGN_IN_READS=`{0}` is not a value (chart `scarab.oauth.signInReads`): want \
         `roles` (reading needs a role, the default) or `everyone` (whoever signs in can read \
         every org)."
    )]
    InvalidSignInReads(String),

    #[error(
        "{env}=`{got}` is not a value (chart `{chart}`): want a whole number of {unit} from 1 \
         to {max}."
    )]
    InvalidCredentialLimit {
        env: &'static str,
        chart: &'static str,
        unit: &'static str,
        max: u32,
        got: String,
    },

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
        "SCARAB_DEPOT_EXPIRY is {0:?}, which is not a mode: want `on` (delete packs past \
         their retention that no record needs), `report` (delete nothing, log what could \
         go) or `off`. It decides what is deleted, so a typo refuses the start."
    )]
    InvalidDepotExpiry(String),

    #[error(
        "SCARAB_DEPOT_EXPIRY_BATCH={0:?} is invalid — want how many stored outputs one pass may \
         delete, 1 to 1000. To delete none, set SCARAB_DEPOT_EXPIRY to `report` or `off`."
    )]
    InvalidDepotExpiryBatch(String),

    #[error(
        "SCARAB_RETENTION_WEBHOOK_DELIVERY_DAYS is set but invalid — want an integer number \
         of days, at least {MIN_WEBHOOK_DELIVERY_RETENTION_DAYS}. GitHub redelivers a \
         delivery up to 3 days after it was sent, and a redelivery of a delivery already \
         pruned creates its Runs again (ADR-0083 §8)."
    )]
    InvalidWebhookDeliveryRetention,

    #[error(
        "SCARAB_RETENTION_SIGN_IN_DAYS is set but invalid — want an integer number of days, \
         at least 1 (how long the records of sign-ins are kept, default 400)."
    )]
    InvalidSignInRetention,

    #[error(
        "SCARAB_RETENTION_RUN_DAYS={0:?} is invalid — want an integer number of days, at least 1 \
         (how long after it ended the daily report counts a Run as old, default 400)."
    )]
    InvalidRunRetention(String),

    #[error(
        "SCARAB_RUN_EXPIRY=on is refused: this version of Scarab cannot delete Runs. Set it to \
         `report` (count once a day which Runs are old, and delete none) or `off`."
    )]
    RunExpiryCannotDelete,

    #[error(
        "SCARAB_RUN_EXPIRY={0:?} is not a mode of the report on old Runs — want `report` (count \
         once a day which Runs are old, and delete none) or `off`."
    )]
    InvalidRunExpiry(String),

    #[error(
        "SCARAB_RUN_FILE_DELETION={0:?} is not a mode: want `on` (an admin of an org can delete \
         the files of one Run early) or `off`."
    )]
    InvalidRunFileDeletion(String),

    #[error(
        "SCARAB_ACCESS_LOG={0:?} is not a mode of the access log: want `sensitive` (a line for \
         each read of a log, a file or a security record) or `off`."
    )]
    InvalidAccessLog(String),

    #[error("SCARAB_METRICS_ADDR cannot be used: {0}")]
    InvalidMetricsAddr(String),

    /// Where events are sent, or the key that signs them, is wrong. The text
    /// names the setting and never its value.
    #[error("the event webhook cannot be used: {0}")]
    InvalidEventWebhook(String),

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
        "SCARAB_PROJECT_RUN_CAP is set but invalid (got {0:?}) — want a non-negative \
         integer: the most Runs of one project that may be Running at once (ADR-0011); \
         0 or unset means no cap."
    )]
    InvalidProjectRunCap(String),

    #[error(
        "SCARAB_FILE_PARAM_MAX_BYTES is set but invalid (got {0:?}) — want a whole number \
         of bytes from 1 to 10485760: the most one file sent for a Run's file input may \
         hold. 10 MiB is the ceiling, the most a Pipeline's `max_size` may name, so the \
         setting can only lower it."
    )]
    InvalidFileParamMaxBytes(String),

    #[error(
        "SCARAB_DEPOT_OUTAGE_WAIT_SECS is set but invalid (got {0:?}) — want a whole number \
         of seconds from 0 to 86400: how long a Step waits for an unavailable Data Depot \
         before it fails (default 1800); 0 turns the wait off."
    )]
    InvalidDepotOutageWait(String),

    #[error(
        "SCARAB_CLIENT_IP_HEADER is set but is not an HTTP header name (got {0:?}). Want \
         the header your proxy writes the client's address into, e.g. `X-Real-IP` or \
         `X-Forwarded-For`, or leave it unset to count requests by the connection's address."
    )]
    InvalidClientIpHeader(String),

    #[error(
        "SCARAB_TRUSTED_PROXIES holds {0:?}, which is not an address range. Want a \
         comma-separated list of CIDR ranges (`10.0.0.0/8`, `2001:db8::/32`) or single \
         addresses: the addresses your proxy or ingress controller connects to the server \
         from."
    )]
    InvalidTrustedProxy(String),

    #[error(
        "SCARAB_CLIENT_IP_HEADER is set but SCARAB_TRUSTED_PROXIES is not. Anything that \
         reaches the server without going through your proxy (a step Pod) could write that \
         header. List the address ranges your proxy or ingress controller connects from in \
         SCARAB_TRUSTED_PROXIES; the header is read only on connections from them."
    )]
    ClientIpHeaderWithoutTrustedProxies,

    #[error(
        "SCARAB_AUDIT_CLIENT_ADDRESS={0:?} is not a switch: want `true` to record the client \
         address of each sign-in, or `false` (the default)"
    )]
    InvalidAuditClientAddress(String),

    /// Never with the value: an address with a password in it can be given.
    #[error(
        "SCARAB_PRIVACY_NOTICE_URL cannot be used: {0}. Want the https address of your \
         company's privacy notice, which the sign-in page then links to"
    )]
    InvalidPrivacyNoticeUrl(String),

    #[error(
        "SCARAB_UNSCHEDULABLE_GRACE_SECS is set but invalid (got {0:?}) — want 0 to 1800: \
         the seconds a k8s step Pod the scheduler calls Unschedulable waits for a node \
         before it fails; 0 fails it at once. The engine fails an attempt that has not \
         started 30 minutes after it was claimed, so a longer wait would never be reached."
    )]
    InvalidUnschedulableGrace(String),

    #[error(
        "SCARAB_BUILDKIT_PROCESS_SANDBOX is set but invalid (got {0:?}) — want on or off \
         (true or false): whether a build Step's Pod runs in its own user namespace so \
         BuildKit can use its process sandbox. on (the default) needs user namespaces for \
         Pods; off builds without the sandbox, in the build Pod of 0.11.1."
    )]
    InvalidBuildkitProcessSandbox(String),

    #[error(
        "SCARAB_NODE_METADATA is set but invalid (got {0:?}) — want blocked or open: whether \
         the chart's NetworkPolicy closes the cloud's node metadata service to step Pods \
         (scarab.nodeMetadata.block)."
    )]
    InvalidNodeMetadata(String),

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
        "the Helm chart's org settings are invalid: {0}\n\
         Fix SCARAB_ORG_SETTINGS[_FILE] (Helm: scarab.orgSettings) and redeploy."
    )]
    InvalidOrgSettings(String),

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
        "SCARAB_WORKSPACE_WARM_MIN_FREE_INODES_PERCENT is set but is not a percentage \
         from 0 to 99: {0:?}. Give a whole number (e.g. 10 keeps 10% of the warm \
         volume's inodes free; 0 turns the inode floor off), or unset it to accept the \
         default of 10. A knob that governs eviction must not be guessed at (ADR-0048)."
    )]
    InvalidWorkspaceWarmInodeFloor(String),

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

/// What a YAML value is, in words, without its content: for a boot error
/// that must not repeat a value that may be a secret. The value is read
/// into a `serde_json::Value`, which drops YAML tags.
pub(crate) fn yaml_kind(value: &serde_json::Value) -> &'static str {
    match value {
        serde_json::Value::Null => "empty",
        serde_json::Value::Bool(_) => "true or false",
        serde_json::Value::Number(_) => "a number",
        serde_json::Value::String(_) => "a string",
        serde_json::Value::Array(_) => "a list",
        serde_json::Value::Object(_) => "a mapping",
    }
}

/// `name` in backticks when it reads like an environment variable name
/// (`[A-Z_][A-Z0-9_]*`), otherwise nothing. A field that should name a
/// variable sometimes gets the secret pasted into it, and a boot error goes
/// to the Pod log.
pub(crate) fn env_var_name_shown(name: &str) -> String {
    let mut chars = name.chars();
    let looks_like_a_name = chars
        .next()
        .is_some_and(|c| c.is_ascii_uppercase() || c == '_')
        && chars.all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_');
    if looks_like_a_name {
        format!(" `{name}`")
    } else {
        String::new()
    }
}

/// A YAML reader message without the value it quotes. The messages "invalid
/// type: string \"…\", expected …", "invalid value: …, expected …",
/// "unknown variant `…`, expected …" and "unknown field `…`, expected …"
/// repeat what was written, and what was written in the wrong place can be a
/// secret: a value written where a key belongs is an unknown field. The kind
/// of value (`string`, `integer`, …) is kept; the field path, what was
/// expected and the line and column stay as the reader wrote them.
pub(crate) fn serde_message_without_values(msg: &str) -> String {
    const KINDS: &[&str] = &[
        "string", "integer", "floating", "boolean", "char", "sequence", "map", "unit", "bytes",
        "byte", "option", "enum", "newtype", "tuple",
    ];
    for prefix in [
        "invalid type: ",
        "invalid value: ",
        "unknown variant ",
        "unknown field ",
    ] {
        let Some(at) = msg.find(prefix) else {
            continue;
        };
        let start = at + prefix.len();
        // What was expected comes from our types, so the last ", expected "
        // is serde's own, whatever the value held.
        let Some(end) = msg.rfind(", expected ").filter(|end| *end >= start) else {
            return format!("{}{prefix}(value not shown)", &msg[..at]);
        };
        let kind = msg[start..end]
            .split_whitespace()
            .next()
            .filter(|word| KINDS.contains(word));
        let shown = match kind {
            Some(kind) => format!("{kind} (value not shown)"),
            None if prefix == "unknown field " => "(name not shown)".to_string(),
            None => "(value not shown)".to_string(),
        };
        return format!("{}{prefix}{shown}{}", &msg[..at], &msg[end..]);
    }
    msg.to_string()
}
