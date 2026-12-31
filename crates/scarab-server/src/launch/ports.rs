//! What a launch driver that runs on its own reads: the cron scheduler and
//! the upstream follow-up drain start Runs with no request to borrow from,
//! so they hold their stores.

use std::sync::Arc;

use scarab_cloud_identity::signing::CloudIdentitySigner;
use scarab_cloud_identity::CloudIdentityStore;
use scarab_engine::{Clock, Db, ScheduleStore};
use scarab_executor_k8s::{AuthorOverlayConfig, PlacementConfig};
use scarab_forge::{ForgeConnectionStore, ForgePort};
use scarab_identity::{ForkRunApprovalStore, IdentityStore};
use scarab_plugin::PluginStore;
use scarab_policy::library::LibraryStore;
use scarab_policy::store::PolicyStore;
use scarab_project::EnvironmentGovernanceStore;
use scarab_secrets::SecretProvider;

use crate::base::oauth::OAuthAuthenticator;
use crate::launch::governance::{ActorLinks, AdmissionPorts};

/// The stores a launch driver reads: the run store, the clock, the forge,
/// the cron schedule index, and what Run admission reads
/// ([`admission_ports`](Self::admission_ports)). The server's state hands
/// it out (`AppState::launch_ports`).
#[derive(Clone)]
pub struct LaunchPorts {
    pub(crate) db: Arc<dyn Db>,
    pub(crate) clock: Arc<dyn Clock>,
    /// `None`: nothing reads a Pipeline, so nothing is launched.
    pub(crate) forge: Option<Arc<dyn ForgePort>>,
    /// `None`: no `on: cron:` Pipeline fires.
    pub(crate) schedules: Option<Arc<dyn ScheduleStore>>,
    pub(crate) connections: Option<Arc<dyn ForgeConnectionStore>>,
    pub(crate) governance: Option<Arc<dyn EnvironmentGovernanceStore>>,
    pub(crate) policies: Option<Arc<dyn PolicyStore>>,
    pub(crate) libraries: Option<Arc<dyn LibraryStore>>,
    pub(crate) plugins: Option<Arc<dyn PluginStore>>,
    pub(crate) identities: Option<Arc<dyn IdentityStore>>,
    pub(crate) providers: Vec<Arc<OAuthAuthenticator>>,
    pub(crate) author_overlay: AuthorOverlayConfig,
    pub(crate) placement: Option<Arc<PlacementConfig>>,
    pub(crate) fork_run_approval: Option<Arc<dyn ForkRunApprovalStore>>,
    pub(crate) cloud_identities: Option<Arc<dyn CloudIdentityStore>>,
    pub(crate) cloud_identity_signer: Option<Arc<CloudIdentitySigner>>,
    pub(crate) secrets: Option<Arc<dyn SecretProvider>>,
    /// Where a repository created again on the forge is recorded as a
    /// Diagnosis when a cron check finds it; `None` records none.
    pub(crate) diagnoses: Option<Arc<dyn scarab_project::repair::DiagnosisStore>>,
}

impl LaunchPorts {
    /// The stores Run admission reads ([`AdmissionPorts`]).
    pub(crate) fn admission_ports(&self) -> AdmissionPorts<'_> {
        AdmissionPorts {
            governance: self.governance.as_deref(),
            policies: self.policies.as_deref(),
            libraries: self.libraries.as_deref(),
            plugins: self.plugins.as_deref(),
            links: ActorLinks {
                connections: self.connections.as_deref(),
                identities: self.identities.as_deref(),
                providers: &self.providers,
            },
            connections: self.connections.as_deref(),
            author_overlay: Some(&self.author_overlay),
            placement: self.placement.as_deref(),
            fork_run_approval: self.fork_run_approval.as_deref(),
            cloud_identities: self.cloud_identities.as_deref(),
            cloud_identity_signer: self.cloud_identity_signer.as_deref(),
            secrets: self.secrets.as_deref(),
            // A cron or follow-up Run takes no file and no secret (a Pipeline
            // with such an input starts on `manual` or `api` only).
            file_storage: None,
            sealer: None,
        }
    }
}
