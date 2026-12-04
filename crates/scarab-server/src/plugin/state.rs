//! What the Plugin handlers read: the installation registry and its policy,
//! PluginApi's handles, the endpoint and frame limits, frame sessions, the
//! OAuth authorization server's records, and what installing reads a
//! manifest and a gate release checks with. The state layer builds it from
//! the server's state.

use std::sync::Arc;

use scarab_engine::{Clock, Db};
use scarab_forge::{ForgeAdapters, ForgeConnectionStore, ForgePort};
use scarab_identity::{ApiTokenStore, IdentityStore, OAuthStore};
use scarab_plugin::{
    DelegatedCallStore, PluginFrameSessionStore, PluginStore, PluginTokenVerifier,
};
use scarab_policy::library::LibraryStore;
use scarab_project::EnvironmentGovernanceStore;
use scarab_secrets::SecretProvider;

use crate::auth::{AuthPorts, AuthState, AuthStores};
use crate::base::library_fetch::AnonymousFetcher;
use crate::govern::libraries::LibrarySources;
use crate::plugin::endpoint::PluginEndpointLimits;
use crate::plugin::frame::{FrameChecks, FrameOrigins};
use crate::plugin::policy::PluginPolicy;

/// The Plugin slice of the server's state.
#[derive(Clone)]
pub(crate) struct PluginState {
    pub(crate) auth: AuthStores,
    pub(crate) db: Arc<dyn Db>,
    pub(crate) clock: Arc<dyn Clock>,
    pub(crate) identities: Option<Arc<dyn IdentityStore>>,
    pub(crate) api_tokens: Option<Arc<dyn ApiTokenStore>>,
    pub(crate) secrets: Option<Arc<dyn SecretProvider>>,
    /// The installation registry. `None`: the Plugin endpoints answer 404.
    pub(crate) plugins: Option<Arc<dyn PluginStore>>,
    pub(crate) plugin_policy: Arc<PluginPolicy>,
    pub(crate) plugin_api_tokens: Option<Arc<dyn PluginTokenVerifier>>,
    pub(crate) delegated_calls: Option<Arc<dyn DelegatedCallStore>>,
    pub(crate) plugin_endpoint_limits: Arc<PluginEndpointLimits>,
    pub(crate) plugin_endpoint_upstream_override: Option<String>,
    /// Frame sessions. `None`: no frame can be minted.
    pub(crate) frame_sessions: Option<Arc<dyn PluginFrameSessionStore>>,
    /// Where frames are served from, and the web UI that embeds them.
    pub(crate) frame_origins: FrameOrigins,
    pub(crate) frame_checks: Arc<FrameChecks>,
    pub(crate) oauth: Option<Arc<dyn OAuthStore>>,
    pub(crate) oauth_refresh_key: Option<Arc<Vec<u8>>>,
    /// Where a manifest or a client document is read from.
    pub(crate) connections: Option<Arc<dyn ForgeConnectionStore>>,
    pub(crate) forge: Option<Arc<dyn ForgePort>>,
    pub(crate) forge_adapters: Option<Arc<dyn ForgeAdapters>>,
    pub(crate) library_fetcher: Option<Arc<dyn AnonymousFetcher>>,
    /// What a gate release checks: the Environment and library yanks.
    pub(crate) environment_governance: Option<Arc<dyn EnvironmentGovernanceStore>>,
    pub(crate) libraries: Option<Arc<dyn LibraryStore>>,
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
