//! What may run as a Plugin on this server: the operator's plugin policy,
//! and the trusted-publisher check every surface applies to a Plugin with
//! an endpoint (ADR-0086 §8).

use scarab_plugin::{image_repository, PluginManifest};

use crate::ApiError;

/// The plugin runtime's policy as the API enforces it (from
/// [`crate::config::PluginsConfig`]).
#[derive(Debug, Clone)]
pub struct PluginPolicy {
    /// `SCARAB_PLUGINS=on`. Off, installs are refused; the registry, kill
    /// switch and read views still work.
    pub enabled: bool,
    /// The namespace a broker caller's ServiceAccount must be in.
    pub namespace: String,
    /// Dev only: any install may name `<repository>:<tag>` instead of a
    /// digest.
    pub dev_allow_tag: bool,
    /// The image repositories a `trusted_service` Plugin may run from
    /// (ADR-0086 §8), as [`scarab_plugin::trusted_publisher`] normalises them. Empty: none.
    pub trusted_publishers: Vec<String>,
}

impl PluginPolicy {
    pub fn from_config(c: &crate::config::PluginsConfig) -> Self {
        Self {
            enabled: c.enabled,
            namespace: c.namespace.clone(),
            dev_allow_tag: c.dev_allow_tag,
            trusted_publishers: c.trusted_publishers.clone(),
        }
    }

    /// Plugins off, every default — a hand-built [`AppState`]'s policy.
    pub fn off() -> Self {
        Self::from_config(&crate::config::PluginsConfig::off())
    }
}

/// May `image` run as a `trusted_service` Plugin with `manifest` (ADR-0086
/// §8)? Only when the manifest has an endpoint registration does this ask
/// anything: then the image must be pinned by digest (a tag under the dev
/// knob, in dev only) and its repository must be one the operator lists in
/// `plugins.trustedPublishers`. No publisher is trusted by default, Scarab's
/// own included.
///
/// `policy` is the server's live one, so a publisher the operator delists
/// is refused at once. Install, upgrade and enable call this, PluginApi on
/// every call, and the endpoint that forwards outside requests (step 7) must
/// call it before forwarding. It does not stop a running Pod: the runtime
/// keeps it until an admin kills or uninstalls it.
pub(crate) fn check_trusted_service(
    policy: &PluginPolicy,
    manifest: &PluginManifest,
    image: &str,
) -> Result<(), ApiError> {
    if manifest.trust_tier().is_none() {
        return Ok(());
    }
    if !image.contains("@sha256:") && !policy.dev_allow_tag {
        return Err(ApiError::BadRequest(format!(
            "image `{image}` is not pinned by digest; a plugin with an endpoint runs as \
             `trusted_service` and only from a digest"
        )));
    }
    let repository = image_repository(image);
    let trusted = scarab_plugin::trusted_publisher(repository)
        .is_some_and(|r| policy.trusted_publishers.iter().any(|t| *t == r));
    if !trusted {
        return Err(ApiError::Denied(format!(
            "plugin `{}` registers an endpoint, so it runs as `trusted_service`, and the \
             operator has not listed its image repository `{repository}` in \
             plugins.trustedPublishers (SCARAB_PLUGIN_TRUSTED_PUBLISHERS)",
            manifest.plugin
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A plugin with an endpoint runs only by digest and only from a
    /// repository the operator lists whole; a plugin without one is not
    /// asked.
    #[test]
    fn a_trusted_service_plugin_runs_only_from_a_listed_publisher() {
        let plain: PluginManifest =
            serde_json::from_str(crate::test_support::ARGOCD_MANIFEST).unwrap();
        let mut endpoint = plain.clone();
        endpoint.extensions = vec![serde_json::from_value(serde_json::json!({
            "point": "endpoint",
            "path": "mcp",
            "operations": {
                "tools_list": {
                    "match": { "method": "POST", "json": { "/method": "tools/list" } },
                    "may": []
                }
            }
        }))
        .unwrap()];
        let policy = |publishers: &[&str], dev_allow_tag: bool| PluginPolicy {
            enabled: true,
            namespace: "scarab-plugins".into(),
            dev_allow_tag,
            trusted_publishers: publishers.iter().map(|p| p.to_string()).collect(),
        };
        let digest = format!("ghcr.io/acme/mcp@sha256:{}", "a".repeat(64));
        let listed = policy(&["ghcr.io/acme/mcp"], false);

        assert!(check_trusted_service(&policy(&[], false), &plain, &digest).is_ok());
        assert!(check_trusted_service(&listed, &endpoint, &digest).is_ok());
        for (why, publishers) in [
            ("nothing listed", vec![]),
            ("another repository", vec!["ghcr.io/acme/other"]),
            ("a namespace is not a repository", vec!["ghcr.io/acme"]),
            ("another registry", vec!["docker.io/acme/mcp"]),
        ] {
            assert!(
                matches!(
                    check_trusted_service(&policy(&publishers, false), &endpoint, &digest),
                    Err(ApiError::Denied(_))
                ),
                "{why}"
            );
        }
        assert!(matches!(
            check_trusted_service(&listed, &endpoint, "ghcr.io/acme/mcp:v1"),
            Err(ApiError::BadRequest(_))
        ));
        assert!(check_trusted_service(
            &policy(&["ghcr.io/acme/mcp"], true),
            &endpoint,
            "ghcr.io/acme/mcp:v1"
        )
        .is_ok());
    }
}
