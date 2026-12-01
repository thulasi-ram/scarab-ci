//! A Plugin endpoint's address (ADR-0086 §1, §7): which registration an
//! installation has at a path, its canonical URL (what an `oauth` token's
//! audience and OAuth's `resource` name), and that URL read back.

use scarab_plugin::{PluginExtensionPoint, PluginExtensionRegistration, PluginInstallation};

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
) -> Option<&'i PluginExtensionRegistration> {
    installation
        .manifest
        .extensions
        .iter()
        .find(|r| r.point == PluginExtensionPoint::Endpoint && r.path == path)
}

/// `org`, installation id and endpoint path of a resource URL, when it is
/// the canonical URL of one under this server.
pub(crate) fn parse_resource(public_url: &str, resource: &str) -> Option<(String, String, String)> {
    let prefix = format!("{}/v1/orgs/", public_url.trim_end_matches('/'));
    let rest = resource.strip_prefix(&prefix)?;
    let (org, rest) = rest.split_once("/plugin-installations/")?;
    let (id, path) = rest.split_once("/endpoints/")?;
    (canonical_endpoint_url(public_url, org, id, path) == resource
        && !org.contains('/')
        && !resource.contains(['?', '#']))
    .then(|| (org.to_string(), id.to_string(), path.to_string()))
}
