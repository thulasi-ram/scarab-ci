//! The admin API's wire types: plugins, manifests, installations, upgrades,
//! connections and the broker journal as the API shows them, and the
//! conversions from the plugin store's records.

use std::collections::BTreeMap;

use scarab_plugin::{
    BrokerJournalPhase, BrokerJournalRecord, ConnectionSlot, InstallationState, ItemChange,
    LinkSlot, LinkSlotChange, ManifestDiff, PluginCapability, PluginConnection, PluginInstallation,
    PluginManifest, PluginStorage, PluginStorageState, RequestRule, RuntimeStatus, SetDiff,
    StoredInstallation, UnreadableInstallation, DEFAULT_CONNECTION,
    PLUGIN_STORAGE_OWNER_ANNOTATION,
};
use serde::{Deserialize, Serialize};
use utoipa::{IntoParams, ToSchema};

use crate::base::error::ApiError;
use crate::plugin::state::PluginState;

/// One entry of the closed PluginCapability vocabulary.
#[derive(Debug, Clone, Copy, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum PluginCapabilityDto {
    /// Retired by ADR-0074; shown only on a manifest approved before then.
    ReportDeployments,
    SubscribeEvents,
    OfferActions,
    UseConnection,
    ContributeUi,
    /// Dropped by ADR-0076 §8; shown only so it can be refused by name.
    ApproveGates,
    /// Resolve this installation's own gates of kind `plugin` (ADR-0076 §7).
    ResolveGates,
    /// Serve the `certificate` cloud identities that name this installation
    /// (ADR-0090), as its `step_credential` registration declares.
    ProvideStepCredentials,
}

impl From<PluginCapability> for PluginCapabilityDto {
    fn from(c: PluginCapability) -> Self {
        match c {
            PluginCapability::ReportDeployments => Self::ReportDeployments,
            PluginCapability::SubscribeEvents => Self::SubscribeEvents,
            PluginCapability::OfferActions => Self::OfferActions,
            PluginCapability::UseConnection => Self::UseConnection,
            PluginCapability::ContributeUi => Self::ContributeUi,
            PluginCapability::ApproveGates => Self::ApproveGates,
            PluginCapability::ResolveGates => Self::ResolveGates,
            PluginCapability::ProvideStepCredentials => Self::ProvideStepCredentials,
        }
    }
}

/// An allowed read on a connection: method + path pattern (`*` = one
/// segment) + the query keys it may carry.
#[derive(Debug, Serialize, ToSchema)]
pub struct RequestRuleDto {
    pub method: String,
    pub path: String,
    /// The query keys a request under this rule may carry, each at most
    /// once; empty = no query. Anything else is refused by the broker.
    pub query: Vec<String>,
}

impl From<&RequestRule> for RequestRuleDto {
    fn from(r: &RequestRule) -> Self {
        Self {
            method: r.method.clone(),
            path: r.path.clone(),
            query: r.query.clone(),
        }
    }
}

/// A named external system the plugin reaches through the broker.
#[derive(Debug, Serialize, ToSchema)]
pub struct ConnectionSlotDto {
    pub name: String,
    pub auth_schemes: Vec<String>,
    pub read_rules: Vec<RequestRuleDto>,
    /// The slot may hold several named connections, not only `default`.
    pub multiple: bool,
}

/// What the plugin asks for — exactly what an admin approves with the
/// digest.
#[derive(Debug, Serialize, ToSchema)]
pub struct PluginManifestDto {
    pub plugin: String,
    /// The image repository the plugin ships as, when the manifest names
    /// one: an install or upgrade must run an image of it. Absent = the
    /// manifest does not name its image, so any repository is accepted.
    pub image: Option<String>,
    pub capabilities: Vec<PluginCapabilityDto>,
    pub connections: Vec<ConnectionSlotDto>,
    pub config_keys: Vec<String>,
    /// The gates the plugin resolves, by name; empty without
    /// `resolve_gates`.
    pub gates: Vec<GateDefinitionDto>,
    /// `trusted_service` when the plugin registers an endpoint: it acts for
    /// many callers, and runs only from a publisher the operator lists.
    /// Absent otherwise.
    pub trust_tier: Option<String>,
    /// The path of each endpoint it registers; empty when it registers none.
    pub endpoints: Vec<String>,
    /// Each request its endpoints take, one line each: `<path>/<operation>:
    /// <method> <JSON checks>; may <operations>; writes <n>`. Empty when it
    /// registers no endpoint.
    pub endpoint_operations: Vec<String>,
    /// What it declares to serve `certificate` cloud identities, one line
    /// each: every identity setting with its pattern, every request it may
    /// send the cloud with a Step's certificate (method, path, and what each
    /// header and body field must hold), and every environment variable it
    /// sets in the Step. Empty without `provide_step_credentials`.
    pub step_credential: Vec<String>,
    /// The values in those requests the plugin chooses, one line each
    /// (`exchange <request>: header <name>`): headers bound to a pattern,
    /// which Scarab checks only against the pattern. Empty when it binds
    /// none.
    pub step_credential_plugin_chosen: Vec<String>,
    /// The pages it shows on the Run page, each in a sandboxed frame. Empty
    /// without `contribute_ui`.
    pub ui: Vec<PluginUiContributionDto>,
    /// The places its pages may link to, by slot name. An org admin binds
    /// each to a base URL; until then the page shows no link there. Empty
    /// without `contribute_ui`.
    pub links: Vec<LinkSlotDto>,
    /// The oldest Scarab the plugin says it works with, `X.Y.Z`; absent when
    /// it says none. A server below it refuses the manifest.
    pub minimum_scarab_version: Option<String>,
}

/// A link slot a manifest declares.
#[derive(Debug, Serialize, ToSchema)]
pub struct LinkSlotDto {
    pub name: String,
    /// What the link opens.
    pub description: String,
    /// A connection slot of the same manifest whose base URL the bind form
    /// offers as the value. Nothing is bound from it.
    pub prefill_from_connection: Option<String>,
    /// The connection slot it is bound once per connection of: a gate's panel opens the binding of the connection the gate
    /// chose. `null` on a slot bound once.
    pub per_connection_of: Option<String>,
}

impl LinkSlotDto {
    pub(crate) fn of(name: &str, slot: &LinkSlot) -> Self {
        Self {
            name: name.to_string(),
            description: slot.description.clone(),
            prefill_from_connection: slot.prefill_from_connection.clone(),
            per_connection_of: slot.per_connection_of.clone(),
        }
    }
}

/// A page a plugin shows on the Run page, in a sandboxed frame: it cannot
/// act as the viewer or read Scarab.
#[derive(Debug, Serialize, ToSchema)]
pub struct PluginUiContributionDto {
    /// `step_panel` (below the pane of a gate step it releases) or
    /// `run_panel` (below the step graph of a Run with such a gate).
    pub point: String,
    /// `framed`: a sandboxed frame with an opaque origin.
    pub tier: String,
    /// The page, relative to the plugin's `/ui/`.
    pub entry: String,
    /// The frame's initial height in CSS pixels.
    pub height: u16,
}

/// A gate a plugin resolves: a Pipeline waits on it with `invoke:
/// plugin:<installation>/<name>`.
#[derive(Debug, Serialize, ToSchema)]
pub struct GateDefinitionDto {
    pub name: String,
    pub description: String,
    /// What a Pipeline passes under `with:`.
    pub inputs: Vec<GateFieldDto>,
    /// What the plugin returns when it releases the gate.
    pub outputs: Vec<GateFieldDto>,
}

/// One input or output of a gate definition, with its type.
#[derive(Debug, Serialize, ToSchema)]
pub struct GateFieldDto {
    pub name: String,
    /// `string`, `boolean`, `number` or `choice` (inputs only).
    #[serde(rename = "type")]
    pub r#type: String,
    /// Whether a Pipeline must pass it (always true for an output).
    pub required: bool,
    /// Whether it takes one of the Pipeline's secret inputs: the plugin gets
    /// the value, and nobody sees it in Scarab.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub secret: bool,
}

fn param_type_wire(t: scarab_pipeline::ParamType) -> String {
    serde_json::to_value(t)
        .ok()
        .and_then(|v| v.as_str().map(str::to_string))
        .unwrap_or_default()
}

impl From<&PluginManifest> for PluginManifestDto {
    fn from(m: &PluginManifest) -> Self {
        Self {
            plugin: m.plugin.clone(),
            image: m.image.clone(),
            capabilities: m.capabilities.iter().map(|c| (*c).into()).collect(),
            connections: m
                .connections
                .iter()
                .map(|s| ConnectionSlotDto {
                    name: s.name.clone(),
                    auth_schemes: s.auth_schemes.clone(),
                    read_rules: s.read_rules.iter().map(RequestRuleDto::from).collect(),
                    multiple: s.multiple,
                })
                .collect(),
            config_keys: m.config_keys.clone(),
            gates: m
                .gates
                .iter()
                .map(|(name, g)| GateDefinitionDto {
                    name: name.clone(),
                    description: g.description.clone(),
                    inputs: g
                        .interface
                        .inputs
                        .iter()
                        .map(|p| GateFieldDto {
                            name: p.name.clone(),
                            r#type: param_type_wire(p.r#type),
                            required: p.required,
                            secret: p.secret,
                        })
                        .collect(),
                    outputs: g
                        .interface
                        .outputs
                        .iter()
                        .map(|o| GateFieldDto {
                            name: o.name.clone(),
                            r#type: param_type_wire(o.r#type),
                            required: true,
                            secret: false,
                        })
                        .collect(),
                })
                .collect(),
            trust_tier: m.trust_tier().map(|t| t.as_str().to_string()),
            endpoints: m.endpoints().map(|e| e.path.clone()).collect(),
            endpoint_operations: m
                .endpoint_operations()
                .into_iter()
                .map(|(name, op)| format!("{name}: {}", op.describe()))
                .collect(),
            step_credential: m
                .step_credential()
                .map(scarab_plugin::StepCredentialRegistration::describe)
                .unwrap_or_default(),
            step_credential_plugin_chosen: m
                .step_credential()
                .map(scarab_plugin::StepCredentialRegistration::plugin_chosen_values)
                .unwrap_or_default(),
            ui: m
                .ui
                .iter()
                .map(|c| PluginUiContributionDto {
                    point: c.point.as_str().to_string(),
                    tier: c.tier.as_str().to_string(),
                    entry: c.entry.clone(),
                    height: c.height,
                })
                .collect(),
            links: m
                .links
                .iter()
                .map(|(name, slot)| LinkSlotDto::of(name, slot))
                .collect(),
            minimum_scarab_version: m.minimum_scarab_version.clone(),
        }
    }
}

/// `POST /v1/orgs/{org}/plugin-fetch`.
#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct FetchPluginManifestRequest {
    /// The plugin's manifest file, `<host>/<owner>/<repo>//<path>@<commit>`;
    /// the path ends in `.json`, `.yaml` or `.yml`.
    pub source: String,
    /// A ForgeConnection id, for a private repository of the org. Omitted:
    /// read anonymously over https from github.com or a Forgejo
    /// connection's host.
    #[serde(default)]
    pub connection: Option<String>,
}

/// A plugin manifest read for review. Nothing is stored or installed.
#[derive(Debug, Serialize, ToSchema)]
pub struct FetchedPluginManifestDto {
    /// The source as read, pinned to its commit.
    pub source: String,
    /// The file as read.
    pub content: String,
    /// What the plugin asks for: what an install approves with the image
    /// digest.
    pub manifest: PluginManifestDto,
    /// Pass it to `POST …/plugins` as `manifest_sha256`.
    pub manifest_sha256: String,
    /// The org's installations of the same plugin (`manifest.plugin`), by
    /// name, each with the manifest hash it was approved with.
    pub installed: Vec<InstalledPluginManifestDto>,
}

/// An installation of the plugin a fetch read.
#[derive(Debug, Serialize, ToSchema)]
pub struct InstalledPluginManifestDto {
    pub name: String,
    pub image: String,
    pub manifest_sha256: String,
}

/// Whether an installation's broker calls are accepted.
#[derive(Debug, Clone, Copy, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum InstallationStateDto {
    Enabled,
    /// Stopped by the kill switch: nothing it sends is accepted.
    Killed,
    /// A state this server does not know, of an `unreadable` installation.
    Unknown,
}

impl From<InstallationState> for InstallationStateDto {
    fn from(s: InstallationState) -> Self {
        match s {
            InstallationState::Enabled => Self::Enabled,
            InstallationState::Killed => Self::Killed,
        }
    }
}

/// What the plugin runtime last observed of the workload.
#[derive(Debug, Clone, Copy, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum RuntimeStatusDto {
    Pending,
    Probing,
    Running,
    ProbeFailed,
    Error,
    Stopped,
    /// A status this server does not know, of an `unreadable` installation.
    Unknown,
}

impl From<RuntimeStatus> for RuntimeStatusDto {
    fn from(s: RuntimeStatus) -> Self {
        match s {
            RuntimeStatus::Pending => Self::Pending,
            RuntimeStatus::Probing => Self::Probing,
            RuntimeStatus::Running => Self::Running,
            RuntimeStatus::ProbeFailed => Self::ProbeFailed,
            RuntimeStatus::Error => Self::Error,
            RuntimeStatus::Stopped => Self::Stopped,
        }
    }
}

/// Why this server cannot read an installation.
#[derive(Debug, Serialize, ToSchema)]
pub struct UnreadablePluginDto {
    /// In one sentence, naming the version it needs when its manifest says
    /// one.
    pub reason: String,
    /// The oldest Scarab its manifest says it needs; absent when it says
    /// none.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub minimum_scarab_version: Option<String>,
    /// What could not be read, and the error.
    pub detail: String,
}

/// A PluginInstallation.
#[derive(Debug, Serialize, ToSchema)]
pub struct PluginInstallationDto {
    /// Server-minted, 10 hex; names the installation's ServiceAccount.
    pub id: String,
    pub org: String,
    /// Unique in the org and never reused.
    pub name: String,
    /// The plugin's own name, from its manifest.
    pub plugin: String,
    /// `plugin:<name>` — what it acts as in audit.
    pub principal: String,
    pub image: String,
    /// What it was approved with. Absent when this server cannot read it
    /// (`unreadable` says why).
    pub manifest: Option<PluginManifestDto>,
    /// Set when this server cannot read the stored installation, which a
    /// newer Scarab stored: nothing acts for it here, and what was
    /// installed is left as it is. It can be killed and uninstalled.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unreadable: Option<UnreadablePluginDto>,
    pub manifest_sha256: String,
    /// Where the approved manifest was read,
    /// `<host>/<owner>/<repo>//<path>@<commit>`. Absent for an installation
    /// made before the source was recorded.
    pub source: Option<String>,
    /// The ForgeConnection the source was read through; absent = read
    /// anonymously, or not recorded.
    pub source_connection: Option<String>,
    /// Empty when the installation is `unreadable`.
    pub config: BTreeMap<String, String>,
    pub state: InstallationStateDto,
    pub runtime_status: RuntimeStatusDto,
    pub runtime_message: String,
    /// Unix-ms the isolation probe last passed.
    pub probe_passed_at: Option<i64>,
    pub approved_by: String,
    /// Unix-ms.
    pub approved_at: i64,
    pub killed_by: Option<String>,
    /// Unix-ms.
    pub killed_at: Option<i64>,
    /// The PersistentVolumeClaim its Pod mounts; absent = none, or not read
    /// for an `unreadable` installation.
    pub storage: Option<PluginStorageDto>,
    /// With no storage set, the storage removed last: setting it again
    /// needs no passkey, setting other storage asks for one. Absent while
    /// storage is set, and when none was ever set (or it was removed by a
    /// server before 0.14.0).
    pub last_storage: Option<PluginStorageDto>,
}

/// An installation's storage: a PersistentVolumeClaim an
/// operator created in the plugin namespace. Scarab mounts it read-write; it
/// never creates, backs up or reads it.
#[derive(Debug, Serialize, ToSchema)]
pub struct PluginStorageDto {
    /// The claim's name in the plugin namespace.
    pub claim: String,
    /// Where the Plugin's container sees it.
    pub mount_path: String,
    /// The annotation the claim must carry before the runtime mounts it…
    pub owner_annotation: String,
    /// …and its value, `<org>/<installation name>`. The plugin namespace is
    /// shared by every org; this is how the operator says which
    /// installation the claim is for.
    pub owner_annotation_value: String,
}

fn storage_dto(i: &PluginInstallation, s: &PluginStorage) -> PluginStorageDto {
    PluginStorageDto {
        claim: s.claim.clone(),
        mount_path: s.mount_path.clone(),
        owner_annotation: PLUGIN_STORAGE_OWNER_ANNOTATION.to_string(),
        owner_annotation_value: i.storage_owner(),
    }
}

/// `storage` on an install, and `PUT …/plugins/{name}/storage`.
#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct PluginStorageRequest {
    /// The PersistentVolumeClaim's name in the plugin namespace (a DNS-1123
    /// subdomain). Scarab does not create it.
    pub claim: String,
    /// An absolute path in the Plugin's container; omitted = `/data`. Not
    /// `/`, and clear of `/tmp`, `/var/run/secrets` and the other paths the
    /// runtime or the kubelet mounts.
    #[serde(default)]
    pub mount_path: Option<String>,
}

impl PluginStorageRequest {
    pub(super) fn validated(&self) -> Result<PluginStorage, ApiError> {
        PluginStorage::new(&self.claim, self.mount_path.as_deref())
            .map_err(|e| ApiError::BadRequest(e.to_string()))
    }
}

/// [`installation_dto`] with each person shown by handle (ADR-0080 §3), and
/// with no storage set, the storage removed last (flow audit 0.14.0 L37).
/// A failed read of it shows none: the passkey prompt still names it.
pub(super) async fn installation_view(
    st: &PluginState,
    i: &PluginInstallation,
) -> PluginInstallationDto {
    let last_storage = match (&i.storage, st.plugins.as_deref()) {
        (None, Some(store)) => match store.storage_state(&i.org, &i.name).await {
            Ok(Some(PluginStorageState::Removed { last })) => Some(storage_dto(i, &last)),
            _ => None,
        },
        _ => None,
    };
    let people = crate::base::people::People::lookup(
        st.identities.as_deref(),
        [i.approved_by.as_str()]
            .into_iter()
            .chain(i.killed_by.as_deref()),
    )
    .await;
    PluginInstallationDto {
        approved_by: people.handle(&i.approved_by),
        killed_by: people.handle_opt(i.killed_by.as_deref()),
        last_storage,
        ..installation_dto(i)
    }
}

/// [`installation_view`] of one this server cannot read: the columns it can,
/// and why.
pub(super) async fn unreadable_view(
    st: &PluginState,
    u: &UnreadableInstallation,
) -> PluginInstallationDto {
    let people = crate::base::people::People::lookup(
        st.identities.as_deref(),
        [u.approved_by.as_str()]
            .into_iter()
            .chain(u.killed_by.as_deref()),
    )
    .await;
    PluginInstallationDto {
        id: u.id.clone(),
        org: u.org.clone(),
        name: u.name.clone(),
        plugin: u.plugin.clone(),
        principal: u.principal().subject().to_string(),
        image: u.image.clone(),
        manifest: None,
        unreadable: Some(UnreadablePluginDto {
            reason: u.reason(),
            minimum_scarab_version: u.minimum_scarab_version.clone(),
            detail: u.detail.clone(),
        }),
        manifest_sha256: u.manifest_sha256.clone(),
        source: u.source.clone(),
        source_connection: u.source_connection.clone(),
        config: BTreeMap::new(),
        state: u
            .state
            .map_or(InstallationStateDto::Unknown, InstallationStateDto::from),
        runtime_status: u
            .runtime_status
            .map_or(RuntimeStatusDto::Unknown, RuntimeStatusDto::from),
        runtime_message: u.runtime_message.clone(),
        probe_passed_at: u.probe_passed_at,
        approved_by: people.handle(&u.approved_by),
        approved_at: u.approved_at,
        killed_by: people.handle_opt(u.killed_by.as_deref()),
        killed_at: u.killed_at,
        storage: None,
        last_storage: None,
    }
}

/// [`installation_view`] or [`unreadable_view`].
pub(super) async fn stored_view(st: &PluginState, i: &StoredInstallation) -> PluginInstallationDto {
    match i {
        StoredInstallation::Readable(i) => installation_view(st, i).await,
        StoredInstallation::Unreadable(u) => unreadable_view(st, u).await,
    }
}

fn installation_dto(i: &PluginInstallation) -> PluginInstallationDto {
    PluginInstallationDto {
        id: i.id.clone(),
        org: i.org.clone(),
        name: i.name.clone(),
        plugin: i.plugin.clone(),
        principal: i.principal().subject().to_string(),
        image: i.image.clone(),
        manifest: Some((&i.manifest).into()),
        unreadable: None,
        manifest_sha256: i.manifest_sha256.clone(),
        source: i.source.clone(),
        source_connection: i.source_connection.clone(),
        config: i.config.clone(),
        state: i.state.into(),
        runtime_status: i.runtime_status.into(),
        runtime_message: i.runtime_message.clone(),
        probe_passed_at: i.probe_passed_at,
        approved_by: i.approved_by.clone(),
        approved_at: i.approved_at,
        killed_by: i.killed_by.clone(),
        killed_at: i.killed_at,
        storage: i.storage.as_ref().map(|s| storage_dto(i, s)),
        last_storage: None,
    }
}

/// `POST /v1/orgs/{org}/plugins`.
#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct InstallPluginRequest {
    /// The installation's name: a DNS-1123 label, unique in the org and
    /// never reused once uninstalled.
    pub name: String,
    /// `<repository>@sha256:<64 hex>`.
    pub image: String,
    /// The manifest's source, as `POST …/plugin-fetch` read it. Read again
    /// here.
    pub source: String,
    /// The connection the fetch read it through, if any.
    #[serde(default)]
    pub connection: Option<String>,
    /// The `manifest_sha256` the fetch returned, which the admin reviewed.
    /// The install is refused (409) when the source no longer reads as it.
    pub manifest_sha256: String,
    /// Values for the manifest's `config_keys`; omitted = none.
    #[serde(default)]
    pub config: BTreeMap<String, String>,
    /// A PersistentVolumeClaim to mount; omitted = none.
    #[serde(default)]
    pub storage: Option<PluginStorageRequest>,
}

/// `POST /v1/orgs/{org}/plugins/{name}/upgrade-fetch`: which manifest to
/// read for the upgrade. Either `source`, or `commit` to read the file the
/// installation's recorded source names at that commit.
#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct FetchPluginUpgradeRequest {
    /// The new manifest's source, `<host>/<owner>/<repo>//<path>@<commit>`.
    /// Omitted: the recorded source's file at `commit`.
    #[serde(default)]
    pub source: Option<String>,
    /// A full commit id (40 or 64 lowercase hex). Read when `source` is
    /// omitted; the installation must have a recorded source then. There is
    /// no branch resolution: the admin names the commit.
    #[serde(default)]
    pub commit: Option<String>,
    /// A ForgeConnection id to read it through. Omitted with `commit`, or
    /// with a `source` in the repository the recorded source is in: the
    /// connection the recorded source was read through. Omitted with a
    /// `source` in another repository: read anonymously.
    #[serde(default)]
    pub connection: Option<String>,
    /// The image the upgrade would run, `<repository>@sha256:<64 hex>`. When
    /// given, it is checked against the new manifest's named repository, and
    /// `needs_step_up` is judged with it: any image other than the installed
    /// one needs a step-up. Omitted: judged as keeping the installed image.
    #[serde(default)]
    pub image: Option<String>,
}

/// One group of an upgrade's manifest diff.
#[derive(Debug, Serialize, ToSchema)]
pub struct ManifestDiffGroupDto {
    /// Only in the new manifest.
    pub added: Vec<String>,
    /// Only in the installed manifest.
    pub removed: Vec<String>,
    /// In both.
    pub unchanged: Vec<String>,
}

impl<T: ToString> From<&SetDiff<T>> for ManifestDiffGroupDto {
    fn from(d: &SetDiff<T>) -> Self {
        let strings = |xs: &[T]| xs.iter().map(ToString::to_string).collect();
        Self {
            added: strings(&d.added),
            removed: strings(&d.removed),
            unchanged: strings(&d.unchanged),
        }
    }
}

/// The installed manifest against the new one, group by group.
#[derive(Debug, Serialize, ToSchema)]
pub struct ManifestDiffDto {
    pub capabilities: ManifestDiffGroupDto,
    /// Connection slot names.
    pub connections: ManifestDiffGroupDto,
    /// Names of the connection slots that declare `multiple`: may hold
    /// several named connections. An added one asks for a step-up.
    pub multiple: ManifestDiffGroupDto,
    /// `<slot>: <scheme>`.
    pub auth_schemes: ManifestDiffGroupDto,
    /// `<slot>: <method> <path>[ ?<query keys>]`. One more allowed query key
    /// is a new rule.
    pub read_rules: ManifestDiffGroupDto,
    pub config_keys: ManifestDiffGroupDto,
    /// Gate names; a gate whose definition changed is both removed and
    /// added.
    pub gates: ManifestDiffGroupDto,
    /// The image repository the manifest names.
    pub image: ManifestDiffGroupDto,
    /// The oldest Scarab the manifest names. Another one asks for no
    /// step-up.
    pub minimum_scarab_version: ManifestDiffGroupDto,
    /// Endpoint operations by `<path>/<operation>`, each compared as its
    /// whole definition; one that changed is both removed and added.
    pub endpoint_operations: ManifestDiffGroupDto,
    /// UI contributions by point (`step_panel`), each compared whole; one
    /// whose page or height changed is both removed and added.
    pub ui: ManifestDiffGroupDto,
    /// Link slot names. An added slot asks for a step-up. A removed
    /// slot's binding is deleted when the upgrade applies, and its last base
    /// URL is kept.
    pub links: ManifestDiffGroupDto,
    /// The `step_credential` registration's approval lines: settings,
    /// exchange requests and environment variables. One that changed is both
    /// removed and added; an added one asks for a step-up.
    pub step_credential: ManifestDiffGroupDto,
    /// Link slots in both manifests whose description or
    /// `prefill_from_connection` changed, as each manifest has them; their
    /// bindings are kept.
    pub links_changed: Vec<LinkSlotChangeDto>,
    /// Endpoint operations only the new manifest has, each with its approval
    /// line: match, what it may use, writes.
    pub new_endpoint_operations: Vec<ManifestItemDto>,
    /// Endpoint operations in both manifests whose definition changed, with
    /// the approval line in each.
    pub endpoint_operations_changed: Vec<ManifestItemChangeDto>,
    /// Gates in both manifests whose definition changed, with the
    /// description and interface in each.
    pub gates_changed: Vec<ManifestItemChangeDto>,
    /// UI contributions at a point both manifests use whose page, tier or
    /// height changed, with each.
    pub ui_changed: Vec<ManifestItemChangeDto>,
}

/// An item only the new manifest has.
#[derive(Debug, Serialize, ToSchema)]
pub struct ManifestItemDto {
    pub name: String,
    /// Its approval line.
    pub line: String,
}

/// An item both manifests name whose definition changed.
#[derive(Debug, Serialize, ToSchema)]
pub struct ManifestItemChangeDto {
    pub name: String,
    /// Its approval line in the installed manifest.
    pub old: String,
    /// Its approval line in the new manifest.
    pub new: String,
    /// What changed, short: `may now also: repo.dispatch, run.cancel`.
    pub what: String,
}

impl From<&ItemChange> for ManifestItemChangeDto {
    fn from(c: &ItemChange) -> Self {
        Self {
            name: c.name.clone(),
            old: c.old.clone(),
            new: c.new.clone(),
            what: c.what.clone(),
        }
    }
}

/// A link slot both manifests declare, whose description,
/// `prefill_from_connection` or `per_connection_of` changed.
#[derive(Debug, Serialize, ToSchema)]
pub struct LinkSlotChangeDto {
    pub name: String,
    /// The description in the installed manifest.
    pub old_description: String,
    /// The description in the new manifest.
    pub new_description: String,
    /// The connection whose base URL the bind form starts from, in the
    /// installed manifest.
    pub old_prefill_from_connection: Option<String>,
    /// The same, in the new manifest.
    pub new_prefill_from_connection: Option<String>,
    /// The connection slot it is bound once per connection of, in the
    /// installed manifest.
    pub old_per_connection_of: Option<String>,
    /// The same, in the new manifest.
    pub new_per_connection_of: Option<String>,
}

impl From<&LinkSlotChange> for LinkSlotChangeDto {
    fn from(c: &LinkSlotChange) -> Self {
        Self {
            name: c.name.clone(),
            old_description: c.old.description.clone(),
            new_description: c.new.description.clone(),
            old_prefill_from_connection: c.old.prefill_from_connection.clone(),
            new_prefill_from_connection: c.new.prefill_from_connection.clone(),
            old_per_connection_of: c.old.per_connection_of.clone(),
            new_per_connection_of: c.new.per_connection_of.clone(),
        }
    }
}

impl From<&ManifestDiff> for ManifestDiffDto {
    fn from(d: &ManifestDiff) -> Self {
        Self {
            capabilities: (&d.capabilities).into(),
            connections: (&d.connections).into(),
            multiple: (&d.multiple).into(),
            auth_schemes: (&d.auth_schemes).into(),
            read_rules: (&d.read_rules).into(),
            config_keys: (&d.config_keys).into(),
            gates: (&d.gates).into(),
            image: (&d.image).into(),
            minimum_scarab_version: (&d.minimum_scarab_version).into(),
            endpoint_operations: (&d.endpoint_operations).into(),
            ui: (&d.ui).into(),
            links: (&d.links).into(),
            step_credential: (&d.step_credential).into(),
            links_changed: d.links_changed.iter().map(Into::into).collect(),
            new_endpoint_operations: d
                .new_endpoint_operations
                .iter()
                .map(|a| ManifestItemDto {
                    name: a.name.clone(),
                    line: a.line.clone(),
                })
                .collect(),
            endpoint_operations_changed: d
                .endpoint_operations_changed
                .iter()
                .map(Into::into)
                .collect(),
            gates_changed: d.gates_changed.iter().map(Into::into).collect(),
            ui_changed: d.ui_changed.iter().map(Into::into).collect(),
        }
    }
}

/// A manifest read for an upgrade, and what it changes. Nothing is stored.
#[derive(Debug, Serialize, ToSchema)]
pub struct FetchedPluginUpgradeDto {
    /// The source as read, pinned to its commit: pass it to `…/upgrade`.
    pub source: String,
    /// The connection it was read through: pass it to `…/upgrade`.
    pub connection: Option<String>,
    /// The file as read.
    pub content: String,
    pub manifest: PluginManifestDto,
    /// Pass it to `…/upgrade` as `manifest_sha256`.
    pub manifest_sha256: String,
    /// The installed manifest's hash: pass it to `…/upgrade` as
    /// `expected_current_sha256`.
    pub current_manifest_sha256: String,
    pub current_image: String,
    pub diff: ManifestDiffDto,
    /// The connections the upgrade deletes with their credentials, as
    /// `<slot>/<name>`: every connection bound in a slot the new manifest
    /// does not declare, and each whose auth scheme its slot no longer
    /// lists.
    pub deleted_connections: Vec<String>,
    /// The open waits whose chosen connection is one of
    /// `deleted_connections`, at most 100: their plugin can
    /// no longer call it. The upgrade does not refuse them.
    pub open_waits_on_deleted_connections: Vec<super::waits::PluginOpenWaitDto>,
    /// The readable addresses in use whose endpoint the new manifest does not
    /// register: each would answer nobody until an admin points it at another
    /// endpoint. The upgrade does not refuse them.
    pub addresses_without_endpoint: Vec<String>,
    /// Why `…/upgrade` asks for a step-up, each as a sentence: what the new
    /// manifest asks for that the installed one did not, and a new image
    /// (any digest other than the installed one is new code); else a source
    /// in another repository or file, or another connection, than the
    /// recorded one (another commit of the recorded file is not). Judged
    /// with the request's `image`, or the installed image when it has none.
    /// Empty = the same or a narrower manifest on the same image, read from
    /// the recorded file and connection, which needs none.
    pub step_up_reasons: Vec<String>,
    /// Whether `…/upgrade` asks for a step-up: exactly when there is a
    /// reason. Decided again by the server at the upgrade.
    pub needs_step_up: bool,
}

/// `POST /v1/orgs/{org}/plugins/{name}/upgrade`.
#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct UpgradePluginRequest {
    /// `<repository>@sha256:<64 hex>`.
    pub image: String,
    /// The new manifest's source, as `…/upgrade-fetch` returned it. Read
    /// again here.
    pub source: String,
    #[serde(default)]
    pub connection: Option<String>,
    /// The new manifest's hash the admin reviewed; 409 when the source no
    /// longer reads as it.
    pub manifest_sha256: String,
    /// The installed manifest's hash the diff was made against; 409 when the
    /// installation has changed since.
    pub expected_current_sha256: String,
}

/// What an uninstall removed.
#[derive(Debug, Serialize, ToSchema)]
pub struct UninstalledPluginDto {
    pub name: String,
}

/// One connection slot of an installation and what an admin bound in it.
/// Its top-level binding fields describe the slot's connection `default`;
/// `connections` lists every connection bound in it. Never carries a
/// credential, nor its secret key.
#[derive(Debug, Serialize, ToSchema)]
pub struct PluginConnectionDto {
    /// The manifest's slot name.
    pub slot: String,
    /// The schemes the manifest allows: `bearer`, or `none` for a
    /// passthrough slot, which holds no credential and carries only the
    /// requests of a step credential exchange.
    pub auth_schemes: Vec<String>,
    /// What the plugin may send through it: reads only.
    pub read_rules: Vec<RequestRuleDto>,
    /// Whether an admin has bound it. Unbound, the broker answers the
    /// plugin's requests on it with 409.
    pub configured: bool,
    /// Where every request on it goes — and nowhere else. On a passthrough
    /// slot it may be `base_url_template`.
    pub base_url: Option<String>,
    /// The host the manifest declares for a passthrough slot, as a base URL
    /// with one `{setting}`: `https://sessions.{region}.example.com`. Bind it
    /// exactly as it is, and each cloud identity's setting of that name
    /// picks the host of its requests. Absent: the manifest declares none.
    /// A `base_url` that holds a `{setting}` and differs from this is one
    /// the manifest no longer declares: the broker refuses the slot's
    /// requests until it is bound again.
    pub base_url_template: Option<String>,
    pub auth_scheme: Option<String>,
    /// Whether the credential is present in the secret store. Write-only:
    /// no endpoint returns it.
    pub credential_set: bool,
    /// The CA certificates (PEM) that are the ONLY trust anchors for
    /// `base_url`; absent = the platform's roots. Certificates are public.
    pub ca_pem: Option<String>,
    /// `base_url` is plain `http://`: the credential crosses the network in
    /// the clear. Allowed (an in-cluster Service, say); the UI warns.
    pub insecure_http: bool,
    pub updated_by: Option<String>,
    /// Unix-ms.
    pub updated_at: Option<i64>,
    /// The slot may hold several named connections, not only `default`.
    pub multiple: bool,
    /// Every connection bound in the slot, `default` first, then by name.
    pub connections: Vec<PluginSlotConnectionDto>,
}

/// One named connection bound in a slot. Never carries the
/// credential, nor its secret key.
#[derive(Debug, Serialize, ToSchema)]
pub struct PluginSlotConnectionDto {
    /// Its name in the slot: a DNS-1123 label; `default` is the one a step
    /// that names none uses.
    pub name: String,
    /// Where every request on it goes — and nowhere else.
    pub base_url: String,
    pub auth_scheme: String,
    /// Whether the credential is present in the secret store. Write-only:
    /// no endpoint returns it.
    pub credential_set: bool,
    /// The CA certificates (PEM) that are the ONLY trust anchors for
    /// `base_url`; absent = the platform's roots.
    pub ca_pem: Option<String>,
    /// `base_url` is plain `http://`: the credential crosses the network in
    /// the clear.
    pub insecure_http: bool,
    pub updated_by: String,
    /// Unix-ms.
    pub updated_at: i64,
    /// When the plugin's last request through it was forwarded, from the
    /// broker journal's last 14 days (Unix-ms); absent when none was.
    pub last_call_at: Option<i64>,
    /// Who suspended it, while it is suspended: the broker
    /// refuses the plugin's calls on it until it is resumed.
    pub suspended_by: Option<String>,
    /// When it was suspended (Unix-ms), while it is.
    pub suspended_at: Option<i64>,
}

/// A slot as the list shows it, from every binding of the installation
/// (`bound`) and each connection's newest call (`last_calls`, Unix-ms by
/// slot and name). `base_url_template` is the manifest's, for this slot.
pub(super) fn connection_dto(
    slot: &ConnectionSlot,
    base_url_template: Option<String>,
    bound: &[PluginConnection],
    credential_keys: &std::collections::BTreeSet<String>,
    last_calls: &BTreeMap<(String, String), i64>,
) -> PluginConnectionDto {
    let mut in_slot: Vec<&PluginConnection> =
        bound.iter().filter(|c| c.slot == slot.name).collect();
    in_slot.sort_by(|a, b| {
        (a.name != DEFAULT_CONNECTION, &a.name).cmp(&(b.name != DEFAULT_CONNECTION, &b.name))
    });
    let default = in_slot
        .iter()
        .copied()
        .find(|c| c.name == DEFAULT_CONNECTION);
    PluginConnectionDto {
        slot: slot.name.clone(),
        auth_schemes: slot.auth_schemes.clone(),
        read_rules: slot.read_rules.iter().map(RequestRuleDto::from).collect(),
        configured: default.is_some(),
        base_url: default.map(|c| c.base_url.clone()),
        base_url_template,
        auth_scheme: default.map(|c| c.auth_scheme.as_str().to_string()),
        credential_set: default.is_some_and(|c| credential_keys.contains(&c.credential_ref)),
        ca_pem: default.and_then(|c| c.ca_pem.clone()),
        insecure_http: default.is_some_and(|c| c.base_url.starts_with("http://")),
        updated_by: default.map(|c| c.updated_by.clone()),
        updated_at: default.map(|c| c.updated_at),
        multiple: slot.multiple,
        connections: in_slot
            .into_iter()
            .map(|c| slot_connection_dto(c, credential_keys, last_calls))
            .collect(),
    }
}

/// One binding as the API shows it, with its newest call from `last_calls`
/// (Unix-ms by slot and name).
pub(super) fn slot_connection_dto(
    c: &PluginConnection,
    credential_keys: &std::collections::BTreeSet<String>,
    last_calls: &BTreeMap<(String, String), i64>,
) -> PluginSlotConnectionDto {
    PluginSlotConnectionDto {
        name: c.name.clone(),
        base_url: c.base_url.clone(),
        auth_scheme: c.auth_scheme.as_str().to_string(),
        credential_set: credential_keys.contains(&c.credential_ref),
        ca_pem: c.ca_pem.clone(),
        insecure_http: c.base_url.starts_with("http://"),
        updated_by: c.updated_by.clone(),
        updated_at: c.updated_at,
        last_call_at: last_calls.get(&(c.slot.clone(), c.name.clone())).copied(),
        suspended_by: c.suspended.as_ref().map(|s| s.by.clone()),
        suspended_at: c.suspended.as_ref().map(|s| s.at),
    }
}

/// `PUT /v1/orgs/{org}/plugins/{name}/connections/{slot}` (the slot's
/// `default`) and `PUT …/slots/{slot}/connections/{connection}`: bind the
/// connection's destination and credential, replacing any previous binding
/// of that name whole.
#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct PutPluginConnectionRequest {
    /// `https://host[:port][/prefix]` (or `http://`, warned about). Every
    /// request the plugin sends on this slot goes here; it cannot pick
    /// another host. A passthrough (`none`) slot takes `https://host[:port]`
    /// alone, with no `http://` and no path, or the slot's
    /// `base_url_template` exactly.
    pub base_url: String,
    /// The bearer token the broker adds upstream. Required on every bind of
    /// a `bearer` slot — a new destination never inherits a credential
    /// entered for another — and never readable back. Refused for a
    /// passthrough (`none`) slot, which holds none.
    #[serde(default)]
    pub credential: Option<String>,
    /// PEM CA certificates to trust INSTEAD of the platform roots, for an
    /// internal CA (https only). There is no skip-verify.
    #[serde(default)]
    pub ca_pem: Option<String>,
}

/// One phase of a broker journal row. `refused`: the broker answered the
/// request itself and sent nothing upstream. `head`: it forwarded the request
/// and the upstream's response head arrived. `end`: that response's body
/// ended. A forwarded request has a `head` and an `end` row with the same
/// `request_id`.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, ToSchema, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum BrokerJournalPhaseDto {
    Refused,
    Head,
    End,
}

impl From<BrokerJournalPhase> for BrokerJournalPhaseDto {
    fn from(p: BrokerJournalPhase) -> Self {
        match p {
            BrokerJournalPhase::Refused => Self::Refused,
            BrokerJournalPhase::Head => Self::Head,
            BrokerJournalPhase::End => Self::End,
        }
    }
}

impl From<BrokerJournalPhaseDto> for BrokerJournalPhase {
    fn from(p: BrokerJournalPhaseDto) -> Self {
        match p {
            BrokerJournalPhaseDto::Refused => Self::Refused,
            BrokerJournalPhaseDto::Head => Self::Head,
            BrokerJournalPhaseDto::End => Self::End,
        }
    }
}

/// One row of an installation's broker journal: a request its plugin sent to
/// the CredentialBroker, and what the broker did with it.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct BrokerJournalEntryDto {
    /// The row's id; pass the last one of a page as `before` for the next.
    pub id: i64,
    /// Ties a request's `head` row to its `end` row.
    pub request_id: String,
    pub phase: BrokerJournalPhaseDto,
    /// The connection slot the request named (it may name no real slot).
    pub slot: String,
    /// The connection in the slot the request named, as sent (it may name
    /// no real connection): `default` on the short route, and on rows from
    /// before named connections; empty when the path named no slot.
    pub connection: String,
    pub method: String,
    /// The request path after the slot, as the plugin sent it.
    pub path: String,
    /// The path forwarded upstream; absent when it was refused before a rule
    /// matched. On a passthrough slot, the host the request went to comes
    /// first (`sessions.eu-west-1.example.com/sessions`), since it may
    /// differ between requests; a request refused before its host was known
    /// has the path alone.
    pub upstream_path: Option<String>,
    /// The names of the query parameters, in order. Their values are not
    /// returned: on a refused row the query is stored as the plugin sent it.
    pub query_keys: Vec<String>,
    /// The read rule that admitted it (`GET /api/v1/applications/*`).
    pub rule: Option<String>,
    /// The status the plugin got: the upstream's, or the broker's refusal.
    pub status: Option<u16>,
    /// Response body bytes delivered to the plugin (`end` rows).
    pub bytes: Option<u64>,
    /// When the request reached the broker (Unix ms).
    pub started_at: i64,
    /// Until the refusal, the response head, or the end of the body.
    pub duration_ms: Option<u64>,
    /// Why the broker refused it, or why its stream ended short (`cut: …`).
    pub denied_reason: Option<String>,
}

/// A page of an installation's broker journal, newest first.
#[derive(Debug, Serialize, ToSchema)]
pub struct BrokerJournalPage {
    pub entries: Vec<BrokerJournalEntryDto>,
    /// Pass as `before` to read the next, older page; absent on the last.
    pub next_before: Option<i64>,
}

/// `GET /v1/orgs/{org}/plugins/{name}/broker-journal` query.
#[derive(Debug, Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
pub struct BrokerJournalQuery {
    /// At most this many rows (default 100, at most 500).
    pub limit: Option<u32>,
    /// Only rows older than this id: the previous page's `next_before`.
    pub before: Option<i64>,
    /// Only rows of this phase.
    pub phase: Option<BrokerJournalPhaseDto>,
    /// `true`: only rows with a `denied_reason` (refusals and streams that
    /// ended short).
    pub denied: Option<bool>,
    /// Only rows that named this connection slot. Given with `connection`:
    /// a name may be bound in two slots.
    pub slot: Option<String>,
    /// Only rows that named this connection in `slot`; given with `slot`.
    /// Rows from before named connections read as `default`.
    pub connection: Option<String>,
}

pub(super) const BROKER_JOURNAL_DEFAULT_LIMIT: u32 = 100;

pub(super) const BROKER_JOURNAL_MAX_LIMIT: u32 = 500;

/// The names of a stored query's parameters, decoded, in order — never a
/// value.
fn query_keys(query: Option<&str>) -> Vec<String> {
    let Some(query) = query.filter(|q| !q.is_empty()) else {
        return Vec::new();
    };
    let mut url = reqwest::Url::parse("http://journal.invalid/").expect("a fixed URL parses");
    url.set_query(Some(query));
    url.query_pairs().map(|(k, _)| k.into_owned()).collect()
}

pub(super) fn broker_journal_dto(record: BrokerJournalRecord) -> BrokerJournalEntryDto {
    let e = record.entry;
    BrokerJournalEntryDto {
        id: record.id,
        query_keys: query_keys(e.query.as_deref()),
        request_id: e.request_id,
        phase: e.phase.into(),
        slot: e.slot,
        connection: e.connection,
        method: e.method,
        path: e.path,
        upstream_path: e.upstream_path,
        rule: e.rule,
        status: e.status,
        bytes: e.bytes,
        started_at: e.started_at,
        duration_ms: e.duration_ms,
        denied_reason: e.denied_reason,
    }
}

impl crate::base::people::ShowsPeople for PluginConnectionDto {
    fn refs(&self) -> Vec<&str> {
        let mut refs: Vec<&str> = self.updated_by.as_deref().into_iter().collect();
        refs.extend(
            self.connections
                .iter()
                .flat_map(crate::base::people::ShowsPeople::refs),
        );
        refs
    }
    fn show(&mut self, people: &crate::base::people::People) {
        if let Some(by) = &mut self.updated_by {
            people.show_one(by);
        }
        for c in &mut self.connections {
            crate::base::people::ShowsPeople::show(c, people);
        }
    }
}

impl crate::base::people::ShowsPeople for PluginSlotConnectionDto {
    fn refs(&self) -> Vec<&str> {
        let mut refs = vec![self.updated_by.as_str()];
        refs.extend(self.suspended_by.as_deref());
        refs
    }
    fn show(&mut self, people: &crate::base::people::People) {
        people.show_one(&mut self.updated_by);
        if let Some(by) = &mut self.suspended_by {
            people.show_one(by);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_journal_query_reads_as_its_keys_only() {
        assert_eq!(query_keys(None), Vec::<String>::new());
        assert_eq!(query_keys(Some("")), Vec::<String>::new());
        assert_eq!(
            query_keys(Some("projects=prod&token=s3cr%20t&a%5Bb%5D&projects=x")),
            vec!["projects", "token", "a[b]", "projects"]
        );
    }
}
