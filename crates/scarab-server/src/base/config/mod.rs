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
//! | `SCARAB_WORKSPACE_WARM_MIN_FREE_INODES_PERCENT` | env | the share of the warm filesystem's inodes the Depot's sweep keeps free (git-bug 6daae1d), 0-99: under it the sweep evicts even with bytes under budget. Unset = 10; `0` = no inode floor; a filesystem with no inode table (`f_files == 0`) has none either. Only meaningful under `--role workspace` |
//! | `SCARAB_DEPOT_BLOB_AUTHZ` | env | blob-read authorization mode on the Depot (ticket 52ef3aa): `enforce` (403 outside the token's roots closure; the default), `log` (the same check, but count and sample-log such a read and serve it), `off` (any valid token reads any blob, no check). Only meaningful under `--role workspace` |
//! | `SCARAB_WORKSPACE_REPLICAS` | env | the Depot StatefulSet's replica count (git-bug 12e2f6b); default 1. Above 1, with the template below, the executor gives each Step Pod its Cache's home replica |
//! | `SCARAB_WORKSPACE_HOME_URL_TEMPLATE` | env | one Depot replica's URL with `{ordinal}` for its StatefulSet ordinal, e.g. `http://scarab-workspace-{ordinal}.scarab.svc` (git-bug 12e2f6b). Cache saves and restores go to the replica chosen from the cache key; everything else keeps `SCARAB_WORKSPACE_URL`. Unset = caches use `SCARAB_WORKSPACE_URL` |
//! | `SCARAB_WSFETCH_IMAGE` | env | the workspace **helper** image every workspace Step Pod carries (ADR-0061): the fetch init container (s3-feed) AND the egress hold/drain sidecar (`scarab-wsfetch hold` / the in-Pod `drain` the control plane execs); default `ghcr.io/thulasi-ram/scarab-wsfetch:edge`. ADR-0062 stage 2 replaces only the **eager-fetch** role; the egress role survives it — the old "dies with the node driver" note (git-bug 0628369) applied to the fetch role alone and is closed as superseded |
//! | `SCARAB_WSFETCH_CPU_MILLIS` | env | requests==limits CPU (millicpu) for BOTH wsfetch helper containers (ticket 16a7768). Unset (or `0`), the helpers get a 50m CPU request and no CPU limit (git-bug e8b5967): a CPU limit throttles the drain's hashing |
//! | `SCARAB_WSFETCH_MEMORY_MIB` | env | requests==limits memory (MiB) for both wsfetch helper containers. Unset (or `0`), the helpers get a 64 MiB request and a 4096 MiB limit (git-bug e8b5967), set high because a lower default could OOM-loop a workspace holding one large file, and no derived budget: the wsfetch binary's own 256 MiB budget bounds transfer memory. When set it also derives the helper's transfer byte budget (half the limit, `SCARAB_WORKSPACE_TRANSFER_BUDGET_BYTES` on the containers) so the limit and the in-flight cap move on one knob. The helper whole-reads each file: a single workspace file approaching the limit needs it raised |
//! | `SCARAB_GITHUB_WEBHOOK_SECRET` | env | HMAC secret for `/webhooks/github`; empty = unset |
//! | `SCARAB_FORGEJO_WEBHOOK_SECRET` | env | HMAC secret for the shared `/webhooks/forgejo`, kept while older hooks move (each connection has its own); empty = unset |
//! | `SCARAB_GATE_TOKEN_SECRET` | env | enables external-gate release tokens (ADR-0034); empty = unset |
//! | `SCARAB_OIDC_ISSUER`, `_SIGNING_KEY_FILE`, `_AUDIENCE`, `_TOKEN_MAX_TTL_SECS`, `_PUBLIC_KEYS` | env | **removed** in 0.18 with the per-step OIDC token (ADR-0090): not read; any of them set is a boot warning, as `SCARAB_CLONE_IMAGE` is reported, so an operator sees that Steps no longer get the token |
//! | `SCARAB_CLOUD_IDENTITY_ISSUER` | env | the `iss` of every cloud identity token (ADR-0090): an `https://` URL naming the install. Nothing fetches it; a cloud is given the JWKS. Set all four `SCARAB_CLOUD_IDENTITY_*` settings or none; with none, cloud identities are off and a Run that asks for one is refused. A partial set refuses boot |
//! | `SCARAB_CLOUD_IDENTITY_TOKEN_KEY_FILE` | env | RSA private keys (PEM, at least 2048 bits) that sign cloud identity tokens: the first signs, every one is in the JWKS, so a key change lists the next key second, then first. `scarab-server identity keygen` writes one |
//! | `SCARAB_CLOUD_IDENTITY_CA_FILE` | env | CA certificates (PEM) for cloud identity certificates: the first signs, every one is published. Each must be `CA:true`; boot refuses one that is not |
//! | `SCARAB_CLOUD_IDENTITY_CA_KEY_FILE` | env | the first CA certificate's private key (PKCS#8 PEM); boot refuses a key that is not that certificate's |
//! | `SCARAB_CREDENTIAL_SERVER_IMAGE` | env | the credential server image (ADR-0090): the sidecar a Step Pod runs when the Step reads a `certificate` identity's credential document through it, on `127.0.0.1:29090`; default `ghcr.io/thulasi-ram/scarab-credential-server:edge` |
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
//! | `SCARAB_DEPOT_OUTAGE_WAIT_SECS` | env | seconds a Step whose inputs could not be fetched because the Data Depot was unavailable keeps being launched again (after 15 s, doubling to 5 min, without using an attempt), from its first such failure, before the next one fails it (GH 298); default 1800, at most 86400. `0` turns the wait off: such a failure uses an attempt like other never-started infra failures |
//! | `SCARAB_FILE_PARAM_MAX_BYTES` | env | the most bytes one Upload (a file for a Run's `type: file` input) may hold; default and ceiling 10485760 (10 MiB, the most a Pipeline's `max_size` may name). Only a lower value is accepted: a higher one, 0 or text refuses boot |
//! | `SCARAB_PROJECT_RUN_CAP` | env | how many of one project's Runs may be `Running` at once; the rest wait `Pending` (ADR-0011). Unset or `0` = no cap (default). A Run waiting on a gate is not counted |
//! | `SCARAB_CLIENT_IP_HEADER` | env | a header the proxy in front of the server writes the client's address into (`X-Real-IP`, `X-Forwarded-For`). Set, per-client limits (the Plugin frame routes) count a request from a `SCARAB_TRUSTED_PROXIES` peer against the last entry of that header's last line (a port and IPv6 brackets stripped), or the peer IP when that entry is missing or is not an IP; any other peer counts as itself. Unset (default) = the peer IP, and the header is never read: behind a proxy every client then shares the proxy's address. Only a header the proxy overwrites or appends to is safe. `Forwarded:` is not read. An invalid name, or a name without `SCARAB_TRUSTED_PROXIES`, refuses boot |
//! | `SCARAB_TRUSTED_PROXIES` | env | comma-separated CIDR ranges (or single addresses) of the proxy or ingress controller: `SCARAB_CLIENT_IP_HEADER` is read only on a connection from one of them. A range that also holds step Pods lets a step write the header. A value that is not CIDR refuses boot; unused without `SCARAB_CLIENT_IP_HEADER` |
//! | `SCARAB_AUDIT_CLIENT_ADDRESS` | env | `true`: the client address, as the two above say it, is stored with each sign-in and each refused one, and is in the access log's lines. `false`, unset or blank (default): it is written down nowhere. Another value refuses boot |
//! | `SCARAB_PRIVACY_NOTICE_URL` | env | the `https` address of the company's own privacy notice, which the sign-in page links to. Unset or blank: no link. Anything else refuses boot |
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
//! | `SCARAB_DEPOT_EXPIRY` | env | what happens to Depot packs past their retention: `on` deletes those no record needs, `report` deletes nothing and logs once an hour what could go, `off` does neither (git-bug d34026b); the default is `DepotExpiry`'s, and another word refuses boot |
//! | `SCARAB_RETENTION_WEBHOOK_DELIVERY_DAYS` | env | how long a webhook delivery and the outcomes it recorded are kept, in days (ADR-0083 §8); default 30, at least 7 (GitHub redelivers up to 3 days back, and a redelivery of a pruned delivery creates its Runs again) |
//! | `SCARAB_RETENTION_SIGN_IN_DAYS` | env | how long a record of a sign-in, a sign-out or a refused sign-in is kept, in days; default 400, at least 1 |
//! | `SCARAB_RETENTION_RUN_DAYS` | env | how long after it ended a Run counts as old in the daily report on old Runs, in days; default 400, at least 1. No Run is deleted |
//! | `SCARAB_RUN_EXPIRY` | env | `report` (default) counts the old Runs once a day and logs how many could go and why the others stay; `off` counts nothing. `on` and any other word refuse boot: this version cannot delete a Run |
//! | `SCARAB_RUN_FILE_DELETION` | env | `on` (default) lets an admin of an org delete the logs, artifacts and outputs of one ended Run early, with a passkey and a reason; `off` refuses it. Any other word refuses boot |
//! | `SCARAB_EVENTS_WEBHOOK_URL` | env | the one address events are sent to; unset = nothing is sent. `https`, or `http` to a Kubernetes Service (`.svc`) or this machine |
//! | `SCARAB_EVENTS_WEBHOOK_SECRET` | env | the key that signs them (`whsec_` and 24 to 64 bytes in base64), or `<new>,<old>` while it changes; required with the address |
//! | `SCARAB_EVENTS_WEBHOOK_NAME` | env | what the receiver's place in the logs is kept under; default `webhook`. A new name starts again |
//! | `SCARAB_EVENTS_WEBHOOK_START_FROM` | env | where a new name starts: `now` (default) or `beginning` |
//! | `SCARAB_RETENTION_STEP_POD_MINUTES` | env | how long after a Run finishes its step Pods, and a shared service's Service and NetworkPolicy, stay in the step namespace, in minutes (git-bug 986542a); default 60. The k8s executor only; a Pod whose Run this database does not know is never deleted |
//! | `SCARAB_RETENTION_CONFIG_FILE` | env | path to the operator retention config (ADR-0065 s2): the named RetentionProfile registry, TTL-only (YAML/JSON, gitops-managed), for logs, artifacts and packs; a bad path/parse/validation is a boot failure |
//! | `SCARAB_OAUTH_OWNERS` | env | comma-separated entries granted `Owner` at login (bootstrap until scoped RBAC, ADR-0049 C2); what everyone else can read is `SCARAB_SIGN_IN_READS`. An entry matches a **Principal id** (`alice` from the legacy provider, `github:alice` from a named one) **or** `<provider>:<email>` when THAT provider asserts `email_verified`. A bare email is accepted only with a single provider (ADR-0069) — unverified/absent verification never grants `Owner` |
//! | `SCARAB_SIGN_IN_READS` | env | what a person who signs in can read before they hold a role (ADR-0111): `roles`, nothing, or `everyone`, every org. Unset or blank is `roles`. Any other value refuses boot |
//! | `SCARAB_MAX_TOKEN_DAYS` | env | the longest a new API token, agent token, service account token or connected app lasts, in days (ADR-0111): 1 to 365, default 365. Ones that exist keep their expiry. Any other value refuses boot |
//! | `SCARAB_MAX_SESSION_HOURS` | env | how long a new login session lasts, in hours (ADR-0111): 1 to 24, default 24. Any other value refuses boot |
//! | `SCARAB_OAUTH_PROVIDER_ID` / `_PROVIDER_NAME` / `_FORGE_URL` | env | the legacy single provider's id (default `default`; it mints the pre-ADR-0069 bare ids), its login-button label, and the forge it IS (equal to that forge's connection `base_url`, e.g. `https://api.github.com`) so a forge import resolves through it (ADR-0069) |
//! | `SCARAB_OAUTH_PROVIDERS` / `_FILE` | env | further login providers as a YAML/JSON list (ADR-0069): `{id, name, client_id, client_secret \| client_secret_env, authorize_url, token_url, userinfo_url, issuer?, scopes?, forge_url?, unqualified_ids?, login?}`. Ids are `[a-z0-9-]+` and prefix the Principal ids they mint. `login: false` (default `true`) makes a provider link-only: accounts on it can be linked, nobody signs in with it. Duplicate ids, two `unqualified_ids`, two providers on one `forge_url`, no provider with `login: true`, or an email owners entry qualified by a link-only provider refuse boot. Inline wins over `_FILE` |
//! | `SCARAB_OAUTH_ALLOW_HTTP` | env | `1` accepts a login provider whose authorize, token, userinfo, issuer or forge URL is plain `http` on a host that is not loopback; each such provider gets a boot warning. Unset (default) refuses the boot, naming the provider and the field. Plain `http` on `localhost`, 127.0.0.0/8 or `::1` is accepted without it |
//! | `SCARAB_OAUTH_LOGIN` | env | `true` (default) or `false`: whether people sign in with the legacy single provider. `false` makes it link-only. Setting it without the five above is partial config and refuses boot |
//! | `SCARAB_CONNECTIONS` | env | the declarative `connections:` block inline (YAML/JSON, ADR-0060 part D): config-owned forge connections, provisioned at boot and read-only in the UI. `connections: []` hands them all back; with neither variable set nothing changes. Wins over `_FILE` |
//! | `SCARAB_CONNECTIONS_FILE` | env | path to a file holding the same `connections:` block (the GitOps shape: a ConfigMap mount). A bad path/parse/validation is a boot failure |
//! | `SCARAB_ORG_SETTINGS` | env | the Environments and Policies the Helm chart owns, inline (YAML/JSON, `org_settings:`; ADR-0101): written at boot, read-only in the UI. `org_settings: []` hands them all back; with neither variable set nothing changes. Wins over `_FILE` |
//! | `SCARAB_ORG_SETTINGS_FILE` | env | path to a file holding the same `org_settings:` list (a ConfigMap mount). A bad path/parse/validation, or an item the UI owns, is a boot failure |
//! | `SCARAB_CHART_VERSION` | env | the Helm chart's version, which the org's security log names beside each change the chart makes; default: this server's version |
//! | `SCARAB_ACCESS_LOG` | env | `sensitive`: one line on stdout for each read of a log, a workspace, an artifact, a file input, the security events or an access review, with who and what. `off`: none. Unset or blank: `sensitive`. Any other value refuses boot |
//! | `SCARAB_METRICS_ADDR` | env | a listener of its own for `/metrics`, as `ip:port`; the API's port then answers 404 for it. Unset or blank: on the API's. Another listener's address, or one that cannot be bound, refuses boot. The Depot ignores it |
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

mod cli;
mod client_address;
mod cloud_identity;
mod declared;
mod depot_settings;
mod error;
mod evidence;
mod node_metadata;
mod oauth;
mod plugins;
mod report;
mod sandbox_notice;
mod stores;

pub use cli::{
    AdminCommand, Cli, ConfigCommand, DepotCommand, ExecutorKind, IdentityCommand, RepairCommand,
    RepairMode, Role, ServerCommand,
};
pub use client_address::ClientAddresses;
pub use cloud_identity::{
    generate_cloud_identity_keys, CloudIdentityConfig, CloudIdentityKeyFiles,
};
pub(crate) use declared::forge_base_url;
pub use declared::{
    connections_from_env, connections_without_credentials, org_settings_from_env, ConnectionSpec,
};
pub use depot_settings::{ignored_by_the_depot, DEPOT_SETTINGS};
pub use error::ConfigError;
pub use evidence::{AccessLog, EventWebhook, SigningKey};
pub use node_metadata::NodeMetadata;
pub use oauth::credential_limits::CredentialLimits;
pub(crate) use oauth::{is_email_owner_entry, is_plain_http_off_loopback, owner_entry_email};
pub use oauth::{OAuthConfig, OAuthServerConfig, SignInReads, MIN_OAUTH_REFRESH_KEY_BYTES};
pub use plugins::{PluginsConfig, DEFAULT_BROKER_ADDR, DEFAULT_PLUGIN_NAMESPACE};
pub use sandbox_notice::BuildSandboxWarning;
pub use stores::{
    BlobAuthzMode, DepotExpiry, ResultsEgressConfig, RunExpiry, S3Config, StoreConfig,
    WorkspaceServiceConfig, DEFAULT_RUN_RETENTION_DAYS, DEFAULT_WARM_MIN_FREE_INODES_PERCENT,
};

use base64::Engine;

use crate::base::config::declared::connections::is_provider_id;
use crate::base::config::oauth::oauth_providers;
use crate::base::config::stores::{cache_home_from_env, helper_axis};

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
/// returns is. Launching or following one Step, which runs beside the cycle,
/// is cut off after as long and tried again. So is a pass that posts commit
/// statuses, where each post is progress.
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

/// The settings of the per-step OIDC token and its public issuer, which 0.18
/// removed (ADR-0090). None is read; any of them set is a boot warning
/// ([`Config::removed_oidc_settings`]), since Steps that relied on the token
/// now start without it.
pub const REMOVED_OIDC_SETTINGS: [&str; 5] = [
    "SCARAB_OIDC_ISSUER",
    "SCARAB_OIDC_SIGNING_KEY_FILE",
    "SCARAB_OIDC_AUDIENCE",
    "SCARAB_OIDC_TOKEN_MAX_TTL_SECS",
    "SCARAB_OIDC_PUBLIC_KEYS",
];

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

/// The default and the floor of `SCARAB_RETENTION_WEBHOOK_DELIVERY_DAYS`
/// (ADR-0083 §8): under GitHub's 3-day redelivery window a Redeliver would
/// find no outcomes and create every Run again; 7 days leaves room for clock
/// and sweep timing.
pub const DEFAULT_WEBHOOK_DELIVERY_RETENTION_DAYS: u32 = 30;

pub const MIN_WEBHOOK_DELIVERY_RETENTION_DAYS: u32 = 7;

/// The default of `SCARAB_RETENTION_SIGN_IN_DAYS`: a year, and the time an
/// audit of that year takes to start.
pub const DEFAULT_SIGN_IN_RETENTION_DAYS: u32 = 400;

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
    /// The cloud identity signing keys (ADR-0090). `None`: cloud
    /// identities are off.
    pub cloud_identity: Option<CloudIdentityConfig>,
    /// `SCARAB_CREDENTIAL_SERVER_IMAGE`: the image of the credential server
    /// a Step Pod runs when the Step reads a cloud identity through it
    /// (ADR-0090). Default [`scarab_executor_k8s::DEFAULT_CREDENTIAL_SERVER_IMAGE`].
    pub credential_server_image: String,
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
    /// `SCARAB_BUILDKIT_PROCESS_SANDBOX`: whether a `rootless-buildkit` Step's
    /// Pod lets BuildKit use its process sandbox (`hostUsers: false`,
    /// `procMount: Unmasked`; git-bug dfa1b5f). `on` (also `true`, unset or
    /// empty) is the default; `off` (also `false`) builds without it, for a
    /// cluster without user namespaces for Pods.
    pub buildkit_process_sandbox: bool,
    /// `SCARAB_NODE_METADATA`, `SCARAB_NODE_METADATA_ORGS`: whether the
    /// chart's NetworkPolicy closes the cloud's node metadata service to step
    /// Pods, and the orgs it stays open to (git-bug dc03e80).
    pub node_metadata: NodeMetadata,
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
    /// `SCARAB_FILE_PARAM_MAX_BYTES`: the most bytes one Upload may hold.
    /// Default and ceiling [`scarab_pipeline::FILE_PARAM_MAX_BYTES`]; the
    /// setting can only lower it.
    pub file_param_max_bytes: u64,
    /// `SCARAB_DEPOT_OUTAGE_WAIT_SECS`: how long a Step waits for an
    /// unavailable Data Depot, from its first failure on it, before the next
    /// one fails it (GH 298). Default 1800; `0` turns the wait off.
    pub depot_outage_wait_secs: u64,
    /// `SCARAB_CLIENT_IP_HEADER` and `SCARAB_TRUSTED_PROXIES`: what
    /// per-client limits count a request against, the connection's peer IP
    /// (unset or blank) or, on a connection from a trusted proxy, the
    /// header that proxy writes the client's address into. With
    /// `SCARAB_AUDIT_CLIENT_ADDRESS`, what is written down too.
    pub client_addresses: ClientAddresses,
    /// The company's own privacy notice, linked to from the sign-in page
    /// (`SCARAB_PRIVACY_NOTICE_URL`).
    pub privacy_notice_url: Option<String>,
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
    /// Read at boot (a bad path is a boot failure, ADR-0048). Overridden by `github_app_pem` if both are set.
    pub github_app_pem_file: Option<String>,
    /// The [`REMOVED_OIDC_SETTINGS`] that are set: not read, named in a boot
    /// warning.
    pub removed_oidc_settings: Vec<&'static str>,
    /// `SCARAB_CLONE_IMAGE` was set. Nothing reads it since ADR-0076 §9:
    /// the clone library pins its image, and an org that mirrors it installs
    /// a version that pins the mirror. The startup report says so.
    pub clone_image_ignored: bool,
    /// Path to the operator **placement config** file (ADR-0055): the cluster
    /// baseline (tolerations/nodeSelector/default resources) + the named
    /// PlacementProfile registry, YAML/JSON, gitops-managed. `None` = no baseline
    /// and an empty registry (pre-0055 behavior). Read at boot; a bad path/parse
    /// is a boot failure (ADR-0048).
    pub placement_config_file: Option<String>,
    /// OAuth/OIDC login providers (ADR-0049 C1, ADR-0069). Non-empty = real
    /// authn wired; empty is only bootable under `SCARAB_DEV_INSECURE=1`. The
    /// legacy single-provider `SCARAB_OAUTH_*` variables, if set, are first.
    pub oauth: Vec<OAuthConfig>,
    /// The ids of the login providers with a plain `http` endpoint off
    /// loopback, accepted only because `SCARAB_OAUTH_ALLOW_HTTP` is set.
    /// Each gets a boot warning.
    pub oauth_plain_http: Vec<String>,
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
    /// Whether packs past that are deleted, only counted, or left alone.
    pub depot_expiry: DepotExpiry,
    /// The most stored outputs one expiry pass deletes.
    pub depot_expiry_batch: u32,
    /// How long after a Run finishes its step Pods stay, in minutes (git-bug
    /// 986542a; default 60). The step Pod sweep deletes them after that.
    pub retention_step_pod_minutes: u32,
    /// How long a webhook delivery and its recorded outcomes are kept, in
    /// days (ADR-0083 §8; default 30, at least
    /// [`MIN_WEBHOOK_DELIVERY_RETENTION_DAYS`]).
    pub retention_webhook_delivery_days: u32,
    /// How long a sign-in record is kept, in days (default
    /// [`DEFAULT_SIGN_IN_RETENTION_DAYS`], at least 1).
    pub retention_sign_in_days: u32,
    /// How long after it ended a Run counts as old, in days (default
    /// [`DEFAULT_RUN_RETENTION_DAYS`], at least 1). No Run is deleted.
    pub retention_run_days: u32,
    /// Whether the old Runs are counted once a day.
    pub run_expiry: RunExpiry,
    /// Whether an admin can delete the files of one Run early.
    pub run_file_deletion: bool,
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
    /// resolved at boot from `SCARAB_CONNECTIONS[_FILE]`. Each of these is
    /// authoritative over its DB row and read-only in the UI. `None` = no
    /// list was given, so the start leaves every connection as it is; an
    /// empty list releases the ones config owned.
    pub connections: Option<Vec<ConnectionSpec>>,
    /// The Environments and Policies the Helm chart owns (ADR-0101), from
    /// `SCARAB_ORG_SETTINGS[_FILE]`.
    pub org_settings: Option<scarab_org_settings::OrgSettings>,
    /// The Helm chart's version (`SCARAB_CHART_VERSION`), as the security
    /// log names it.
    pub chart_version: String,
    /// The plugin runtime and its CredentialBroker (ADR-0072).
    pub plugins: PluginsConfig,
    /// A listener of its own for `/metrics` (`SCARAB_METRICS_ADDR`). `None`:
    /// it is on the API's.
    pub metrics_addr: Option<String>,
    /// Whether each sensitive read gets a line in the server's own log
    /// (`SCARAB_ACCESS_LOG`).
    pub access_log: AccessLog,
    /// Step-up confirmation (ADR-0073, `SCARAB_STEP_UP`).
    pub step_up: StepUpMode,
    /// What a person who signs in may read without a role (ADR-0111 §1),
    /// `SCARAB_SIGN_IN_READS`.
    pub sign_in_reads: SignInReads,
    /// How long a new token and a new session last at most (ADR-0111 §6),
    /// `SCARAB_MAX_TOKEN_DAYS` and `SCARAB_MAX_SESSION_HOURS`.
    pub credential_limits: CredentialLimits,
    /// The OAuth authorization server for Plugin endpoints (ADR-0086 §7),
    /// `SCARAB_OAUTH_SERVER=on`. `None`: off, and every OAuth route answers
    /// 404.
    pub oauth_server: Option<OAuthServerConfig>,
    /// Where events are sent, `SCARAB_EVENTS_WEBHOOK_URL`. `None`: nowhere.
    pub event_webhook: Option<EventWebhook>,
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

/// An HMAC secret from the environment: `None` when unset or empty.
fn hmac_secret(raw: Option<String>) -> Option<Vec<u8>> {
    raw.filter(|v| !v.is_empty()).map(String::into_bytes)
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

impl Config {
    /// Resolve and validate the boot configuration from the parsed CLI plus the
    /// process environment. The only place the server reads `SCARAB_*` env.
    pub fn resolve(cli: &Cli) -> Result<Self, ConfigError> {
        Self::resolve_from(cli, |key| std::env::var(key).ok())
    }

    /// [`resolve`](Self::resolve) with `env` in place of the process
    /// environment (tests, and the operator's commands run in one).
    pub fn resolve_from(
        cli: &Cli,
        env: impl Fn(&str) -> Option<String>,
    ) -> Result<Self, ConfigError> {
        // Each role is asked for what it uses: the Depot for its own settings.
        // A new `env(..)` read that the Depot needs also needs an entry in
        // `DEPOT_SETTINGS`; without one it is always unset there.
        let env = depot_settings::settings_of(cli.role, env);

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

        let cloud_identity = CloudIdentityConfig::resolve(&env)?;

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
                login: match env("SCARAB_OAUTH_LOGIN").filter(|v| !v.trim().is_empty()) {
                    None => true,
                    Some(v) => match v.trim().to_ascii_lowercase().as_str() {
                        "true" => true,
                        "false" => false,
                        _ => {
                            // The value is not named: it may be a secret set
                            // in the wrong variable, and this error is logged.
                            return Err(ConfigError::InvalidOAuthProviders(
                                "SCARAB_OAUTH_LOGIN must be `true` or `false`".into(),
                            ));
                        }
                    },
                },
            })
        } else if oauth_vals.iter().any(Option::is_some)
            || ["SCARAB_OAUTH_ISSUER", "SCARAB_OAUTH_LOGIN"]
                .iter()
                .any(|k| env(k).filter(|v| !v.trim().is_empty()).is_some())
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
        let (oauth, oauth_plain_http) = oauth_providers(oauth, &env)?;

        // Auth default-deny (ADR-0048): a boot that can authenticate no one
        // must not pretend to be up — OAuth login (ADR-0049) or the loud
        // dev escape hatch. Scoped to the roles that serve the human-facing
        // surface: the workspace role's authenticator is the fence-scoped
        // workspace token (SCARAB_WORKSPACE_TOKEN_SECRET — its own refusal
        // below, so this is not "authenticates no one"), it mounts no OAuth
        // login route, and no OAuth setting is read for it.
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

        let buildkit_process_sandbox =
            match env("SCARAB_BUILDKIT_PROCESS_SANDBOX").filter(|v| !v.trim().is_empty()) {
                None => true,
                // `true` and `false` are the values of 0.11.2 to 0.15; a
                // chart value written `on` or `off` without quotes reaches
                // here as `true` or `false` (YAML 1.1 booleans).
                Some(v) => match v.trim().to_ascii_lowercase().as_str() {
                    "on" | "true" => true,
                    "off" | "false" => false,
                    _ => return Err(ConfigError::InvalidBuildkitProcessSandbox(v)),
                },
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

        let file_param_max_bytes =
            match env("SCARAB_FILE_PARAM_MAX_BYTES").filter(|v| !v.trim().is_empty()) {
                Some(v) => v
                    .trim()
                    .parse::<u64>()
                    .ok()
                    .filter(|n| (1..=scarab_pipeline::FILE_PARAM_MAX_BYTES).contains(n))
                    .ok_or(ConfigError::InvalidFileParamMaxBytes(v))?,
                None => scarab_pipeline::FILE_PARAM_MAX_BYTES,
            };

        let depot_outage_wait_secs =
            match env("SCARAB_DEPOT_OUTAGE_WAIT_SECS").filter(|v| !v.trim().is_empty()) {
                Some(v) => v
                    .trim()
                    .parse::<u64>()
                    .ok()
                    .filter(|s| *s <= 86_400)
                    .ok_or(ConfigError::InvalidDepotOutageWait(v))?,
                None => (scarab_engine::DEFAULT_DEPOT_OUTAGE_WAIT_MS / 1000) as u64,
            };

        let client_addresses = ClientAddresses::resolve(
            env("SCARAB_CLIENT_IP_HEADER"),
            env("SCARAB_TRUSTED_PROXIES"),
            env("SCARAB_AUDIT_CLIENT_ADDRESS"),
        )?;
        let privacy_notice_url = evidence::privacy_notice::from_env(&env)?;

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
        let org_settings = org_settings_from_env(&env)?;
        let chart_version = env("SCARAB_CHART_VERSION")
            .filter(|v| !v.is_empty())
            .unwrap_or_else(|| env!("CARGO_PKG_VERSION").to_string());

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
                warm_min_free_inodes_percent: match env(
                    "SCARAB_WORKSPACE_WARM_MIN_FREE_INODES_PERCENT",
                )
                .filter(|v| !v.is_empty())
                {
                    Some(raw) => raw
                        .trim()
                        .parse::<u8>()
                        .ok()
                        .filter(|p| *p < 100)
                        .ok_or_else(|| ConfigError::InvalidWorkspaceWarmInodeFloor(raw.clone()))?,
                    None => DEFAULT_WARM_MIN_FREE_INODES_PERCENT,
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
                // shipped default (`enforce`); garbage refuses the boot, so a
                // typo never picks a mode the operator did not name.
                blob_authz: match env("SCARAB_DEPOT_BLOB_AUTHZ")
                    .map(|v| v.trim().to_string())
                    .filter(|v| !v.is_empty())
                {
                    None => BlobAuthzMode::default(),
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

        let metrics_addr = evidence::metrics_addr_from_env(&env, &cli.addr, &plugins)?;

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
        if step_up == StepUpMode::Enforce && !oauth.is_empty() && !step_up_public_url_ok(&ui_url) {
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
            // An HMAC secret set to "" is unset, not a zero-length key that
            // anyone can sign with (an env file's `KEY=` line).
            github_webhook_secret: hmac_secret(env("SCARAB_GITHUB_WEBHOOK_SECRET")),
            forgejo_webhook_secret: hmac_secret(env("SCARAB_FORGEJO_WEBHOOK_SECRET")),
            gate_token_secret: hmac_secret(env("SCARAB_GATE_TOKEN_SECRET")),
            cloud_identity,
            credential_server_image: env("SCARAB_CREDENTIAL_SERVER_IMAGE")
                .filter(|v| !v.trim().is_empty())
                .unwrap_or_else(|| {
                    scarab_executor_k8s::DEFAULT_CREDENTIAL_SERVER_IMAGE.to_string()
                }),
            master_keys,
            master_key_warnings,
            dev_insecure,
            step_timeout_secs,
            unschedulable_grace_secs,
            buildkit_process_sandbox,
            node_metadata: NodeMetadata::from_env(&env)?,
            driver_stall_cutoff_secs,
            driver_stalled_after_secs,
            log_automata_budget_mib,
            project_run_cap,
            file_param_max_bytes,
            depot_outage_wait_secs,
            client_addresses,
            privacy_notice_url,
            public_url,
            ui_url,
            github_app_id: env("SCARAB_GITHUB_APP_ID").filter(|v| !v.is_empty()),
            github_app_pem: env("SCARAB_GITHUB_APP_PEM").filter(|v| !v.is_empty()),
            github_app_pem_file: env("SCARAB_GITHUB_APP_PEM_FILE").filter(|v| !v.is_empty()),
            removed_oidc_settings: REMOVED_OIDC_SETTINGS
                .into_iter()
                .filter(|name| env(name).is_some_and(|v| !v.trim().is_empty()))
                .collect(),
            clone_image_ignored: env("SCARAB_CLONE_IMAGE").is_some_and(|v| !v.is_empty()),
            placement_config_file: env("SCARAB_PLACEMENT_CONFIG_FILE").filter(|v| !v.is_empty()),
            oauth,
            oauth_plain_http,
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
            depot_expiry: DepotExpiry::from_env(&env)?,
            depot_expiry_batch: stores::depot_expiry_batch(&env)?,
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
            retention_sign_in_days: match env("SCARAB_RETENTION_SIGN_IN_DAYS")
                .filter(|v| !v.is_empty())
            {
                Some(v) => v
                    .parse::<u32>()
                    .ok()
                    .filter(|d| *d >= 1)
                    .ok_or(ConfigError::InvalidSignInRetention)?,
                None => DEFAULT_SIGN_IN_RETENTION_DAYS,
            },
            retention_run_days: stores::run_retention_days(&env)?,
            run_expiry: RunExpiry::from_env(&env)?,
            run_file_deletion: stores::run_file_deletion(&env)?,
            retention_config_file: env("SCARAB_RETENTION_CONFIG_FILE").filter(|v| !v.is_empty()),
            cas_concurrency,
            connections,
            org_settings,
            chart_version,
            plugins,
            metrics_addr,
            access_log: AccessLog::from_env(&env)?,
            step_up,
            sign_in_reads: SignInReads::from_env(env("SCARAB_SIGN_IN_READS"))?,
            credential_limits: CredentialLimits::from_env(&env)?,
            oauth_server: OAuthServerConfig::resolve(&env)?,
            event_webhook: EventWebhook::from_env(&env)?,
        })
    }
}

#[cfg(test)]
mod tests;
