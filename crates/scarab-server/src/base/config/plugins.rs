//! The plugin runtime's settings (ADR-0072): on or off, the broker listener,
//! the plugin namespace and the dev-only knobs.

use crate::base::config::error::ConfigError;
use crate::base::config::Redacted;

/// The broker listener's default address (ADR-0072 §11).
pub const DEFAULT_BROKER_ADDR: &str = "0.0.0.0:8090";

/// The shared namespace Plugins run in (ADR-0072 §9).
pub const DEFAULT_PLUGIN_NAMESPACE: &str = "scarab-plugins";

/// The plugin runtime's knobs (ADR-0072). Fail-closed: `enabled` is off
/// unless asked for, a junk value refuses boot, and the two dev knobs exist
/// only under `SCARAB_DEV_INSECURE`.
#[derive(Debug, Clone)]
pub struct PluginsConfig {
    /// `SCARAB_PLUGINS=on`: serve the broker and accept installs. Off, the
    /// registry, kill switch and read views still work — an operator who
    /// turned plugins off can still see and clean up what is installed.
    pub enabled: bool,
    /// `SCARAB_BROKER_ADDR`, validated as a socket address.
    pub broker_addr: String,
    pub namespace: String,
    pub broker_url: String,
    /// `pods:<ns>:<k=v,…>` or `cidr:<cidr>`, validated. `None` = unset: the
    /// plugin runtime then refuses its namespace baseline and nothing runs.
    pub broker_peer: Option<String>,
    /// `None` = the runtime's default probe image (busybox).
    pub probe_image: Option<String>,
    /// `SCARAB_PLUGIN_PLACEMENT`, parsed. Empty = none.
    pub placement: scarab_plugin_k8s::PluginPlacement,
    /// `SCARAB_PLUGIN_OWNER`: which Scarab release this is
    /// (`<release namespace>.<release name>`), stamped on the plugin
    /// namespace and on everything the runtime creates. Validated as a
    /// label value. `None` = unset: the runtime refuses its baseline.
    pub owner: Option<String>,
    /// Dev only: accept `<repo>:<tag>` instead of `<repo>@sha256:<digest>`
    /// for any plugin install.
    pub dev_allow_tag: bool,
    /// Dev only: static `(installation id, token)` pairs standing in for
    /// TokenReview.
    pub dev_tokens: Vec<(String, Redacted)>,
    /// `SCARAB_PLUGIN_TRUSTED_PUBLISHERS` (ADR-0086 §8): the image
    /// repositories (`registry/namespace/name`, the registry lowercased) a
    /// `trusted_service` Plugin may run from, compared whole. Empty (the
    /// default): no Plugin with an endpoint can be installed.
    pub trusted_publishers: Vec<String>,
    /// `SCARAB_PLUGIN_FRAME_ORIGIN`: the origin (`https://host[:port]`) a
    /// Plugin's framed UI pages are served from. Every frame URL, the
    /// frame's CSP and the web UI's `frame-src` are built from it. `None`
    /// (the default): the web UI's own origin.
    pub frame_origin: Option<String>,
}

impl PluginsConfig {
    /// Resolve the plugin knobs. `dev_insecure` gates the two dev knobs;
    /// `exec_namespace` is `SCARAB_NAMESPACE`, which the plugin namespace
    /// must never be.
    pub(super) fn resolve(
        env: &impl Fn(&str) -> Option<String>,
        dev_insecure: bool,
        api_addr: &str,
        exec_namespace: &str,
    ) -> Result<Self, ConfigError> {
        let set = |k: &str| {
            env(k)
                .map(|v| v.trim().to_string())
                .filter(|v| !v.is_empty())
        };
        let invalid = |m: String| ConfigError::InvalidPlugins(m);
        let enabled = match set("SCARAB_PLUGINS").as_deref() {
            None | Some("off") => false,
            Some("on") => true,
            Some(other) => {
                return Err(invalid(format!(
                    "SCARAB_PLUGINS must be `on` or `off`, got {other:?}"
                )))
            }
        };
        let broker_addr = set("SCARAB_BROKER_ADDR").unwrap_or_else(|| DEFAULT_BROKER_ADDR.into());
        if broker_addr.parse::<std::net::SocketAddr>().is_err() {
            return Err(invalid(format!(
                "SCARAB_BROKER_ADDR must be an `ip:port` socket address, got {broker_addr:?}"
            )));
        }
        if enabled && listeners_clash(&broker_addr, api_addr) {
            return Err(invalid(format!(
                "SCARAB_BROKER_ADDR ({broker_addr}) is the API's own address; the broker is a \
                 separate listener so plugins never reach the public API (ADR-0072 §11)"
            )));
        }
        let namespace =
            set("SCARAB_PLUGIN_NAMESPACE").unwrap_or_else(|| DEFAULT_PLUGIN_NAMESPACE.into());
        if scarab_plugin::validate_installation_name(&namespace).is_err() {
            return Err(invalid(format!(
                "SCARAB_PLUGIN_NAMESPACE must be a DNS-1123 label, got {namespace:?}"
            )));
        }
        // The runtime applies a default-deny NetworkPolicy selecting EVERY
        // Pod of this namespace (ADR-0072 §9): shared with step Pods it would
        // cut them off — and put PR code beside plugins — and `default` or a
        // `kube-*` namespace is no place for Scarab to create workloads. Only
        // with plugins on: off, nothing is ever created there, and an
        // unrelated deployment should not refuse to boot over it.
        if enabled && namespace == exec_namespace {
            return Err(invalid(format!(
                "SCARAB_PLUGIN_NAMESPACE ({namespace}) is SCARAB_NAMESPACE, where step Pods \
                 run; plugins need a namespace of their own (ADR-0072 §9)"
            )));
        }
        if enabled && (namespace == "default" || namespace.starts_with("kube-")) {
            return Err(invalid(format!(
                "SCARAB_PLUGIN_NAMESPACE ({namespace}) is a namespace Kubernetes owns; plugins \
                 need a namespace of their own (ADR-0072 §9)"
            )));
        }
        let broker_url =
            set("SCARAB_PLUGIN_BROKER_URL").unwrap_or_else(|| "http://scarab-broker:8090".into());
        // The runtime takes it apart to hand Pods the broker by IP; a URL it
        // cannot take apart would refuse every pass, so refuse boot instead.
        if let Err(e) = scarab_plugin_k8s::BrokerUrl::parse(&broker_url) {
            return Err(invalid(format!("SCARAB_PLUGIN_BROKER_URL: {e}")));
        }
        let owner = set("SCARAB_PLUGIN_OWNER");
        if let Some(owner) = &owner {
            if !scarab_plugin_k8s::valid_label_value(owner) {
                return Err(invalid(format!(
                    "SCARAB_PLUGIN_OWNER must be a Kubernetes label value (at most 63 \
                     characters: letters, digits, '-', '_' and '.', starting and ending with a \
                     letter or digit), got {owner:?}"
                )));
            }
        }
        let broker_peer = set("SCARAB_PLUGIN_BROKER_PEER");
        if let Some(peer) = &broker_peer {
            // Parsed in full, not just by prefix: this is the one egress
            // allowance a Plugin gets, so a selector that matches every Pod
            // or a CIDR wider than a broker refuses boot (ADR-0072 §9).
            if let Err(e) = scarab_plugin_k8s::BrokerPeer::parse(peer) {
                return Err(invalid(format!("SCARAB_PLUGIN_BROKER_PEER: {e}")));
            }
        }
        // Parsed here, not per pass: a placement the runtime cannot read
        // would leave every plugin Pod Pending, so refuse boot instead.
        let placement = match set("SCARAB_PLUGIN_PLACEMENT") {
            None => scarab_plugin_k8s::PluginPlacement::default(),
            Some(raw) => scarab_plugin_k8s::PluginPlacement::parse(&raw)
                .map_err(|e| invalid(format!("SCARAB_PLUGIN_PLACEMENT: {e}")))?,
        };
        let dev_allow_tag = match set("SCARAB_DEV_PLUGIN_ALLOW_TAG").as_deref() {
            None | Some("0") | Some("false") => false,
            Some("1") | Some("true") if dev_insecure => true,
            Some("1") | Some("true") => {
                return Err(invalid(
                    "SCARAB_DEV_PLUGIN_ALLOW_TAG needs SCARAB_DEV_INSECURE=1: installing a \
                     plugin by tag is a dev convenience, never a production mode"
                        .into(),
                ))
            }
            Some(other) => {
                return Err(invalid(format!(
                    "SCARAB_DEV_PLUGIN_ALLOW_TAG must be `1` or `0`, got {other:?}"
                )))
            }
        };
        let dev_tokens = match set("SCARAB_DEV_PLUGIN_TOKENS") {
            None => Vec::new(),
            Some(_) if !dev_insecure => {
                return Err(invalid(
                    "SCARAB_DEV_PLUGIN_TOKENS needs SCARAB_DEV_INSECURE=1: static broker \
                     tokens stand in for TokenReview in dev only"
                        .into(),
                ))
            }
            Some(raw) => {
                let mut tokens: Vec<(String, Redacted)> = Vec::new();
                for pair in raw.split(',').map(str::trim).filter(|p| !p.is_empty()) {
                    let (id, token) = pair.split_once('=').ok_or_else(|| {
                        invalid(
                            "SCARAB_DEV_PLUGIN_TOKENS wants `<installation-id>=<token>,…`".into(),
                        )
                    })?;
                    if !scarab_plugin::is_installation_id(id) || token.is_empty() {
                        return Err(invalid(format!(
                            "SCARAB_DEV_PLUGIN_TOKENS: `{id}` must be a 10-hex installation id \
                             with a non-empty token"
                        )));
                    }
                    if tokens.iter().any(|(i, t)| i == id || t.expose() == token) {
                        return Err(invalid(
                            "SCARAB_DEV_PLUGIN_TOKENS repeats an installation id or a token".into(),
                        ));
                    }
                    tokens.push((id.to_string(), Redacted::new(token)));
                }
                tokens
            }
        };
        let trusted_publishers = match set("SCARAB_PLUGIN_TRUSTED_PUBLISHERS") {
            None => Vec::new(),
            Some(raw) => {
                let mut publishers: Vec<String> = Vec::new();
                for entry in raw.split(',').map(str::trim).filter(|e| !e.is_empty()) {
                    let publisher = scarab_plugin::trusted_publisher(entry).ok_or_else(|| {
                        invalid(format!(
                            "SCARAB_PLUGIN_TRUSTED_PUBLISHERS: `{entry}` is not an image \
                             repository `registry/namespace/name` (or `registry/name`) with no tag, digest or \
                             glob"
                        ))
                    })?;
                    if !publishers.contains(&publisher) {
                        publishers.push(publisher);
                    }
                }
                publishers
            }
        };
        let frame_origin = match set("SCARAB_PLUGIN_FRAME_ORIGIN") {
            None => None,
            Some(raw) => Some(bare_origin(&raw).ok_or_else(|| {
                invalid(
                    "SCARAB_PLUGIN_FRAME_ORIGIN must be an origin, `http(s)://host[:port]` with \
                     no path, query or credentials; the value is not repeated here because it \
                     may hold credentials"
                        .to_string(),
                )
            })?),
        };
        Ok(PluginsConfig {
            enabled,
            broker_addr,
            namespace,
            broker_url,
            broker_peer,
            probe_image: set("SCARAB_PLUGIN_PROBE_IMAGE"),
            placement,
            owner,
            dev_allow_tag,
            dev_tokens,
            trusted_publishers,
            frame_origin,
        })
    }

    /// Off, with every default: what a hand-built [`Config`] (tests) uses.
    pub fn off() -> Self {
        PluginsConfig {
            enabled: false,
            broker_addr: DEFAULT_BROKER_ADDR.into(),
            namespace: DEFAULT_PLUGIN_NAMESPACE.into(),
            broker_url: "http://scarab-broker:8090".into(),
            broker_peer: None,
            probe_image: None,
            placement: scarab_plugin_k8s::PluginPlacement::default(),
            owner: None,
            dev_allow_tag: false,
            dev_tokens: Vec::new(),
            trusted_publishers: Vec::new(),
            frame_origin: None,
        }
    }
}

/// `raw` as an origin (`scheme://host[:port]`, no trailing `/`), if it is
/// an `http` or `https` URL with nothing but an origin: no credentials,
/// path, query or fragment.
fn bare_origin(raw: &str) -> Option<String> {
    let url = reqwest::Url::parse(raw).ok()?;
    let bare = matches!(url.scheme(), "http" | "https")
        && url.host_str().is_some()
        && url.username().is_empty()
        && url.password().is_none()
        && url.path() == "/"
        && url.query().is_none()
        && url.fragment().is_none();
    bare.then(|| url.origin().ascii_serialization())
}

/// Whether the broker's address and the API's would bind the same socket.
/// Compared as socket addresses, not strings: `127.0.0.1:8080` or
/// `[::]:8080` against an API on `0.0.0.0:8080` is the same port on an
/// overlapping address — a wildcard covers every address of its port. An
/// API address that is not `ip:port` falls back to a string compare.
pub(super) fn listeners_clash(broker_addr: &str, api_addr: &str) -> bool {
    use std::net::SocketAddr;
    match (
        broker_addr.parse::<SocketAddr>(),
        api_addr.parse::<SocketAddr>(),
    ) {
        (Ok(b), Ok(a)) => {
            b.port() == a.port()
                && (b.ip() == a.ip() || b.ip().is_unspecified() || a.ip().is_unspecified())
        }
        _ => broker_addr == api_addr,
    }
}
