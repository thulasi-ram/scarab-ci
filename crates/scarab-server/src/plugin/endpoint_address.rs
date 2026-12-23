//! A Plugin endpoint's addresses (ADR-0086 §1, §7, ADR-0102): which
//! registration an installation has at a path, the endpoint's canonical URL
//! and its readable one (what an `oauth` token's audience and OAuth's
//! `resource` name), those URLs read back, and what one leads to now.

use scarab_identity::{PluginEndpointAddressError, PluginEndpointTarget};
use scarab_plugin::{PluginEndpointRegistration, PluginInstallation};

use crate::plugin::endpoint::protected_resource_metadata_url;
use crate::plugin::state::PluginState;

/// The endpoint's canonical URL: what an `oauth` token's audience must equal,
/// byte for byte, and what OAuth's `resource` names.
pub fn canonical_endpoint_url(
    public_url: &str,
    org: &str,
    installation_id: &str,
    path: &str,
) -> String {
    format!(
        "{}/v1/orgs/{org}/plugin-installations/{installation_id}/endpoints/{path}",
        public_url.trim_end_matches('/')
    )
}

/// The registration of `installation` for endpoint `path`, if it registers
/// one.
pub fn endpoint_registration<'i>(
    installation: &'i PluginInstallation,
    path: &str,
) -> Option<&'i PluginEndpointRegistration> {
    installation.manifest.endpoints().find(|r| r.path == path)
}

/// Can `label` end a readable address (ADR-0102 §1): a DNS label, so nothing
/// in it needs escaping and two of them never differ only in case.
pub(crate) fn is_address_label(label: &str) -> bool {
    scarab_plugin::validate_installation_name(label).is_ok()
}

/// Can `org` be in a readable address: only characters that a URL and a
/// quoted header value hold as they are.
pub(crate) fn is_address_org(org: &str) -> bool {
    !matches!(org, "" | "." | "..")
        && org
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

/// What every readable address of `org` starts with; its label follows.
pub(crate) fn address_url_prefix(public_url: &str, org: &str) -> String {
    format!(
        "{}{}",
        public_url.trim_end_matches('/'),
        address_path(org, "")
    )
}

/// The path of a readable address, which no change of the public URL changes.
pub(crate) fn address_path(org: &str, label: &str) -> String {
    format!("/v1/plugins/{org}/{label}")
}

/// What an `oauth` token's audience and OAuth's `resource` name: a Plugin's
/// endpoint, by one of its two kinds of URL. A token for one URL is not good
/// at the other.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum EndpointResource {
    /// The long address, which names the installation and the endpoint.
    Installation {
        org: String,
        target: PluginEndpointTarget,
    },
    /// A readable address, which points at what an org admin set it to.
    Address { org: String, label: String },
}

impl EndpointResource {
    /// The readable address of `label` in `org`, when both have the shape of
    /// one. Whether the org has it is not looked at.
    pub(crate) fn address(org: &str, label: &str) -> Option<Self> {
        (is_address_org(org) && is_address_label(label)).then(|| EndpointResource::Address {
            org: org.to_string(),
            label: label.to_string(),
        })
    }

    /// `resource` read back, when it is byte for byte the URL of one under
    /// this server.
    pub(crate) fn parse(public_url: &str, resource: &str) -> Option<Self> {
        let rest = resource.strip_prefix(public_url.trim_end_matches('/'))?;
        if let Some(address) = rest.strip_prefix("/v1/plugins/") {
            let (org, label) = address.split_once('/')?;
            return Self::address(org, label);
        }
        let (org, rest) = rest
            .strip_prefix("/v1/orgs/")?
            .split_once("/plugin-installations/")?;
        let (id, path) = rest.split_once("/endpoints/")?;
        (!org.contains('/') && !resource.contains(['?', '#'])).then(|| {
            EndpointResource::Installation {
                org: org.to_string(),
                target: PluginEndpointTarget {
                    installation_id: id.to_string(),
                    endpoint_path: path.to_string(),
                },
            }
        })
    }

    pub(crate) fn org(&self) -> &str {
        match self {
            EndpointResource::Installation { org, .. } | EndpointResource::Address { org, .. } => {
                org
            }
        }
    }

    pub(crate) fn url(&self, public_url: &str) -> String {
        match self {
            EndpointResource::Installation { org, target } => canonical_endpoint_url(
                public_url,
                org,
                &target.installation_id,
                &target.endpoint_path,
            ),
            EndpointResource::Address { org, label } => {
                format!("{}{label}", address_url_prefix(public_url, org))
            }
        }
    }

    /// The URL of its protected resource metadata (RFC 9728), as a quoted
    /// header value can hold it.
    pub(crate) fn metadata_url(&self, public_url: &str) -> String {
        match self {
            EndpointResource::Installation { org, target } => protected_resource_metadata_url(
                public_url,
                org,
                &target.installation_id,
                &target.endpoint_path,
            ),
            // Its shape leaves nothing to encode.
            EndpointResource::Address { org, label } => format!(
                "{}/.well-known/oauth-protected-resource/v1/plugins/{org}/{label}",
                public_url.trim_end_matches('/')
            ),
        }
    }

    /// Is a consent given here to endpoint `path` of installation `id` one
    /// for `target`, where this points now? A consent stored without its path
    /// was given at a long address, which names it.
    pub(crate) fn consent_covers(
        &self,
        id: &str,
        path: Option<&str>,
        target: &PluginEndpointTarget,
    ) -> bool {
        let same_path = match (path, self) {
            (Some(path), _) => path == target.endpoint_path,
            (None, EndpointResource::Installation { .. }) => true,
            (None, EndpointResource::Address { .. }) => false,
        };
        same_path && id == target.installation_id
    }
}

/// What `resource` leads to now, read on every use and never cached: a move
/// is seen by the next request on every server. `None` for a readable address
/// the org does not have or does not use.
pub(crate) async fn target_of(
    st: &PluginState,
    resource: &EndpointResource,
) -> Result<Option<PluginEndpointTarget>, PluginEndpointAddressError> {
    match resource {
        EndpointResource::Installation { target, .. } => Ok(Some(target.clone())),
        EndpointResource::Address { org, label } => match st.plugin_endpoint_addresses.as_deref() {
            Some(addresses) => addresses.address_target(org, label).await,
            None => Ok(None),
        },
    }
}

/// The endpoint access token `token_id` was granted for at `resource`, while
/// `resource` still leads there. Read from its grant on every use: the URL a
/// token names says where it may be used, and only the grant says which
/// installation and endpoint the person agreed to. `None` when it cannot be
/// read.
pub(crate) async fn granted_endpoint(
    st: &PluginState,
    token_id: &str,
    resource: &EndpointResource,
) -> Option<PluginEndpointTarget> {
    let unread = |e: &dyn std::fmt::Display| {
        tracing::warn!(token = %token_id, error = %e, "plugin endpoint: what a token was granted for was not read");
    };
    let store = st.oauth.as_deref()?;
    let grant = store.oauth_grant_of_token(token_id).await;
    let grant = grant.map_err(|e| unread(&e)).ok()??;
    if grant.revoked_at.is_some() {
        return None;
    }
    let target = target_of(st, resource).await;
    let target = target.map_err(|e| unread(&e)).ok()??;
    resource
        .consent_covers(
            &grant.installation_id,
            grant.endpoint_path.as_deref(),
            &target,
        )
        .then_some(target)
}
