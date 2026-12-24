//! # scarab-plugin — the governed extension point beside Steps
//!
//! Pure domain crate (CONTEXT §4.7, ADR-0072). A **Plugin** is a
//! digest-pinned OCI image plus a [`PluginManifest`]; an org's approval to
//! run one pinned digest of it is a [`PluginInstallation`], which acts under
//! its own [`PluginPrincipal`]. What a Plugin may do is a **closed**
//! vocabulary ([`PluginCapability`]) that grows only with a Scarab release,
//! and what this release can actually run is narrower still
//! ([`admit_for_mmp`]).
//!
//! This crate decides shapes and rules only. Running the Plugin
//! (Kubernetes), proving who is calling (TokenReview) and storing anything
//! (Postgres) are adapters behind [`PluginTokenVerifier`] and
//! [`PluginStore`].
//!
//! ## Rules
//!
//! - **The manifest is the approval.** An org admin approves exactly
//!   *(image digest, manifest)*; nothing changes without another admin
//!   action (ADR-0072 §10). A manifest with a field this release does not
//!   understand is refused, never partly read.

use std::collections::BTreeMap;
use std::fmt;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};

mod admission;
mod connection;
mod delegation;
mod extension;
mod frame;
mod link;
mod readable;
mod step_credential;
mod storage;
mod store;
mod ui;
mod upgrade;

pub use admission::{AdmissionRefusal, AdmittedManifest, ImageToRun, PluginImage, TrustRefusal};

pub use connection::{
    chosen_connection, chosen_connections, match_read_request, validate_connection_name,
    BrokerJournalEntry, BrokerJournalFilter, BrokerJournalPhase, BrokerJournalRecord,
    ConnectionSuspension, PluginConnection, PluginConnectionAuthScheme, ReadRequestMatch,
    ReadRequestRefusal, BROKER_JOURNAL_RETENTION_MS, DEFAULT_CONNECTION, MAX_CONNECTIONS_PER_SLOT,
    MAX_CONNECTION_BASE_URL_CHARS, MAX_CONNECTION_CA_PEM_BYTES, MAX_CONNECTION_CREDENTIAL_BYTES,
    MAX_PROXY_PATH_CHARS, MAX_PROXY_PATH_SEGMENTS, MAX_PROXY_QUERY_CHARS, MAX_PROXY_QUERY_PARAMS,
};

pub use delegation::{
    DelegatedCallJournalEntry, DelegatedCallSpend, DelegatedCallStore, DelegatedCallerHandle,
    HandleRefusal, JournaledCall, PresentedHandle, DELEGATED_CALLER_HANDLE_HEARTBEAT_STALE_MS,
    DELEGATED_CALLER_HANDLE_MAX_CALLS, DELEGATED_CALLER_HANDLE_MAX_LIFETIME_MS,
    DELEGATED_CALL_JOURNAL_RETENTION_MS, MAX_PLUGIN_REQUEST_ID_CHARS,
};

pub use extension::{
    PluginEndpointJsonCheck, PluginEndpointJsonPresence, PluginEndpointOperation,
    PluginEndpointRegistration, PluginEndpointRequestRule, PluginExtensionPoint,
    PluginExtensionRegistration, PluginTrustTier, MAX_ENDPOINT_JSON_CHECKS,
    MAX_ENDPOINT_MAY_OPERATIONS, MAX_ENDPOINT_OPERATIONS, MAX_ENDPOINT_OPERATION_WRITES,
    MAX_EXTENSION_REGISTRATIONS,
};

pub use frame::{
    PluginFrameSession, PluginFrameSessionStore, FRAME_SESSION_IDLE_MS,
    FRAME_SESSION_MAX_LIFETIME_MS, MAX_LIVE_FRAME_SESSIONS_PER_LOGIN_INSTALLATION,
};

pub use link::{
    LinkKey, LinkSlot, LinkSlotState, PluginLinkBinding, MAX_LINK_DESCRIPTION_CHARS, MAX_LINK_SLOTS,
};

pub use readable::{
    stated_minimum_version, Installations, ManifestUnreadable, StoredInstallation,
    UnreadableInstallation, SCARAB_VERSION,
};

pub use step_credential::{
    match_exchange_request, step_env_name_refusal, EnvBinding, ExchangeBindings,
    ExchangeDeclaration, ExchangeDestinationRefusal, ExchangeMatch, ExchangeRefusal,
    ExchangeRequestRule, SettingRule, SettingsRefusal, StepCredentialAnswer,
    StepCredentialIdentity, StepCredentialRefusal, StepCredentialRefusalReason,
    StepCredentialRegistration, StepCredentialRequest, ValueBinding, EXCHANGE_TRANSPORT_HEADERS,
    MAX_EXCHANGE_BODY_BYTES, PLUGIN_BROKER_TOKEN_HEADER, PLUGIN_EXCHANGE_TOKEN_HEADER,
    STEP_CREDENTIAL_PATH,
};

pub use storage::{
    storage_owner, validate_storage_claim, validate_storage_mount_path, PluginStorage,
    PluginStorageState, DEFAULT_PLUGIN_STORAGE_MOUNT_PATH, MAX_STORAGE_CLAIM_CHARS,
    MAX_STORAGE_MOUNT_PATH_CHARS, PLUGIN_STORAGE_OWNER_ANNOTATION, RESERVED_PLUGIN_MOUNT_PATHS,
};

pub use store::{
    BoundCredential, PluginInstallationVersion, PluginStore, PluginStoreError, PluginUninstall,
    PluginUpgrade, PluginUpgraded, UpgradeBase, PAGE_DEFAULT_LIMIT, PAGE_MAX_LIMIT,
};

pub use ui::{
    read_ui_path, PluginUiContribution, PluginUiTrustTier, UiExtensionPoint, UiPageUnavailable,
    UiPath, MAX_UI_CONTRIBUTIONS, MAX_UI_ENTRY_CHARS, UI_DATA_SEGMENT, UI_PATH_PREFIX,
};

pub use upgrade::{
    connections_an_upgrade_deletes, link_bindings_an_upgrade_blocks, link_bindings_of_connections,
    ItemAdded, ItemChange, LinkSlotChange, ManifestDiff, SetDiff,
};

/// The longest installation or plugin name: a DNS-1123 label. Both name
/// Kubernetes objects in slice (d2).
pub use scarab_project::MAX_INSTALLATION_NAME_CHARS;

/// How many hex characters a server-minted installation id has.
pub const INSTALLATION_ID_HEX_CHARS: usize = 10;

/// The most connection slots, read rules per slot, and config keys a manifest
/// may declare: generous for any real vendor API, small enough that an
/// approval screen can show all of it.
pub const MAX_CONNECTION_SLOTS: usize = 16;
pub const MAX_READ_RULES_PER_SLOT: usize = 64;
pub const MAX_CONFIG_KEYS: usize = 32;
/// The longest read-rule path pattern and config value, in characters.
pub const MAX_RULE_PATH_CHARS: usize = 512;
/// The most query keys one read rule may allow, and the longest key.
pub const MAX_RULE_QUERY_KEYS: usize = 16;
pub const MAX_RULE_QUERY_KEY_CHARS: usize = 64;
pub const MAX_CONFIG_VALUE_CHARS: usize = 2048;

/// Config keys may not start with this: core sets the `SCARAB_*` variables a
/// Plugin's container gets ([`PLUGIN_ENV_BROKER_URL`],
/// [`PLUGIN_ENV_BROKER_TOKEN_FILE`]), and an approved config value must never
/// be able to point a Plugin's token at another broker.
pub const RESERVED_CONFIG_KEY_PREFIX: &str = "SCARAB_";

/// The audience of a Plugin's projected ServiceAccount token (ADR-0072 §11).
/// The runtime projects tokens for it and the broker's verifier accepts no
/// other, so a token minted for the API server — or for any other consumer —
/// is useless against the broker, and a broker token is useless elsewhere.
pub const BROKER_TOKEN_AUDIENCE: &str = "scarab-broker";

/// The audience of the second projected token a Plugin that resolves gates
/// gets (ADR-0076 §7): it calls the gate API with it. The broker's verifier
/// refuses it and the gate API's refuses a broker token, so neither can
/// stand in for the other.
pub const API_TOKEN_AUDIENCE: &str = "scarab-api";

/// Where a Plugin that resolves gates finds its `scarab-api` token, kept
/// current by the kubelet. It calls the gate API at the broker's address
/// (`SCARAB_BROKER_URL`), the one its network reaches, under the public
/// API's paths.
pub const PLUGIN_ENV_API_TOKEN_FILE: &str = "SCARAB_API_TOKEN_FILE";

/// The port a Plugin that registers an endpoint serves it on (ADR-0086 §1),
/// inside its Pod. Core reaches it through the installation's own Service,
/// and a NetworkPolicy admits the Scarab server to it and nothing else.
pub const PLUGIN_ENDPOINT_PORT: u16 = 8080;

/// The variable a Plugin that registers an endpoint or a step credential,
/// or declares UI pages, reads its port from ([`PLUGIN_ENDPOINT_PORT`]).
/// Core sends it a POST to `/<path>` for each request of a registered
/// endpoint `path`, with the request's JSON body and the
/// [`PLUGIN_DELEGATED_CALLER_HANDLE_HEADER`], never the caller's token; a
/// GET to `/ui/<page>` for each request of one of its frames, with the
/// [`PLUGIN_FRAME_CONTEXT_HEADER`]; and a POST to
/// [`/step-credential`](STEP_CREDENTIAL_PATH) for each Step credential.
pub const PLUGIN_ENV_ENDPOINT_PORT: &str = "SCARAB_ENDPOINT_PORT";

/// The header core passes a Plugin's UI pages their context in: base64url
/// (no padding) of a JSON object naming the Run, the place and, for a gate,
/// its state.
pub const PLUGIN_FRAME_CONTEXT_HEADER: &str = "x-scarab-frame-context";

/// The header core passes a Plugin's endpoint the DelegatedCallerHandle in,
/// and the Plugin presents it back in on PluginApi.
pub const PLUGIN_DELEGATED_CALLER_HANDLE_HEADER: &str = "x-scarab-delegated-caller-handle";

/// The Plugin contract's environment, as the runtime sets it: where the
/// broker is, and the file the projected broker token is kept current in.
/// The kubelet rotates the token in place before it expires, so a Plugin
/// re-reads the file for every request rather than caching it.
pub const PLUGIN_ENV_BROKER_URL: &str = "SCARAB_BROKER_URL";
pub const PLUGIN_ENV_BROKER_TOKEN_FILE: &str = "SCARAB_BROKER_TOKEN_FILE";

/// One entry of the **closed** PluginCapability vocabulary (ADR-0072 §2).
/// Every variant exists so a manifest naming it parses and can be refused by
/// name; which ones this release runs is [`admit_for_mmp`]'s call.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PluginCapability {
    /// Retired by ADR-0074 with the Deployment record: plugins no longer
    /// report deployments into core. Still parses, so a manifest approved
    /// before then can be read back, but [`admit_for_mmp`] refuses it by
    /// name.
    ReportDeployments,
    /// Read-only Run events.
    SubscribeEvents,
    /// Declare PluginActions humans or Runs may invoke (ADR-0072 §4).
    OfferActions,
    /// Reach a named external system through the CredentialBroker without
    /// holding its credential (ADR-0072 §5).
    UseConnection,
    /// A PluginUiContribution at a declared trust tier (ADR-0072 §7).
    ContributeUi,
    /// Approve or reject approval gates where an Environment admin names the
    /// PluginPrincipal (ADR-0072 §3). Dropped by ADR-0076 §8: a plugin is
    /// never an approver on a manual gate. Still parses, so admission can
    /// refuse it by name.
    ApproveGates,
    /// Resolve the gates of kind `plugin` that name this installation, in its
    /// own org, and only those (ADR-0076 §7): list them and release or fail
    /// them. The manifest's [`gates`](PluginManifest::gates) are what it
    /// resolves.
    ResolveGates,
    /// Serve the `certificate` cloud identities that name this installation
    /// (ADR-0090): core asks it for a Step's credential, it has core sign a
    /// certificate for a key it holds, and exchanges the certificate with
    /// the cloud through a passthrough connection. Its `step_credential`
    /// extension registration says which settings, requests and
    /// environment variables it uses.
    ProvideStepCredentials,
}

impl PluginCapability {
    /// Every capability, in declaration order.
    pub const ALL: [PluginCapability; 8] = [
        PluginCapability::ReportDeployments,
        PluginCapability::SubscribeEvents,
        PluginCapability::OfferActions,
        PluginCapability::UseConnection,
        PluginCapability::ContributeUi,
        PluginCapability::ApproveGates,
        PluginCapability::ResolveGates,
        PluginCapability::ProvideStepCredentials,
    ];

    /// The wire name (`report_deployments`, …).
    pub fn as_str(self) -> &'static str {
        match self {
            PluginCapability::ReportDeployments => "report_deployments",
            PluginCapability::SubscribeEvents => "subscribe_events",
            PluginCapability::OfferActions => "offer_actions",
            PluginCapability::UseConnection => "use_connection",
            PluginCapability::ContributeUi => "contribute_ui",
            PluginCapability::ApproveGates => "approve_gates",
            PluginCapability::ResolveGates => "resolve_gates",
            PluginCapability::ProvideStepCredentials => "provide_step_credentials",
        }
    }
}

impl fmt::Display for PluginCapability {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// The capabilities this release can run (ADR-0072, MMP horizon; ADR-0076
/// §8; ADR-0090): connections with **read** rules only (and passthrough
/// connections that carry a step credential exchange), resolving the
/// plugin's own gates, pages shown in a sandboxed frame
/// ([`PluginManifest::ui`]), and serving `certificate` cloud identities.
/// Everything else is refused at install, by name, rather than accepted and
/// ignored.
pub const MMP_ADMITTED_CAPABILITIES: [PluginCapability; 4] = [
    PluginCapability::UseConnection,
    PluginCapability::ResolveGates,
    PluginCapability::ContributeUi,
    PluginCapability::ProvideStepCredentials,
];

/// The most gate definitions a manifest may declare, and the most inputs
/// and outputs each may have: an approval screen shows all of them.
pub const MAX_GATE_DEFINITIONS: usize = 16;
pub const MAX_GATE_INPUTS: usize = 32;
pub const MAX_GATE_OUTPUTS: usize = 32;
/// The longest gate description, in characters.
pub const MAX_GATE_DESCRIPTION_CHARS: usize = 512;

/// A gate the plugin resolves (ADR-0076 §7): a Pipeline waits on it with
/// `invoke: plugin:<installation>/<name>`, passing `interface.inputs` under
/// `with:`; the plugin releases it with `interface.outputs`, each of its
/// declared type.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GateDefinition {
    /// What the gate waits for, as the approval screen and the Pipeline
    /// author read it.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub description: String,
    #[serde(default)]
    pub interface: scarab_pipeline::Interface,
}

/// An allowed request shape on a PluginConnection (ADR-0072 §5): a method,
/// a path pattern (`*` matching exactly one segment) and the query keys the
/// request may carry. The manifest declares **read** rules only; write rules
/// belong to PluginActions (MLP).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RequestRule {
    /// `GET` or `HEAD`: a read rule may not change anything.
    pub method: String,
    /// Absolute, `/`-separated; `*` is one whole segment.
    pub path: String,
    /// The query keys a request under this rule may carry, each at most
    /// once; empty (the default) = no query at all. An allowlist, because a
    /// read path can still have a side effect behind a query key (Argo CD's
    /// `?refresh=hard`), and dropping an undeclared key instead of refusing
    /// could re-target the read (`appNamespace`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub query: Vec<String>,
}

/// A named external system the Plugin reaches through the broker (Argo CD's
/// API, say). The admin binds it to one destination and credential as a
/// PluginConnection (slice d3); the manifest only names the slot.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ConnectionSlot {
    pub name: String,
    /// The schemes the broker may inject: `bearer`, or `none` alone for a
    /// passthrough slot, which carries only the requests of a step
    /// credential exchange and has no read rules.
    pub auth_schemes: Vec<String>,
    #[serde(default)]
    pub read_rules: Vec<RequestRule>,
    /// May the slot hold several named connections (ADR 0097 §8)? Without
    /// it the slot holds only [`DEFAULT_CONNECTION`]. Absent when false, so
    /// the SHA-256 of a manifest approved before it existed does not change.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub multiple: bool,
}

/// The auth schemes a slot may name (ADR-0072 §5): `bearer`, which the
/// broker injects, and `none`, a passthrough slot (ADR-0090) with no
/// credential, which forwards the plugin's own signed requests of a step
/// credential exchange.
pub const KNOWN_AUTH_SCHEMES: [&str; 2] = ["bearer", "none"];

impl ConnectionSlot {
    /// Is it a passthrough slot (`auth_schemes: [none]`)?
    pub fn is_passthrough(&self) -> bool {
        self.auth_schemes
            .iter()
            .any(|s| s == PluginConnectionAuthScheme::None.as_str())
    }
}

/// Everything a Plugin asks for (ADR-0072 §1-2). What an org admin approves
/// is exactly *(image digest, this document)*.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PluginManifest {
    /// The Plugin's name: a DNS-1123 label.
    pub plugin: String,
    /// The image repository the Plugin ships as (`ghcr.io/acme/plugin`: no
    /// tag, no digest). When set, an install or upgrade names an image of
    /// this repository and no other, so a manifest cannot be paired with
    /// another publisher's code. Absent from a manifest that does not name
    /// one, so the SHA-256 of a manifest approved before this field existed
    /// does not change.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image: Option<String>,
    pub capabilities: Vec<PluginCapability>,
    #[serde(default)]
    pub connections: Vec<ConnectionSlot>,
    /// The configuration an installation may set (non-secret; secrets are
    /// PluginConnections). Environment-variable shaped.
    #[serde(default)]
    pub config_keys: Vec<String>,
    /// The gates this plugin resolves, by name (ADR-0076 §7). Declared
    /// exactly when it asks for `resolve_gates`. Absent from a manifest that
    /// has none, so the SHA-256 of a manifest approved before gates existed
    /// does not change.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub gates: BTreeMap<String, GateDefinition>,
    /// Where core calls this Plugin (ADR-0086 §1): its
    /// PluginExtensionRegistrations, approved with the manifest. Absent from
    /// a manifest that has none, so the SHA-256 of a manifest approved before
    /// extensions existed does not change.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub extensions: Vec<PluginExtensionRegistration>,
    /// The pages it shows on the Run page, each in a sandboxed frame
    /// ([`PluginUiContribution`]). Declared exactly when it asks for
    /// `contribute_ui`. Absent from a manifest that has none, so the SHA-256
    /// of a manifest approved before UI contributions existed does not
    /// change.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ui: Vec<PluginUiContribution>,
    /// The places its UI pages may link to, by slot name ([`LinkSlot`]):
    /// an org admin binds each to a base URL, and a page asks to open a
    /// slot and a path under it. Declared only with `contribute_ui`. Absent
    /// from a manifest that has none, so the SHA-256 of a manifest approved
    /// before link slots existed does not change.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub links: BTreeMap<String, LinkSlot>,
    /// The oldest Scarab that runs the plugin, `X.Y.Z`. A server below it
    /// refuses the manifest by version, before it reads the rest
    /// ([`PluginManifest::from_json`]). Absent from a manifest that names
    /// none, so the SHA-256 of a manifest approved before this field existed
    /// does not change.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub minimum_scarab_version: Option<String>,
}

impl PluginManifest {
    /// Does it ask for `capability`?
    pub fn has(&self, capability: PluginCapability) -> bool {
        self.capabilities.contains(&capability)
    }

    /// The trust tier its registrations put it in (ADR-0086 §8): an endpoint
    /// makes it `trusted_service`. `None`: no tier beyond the ordinary
    /// isolation every Plugin gets.
    pub fn trust_tier(&self) -> Option<PluginTrustTier> {
        self.endpoints()
            .next()
            .map(|_| PluginTrustTier::TrustedService)
    }

    /// Its endpoint registrations.
    pub fn endpoints(&self) -> impl Iterator<Item = &PluginEndpointRegistration> {
        self.extensions.iter().filter_map(|r| match r {
            PluginExtensionRegistration::Endpoint(e) => Some(e),
            PluginExtensionRegistration::StepCredential(_) => None,
        })
    }

    /// Its `step_credential` registration (ADR-0090), when it serves
    /// `certificate` cloud identities.
    pub fn step_credential(&self) -> Option<&StepCredentialRegistration> {
        self.extensions.iter().find_map(|r| match r {
            PluginExtensionRegistration::StepCredential(s) => Some(s),
            PluginExtensionRegistration::Endpoint(_) => None,
        })
    }

    /// Does it serve `certificate` cloud identities: it asks for
    /// `provide_step_credentials` and registers a `step_credential`?
    pub fn provides_step_credentials(&self) -> bool {
        self.has(PluginCapability::ProvideStepCredentials) && self.step_credential().is_some()
    }

    /// Its UI contribution at `point`, if it declares one.
    pub fn ui_at(&self, point: UiExtensionPoint) -> Option<&PluginUiContribution> {
        self.ui.iter().find(|c| c.point == point)
    }

    /// Every endpoint operation it declares, as `<path>/<operation>` with
    /// the operation.
    pub fn endpoint_operations(&self) -> Vec<(String, &PluginEndpointOperation)> {
        self.endpoints()
            .flat_map(|r| {
                r.operations
                    .iter()
                    .map(move |(name, op)| (format!("{}/{name}", r.path), op))
            })
            .collect()
    }

    /// Every ApiOperation id any endpoint operation's `may` names, each once.
    pub fn delegable_operations(&self) -> std::collections::BTreeSet<&str> {
        self.endpoint_operations()
            .into_iter()
            .flat_map(|(_, op)| op.may.iter().map(String::as_str))
            .collect()
    }

    /// Check every rule the types do not already guarantee: names, no
    /// duplicates, bounded sizes, read rules that are reads, and connections
    /// declared exactly when `use_connection` is asked for.
    pub fn validate(&self) -> Result<(), PluginError> {
        let invalid = |m: String| Err(PluginError::InvalidManifest(m));
        if !is_dns1123_label(&self.plugin) {
            return invalid(format!(
                "plugin name `{}` must be a DNS-1123 label (1-{MAX_INSTALLATION_NAME_CHARS} \
                 lowercase letters, digits or `-`)",
                self.plugin
            ));
        }
        if let Some(minimum) = &self.minimum_scarab_version {
            if let Err(e) = readable::check_minimum_version(Some(&self.plugin), minimum) {
                return invalid(e.to_string());
            }
        }
        if let Some(image) = &self.image {
            if !is_image_repository(image) {
                return invalid(format!(
                    "image `{image}` must be a repository without a tag or digest \
                     (`ghcr.io/acme/plugin`): lowercase path parts of `a-z`, `0-9`, `.`, `_`, `-`"
                ));
            }
        }
        // An endpoint registration is itself what the plugin asks for
        // (ADR-0086 §1): a plugin that only serves an endpoint needs no
        // capability beside it.
        if self.capabilities.is_empty() && self.extensions.is_empty() {
            return invalid(
                "a plugin must ask for at least one capability or register an extension".into(),
            );
        }
        let mut seen = std::collections::BTreeSet::new();
        for capability in &self.capabilities {
            if !seen.insert(capability) {
                return invalid(format!("capability `{capability}` is listed twice"));
            }
        }
        // A slot without the capability would be a grant nobody approved by
        // name; the capability without a slot names nothing to reach.
        match (
            self.has(PluginCapability::UseConnection),
            self.connections.is_empty(),
        ) {
            (true, true) => {
                return invalid("`use_connection` needs at least one connection slot".into())
            }
            (false, false) => {
                return invalid("connection slots need the `use_connection` capability".into())
            }
            _ => {}
        }
        // A gate definition without the capability is a grant nobody approved
        // by name; the capability without one names nothing to resolve.
        match (
            self.has(PluginCapability::ResolveGates),
            self.gates.is_empty(),
        ) {
            (true, true) => {
                return invalid("`resolve_gates` needs at least one gate definition".into())
            }
            (false, false) => {
                return invalid("gate definitions need the `resolve_gates` capability".into())
            }
            _ => {}
        }
        // A page without the capability is UI nobody approved by name; the
        // capability without one names nothing to show.
        match (self.has(PluginCapability::ContributeUi), self.ui.is_empty()) {
            (true, true) => return invalid("`contribute_ui` needs at least one `ui` entry".into()),
            (false, false) => {
                return invalid("`ui` entries need the `contribute_ui` capability".into())
            }
            _ => {}
        }
        ui::validate_contributions(&self.ui)?;
        // A link opens from a page: without one there is nothing to open it.
        if !self.links.is_empty() && !self.has(PluginCapability::ContributeUi) {
            return invalid("`links` need the `contribute_ui` capability".into());
        }
        link::validate_links(&self.links, &self.connections)?;
        if self.gates.len() > MAX_GATE_DEFINITIONS {
            return invalid(format!(
                "at most {MAX_GATE_DEFINITIONS} gate definitions, got {}",
                self.gates.len()
            ));
        }
        for (name, gate) in &self.gates {
            gate.validate(name)?;
        }
        if self.connections.len() > MAX_CONNECTION_SLOTS {
            return invalid(format!(
                "at most {MAX_CONNECTION_SLOTS} connection slots, got {}",
                self.connections.len()
            ));
        }
        let mut slots = std::collections::BTreeSet::new();
        for slot in &self.connections {
            slot.validate()?;
            if !slots.insert(slot.name.as_str()) {
                return invalid(format!("connection slot `{}` is listed twice", slot.name));
            }
        }
        if self.config_keys.len() > MAX_CONFIG_KEYS {
            return invalid(format!(
                "at most {MAX_CONFIG_KEYS} config keys, got {}",
                self.config_keys.len()
            ));
        }
        if self.extensions.len() > MAX_EXTENSION_REGISTRATIONS {
            return invalid(format!(
                "at most {MAX_EXTENSION_REGISTRATIONS} extension registrations, got {}",
                self.extensions.len()
            ));
        }
        // A plugin that resolves gates holds a `scarab-api` token of its own
        // that acts as its installation, and an endpoint plugin acts for many
        // callers: one Plugin is never both, so neither authority can stand
        // in for the other.
        if !self.extensions.is_empty() && self.has(PluginCapability::ResolveGates) {
            return invalid(
                "a plugin that registers an extension may not also ask for `resolve_gates`".into(),
            );
        }
        let mut paths = std::collections::BTreeSet::new();
        for registration in &self.extensions {
            registration.validate(&self.connections)?;
            let (point, path) = registration.key();
            if !paths.insert((point, path)) {
                return invalid(if path.is_empty() {
                    format!("{} is registered twice", point.as_str())
                } else {
                    format!("{} `{path}` is registered twice", point.as_str())
                });
            }
        }
        // The registration without the capability is a grant nobody
        // approved by name; the capability without one names nothing to
        // serve.
        match (
            self.has(PluginCapability::ProvideStepCredentials),
            self.step_credential().is_some(),
        ) {
            (true, false) => {
                return invalid(
                    "`provide_step_credentials` needs a `step_credential` extension registration"
                        .into(),
                )
            }
            (false, true) => {
                return invalid(
                    "a `step_credential` registration needs the `provide_step_credentials` \
                     capability"
                        .into(),
                )
            }
            _ => {}
        }
        // A passthrough slot carries only exchange requests: without a
        // `step_credential` registration nothing uses it.
        if self.step_credential().is_none() {
            if let Some(slot) = self.connections.iter().find(|s| s.is_passthrough()) {
                return invalid(format!(
                    "connection slot `{}` is a passthrough slot, which only a \
                     `step_credential` registration uses",
                    slot.name
                ));
            }
        }
        let mut keys = std::collections::BTreeSet::new();
        for key in &self.config_keys {
            if !is_config_key(key) {
                return invalid(format!(
                    "config key `{key}` must be 1-64 of `A-Z`, `0-9`, `_`, not starting \
                     with a digit"
                ));
            }
            if key.starts_with(RESERVED_CONFIG_KEY_PREFIX) {
                return invalid(format!(
                    "config key `{key}` starts with `{RESERVED_CONFIG_KEY_PREFIX}`, which is \
                     reserved for the variables core sets"
                ));
            }
            if !keys.insert(key.as_str()) {
                return invalid(format!("config key `{key}` is listed twice"));
            }
        }
        Ok(())
    }

    /// Is `image` (`<repository>@sha256:<digest>`, or `<repository>:<tag>`)
    /// one this manifest may run? Any image when the manifest names no
    /// repository; otherwise one of exactly that repository.
    pub(crate) fn check_image(&self, image: &str) -> Result<(), PluginError> {
        match &self.image {
            Some(named) if image_repository(image) != named => Err(PluginError::ImageNotNamed {
                image: image.to_string(),
                named: named.clone(),
            }),
            _ => Ok(()),
        }
    }

    /// The installation `config` checked against the declared keys: an
    /// undeclared key is refused (it would be configuration nobody approved),
    /// and values are bounded, single-line text.
    pub(crate) fn validate_config(
        &self,
        config: &BTreeMap<String, String>,
    ) -> Result<(), PluginError> {
        for (key, value) in config {
            if !self.config_keys.iter().any(|k| k == key) {
                return Err(PluginError::InvalidConfig(format!(
                    "`{key}` is not a config key plugin `{}` declares",
                    self.plugin
                )));
            }
            if value.chars().count() > MAX_CONFIG_VALUE_CHARS {
                return Err(PluginError::InvalidConfig(format!(
                    "`{key}` is longer than {MAX_CONFIG_VALUE_CHARS} characters"
                )));
            }
            if value.chars().any(char::is_control) {
                return Err(PluginError::InvalidConfig(format!(
                    "`{key}` contains a control character"
                )));
            }
        }
        Ok(())
    }
}

impl GateDefinition {
    /// The gate's name is a DNS-1123 label (it is the part after the `/` in
    /// `invoke: plugin:<installation>/<gate>`); its description is one
    /// bounded line; its interface is one a release can be checked against
    /// ([`scarab_pipeline::validate_gate_interface`]).
    fn validate(&self, name: &str) -> Result<(), PluginError> {
        let invalid = |m: String| Err(PluginError::InvalidManifest(m));
        if !is_dns1123_label(name) {
            return invalid(format!("gate `{name}` must be a DNS-1123 label"));
        }
        if self.description.chars().count() > MAX_GATE_DESCRIPTION_CHARS
            || self.description.chars().any(char::is_control)
        {
            return invalid(format!(
                "gate `{name}`: the description must be one line of at most \
                 {MAX_GATE_DESCRIPTION_CHARS} characters"
            ));
        }
        if self.interface.inputs.len() > MAX_GATE_INPUTS
            || self.interface.outputs.len() > MAX_GATE_OUTPUTS
        {
            return invalid(format!(
                "gate `{name}`: at most {MAX_GATE_INPUTS} inputs and {MAX_GATE_OUTPUTS} outputs"
            ));
        }
        let mut diagnostics = Vec::new();
        scarab_pipeline::validate_gate_interface(
            &self.interface,
            &format!("gate `{name}`"),
            &mut diagnostics,
        );
        if !diagnostics.is_empty() {
            return invalid(diagnostics.join("; "));
        }
        Ok(())
    }
}

impl ConnectionSlot {
    fn validate(&self) -> Result<(), PluginError> {
        let invalid = |m: String| Err(PluginError::InvalidManifest(m));
        if !is_dns1123_label(&self.name) {
            return invalid(format!(
                "connection slot `{}` must be a DNS-1123 label",
                self.name
            ));
        }
        if self.auth_schemes.is_empty() {
            return invalid(format!(
                "connection slot `{}` needs an auth scheme",
                self.name
            ));
        }
        for scheme in &self.auth_schemes {
            if !KNOWN_AUTH_SCHEMES.contains(&scheme.as_str()) {
                return invalid(format!(
                    "connection slot `{}`: unknown auth scheme `{scheme}` (known: {})",
                    self.name,
                    KNOWN_AUTH_SCHEMES.join(", ")
                ));
            }
        }
        // A passthrough slot holds no credential and carries only the
        // requests of an exchange core started (ADR-0090): a read rule on it
        // would let the plugin reach the destination at any time.
        if self.is_passthrough() {
            if self.auth_schemes.len() != 1 {
                return invalid(format!(
                    "connection slot `{}`: `none` is a passthrough slot and takes no other \
                     auth scheme",
                    self.name
                ));
            }
            if !self.read_rules.is_empty() {
                return invalid(format!(
                    "connection slot `{}` is a passthrough slot (`none`): it carries only step \
                     credential exchange requests and takes no read rules",
                    self.name
                ));
            }
            if self.multiple {
                return invalid(format!(
                    "connection slot `{}` is a passthrough slot (`none`): it cannot hold several \
                     connections",
                    self.name
                ));
            }
        }
        if self.read_rules.len() > MAX_READ_RULES_PER_SLOT {
            return invalid(format!(
                "connection slot `{}`: at most {MAX_READ_RULES_PER_SLOT} read rules",
                self.name
            ));
        }
        for rule in &self.read_rules {
            rule.validate_read(&self.name)?;
        }
        Ok(())
    }
}

impl RequestRule {
    /// A read rule: `GET`/`HEAD`, and a path pattern that cannot be read two
    /// ways — absolute, no empty, `.` or `..` segment, no `%`, `\`, `?` or
    /// `#` (the broker decodes before matching, slice d3, so an encoded
    /// separator in a *pattern* could only be a mistake), and `*` only as a
    /// whole segment.
    fn validate_read(&self, slot: &str) -> Result<(), PluginError> {
        let invalid = |m: String| Err(PluginError::InvalidManifest(m));
        if !matches!(self.method.as_str(), "GET" | "HEAD") {
            return invalid(format!(
                "connection slot `{slot}`: read rule method `{}` is not GET or HEAD",
                self.method
            ));
        }
        let path = &self.path;
        let Some(rest) = path.strip_prefix('/') else {
            return invalid(format!(
                "connection slot `{slot}`: rule path `{path}` must start with `/`"
            ));
        };
        if path.chars().count() > MAX_RULE_PATH_CHARS
            || path
                .chars()
                .any(|c| c.is_control() || c.is_whitespace() || matches!(c, '%' | '\\' | '?' | '#'))
        {
            return invalid(format!(
                "connection slot `{slot}`: rule path `{}` is too long or has a character \
                 a pattern may not hold",
                path.escape_debug()
            ));
        }
        for segment in rest.split('/') {
            let bad = segment.is_empty()
                || segment == "."
                || segment == ".."
                || (segment.contains('*') && segment != "*");
            if bad {
                return invalid(format!(
                    "connection slot `{slot}`: rule path `{path}` has an empty, `.`/`..` or \
                     partial-`*` segment"
                ));
            }
        }
        if self.query.len() > MAX_RULE_QUERY_KEYS {
            return invalid(format!(
                "connection slot `{slot}`: rule `{path}` allows more than \
                 {MAX_RULE_QUERY_KEYS} query keys"
            ));
        }
        let mut keys = std::collections::BTreeSet::new();
        for key in &self.query {
            if !is_query_key(key) {
                return invalid(format!(
                    "connection slot `{slot}`: rule `{path}` query key `{}` must be 1-\
                     {MAX_RULE_QUERY_KEY_CHARS} of `A-Z`, `a-z`, `0-9`, `_`, `.`, `-`",
                    key.escape_debug()
                ));
            }
            if !keys.insert(key.as_str()) {
                return invalid(format!(
                    "connection slot `{slot}`: rule `{path}` lists query key `{key}` twice"
                ));
            }
        }
        Ok(())
    }
}

/// A query key a read rule may allow: plain ASCII, so what the broker
/// compares is what the upstream reads.
fn is_query_key(key: &str) -> bool {
    !key.is_empty()
        && key.len() <= MAX_RULE_QUERY_KEY_CHARS
        && key
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'))
}

/// Is `r` an image repository: `[host[:port]/]path`, lowercase path
/// components of `[a-z0-9._-]`, no tag and no digest?
pub(crate) fn is_image_repository(r: &str) -> bool {
    if r.is_empty() || r.len() > 255 {
        return false;
    }
    let parts: Vec<&str> = r.split('/').collect();
    parts.iter().enumerate().all(|(i, part)| {
        let host = i == 0 && parts.len() > 1;
        !part.is_empty()
            && !part.starts_with(['.', '-', '_'])
            && part.bytes().all(|b| {
                b.is_ascii_lowercase()
                    || b.is_ascii_digit()
                    || matches!(b, b'.' | b'_' | b'-')
                    || (host && b == b':')
            })
    })
}

/// The repository of an image reference: what is before `@sha256:`, or
/// before the tag (the last `:` of the last path part, so a registry port is
/// not read as a tag). A reference with neither is returned whole.
pub(crate) fn image_repository(image: &str) -> &str {
    if let Some((repository, _)) = image.split_once('@') {
        return repository;
    }
    let last = image.rsplit('/').next().unwrap_or(image);
    match last.rsplit_once(':') {
        Some((_, tag)) => &image[..image.len() - tag.len() - 1],
        None => image,
    }
}

/// An operator's trusted-publisher entry, or an installed image's
/// repository, as the two are compared (ADR-0086 §8): `registry/namespace/
/// name` (or `registry/name` on a registry without namespaces) with the
/// registry lowercased, no tag, no digest, no glob. `None` for anything
/// else, a reference without a registry host included: the registry is part
/// of who published it.
pub fn trusted_publisher(repository: &str) -> Option<String> {
    let (registry, rest) = repository.split_once('/')?;
    let registry = registry.to_ascii_lowercase();
    let normalised = format!("{registry}/{rest}");
    let looks_like_registry = registry.contains('.') || registry.contains(':');
    (looks_like_registry && is_image_repository(&normalised)).then_some(normalised)
}

/// Can this release run a Plugin with `manifest`? Only the MMP's
/// capabilities ([`MMP_ADMITTED_CAPABILITIES`]); anything else is refused by
/// name so the admin learns what is missing, never accepted and ignored.
/// Connections are read-only by construction — a manifest has no write rules
/// — and their rules are re-checked here so admission never depends on a
/// caller having validated first.
pub fn admit_for_mmp(manifest: &PluginManifest) -> Result<(), PluginError> {
    manifest.validate()?;
    let refused: Vec<&str> = manifest
        .capabilities
        .iter()
        .filter(|c| !MMP_ADMITTED_CAPABILITIES.contains(c))
        .map(|c| c.as_str())
        .collect();
    if !refused.is_empty() {
        return Err(PluginError::CapabilityNotAdmitted(refused.join(", ")));
    }
    Ok(())
}

/// Whether an installation's broker calls are accepted. The kill switch
/// (ADR-0072 §10): `Killed` stops them at once, without an upgrade or
/// uninstall, and revokes at the token-to-installation mapping.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum InstallationState {
    Enabled,
    Killed,
}

impl InstallationState {
    pub fn as_str(self) -> &'static str {
        match self {
            InstallationState::Enabled => "enabled",
            InstallationState::Killed => "killed",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "enabled" => Some(InstallationState::Enabled),
            "killed" => Some(InstallationState::Killed),
            _ => None,
        }
    }
}

/// What the plugin runtime (slice d2) last observed of an installation's
/// workload. Reported, never acted on by the broker: whether a call is
/// accepted is [`InstallationState`]'s alone.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RuntimeStatus {
    /// Installed; the runtime has not acted on it yet.
    Pending,
    /// The isolation probe is running (ADR-0072 §9).
    Probing,
    Running,
    /// The isolation probe found NetworkPolicy unenforced; the Plugin was not
    /// started.
    ProbeFailed,
    Error,
    /// Scaled to zero (killed).
    Stopped,
}

impl RuntimeStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            RuntimeStatus::Pending => "pending",
            RuntimeStatus::Probing => "probing",
            RuntimeStatus::Running => "running",
            RuntimeStatus::ProbeFailed => "probe_failed",
            RuntimeStatus::Error => "error",
            RuntimeStatus::Stopped => "stopped",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "pending" => Some(RuntimeStatus::Pending),
            "probing" => Some(RuntimeStatus::Probing),
            "running" => Some(RuntimeStatus::Running),
            "probe_failed" => Some(RuntimeStatus::ProbeFailed),
            "error" => Some(RuntimeStatus::Error),
            "stopped" => Some(RuntimeStatus::Stopped),
            _ => None,
        }
    }
}

/// An org's approval to run one pinned digest of a Plugin with its
/// PluginManifest (ADR-0072 §10).
///
/// `name` is unique per Org and **never reused** there once uninstalled — a
/// reused name would let a new installation inherit another's history.
/// `id` is server-minted, unique across Orgs, and names the
/// installation's ServiceAccount, so a reinstall gets a new id and the old
/// tokens map to nothing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PluginInstallation {
    pub id: String,
    pub org: String,
    pub name: String,
    /// The plugin's name (the manifest's `plugin`).
    pub plugin: String,
    /// `<repository>@sha256:<digest>` (a tag only under the dev knob).
    pub image: String,
    pub manifest: PluginManifest,
    /// SHA-256 (hex) of the manifest as approved.
    pub manifest_sha256: String,
    /// Where the manifest was read, `<host>/<owner>/<repo>//<path>@<commit>`;
    /// `None` for an installation made before the source was recorded.
    pub source: Option<String>,
    /// The ForgeConnection the source was read through; `None` = read
    /// anonymously (or not recorded).
    pub source_connection: Option<String>,
    pub config: BTreeMap<String, String>,
    pub state: InstallationState,
    /// Bumped by every change of `state`. The plugin runtime's status write
    /// must name it, so a kill and re-enable while the runtime decided (the
    /// same state before and after) still refuses that write.
    pub state_version: i64,
    pub runtime_status: RuntimeStatus,
    pub runtime_message: String,
    pub probe_passed_at: Option<i64>,
    /// The Principal subject that approved the install, and when (Unix-ms).
    pub approved_by: String,
    pub approved_at: i64,
    pub killed_by: Option<String>,
    pub killed_at: Option<i64>,
    /// The operator-made PersistentVolumeClaim its Pod mounts (ADR-0074 §7);
    /// `None` = no storage beyond the scratch `/tmp`.
    pub storage: Option<PluginStorage>,
}

impl PluginInstallation {
    /// Has the plugin runtime held this installation: its isolation probe
    /// failed, or the runtime refused to run it (a hold records `error` and
    /// clears the probe)? Not a workload that is merely failing (a crash
    /// loop, an image pull, a refused apply): those record `error` but keep
    /// the probe that let them run, and are not held (git-bug da0af59).
    pub fn held_by_the_runtime(&self) -> bool {
        match self.runtime_status {
            RuntimeStatus::ProbeFailed => true,
            RuntimeStatus::Error => self.probe_passed_at.is_none(),
            _ => false,
        }
    }

    /// The identity this installation acts under.
    pub fn principal(&self) -> PluginPrincipal {
        PluginPrincipal::of(&self.name)
    }

    /// Check the parts an adapter or caller could get wrong: the name and id
    /// shapes, the manifest, that the manifest is the one named, and the
    /// config against it.
    pub fn validate(&self) -> Result<(), PluginError> {
        validate_installation_name(&self.name)?;
        if !is_installation_id(&self.id) {
            return Err(PluginError::Invalid(format!(
                "installation id `{}` must be {INSTALLATION_ID_HEX_CHARS} lowercase hex characters",
                self.id
            )));
        }
        self.manifest.validate()?;
        if self.manifest.plugin != self.plugin {
            return Err(PluginError::Invalid(format!(
                "installation names plugin `{}` but its manifest is `{}`",
                self.plugin, self.manifest.plugin
            )));
        }
        self.manifest.validate_config(&self.config)?;
        if let Some(storage) = &self.storage {
            storage.validate()?;
        }
        Ok(())
    }

    /// What [`PLUGIN_STORAGE_OWNER_ANNOTATION`] must say on its storage
    /// claim: `<org>/<name>`.
    pub fn storage_owner(&self) -> String {
        storage_owner(&self.org, &self.name)
    }
}

/// An installation's identity (ADR-0072 §3): `plugin:<name>`, tied to no
/// human. Under it the installation calls the broker, and — once
/// named an approver (target state) — approves.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct PluginPrincipal(String);

/// The prefix every PluginPrincipal subject carries. Reserved: no login
/// provider may mint a Principal id under it (ADR-0069 ids are
/// `<provider>:<login>`).
pub const PLUGIN_PRINCIPAL_PREFIX: &str = "plugin:";

impl PluginPrincipal {
    /// The principal of the installation named `installation_name`.
    pub fn of(installation_name: &str) -> Self {
        Self(format!("{PLUGIN_PRINCIPAL_PREFIX}{installation_name}"))
    }

    /// `plugin:<name>`, as audit and the UI show it.
    pub fn subject(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for PluginPrincipal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// The installation-name rule: a DNS-1123 label (it becomes a Kubernetes
/// object name in slice d2).
pub fn validate_installation_name(name: &str) -> Result<(), PluginError> {
    if is_dns1123_label(name) {
        Ok(())
    } else {
        Err(PluginError::Invalid(format!(
            "installation name `{name}` must be a DNS-1123 label: 1-{MAX_INSTALLATION_NAME_CHARS} \
             lowercase letters, digits or `-`, starting and ending with a letter or digit"
        )))
    }
}

/// A server-minted installation id: exactly
/// [`INSTALLATION_ID_HEX_CHARS`] lowercase hex characters.
pub fn is_installation_id(id: &str) -> bool {
    id.len() == INSTALLATION_ID_HEX_CHARS
        && id
            .chars()
            .all(|c| c.is_ascii_digit() || ('a'..='f').contains(&c))
}

/// The ServiceAccount an installation's workload runs as: `plugin-<id>`.
/// Keyed by the id, not the name, so a reinstall under a new id can never
/// be reached with the old installation's tokens.
pub fn service_account_for(installation_id: &str) -> String {
    format!("plugin-{installation_id}")
}

/// The installation id a ServiceAccount name stands for, if it is one of
/// ours ([`service_account_for`]'s inverse).
pub fn installation_id_of_service_account(service_account: &str) -> Option<&str> {
    service_account
        .strip_prefix("plugin-")
        .filter(|id| is_installation_id(id))
}

pub(crate) fn is_dns1123_label(s: &str) -> bool {
    let alnum = |c: char| c.is_ascii_lowercase() || c.is_ascii_digit();
    !s.is_empty()
        && s.len() <= MAX_INSTALLATION_NAME_CHARS
        && s.chars().all(|c| alnum(c) || c == '-')
        && s.starts_with(alnum)
        && s.ends_with(alnum)
}

fn is_config_key(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 64
        && !s.starts_with(|c: char| c.is_ascii_digit())
        && s.chars()
            .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_')
}

/// A ServiceAccount the cluster vouched for (ADR-0072 §11): a projected
/// token, audience `scarab-broker`, checked by TokenReview (slice d2).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifiedServiceAccount {
    pub namespace: String,
    pub service_account: String,
}

/// Why a broker token was not accepted. The text is for the server's log;
/// the caller only ever sees a 401.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("plugin token rejected: {0}")]
pub struct TokenRejected(pub String);

/// Proves who is calling the broker. The production adapter is TokenReview
/// (slice d2); a verdict may be cached briefly, but the kill switch is a
/// separate check on every request, so a cache never delays revocation.
#[async_trait]
pub trait PluginTokenVerifier: Send + Sync {
    async fn verify(&self, token: &str) -> Result<VerifiedServiceAccount, TokenRejected>;
}

/// Errors from the rules in this crate.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum PluginError {
    #[error("invalid plugin manifest: {0}")]
    InvalidManifest(String),
    #[error("invalid plugin config: {0}")]
    InvalidConfig(String),
    #[error("{0}")]
    Invalid(String),
    /// The manifest asks for a capability this release cannot run (ADR-0072
    /// implementation horizon). Lists them, comma-separated.
    /// The manifest names its image repository and the image is of another.
    #[error(
        "image `{image}` is not of the repository the manifest names, `{named}`; a plugin \
         runs only from the image its manifest names"
    )]
    ImageNotNamed { image: String, named: String },
    #[error(
        "this Scarab release cannot run plugins that ask for: {0} (only read-only \
         use_connection, resolve_gates and contribute_ui are available, ADR-0072, \
         ADR-0076 §8; report_deployments was removed by ADR-0074)"
    )]
    CapabilityNotAdmitted(String),
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An operator's `plugins.trustedPublishers` entry and an image's
    /// repository compare as `registry/namespace/name`, the registry
    /// lowercased; a reference with no registry host, a tag, a digest or a
    /// glob names no publisher.
    #[test]
    fn a_trusted_publisher_is_a_whole_repository_with_its_registry() {
        for (entry, publisher) in [
            ("ghcr.io/acme/mcp", Some("ghcr.io/acme/mcp")),
            ("GHCR.io/acme/mcp", Some("ghcr.io/acme/mcp")),
            (
                "registry.example.com:5000/mcp",
                Some("registry.example.com:5000/mcp"),
            ),
            ("acme/mcp", None),
            ("mcp", None),
            ("ghcr.io/acme/mcp:v1", None),
            ("ghcr.io/acme/mcp@sha256:abc", None),
            ("ghcr.io/acme/*", None),
            ("ghcr.io/Acme/mcp", None),
        ] {
            assert_eq!(trusted_publisher(entry).as_deref(), publisher, "{entry}");
        }
    }

    fn rule(method: &str, path: &str) -> RequestRule {
        RequestRule {
            method: method.into(),
            path: path.into(),
            query: vec![],
        }
    }

    fn argo_like() -> PluginManifest {
        PluginManifest {
            plugin: "argocd".into(),
            image: None,
            capabilities: vec![PluginCapability::UseConnection],
            connections: vec![ConnectionSlot {
                name: "argocd".into(),
                auth_schemes: vec!["bearer".into()],
                read_rules: vec![
                    rule("GET", "/api/v1/applications"),
                    rule("GET", "/api/v1/applications/*/managed-resources"),
                ],
                multiple: false,
            }],
            config_keys: vec!["ARGOCD_UI_URL".into()],
            gates: BTreeMap::new(),
            extensions: Vec::new(),
            ui: Vec::new(),
            links: Default::default(),
            minimum_scarab_version: None,
        }
    }

    /// A manifest without `extensions` writes no `extensions` key, so its
    /// SHA-256 (over what serde writes) is what it was before the field
    /// existed. One with them decodes the way the store reads it (a JSON
    /// value from JSONB) and from text, and keeps them when written back.
    #[test]
    fn extensions_are_absent_unless_declared_and_kept_through_the_store() {
        let base = serde_json::to_string(&argo_like()).unwrap();
        assert!(!base.contains("extensions"), "{base}");
        let back: PluginManifest = serde_json::from_str(&base).unwrap();
        assert_eq!(serde_json::to_string(&back).unwrap(), base);

        let mut row = serde_json::to_value(argo_like()).unwrap();
        row["extensions"] = serde_json::json!([{
            "point": "endpoint",
            "path": "mcp",
            "operations": {
                "ping": { "match": { "method": "POST", "json": { "/method": "ping" } }, "may": [] }
            }
        }]);
        // As `installation_from_row` decodes the manifest column.
        let stored: PluginManifest = serde_json::from_value(row.clone()).unwrap();
        assert_eq!(stored.extensions.len(), 1);
        let written = serde_json::to_value(&stored).unwrap();
        let again: PluginManifest = serde_json::from_value(written).unwrap();
        assert_eq!(again, stored, "kept when written back");
        let from_text: PluginManifest = serde_json::from_str(&row.to_string()).unwrap();
        assert_eq!(from_text, stored);
    }

    /// J7: an endpoint registration never comes with `resolve_gates`.
    #[test]
    fn an_endpoint_plugin_may_not_resolve_gates() {
        let endpoint: PluginExtensionRegistration = serde_json::from_value(serde_json::json!({
            "point": "endpoint",
            "path": "mcp",
            "operations": {
                "tools_list": {
                    "match": { "method": "POST", "json": { "/method": "tools/list" } },
                    "may": []
                }
            }
        }))
        .unwrap();
        let mut m = argo_like();
        m.extensions = vec![endpoint];
        assert_eq!(m.validate(), Ok(()));
        assert_eq!(m.trust_tier(), Some(PluginTrustTier::TrustedService));

        m.capabilities.push(PluginCapability::ResolveGates);
        m.gates = BTreeMap::from([(
            "wait-live".to_string(),
            serde_json::from_value(serde_json::json!({ "description": "x" })).unwrap(),
        )]);
        assert!(matches!(
            m.validate(),
            Err(PluginError::InvalidManifest(msg)) if msg.contains("resolve_gates")
        ));
    }

    /// 90ec77bf: an endpoint registration is what a plugin asks for, so a
    /// plugin that only serves an endpoint (the MCP plugin) needs no
    /// capability; a plugin that asks for nothing at all is still refused.
    #[test]
    fn an_endpoint_alone_is_enough_to_ask_for_and_nothing_is_not() {
        let mut m = argo_like();
        m.capabilities.clear();
        m.connections.clear();
        m.extensions = vec![serde_json::from_value(serde_json::json!({
            "point": "endpoint",
            "path": "mcp",
            "operations": {
                "ping": {
                    "match": { "method": "POST", "json": { "/method": "ping" } },
                    "may": []
                }
            }
        }))
        .unwrap()];
        assert_eq!(m.validate(), Ok(()));
        assert_eq!(admit_for_mmp(&m), Ok(()));

        m.extensions.clear();
        assert!(matches!(
            m.validate(),
            Err(PluginError::InvalidManifest(msg)) if msg.contains("at least one capability")
        ));
    }

    #[test]
    fn the_argocd_shape_validates_and_is_admitted() {
        assert_eq!(argo_like().validate(), Ok(()));
        assert_eq!(admit_for_mmp(&argo_like()), Ok(()));
    }

    #[test]
    fn every_capability_round_trips_by_its_wire_name() {
        for capability in PluginCapability::ALL {
            let json = serde_json::to_string(&capability).unwrap();
            assert_eq!(json, format!("\"{}\"", capability.as_str()));
            assert_eq!(
                serde_json::from_str::<PluginCapability>(&json).unwrap(),
                capability
            );
        }
        assert!(serde_json::from_str::<PluginCapability>("\"run_anything\"").is_err());
    }

    #[test]
    fn admission_refuses_every_capability_beyond_the_mmp_by_name() {
        for capability in [
            PluginCapability::ReportDeployments,
            PluginCapability::SubscribeEvents,
            PluginCapability::OfferActions,
            PluginCapability::ApproveGates,
        ] {
            let mut m = argo_like();
            m.capabilities.push(capability);
            assert_eq!(
                admit_for_mmp(&m),
                Err(PluginError::CapabilityNotAdmitted(
                    capability.as_str().to_string()
                )),
                "{capability}"
            );
        }
        // A manifest approved before ADR-0074 still parses, so it can be
        // read back; only admission refuses it.
        let json = r#"{"plugin":"argocd","capabilities":["report_deployments"]}"#;
        let m: PluginManifest = serde_json::from_str(json).unwrap();
        assert_eq!(m.validate(), Ok(()));
        assert!(matches!(
            admit_for_mmp(&m),
            Err(PluginError::CapabilityNotAdmitted(_))
        ));
    }

    #[test]
    fn a_manifest_with_an_unknown_field_is_refused_not_partly_read() {
        let json = r#"{"plugin":"argocd","capabilities":["subscribe_events"],
                       "write_rules":[{"method":"POST","path":"/x"}]}"#;
        assert!(serde_json::from_str::<PluginManifest>(json).is_err());
        let json = r#"{"plugin":"argocd","capabilities":["subscribe_events"]}"#;
        let m: PluginManifest = serde_json::from_str(json).unwrap();
        assert_eq!(m.validate(), Ok(()));
    }

    #[test]
    fn read_rules_are_reads_with_unambiguous_patterns() {
        for (method, path) in [
            ("POST", "/api/v1/applications"),
            ("get", "/api/v1/applications"),
            ("GET", "api/v1/applications"),
            ("GET", "/api//applications"),
            ("GET", "/api/../applications"),
            ("GET", "/api/./applications"),
            ("GET", "/api/v1/app*"),
            ("GET", "/api/v1/%2e%2e"),
            ("GET", "/api\\v1"),
            ("GET", "/api/v1?x=1"),
            ("GET", "/api/v1/ applications"),
            ("GET", "/"),
        ] {
            let mut m = argo_like();
            m.connections[0].read_rules = vec![rule(method, path)];
            assert!(
                matches!(m.validate(), Err(PluginError::InvalidManifest(_))),
                "{method} {path}"
            );
        }
        let mut m = argo_like();
        m.connections[0].read_rules = vec![rule("HEAD", "/api/v1/*/x")];
        assert_eq!(m.validate(), Ok(()));
    }

    #[test]
    fn a_rule_s_query_keys_are_plain_distinct_and_bounded() {
        let with_query = |keys: Vec<String>| {
            let mut m = argo_like();
            m.connections[0].read_rules[0].query = keys;
            m.validate()
        };
        assert_eq!(
            with_query(vec!["appNamespace".into(), "project".into()]),
            Ok(())
        );
        for keys in [
            vec![String::new()],
            vec!["app namespace".into()],
            vec!["a=b".into()],
            vec!["a&b".into()],
            vec!["café".into()],
            vec!["x".repeat(MAX_RULE_QUERY_KEY_CHARS + 1)],
            vec!["project".into(), "project".into()],
            (0..=MAX_RULE_QUERY_KEYS).map(|i| format!("k{i}")).collect(),
        ] {
            assert!(
                matches!(
                    with_query(keys.clone()),
                    Err(PluginError::InvalidManifest(_))
                ),
                "{keys:?}"
            );
        }
        // Absent in the JSON = no query; and an empty list is not written back.
        let json = r#"{"method":"GET","path":"/api/version"}"#;
        let rule: RequestRule = serde_json::from_str(json).unwrap();
        assert!(rule.query.is_empty());
        assert_eq!(serde_json::to_string(&rule).unwrap(), json);
    }

    #[test]
    fn connections_and_use_connection_come_together() {
        let mut m = argo_like();
        m.capabilities = vec![PluginCapability::SubscribeEvents];
        assert!(matches!(m.validate(), Err(PluginError::InvalidManifest(_))));
        let mut m = argo_like();
        m.connections.clear();
        assert!(matches!(m.validate(), Err(PluginError::InvalidManifest(_))));
    }

    #[test]
    fn names_capabilities_slots_and_keys_are_checked() {
        type Mutation = Box<dyn Fn(&mut PluginManifest)>;
        let cases: Vec<Mutation> = vec![
            Box::new(|m| m.plugin = "Argo CD".into()),
            Box::new(|m| m.capabilities.clear()),
            Box::new(|m| m.capabilities.push(PluginCapability::UseConnection)),
            Box::new(|m| m.connections[0].auth_schemes = vec!["basic".into()]),
            Box::new(|m| m.connections[0].auth_schemes.clear()),
            Box::new(|m| m.connections.push(m.connections[0].clone())),
            Box::new(|m| m.config_keys.push("argocd_url".into())),
            Box::new(|m| m.config_keys.push("1URL".into())),
            Box::new(|m| m.config_keys.push("ARGOCD_UI_URL".into())),
            // Core's own variables: a config value must never re-aim the
            // Plugin's broker or its token file.
            Box::new(|m| m.config_keys.push("SCARAB_BROKER_URL".into())),
        ];
        for (i, mutate) in cases.iter().enumerate() {
            let mut m = argo_like();
            mutate(&mut m);
            assert!(
                matches!(m.validate(), Err(PluginError::InvalidManifest(_))),
                "case {i}"
            );
        }
    }

    #[test]
    fn config_must_be_declared_and_single_line() {
        let m = argo_like();
        let ok: BTreeMap<_, _> = [("ARGOCD_UI_URL".to_string(), "https://argo".to_string())].into();
        assert_eq!(m.validate_config(&ok), Ok(()));
        let undeclared: BTreeMap<_, _> = [("TOKEN".to_string(), "x".to_string())].into();
        assert!(matches!(
            m.validate_config(&undeclared),
            Err(PluginError::InvalidConfig(_))
        ));
        let multiline: BTreeMap<_, _> = [("ARGOCD_UI_URL".to_string(), "a\nb".to_string())].into();
        assert!(matches!(
            m.validate_config(&multiline),
            Err(PluginError::InvalidConfig(_))
        ));
    }

    #[test]
    fn service_accounts_map_to_installation_ids_and_nothing_else() {
        let sa = service_account_for("0123456789");
        assert_eq!(sa, "plugin-0123456789");
        assert_eq!(installation_id_of_service_account(&sa), Some("0123456789"));
        for other in [
            "plugin-012345678",
            "plugin-0123456789a",
            "plugin-ABCDEF0123",
            "default",
            "plugin-",
            "scarab-0123456789",
        ] {
            assert_eq!(installation_id_of_service_account(other), None, "{other}");
        }
    }

    fn with_wait_live() -> PluginManifest {
        let mut m = argo_like();
        m.capabilities.push(PluginCapability::ResolveGates);
        m.gates.insert(
            "wait-live".into(),
            serde_json::from_value(serde_json::json!({
                "description": "Pass when the Application is live at the image.",
                "interface": {
                    "inputs": [{ "name": "app", "type": "string" }],
                    "outputs": [{ "name": "revision", "type": "string" }]
                }
            }))
            .unwrap(),
        );
        m
    }

    #[test]
    fn resolve_gates_is_admitted_with_the_gates_it_declares() {
        assert_eq!(admit_for_mmp(&with_wait_live()), Ok(()));
        // The capability and its definitions come together.
        let mut m = with_wait_live();
        m.gates.clear();
        assert!(matches!(m.validate(), Err(PluginError::InvalidManifest(_))));
        let mut m = with_wait_live();
        m.capabilities
            .retain(|c| *c != PluginCapability::ResolveGates);
        assert!(matches!(m.validate(), Err(PluginError::InvalidManifest(_))));
    }

    #[test]
    fn a_gate_definition_is_named_bounded_and_typed() {
        type Mutation = Box<dyn Fn(&mut GateDefinition)>;
        let cases: Vec<(&str, Mutation)> = vec![
            (
                "choice output",
                Box::new(|g| g.interface.outputs[0].r#type = scarab_pipeline::ParamType::Choice),
            ),
            (
                "output name",
                Box::new(|g| g.interface.outputs[0].name = "a b".into()),
            ),
            (
                "description",
                Box::new(|g| g.description = "two\nlines".into()),
            ),
            (
                "input name",
                Box::new(|g| g.interface.inputs[0].name = "1app".into()),
            ),
        ];
        for (what, mutate) in cases {
            let mut m = with_wait_live();
            mutate(m.gates.get_mut("wait-live").unwrap());
            assert!(
                matches!(m.validate(), Err(PluginError::InvalidManifest(_))),
                "{what}"
            );
        }
        let mut m = with_wait_live();
        let g = m.gates.remove("wait-live").unwrap();
        m.gates.insert("Wait Live".into(), g);
        assert!(matches!(m.validate(), Err(PluginError::InvalidManifest(_))));
    }

    #[test]
    fn a_manifest_without_gates_serializes_as_it_did() {
        // The approved manifest's SHA-256 is over its JSON: a field added
        // empty must not change it.
        let json = serde_json::to_value(argo_like()).unwrap();
        assert!(json.get("gates").is_none(), "{json}");
    }

    /// [`with_wait_live`] with a frame below its gate steps: the shape of a
    /// plugin that both resolves gates and shows their progress.
    fn with_step_panel() -> PluginManifest {
        let mut m = with_wait_live();
        m.capabilities.push(PluginCapability::ContributeUi);
        m.ui = vec![PluginUiContribution {
            point: UiExtensionPoint::StepPanel,
            tier: PluginUiTrustTier::Framed,
            entry: "step.html".into(),
            height: 300,
        }];
        m
    }

    /// The SHA-256 an install records is over what serde writes: a manifest
    /// without `ui` writes exactly the bytes it wrote before the field
    /// existed, so every stored hash still matches.
    #[test]
    fn a_manifest_without_ui_writes_the_bytes_it_wrote_before() {
        let json = r#"{"plugin":"p","capabilities":["use_connection"],"connections":[{"name":"api","auth_schemes":["bearer"],"read_rules":[{"method":"GET","path":"/version"}]}],"config_keys":["X"]}"#;
        let m: PluginManifest = serde_json::from_str(json).unwrap();
        assert!(m.ui.is_empty());
        assert_eq!(serde_json::to_string(&m).unwrap(), json);
    }

    /// ADR 0097 §8: `multiple` is absent unless true, so a manifest approved
    /// before it existed writes the bytes it wrote before (its SHA-256 is
    /// over them), also when it spells `multiple: false` out. True is kept.
    #[test]
    fn a_slot_without_multiple_writes_the_bytes_it_wrote_before() {
        let json = r#"{"plugin":"p","capabilities":["use_connection"],"connections":[{"name":"api","auth_schemes":["bearer"],"read_rules":[{"method":"GET","path":"/version"}]}],"config_keys":["X"]}"#;
        let m: PluginManifest = serde_json::from_str(json).unwrap();
        assert!(!m.connections[0].multiple);
        assert_eq!(serde_json::to_string(&m).unwrap(), json);

        let explicit = json.replace(r#""read_rules""#, r#""multiple":false,"read_rules""#);
        let spelled: PluginManifest = serde_json::from_str(&explicit).unwrap();
        assert_eq!(serde_json::to_string(&spelled).unwrap(), json);

        let mut wide = m.clone();
        wide.connections[0].multiple = true;
        let written = serde_json::to_string(&wide).unwrap();
        assert!(written.contains(r#""multiple":true"#), "{written}");
        assert_eq!(
            serde_json::from_str::<PluginManifest>(&written).unwrap(),
            wide
        );
    }

    /// A passthrough slot carries one exchange's requests to one destination
    /// (ADR-0090): it cannot hold several connections. A bearer slot can.
    #[test]
    fn multiple_is_refused_on_a_passthrough_slot_and_allowed_on_a_bearer_slot() {
        let mut bearer = argo_like();
        bearer.connections[0].multiple = true;
        assert_eq!(bearer.validate(), Ok(()));

        let mut passthrough = argo_like();
        passthrough.connections[0] = ConnectionSlot {
            name: "aws".into(),
            auth_schemes: vec!["none".into()],
            read_rules: vec![],
            multiple: true,
        };
        assert!(matches!(
            passthrough.validate(),
            Err(PluginError::InvalidManifest(msg))
                if msg == "connection slot `aws` is a passthrough slot (`none`): it cannot hold \
                           several connections"
        ));
    }

    /// `contribute_ui` and its `ui` entries come together, and are admitted
    /// beside `resolve_gates` (a `ui` entry is not an extension
    /// registration). Neither the capability nor an entry makes the plugin
    /// `trusted_service`.
    #[test]
    fn contribute_ui_is_admitted_with_its_ui_entries() {
        let m = with_step_panel();
        assert_eq!(admit_for_mmp(&m), Ok(()));
        assert_eq!(m.trust_tier(), None);
        assert!(m.ui_at(UiExtensionPoint::StepPanel).is_some());
        assert!(m.ui_at(UiExtensionPoint::RunPanel).is_none());

        let mut no_ui = with_step_panel();
        no_ui.ui.clear();
        assert!(matches!(
            admit_for_mmp(&no_ui),
            Err(PluginError::InvalidManifest(msg)) if msg.contains("contribute_ui")
        ));
        let mut no_capability = with_step_panel();
        no_capability
            .capabilities
            .retain(|c| *c != PluginCapability::ContributeUi);
        assert!(matches!(
            admit_for_mmp(&no_capability),
            Err(PluginError::InvalidManifest(msg)) if msg.contains("contribute_ui")
        ));
        for (what, mutate) in [
            (
                "entry",
                Box::new(|c: &mut PluginUiContribution| c.entry = "../x.html".into())
                    as Box<dyn Fn(&mut PluginUiContribution)>,
            ),
            (
                "height",
                Box::new(|c: &mut PluginUiContribution| c.height = 1201),
            ),
            (
                "run_panel height",
                Box::new(|c: &mut PluginUiContribution| {
                    c.point = UiExtensionPoint::RunPanel;
                    c.height = 481;
                }),
            ),
        ] {
            let mut m = with_step_panel();
            mutate(&mut m.ui[0]);
            assert!(
                matches!(m.validate(), Err(PluginError::InvalidManifest(_))),
                "{what}"
            );
        }
        let mut twice = with_step_panel();
        twice.ui.push(twice.ui[0].clone());
        assert!(matches!(
            twice.validate(),
            Err(PluginError::InvalidManifest(_))
        ));
    }

    /// The plugin's UI pages are served under `/ui/` on the endpoint's
    /// port: no endpoint may register `ui` or a path under it.
    #[test]
    fn the_ui_endpoint_path_is_reserved() {
        for (path, ok) in [
            ("ui", false),
            ("ui/x", false),
            ("uix", true),
            ("mcp/ui", true),
        ] {
            let mut m = argo_like();
            m.extensions = vec![serde_json::from_value(serde_json::json!({
                "point": "endpoint",
                "path": path,
                "operations": {
                    "ping": { "match": { "method": "POST", "json": { "/method": "ping" } }, "may": [] }
                }
            }))
            .unwrap()];
            assert_eq!(m.validate().is_ok(), ok, "{path}");
        }
    }

    #[test]
    fn a_manifest_that_names_its_image_runs_only_that_repository() {
        let mut m = argo_like();
        // Absent: any repository, and the manifest serializes as before.
        assert_eq!(m.check_image("ghcr.io/x/p@sha256:00"), Ok(()));
        assert!(serde_json::to_value(&m).unwrap().get("image").is_none());

        m.image = Some("ghcr.io/thulasi-ram/scarab-plugin-argocd".into());
        assert_eq!(m.validate(), Ok(()));
        let digest = "a".repeat(64);
        for ok in [
            format!("ghcr.io/thulasi-ram/scarab-plugin-argocd@sha256:{digest}"),
            "ghcr.io/thulasi-ram/scarab-plugin-argocd:dev".to_string(),
        ] {
            assert_eq!(m.check_image(&ok), Ok(()), "{ok}");
        }
        for other in [
            format!("ghcr.io/someone-else/scarab-plugin-argocd@sha256:{digest}"),
            format!("ghcr.io/thulasi-ram/scarab-plugin-argocd-fork@sha256:{digest}"),
            format!("ghcr.io/thulasi-ram@sha256:{digest}"),
        ] {
            assert!(
                matches!(
                    m.check_image(&other),
                    Err(PluginError::ImageNotNamed { .. })
                ),
                "{other}"
            );
        }
        // The field is a repository: no tag, no digest, no upper case.
        for bad in ["ghcr.io/x/p:v1", "ghcr.io/x/p@sha256:00", "ghcr.io/X/p", ""] {
            m.image = Some(bad.into());
            assert!(
                matches!(m.validate(), Err(PluginError::InvalidManifest(_))),
                "{bad}"
            );
        }
    }

    #[test]
    fn an_image_s_repository_is_before_its_digest_or_tag() {
        assert_eq!(image_repository("ghcr.io/x/p@sha256:ab"), "ghcr.io/x/p");
        assert_eq!(image_repository("ghcr.io/x/p:v1"), "ghcr.io/x/p");
        assert_eq!(
            image_repository("registry:5000/x/p:v1"),
            "registry:5000/x/p"
        );
        assert_eq!(image_repository("registry:5000/x/p"), "registry:5000/x/p");
        assert_eq!(image_repository("p"), "p");
    }

    #[test]
    fn the_principal_is_plugin_colon_name() {
        assert_eq!(
            PluginPrincipal::of("argocd-prod").subject(),
            "plugin:argocd-prod"
        );
    }
}
