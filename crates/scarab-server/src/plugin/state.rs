//! What the Plugin handlers read: the installation registry and its policy,
//! PluginApi's handles, the endpoint limits, the framed UI's handle, the
//! OAuth authorization server's records, and what installing reads a
//! manifest and a gate release checks with. The state layer builds it from
//! the server's state.

use std::sync::Arc;

use scarab_engine::{Clock, Db};
use scarab_forge::{ForgeAdapters, ForgeConnectionStore, ForgePort};
use scarab_identity::{ApiTokenStore, IdentityStore, OAuthStore};
use scarab_plugin::{DelegatedCallStore, PluginStore, PluginTokenVerifier};
use scarab_policy::library::LibraryStore;
use scarab_project::EnvironmentGovernanceStore;
use scarab_secrets::{Sealer, SecretProvider};

use crate::auth::{AuthPorts, AuthState, AuthStores};
use crate::base::config::ClientAddresses;
use crate::base::library_fetch::AnonymousFetcher;
use crate::govern::libraries::LibrarySources;
use crate::plugin::endpoint::PluginEndpointLimits;
use crate::plugin::frame::Frames;
use crate::plugin::policy::PluginPolicy;
use crate::plugin::upstream::PluginUpstream;

/// The Plugin slice of the server's state.
#[derive(Clone)]
pub(crate) struct PluginState {
    pub(crate) auth: AuthStores,
    pub(crate) db: Arc<dyn Db>,
    pub(crate) clock: Arc<dyn Clock>,
    pub(crate) identities: Option<Arc<dyn IdentityStore>>,
    pub(crate) api_tokens: Option<Arc<dyn ApiTokenStore>>,
    pub(crate) secrets: Option<Arc<dyn SecretProvider>>,
    /// Opens the secret inputs a Run gives a plugin's gate.
    pub(crate) sealer: Option<Arc<dyn Sealer>>,
    /// The installation registry. `None`: the Plugin endpoints answer 404.
    pub(crate) plugins: Option<Arc<dyn PluginStore>>,
    pub(crate) plugin_policy: Arc<PluginPolicy>,
    pub(crate) plugin_api_tokens: Option<Arc<dyn PluginTokenVerifier>>,
    pub(crate) delegated_calls: Option<Arc<dyn DelegatedCallStore>>,
    pub(crate) plugin_endpoint_limits: Arc<PluginEndpointLimits>,
    /// What the frame routes' per-client limits count a request against.
    pub(crate) client_addresses: ClientAddresses,
    /// Where every installation's own HTTP server is reached.
    pub(crate) upstream: PluginUpstream,
    /// The framed UI's origins, sessions, checks and limits.
    pub(crate) frames: Arc<Frames>,
    pub(crate) oauth: Option<Arc<dyn OAuthStore>>,
    pub(crate) oauth_refresh_key: Option<Arc<Vec<u8>>>,
    pub(crate) plugin_endpoint_addresses:
        Option<Arc<dyn scarab_identity::PluginEndpointAddressStore>>,
    /// Where a manifest or a client document is read from.
    pub(crate) connections: Option<Arc<dyn ForgeConnectionStore>>,
    pub(crate) forge: Option<Arc<dyn ForgePort>>,
    pub(crate) forge_adapters: Option<Arc<dyn ForgeAdapters>>,
    pub(crate) library_fetcher: Option<Arc<dyn AnonymousFetcher>>,
    /// What a gate release checks: the Environment and library yanks.
    pub(crate) environment_governance: Option<Arc<dyn EnvironmentGovernanceStore>>,
    pub(crate) libraries: Option<Arc<dyn LibraryStore>>,
    /// The longest a connected app lasts, as an API token does.
    pub(crate) credential_limits: crate::base::config::CredentialLimits,
    /// Scarab's public base URL.
    pub(crate) public_url: String,
    /// The UI's base URL without a trailing slash.
    pub(crate) ui_url: String,
}

impl AuthState for PluginState {
    fn auth_ports(&self) -> AuthPorts<'_> {
        self.auth.auth_ports()
    }
}

impl PluginState {
    /// Where a Plugin manifest's source is read from.
    pub(crate) fn library_sources(&self) -> LibrarySources<'_> {
        LibrarySources::new(
            self.connections.as_deref(),
            self.forge.as_ref(),
            self.forge_adapters.as_deref(),
            self.library_fetcher.as_deref(),
        )
    }
}
