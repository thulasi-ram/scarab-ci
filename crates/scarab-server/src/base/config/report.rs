//! What the server says about its configuration at boot: the dev-mode
//! warnings, the step-up line and the startup report.

use crate::base::config::cli::{ExecutorKind, Role};
use crate::base::config::declared::connections::redact_url;
use crate::base::config::stores::StoreConfig;
use crate::base::config::{Config, EventWebhook, StepUpMode};

impl Config {
    /// The loud boot warnings the dev escape hatch trades hard-fails for
    /// (ADR-0048): insecure is opt-in and screaming, never silent.
    pub fn boot_warnings(&self) -> Vec<String> {
        let mut warnings = self.master_key_warnings.clone();
        if !self.removed_oidc_settings.is_empty() {
            warnings.push(format!(
                "⚠ PER-STEP OIDC TOKEN REMOVED — {} is set and not read: since 0.18 no Step \
                 gets SCARAB_OIDC_TOKEN_FILE (ADR-0090). Move the Steps that used it to cloud \
                 identities (the CHANGELOG lists the steps), then unset it",
                self.removed_oidc_settings.join(", ")
            ));
        }
        if !self.oauth_plain_http.is_empty() {
            warnings.push(format!(
                "⚠ PLAIN-HTTP LOGIN — login provider(s) {} have an http:// URL off loopback: \
                 what sign-in sends through it (the client secret, the authorization code or \
                 people's access tokens) crosses the network unencrypted \
                 (SCARAB_OAUTH_ALLOW_HTTP=1)",
                self.oauth_plain_http.join(", ")
            ));
        }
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
            if self.buildkit_process_sandbox {
                "build sandbox: on, build Pods are made for BuildKit's process sandbox \
                 (hostUsers: false; the default), and a build library that does not confirm it \
                 is named on the Run. A cluster without user namespaces for Pods fails build \
                 steps; SCARAB_BUILDKIT_PROCESS_SANDBOX=off builds without it"
                    .to_string()
            } else {
                "build sandbox: off, BuildKit runs without its process sandbox \
                 (SCARAB_BUILDKIT_PROCESS_SANDBOX=off)"
                    .to_string()
            },
            match self.executor {
                ExecutorKind::K8s => self.node_metadata.report(),
                ExecutorKind::Local => "node metadata: steps are processes of this host and \
                                        reach what it reaches"
                    .to_string(),
            },
            format!(
                "driver limits: a cycle with no progress for {}s is cut off; /livez fails \
                 after {}s",
                self.driver_stall_cutoff_secs, self.driver_stalled_after_secs,
            ),
            format!(
                "log redaction tables: at most {} MiB built at once",
                self.log_automata_budget_mib
            ),
            format!(
                "client address (per-client limits): {}",
                self.client_addresses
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
            match &self.master_keys {
                None if matches!(self.role, Role::Workspace) => {
                    "secrets store: not opened (workspace role)".to_string()
                }
                keys => format!(
                "secrets store: enabled (envelope encryption, ADR-0014; KEK {})",
                match keys {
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
            )},
            format!(
                "auth: {}",
                match (self.oauth.as_slice(), self.dev_insecure) {
                    _ if matches!(self.role, Role::Workspace) =>
                        "the workspace token of each step (workspace role)".to_string(),
                    ([], true) =>
                        "DISABLED — SCARAB_DEV_INSECURE (all callers are Owner)".to_string(),
                    ([], false) => "enabled".to_string(),
                    (providers, _) => format!(
                        "OAuth/OIDC login enabled — {} ({} owner(s), ADR-0049/0069)",
                        providers
                            .iter()
                            .map(|o| o.provider_id.as_str())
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
                "forgejo shared webhook (hooks not yet moved): {}",
                on_off(self.forgejo_webhook_secret.is_some())
            ),
            format!(
                "gate release tokens: {}",
                on_off(self.gate_token_secret.is_some())
            ),
            match &self.cloud_identity {
                Some(c) => format!(
                    "cloud identities: ON (issuer {}; token keys {}; CA {}; CA key {})",
                    c.issuer, c.token_key_file, c.ca_file, c.ca_key_file
                ),
                None => "cloud identities: off".to_string(),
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
            match &self.connections {
                None => "not set".to_string(),
                Some(declared) if declared.is_empty() => "none".to_string(),
                Some(declared) => declared.len().to_string(),
            },
        )))
        .chain(self.connections.iter().flatten().map(|c| {
            format!(
                "  connection {}: {} {} (credential: {}) → {} repo(s)",
                c.id,
                c.kind.as_str(),
                c.base_url,
                c.credential_source,
                c.repos.len(),
            )
        }))
        .chain(std::iter::once(EventWebhook::report(
            self.event_webhook.as_ref(),
        )))
        .chain(std::iter::once(self.access_log.report()))
        .chain(std::iter::once(match &self.metrics_addr {
            Some(addr) => format!("metrics: on {addr}, and 404 on the API's port"),
            None => "metrics: on the API's port, for whoever reaches it".to_string(),
        }))
        .chain(std::iter::once(match &self.org_settings {
            Some(settings) => format!(
                "org settings from the Helm chart: {} Environment(s), {} Polic(ies), in {} \
                 org(s) (read-only in the UI)",
                settings.environments.len(),
                settings.policies.len(),
                settings.orgs.len(),
            ),
            None => "org settings from the Helm chart: not set".to_string(),
        }))
        .collect()
    }
}
