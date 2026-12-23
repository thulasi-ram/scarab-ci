//! What the governance handlers read: the library and org-Environment
//! stores and the sources libraries are read from. The state layer builds
//! it from the server's state.

use std::sync::Arc;

use scarab_cloud_identity::CloudIdentityStore;
use scarab_engine::{Clock, Db};
use scarab_forge::{ForgeAdapters, ForgeConnectionStore, ForgePort};
use scarab_identity::{IdentityStore, MemberGroupStore, OrgSecurityEventLog};
use scarab_org_settings::ChartItemStore;
use scarab_policy::library::LibraryStore;
use scarab_policy::store::PolicyStore;
use scarab_project::{EnvironmentGovernanceStore, OrgEnvironmentStore};
use scarab_secrets::SecretProvider;

use crate::auth::{AuthPorts, AuthState, AuthStores};
use crate::base::approvers::forge_teams::ForgeTeams;
use crate::base::approvers::Approvers;
use crate::base::library_fetch::AnonymousFetcher;
use crate::govern::chart_items::ChartItems;
use crate::govern::libraries::LibrarySources;

/// The governance slice of the server's state.
#[derive(Clone)]
pub(crate) struct GovernState {
    pub(crate) auth: AuthStores,
    pub(crate) db: Arc<dyn Db>,
    pub(crate) clock: Arc<dyn Clock>,
    pub(crate) identities: Option<Arc<dyn IdentityStore>>,
    pub(crate) connections: Option<Arc<dyn ForgeConnectionStore>>,
    pub(crate) forge: Option<Arc<dyn ForgePort>>,
    pub(crate) forge_adapters: Option<Arc<dyn ForgeAdapters>>,
    pub(crate) libraries: Option<Arc<dyn LibraryStore>>,
    pub(crate) library_fetcher: Option<Arc<dyn AnonymousFetcher>>,
    pub(crate) environment_governance: Option<Arc<dyn EnvironmentGovernanceStore>>,
    pub(crate) org_environments: Option<Arc<dyn OrgEnvironmentStore>>,
    pub(crate) member_groups: Option<Arc<dyn MemberGroupStore>>,
    pub(crate) forge_teams: Option<Arc<ForgeTeams>>,
    pub(crate) chart_items: Option<Arc<dyn ChartItemStore>>,
    pub(crate) security_events: Option<Arc<dyn OrgSecurityEventLog>>,
    pub(crate) secrets: Option<Arc<dyn SecretProvider>>,
    pub(crate) cloud_identities: Option<Arc<dyn CloudIdentityStore>>,
    pub(crate) policies: Option<Arc<dyn PolicyStore>>,
}

impl AuthState for GovernState {
    fn auth_ports(&self) -> AuthPorts<'_> {
        self.auth.auth_ports()
    }
}

impl GovernState {
    /// Who an Environment's approvers are.
    pub(crate) fn approvers(&self) -> Approvers<'_> {
        Approvers {
            identities: self.identities.as_deref(),
            groups: self.member_groups.as_deref(),
            log: self.security_events.as_deref(),
            teams: self.forge_teams.as_deref(),
        }
    }

    /// What the Helm chart owns.
    pub(crate) fn chart(&self) -> ChartItems<'_> {
        ChartItems {
            store: self.chart_items.as_deref(),
            identities: self.identities.as_deref(),
        }
    }

    /// Where library sources are read from.
    pub(crate) fn library_sources(&self) -> LibrarySources<'_> {
        LibrarySources::new(
            self.connections.as_deref(),
            self.forge.as_ref(),
            self.forge_adapters.as_deref(),
            self.library_fetcher.as_deref(),
        )
    }
}
