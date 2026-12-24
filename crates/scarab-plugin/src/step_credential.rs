//! The `step_credential` extension point (ADR-0090): a Plugin that serves
//! `certificate` cloud identities.
//!
//! For each Step that holds such an identity, core asks the Plugin for a
//! credential (`POST /step-credential` on its endpoint port) with a
//! single-use **exchange token**. The Plugin makes a key, has core sign a
//! certificate for it through the broker, sends the cloud the request that
//! exchanges the certificate for the cloud's credential through a
//! **passthrough** PluginConnection, and returns the credential document the
//! Step's SDK reads. The certificate and its key never reach the Step.
//!
//! Core has no cloud-specific code. What it knows of the cloud is what the
//! [`StepCredentialRegistration`] declares and an org admin approved:
//!
//! - the identity **settings** the Plugin needs, each with a pattern its
//!   value must match ([`StepCredentialRegistration::check_identity_settings`]);
//! - the **exchange rules**: every request the Plugin may send on its
//!   passthrough connection, with its method, path, and every header and
//!   JSON body field, each bound to one identity setting, the certificate
//!   core issued for this exchange or a constant, and a header also to a
//!   pattern ([`match_exchange_request`]). The destination host alone does
//!   not pin the cloud account, so the bindings are what stop a Plugin
//!   sending a credential to another account;
//! - optionally the **host template** those requests go to, with one label
//!   an identity setting fills in ([`ExchangeDeclaration::host`]);
//! - the **environment variables** the Step gets, each bound to an identity
//!   setting or a value core supplies ([`EnvBinding`]). The Plugin never
//!   chooses a value, and a name that would let it run code in, or redirect,
//!   the Step is refused ([`step_env_name_refusal`]).
//!
//! Core checks names and values only; it does not know what they mean.

use std::collections::{BTreeMap, BTreeSet};

use serde::de::{MapAccess, Visitor};
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{Map, Value};

use crate::{ConnectionSlot, PluginError};

mod host;

use host::host_label_refusal;
pub use host::ExchangeDestinationRefusal;

/// The most settings a registration may declare.
pub const MAX_STEP_CREDENTIAL_SETTINGS: usize = 16;
/// The longest setting name, body field name and header name, in
/// characters.
pub const MAX_STEP_CREDENTIAL_NAME_CHARS: usize = 64;
/// The longest pattern, in characters.
pub const MAX_STEP_CREDENTIAL_PATTERN_CHARS: usize = 512;
/// The longest identity setting value, in characters.
pub const MAX_STEP_CREDENTIAL_SETTING_VALUE_CHARS: usize = 2048;
/// The most exchange requests a registration may declare.
pub const MAX_EXCHANGE_REQUESTS: usize = 4;
/// The most headers, and the most body fields, one exchange request may
/// declare.
pub const MAX_EXCHANGE_HEADERS: usize = 16;
/// The most response headers an exchange rule may ask the broker to pass
/// back.
pub const MAX_EXCHANGE_RESPONSE_HEADERS: usize = 8;
pub const MAX_EXCHANGE_BODY_FIELDS: usize = 16;
/// The longest exchange request path and constant, in characters.
pub const MAX_EXCHANGE_PATH_CHARS: usize = 256;
pub const MAX_EXCHANGE_CONSTANT_CHARS: usize = 512;
/// The largest exchange request body the broker reads, in bytes.
pub const MAX_EXCHANGE_BODY_BYTES: usize = 64 * 1024;
/// The most environment variables a registration may bind.
pub const MAX_STEP_CREDENTIAL_ENV: usize = 16;

/// The compiled size a pattern may take, so an approved manifest cannot
/// make core build a huge automaton.
const PATTERN_SIZE_LIMIT: usize = 1 << 20;

/// Where core asks a Plugin for a Step's credential: `POST
/// /step-credential` on [`crate::PLUGIN_ENDPOINT_PORT`], with a
/// [`StepCredentialRequest`]; the Plugin answers a
/// [`StepCredentialAnswer`].
pub const STEP_CREDENTIAL_PATH: &str = "step-credential";

/// The header a Plugin sends its broker token in on an exchange request,
/// whose `Authorization` header is the cloud's.
pub const PLUGIN_BROKER_TOKEN_HEADER: &str = "x-scarab-broker-token";

/// The header a Plugin sends the exchange token in on an exchange request.
pub const PLUGIN_EXCHANGE_TOKEN_HEADER: &str = "x-scarab-exchange-token";

/// Headers that describe one HTTP hop, not the request: neither matched
/// nor forwarded as sent (the broker's client sets `host` and
/// `content-length` for the destination). A rule may not declare them.
pub const EXCHANGE_TRANSPORT_HEADERS: [&str; 9] = [
    "host",
    "content-length",
    "connection",
    "keep-alive",
    "transfer-encoding",
    "te",
    "trailer",
    "upgrade",
    "proxy-connection",
];

/// Response headers a rule may not ask for, besides
/// [`EXCHANGE_TRANSPORT_HEADERS`]: they set a cookie, send the caller
/// elsewhere, carry a challenge or a credential, or tell an HTTP client
/// where to connect or how to decode a body.
const REFUSED_RESPONSE_HEADERS: [&str; 12] = [
    "set-cookie",
    "set-cookie2",
    "location",
    "refresh",
    "www-authenticate",
    "proxy-authenticate",
    "authorization",
    "proxy-authorization",
    "authentication-info",
    "proxy-authentication-info",
    "alt-svc",
    "content-encoding",
];

/// Words a response header's name may not hold, anywhere in it: `x-api-key`,
/// `x-apikey` and a gateway's renamed `authorization` are all refused, and so
/// is a rare harmless name such as `x-author`. A declared header is for the
/// name of an error. A credential belongs in the JSON body, whose strings
/// core records, so that a Plugin cannot hand a Step another identity's.
const CREDENTIAL_HEADER_WORDS: [&str; 11] = [
    "token",
    "secret",
    "credential",
    "cookie",
    "password",
    "session",
    "auth",
    "key",
    "jwt",
    "bearer",
    "signature",
];

/// What a `step_credential` registration declares (ADR-0090). See the
/// module docs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StepCredentialRegistration {
    /// The settings an identity this Plugin serves holds, by name. An
    /// identity's settings are checked against them when it is defined or
    /// changed: an unknown key is refused, a missing required one too, and
    /// every value is a string its pattern matches.
    #[serde(default)]
    pub settings: BTreeMap<String, SettingRule>,
    pub exchange: ExchangeDeclaration,
    /// The Step container's environment variables, by name.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub env: BTreeMap<String, EnvBinding>,
}

/// One identity setting the Plugin needs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SettingRule {
    /// A regular expression the whole value must match (core anchors it).
    pub pattern: String,
    /// An identity may leave it out.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub optional: bool,
}

/// The passthrough connection an exchange uses and every request it may
/// send there.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExchangeDeclaration {
    /// A connection slot of the manifest whose auth scheme is `none`.
    pub connection: String,
    /// The **host template** the requests go to, over https:
    /// `sessions.{region}.example.com`, whose `{region}` is the identity's
    /// setting of that name, checked to be one DNS label
    /// ([`StepCredentialRegistration::exchange_base_url`]). An org admin
    /// binds the connection to it, or to a fixed host instead. `None`: to a
    /// fixed host only. Left out of the JSON when absent, so the hash of a
    /// manifest approved before it existed is unchanged.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host: Option<String>,
    /// The requests, by name: an **exchange rule** each.
    pub requests: BTreeMap<String, ExchangeRequestRule>,
}

/// An exchange rule: one request the Plugin may send on its passthrough
/// connection during an exchange. It has exactly the declared headers
/// (besides [`EXCHANGE_TRANSPORT_HEADERS`]) and, when `body` is declared, a
/// JSON object body with exactly the declared fields; no query.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExchangeRequestRule {
    /// `POST`, `PUT` or `GET`.
    pub method: String,
    /// The path under the connection's base URL, exactly: no pattern, no
    /// query.
    pub path: String,
    /// Each header, by lowercase name.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub headers: BTreeMap<String, ValueBinding>,
    /// Each top-level field of the JSON object body. Empty: no body.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub body: BTreeMap<String, ValueBinding>,
    /// Response headers the broker passes back to the Plugin, by lowercase
    /// name, besides the ones it always passes: where a cloud names its
    /// error. Left out of the JSON when empty, so the hash of a manifest
    /// approved before it existed is unchanged.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub response_headers: Vec<String>,
    /// The one of `response_headers` that holds the cloud's name for an
    /// error (`AccessDenied`). When the cloud refuses the request, the Run
    /// page shows it beside the status. Left out of the JSON when absent, as
    /// `response_headers` is.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_type_header: Option<String>,
}

/// What one header or body field of an exchange request must hold.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ValueBinding {
    /// The identity's setting of that name, as a string.
    Setting(String),
    /// The certificate core issued for this exchange: base64 (standard
    /// alphabet, padded) of its DER.
    IssuedCertificate,
    /// This value. A header's is a string; a body field's is a string,
    /// number or boolean.
    Constant(Value),
    /// A string the pattern matches whole (core anchors it), for a value
    /// that cannot be known in advance: a signature, a date. A header's
    /// only: the Plugin chooses the value, so a body field, which carries
    /// what the cloud acts on, is never one. A pattern that admits any
    /// value is refused.
    Pattern(String),
}

/// What one environment variable of the Step container holds. Never a
/// value the Plugin chooses.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EnvBinding {
    /// The identity's setting of that name.
    Setting(String),
    /// The credential server's address for this identity:
    /// [`scarab_pipeline::cloud_identity_credential_server_url`].
    CredentialServerUrl,
    /// The file the credential server's token is in:
    /// [`scarab_pipeline::CLOUD_IDENTITY_SERVER_TOKEN_FILE`].
    CredentialServerTokenFile,
}

/// What core sends a Plugin at `POST /step-credential`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StepCredentialRequest {
    /// The single-use token the Plugin presents on its sign and exchange
    /// requests. Valid for about a minute.
    pub exchange_token: String,
    pub identity: StepCredentialIdentity,
    /// The identity's settings, as checked against the registration.
    pub settings: Map<String, Value>,
    /// The host (`host` or `host:port`) the broker sends this exchange's
    /// requests to, for a signature that covers it. Sent only when the
    /// manifest declares `exchange.host`, whether the connection is bound to
    /// the template or to a fixed host: a Plugin built before the field
    /// existed refuses a request that carries it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub destination: Option<String>,
}

/// The identity a [`StepCredentialRequest`] is for.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StepCredentialIdentity {
    pub id: String,
    pub name: String,
}

/// What a Plugin answers core's `POST /step-credential`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StepCredentialAnswer {
    /// The document the Step's SDK reads, base64 (standard alphabet).
    pub credential_document: String,
    /// When the credential in it expires, unix seconds.
    pub expires_at: i64,
}

/// What a Plugin answers core's `POST /step-credential`, with any status but
/// 200, when it has no credential to give. Other fields are ignored.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StepCredentialRefusal {
    /// Why, for a person: what the cloud answered, say. Core cuts and cleans
    /// it, and drops it when the cloud answered any request of the exchange
    /// with success.
    pub error: String,
    /// Which of the reasons core knows this is. A value core does not know,
    /// from a Plugin newer than it, reads as none, and so does a Plugin that
    /// sends none; `error` is read either way.
    #[serde(
        default,
        deserialize_with = "known_reason",
        skip_serializing_if = "Option::is_none"
    )]
    pub reason: Option<StepCredentialRefusalReason>,
}

/// Why the cloud gave no credential, as far as a Plugin can tell from the
/// cloud's answer. Everyone who can view the Run may read core's sentence for
/// it, so a Plugin picks a reason and never words one.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StepCredentialRefusalReason {
    /// The cloud did not let the identity take its role: the role does not
    /// exist, or its trust rule does not admit the identity.
    RoleRefused,
    /// The access profile the settings name does not exist.
    ProfileNotFound,
    /// What the settings name as the cloud's record of Scarab's CA does not
    /// exist (AWS: a trust anchor).
    CaRegistrationNotFound,
}

fn known_reason<'de, D: serde::Deserializer<'de>>(
    value: D,
) -> Result<Option<StepCredentialRefusalReason>, D::Error> {
    Ok(serde_json::from_value(Value::deserialize(value)?).ok())
}

/// Why a registration does not admit an identity's settings.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SettingsRefusal {
    reason: String,
    /// The pattern it is about, or the regular expression error that quotes
    /// it.
    pattern: Option<String>,
}

impl SettingsRefusal {
    /// The refusal without the pattern: it names settings, requests and
    /// headers, whose names a manifest may write in a few characters only. A
    /// pattern is any text the Plugin's author wrote, so what everyone who
    /// can view a Run reads leaves it out.
    pub fn reason(&self) -> &str {
        &self.reason
    }
}

/// A refusal with no pattern to show.
impl From<String> for SettingsRefusal {
    fn from(reason: String) -> Self {
        Self {
            reason,
            pattern: None,
        }
    }
}

/// The whole refusal, pattern included: for whoever defines the identity.
impl std::fmt::Display for SettingsRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.reason)?;
        match &self.pattern {
            Some(pattern) => write!(f, ": {pattern}"),
            None => Ok(()),
        }
    }
}

/// Why core refuses a name for a Step container's environment variable that
/// a Plugin binds, or `None` when it may bind it.
///
/// A bound value is a core constant or an identity setting an org admin
/// typed, never one the Plugin chooses. The name still decides what the
/// value does, and the Step that gets it holds the Run's secrets: a name
/// that redirects a tool's code, trust or network can turn an admin-typed
/// value into code that runs in the Step or a server that sees its traffic.
/// So core refuses:
///
/// - **code** a loader, interpreter, package manager or build tool runs or
///   loads: `LD_*`, `DYLD_*`, `GLIBC_TUNABLES`, `GCONV_PATH`, `NODE_*`,
///   `NPM_CONFIG_*`, `YARN_*`, `PIP_*`, `UV_*`, `PYTHON*`, `PERL*`,
///   `RUBYOPT`, `RUBYLIB`, `GEM_*`, `BUNDLE_*`, `CLASSPATH`, the JVM's
///   option variables, `*_OPTS`, `*_OPTIONS`, Go's (`GO` and no `_`, such as
///   `GOFLAGS` and `GOPROXY`, and `CGO_*`), `RUST*`, `CARGO_*`, `GIT_*`,
///   `DOCKER_*`, `HELM_*`, `CLOUDSDK_*`, `TF_CLI_*`, `TF_PLUGIN_*` and
///   `*_ASKPASS`; runtime start-up hooks: `DOTNET_*` (such as
///   `DOTNET_STARTUP_HOOKS`), `CORECLR_*`, `PHPRC`, `PHP_INI_SCAN_DIR`,
///   `LUA_*` and `ERL_*`; and the programs a tool starts to page, edit or
///   open a link: `PAGER`, `MANPAGER`, `*_PAGER` (such as `AWS_PAGER`), `EDITOR`,
///   `*_EDITOR`, `VISUAL`, `BROWSER` and `LESS*` (such as `LESSOPEN`);
/// - **shell** start-up hooks and search paths: `BASH_ENV`, `ENV`, `PS4`,
///   `PROMPT_COMMAND`, `SHELLOPTS`, `BASHOPTS`, `IFS`, `SHELL`, `CDPATH`,
///   `PATH`, `HOME`, `TMPDIR`, `ZDOTDIR`, `INPUTRC` and `XDG_*`;
/// - **configuration files** a tool reads: `KUBECONFIG`, `*_CONFIG`,
///   `*_CONFIG_FILE`, `*_CONFIG_DIR`, `CURL_*` and `WGETRC`;
/// - **TLS trust**: `*_CA_BUNDLE`, `*_CACERT`, `*_CA_CERT`, `*_CAPATH`,
///   `*_CAFILE`, `SSL_CERT_*`, `OPENSSL_*`, `SSLKEYLOGFILE`, `*_SKIP_VERIFY`,
///   names with `INSECURE` and names with a `TLS` part;
/// - **where traffic goes**: `*_PROXY`, names with an `ENDPOINT` part (such
///   as `AWS_ENDPOINT_URL` and `AWS_EC2_METADATA_SERVICE_ENDPOINT`),
///   `HOSTALIASES`, `LOCALDOMAIN`, `RES_OPTIONS`, the servers and sockets
///   a client connects to: `*_ADDR` (such as `VAULT_ADDR`), `*_HOST`,
///   `KUBERNETES_*` (such as `KUBERNETES_SERVICE_HOST`), libpq's (`PG` and
///   no `_`, such as `PGHOST` and `PGSERVICEFILE`), `MYSQL_*` and `SSH_*`
///   (such as `SSH_AUTH_SOCK`). `*_HOST` refuses `AZURE_AUTHORITY_HOST`
///   too: it chooses where a token is fetched from.
///
/// `SCARAB_*` and every other name Scarab sets itself
/// ([`scarab_pipeline::scarab_sets_env`]) are Scarab's. Names are compared
/// ignoring ASCII case, since some programs read either.
pub fn step_env_name_refusal(name: &str) -> Option<&'static str> {
    if !scarab_pipeline::is_env_var_name(name) {
        return Some("not an environment variable name (`[A-Za-z_][A-Za-z0-9_]*`)");
    }
    if scarab_pipeline::scarab_sets_env(name) {
        return Some("Scarab sets it");
    }
    let upper = name.to_ascii_uppercase();
    let n = upper.as_str();
    let parts = || n.split('_').filter(|p| !p.is_empty());
    let code = [
        "GLIBC_TUNABLES",
        "GCONV_PATH",
        "RUBYOPT",
        "RUBYLIB",
        "CLASSPATH",
        "JAVA_TOOL_OPTIONS",
        "_JAVA_OPTIONS",
        "JDK_JAVA_OPTIONS",
        "PHPRC",
        "PHP_INI_SCAN_DIR",
        "PAGER",
        "MANPAGER",
        "EDITOR",
        "VISUAL",
        "BROWSER",
    ]
    .contains(&n)
        || [
            "LD_",
            "DYLD_",
            "NODE_",
            "NPM_CONFIG_",
            "YARN_",
            "PIP_",
            "UV_",
            "PYTHON",
            "PERL",
            "GEM_",
            "BUNDLE_",
            "CGO_",
            "RUST",
            "CARGO_",
            "GIT_",
            "DOCKER_",
            "HELM_",
            "CLOUDSDK_",
            "TF_CLI_",
            "TF_PLUGIN_",
            "SCARAB_",
            "DOTNET_",
            "CORECLR_",
            "LUA_",
            "ERL_",
            "LESS",
        ]
        .iter()
        .any(|p| n.starts_with(p))
        || ["_OPTS", "_OPTIONS", "_ASKPASS", "_PAGER", "_EDITOR"]
            .iter()
            .any(|s| n.ends_with(s))
        || (n.starts_with("GO") && !n.contains('_'));
    if code {
        return Some("it changes what code a loader, interpreter or tool runs");
    }
    let shell = [
        "BASH_ENV",
        "ENV",
        "PS4",
        "PROMPT_COMMAND",
        "SHELLOPTS",
        "BASHOPTS",
        "IFS",
        "SHELL",
        "CDPATH",
        "PATH",
        "HOME",
        "TMPDIR",
        "ZDOTDIR",
        "INPUTRC",
    ]
    .contains(&n)
        || n.starts_with("XDG_");
    if shell {
        return Some("a shell start-up hook or search path");
    }
    let config = ["KUBECONFIG", "WGETRC"].contains(&n)
        || n.starts_with("CURL_")
        || ["_CONFIG", "_CONFIG_FILE", "_CONFIG_DIR"]
            .iter()
            .any(|s| n.ends_with(s));
    if config {
        return Some("it names a configuration file a tool reads");
    }
    let trust = ["SSLKEYLOGFILE", "REQUESTS_CA_BUNDLE"].contains(&n)
        || ["SSL_CERT_", "OPENSSL_"].iter().any(|p| n.starts_with(p))
        || [
            "_CA_BUNDLE",
            "_CACERT",
            "_CA_CERT",
            "_CAPATH",
            "_CAFILE",
            "_SKIP_VERIFY",
        ]
        .iter()
        .any(|s| n.ends_with(s))
        || n.contains("INSECURE")
        || parts().any(|p| p == "TLS");
    if trust {
        return Some("it changes which servers a tool trusts");
    }
    let network = ["HOSTALIASES", "LOCALDOMAIN", "RES_OPTIONS"].contains(&n)
        || ["_PROXY", "_ADDR", "_HOST"].iter().any(|s| n.ends_with(s))
        || ["KUBERNETES_", "MYSQL_", "SSH_"]
            .iter()
            .any(|p| n.starts_with(p))
        || (n.starts_with("PG") && !n.contains('_'))
        || parts().any(|p| p.starts_with("ENDPOINT"));
    if network {
        return Some("it changes where a tool sends its traffic");
    }
    None
}

impl StepCredentialRegistration {
    /// Check every rule the types do not already guarantee, against the
    /// manifest's connection slots.
    pub(crate) fn validate(&self, connections: &[ConnectionSlot]) -> Result<(), PluginError> {
        let invalid = |m: String| Err(PluginError::InvalidManifest(m));
        if self.settings.len() > MAX_STEP_CREDENTIAL_SETTINGS {
            return invalid(format!(
                "step_credential: at most {MAX_STEP_CREDENTIAL_SETTINGS} settings"
            ));
        }
        for (name, rule) in &self.settings {
            if !is_setting_name(name) {
                return invalid(format!(
                    "step_credential: setting `{}` must be 1-{MAX_STEP_CREDENTIAL_NAME_CHARS} of \
                     `a-z`, `0-9`, `_`, starting with a letter",
                    name.escape_debug()
                ));
            }
            compile_pattern(&rule.pattern).map_err(|e| {
                PluginError::InvalidManifest(format!("step_credential: setting `{name}`: {e}"))
            })?;
        }
        let Some(slot) = connections
            .iter()
            .find(|s| s.name == self.exchange.connection)
        else {
            return invalid(format!(
                "step_credential: the exchange names connection slot `{}`, which the manifest \
                 does not declare",
                self.exchange.connection.escape_debug()
            ));
        };
        if !slot.is_passthrough() {
            return invalid(format!(
                "step_credential: the exchange's connection slot `{}` must be a passthrough slot \
                 (`auth_schemes: [none]`)",
                slot.name
            ));
        }
        if let Some(other) = connections
            .iter()
            .find(|s| s.is_passthrough() && s.name != slot.name)
        {
            return invalid(format!(
                "connection slot `{}` is a passthrough slot that no exchange uses",
                other.name
            ));
        }
        self.validate_host()?;
        if self.exchange.requests.is_empty() || self.exchange.requests.len() > MAX_EXCHANGE_REQUESTS
        {
            return invalid(format!(
                "step_credential: the exchange declares 1-{MAX_EXCHANGE_REQUESTS} requests"
            ));
        }
        let mut shapes = BTreeSet::new();
        for (name, rule) in &self.exchange.requests {
            if !is_setting_name(name) {
                return invalid(format!(
                    "step_credential: exchange request `{}` must be 1-\
                     {MAX_STEP_CREDENTIAL_NAME_CHARS} of `a-z`, `0-9`, `_`, starting with a letter",
                    name.escape_debug()
                ));
            }
            rule.validate(name, &self.settings)?;
            // The first rule whose method and path match decides; two with
            // the same would leave one unusable.
            if !shapes.insert((rule.method.as_str(), rule.path.as_str())) {
                return invalid(format!(
                    "step_credential: exchange request `{name}` has the method and path of \
                     another"
                ));
            }
        }
        if self.env.len() > MAX_STEP_CREDENTIAL_ENV {
            return invalid(format!(
                "step_credential: at most {MAX_STEP_CREDENTIAL_ENV} environment variables"
            ));
        }
        for (name, binding) in &self.env {
            if let Some(why) = step_env_name_refusal(name) {
                return invalid(format!(
                    "step_credential: environment variable `{}` may not be bound: {why}",
                    name.escape_debug()
                ));
            }
            if let EnvBinding::Setting(setting) = binding {
                if !self.settings.contains_key(setting) {
                    return invalid(format!(
                        "step_credential: environment variable `{name}` names setting \
                         `{setting}`, which is not declared"
                    ));
                }
            }
        }
        Ok(())
    }

    /// Check a `certificate` identity's `settings` against the declared
    /// ones: every key declared, every required one present, every value a
    /// string of at most [`MAX_STEP_CREDENTIAL_SETTING_VALUE_CHARS`] that
    /// its pattern matches, and the one the host template names one DNS
    /// label. The message names the key, never the value.
    ///
    /// A manifest approved by an older server may hold a pattern core
    /// refuses now. One of a setting the identity holds, or of any exchange
    /// header, is an error here too, so the identity is withheld with that
    /// reason instead of failing in the exchange.
    pub fn check_identity_settings(
        &self,
        settings: &Map<String, Value>,
    ) -> Result<(), SettingsRefusal> {
        for (request, rule) in &self.exchange.requests {
            for (header, binding) in &rule.headers {
                if let ValueBinding::Pattern(p) = binding {
                    compile_pattern(p).map_err(|e| SettingsRefusal {
                        reason: format!(
                            "exchange request `{request}` header `{header}` has a pattern core \
                             cannot use"
                        ),
                        pattern: Some(e),
                    })?;
                }
            }
        }
        for key in settings.keys() {
            if !self.settings.contains_key(key) {
                let known: Vec<&str> = self.settings.keys().map(String::as_str).collect();
                return Err(format!(
                    "setting `{}` is not one the plugin declares ({})",
                    key.escape_debug(),
                    if known.is_empty() {
                        "it declares none".to_string()
                    } else {
                        known.join(", ")
                    }
                )
                .into());
            }
        }
        let host_setting = self.exchange.host_setting();
        for (name, rule) in &self.settings {
            let Some(value) = settings.get(name) else {
                if rule.optional {
                    continue;
                }
                return Err(format!("setting `{name}` is required").into());
            };
            let value = rule.check(name, value)?;
            if host_setting == Some(name) {
                if let Some(why) = host_label_refusal(value) {
                    return Err(format!("setting `{name}` {why}").into());
                }
            }
        }
        Ok(())
    }

    /// Whether a Step reads the credential document through the credential
    /// server: a variable is bound to its address. Core then runs the
    /// server in the Step's Pod.
    pub fn reads_through_credential_server(&self) -> bool {
        self.env
            .values()
            .any(|b| matches!(b, EnvBinding::CredentialServerUrl))
    }

    /// The Step container's environment for identity `identity_name` with
    /// `settings`: each declared variable with its value, by name. A
    /// variable bound to an optional setting the identity leaves out is not
    /// set.
    pub fn resolve_env(
        &self,
        identity_name: &str,
        settings: &Map<String, Value>,
    ) -> Result<Vec<(String, String)>, String> {
        let mut out = Vec::with_capacity(self.env.len());
        for (name, binding) in &self.env {
            let value = match binding {
                EnvBinding::CredentialServerUrl => {
                    scarab_pipeline::cloud_identity_credential_server_url(identity_name)
                }
                EnvBinding::CredentialServerTokenFile => {
                    scarab_pipeline::CLOUD_IDENTITY_SERVER_TOKEN_FILE.to_string()
                }
                EnvBinding::Setting(setting) => match settings.get(setting) {
                    Some(Value::String(v)) => v.clone(),
                    None if self.settings.get(setting).is_some_and(|r| r.optional) => continue,
                    _ => {
                        return Err(format!(
                            "environment variable `{name}` is bound to setting `{setting}`, \
                             which the identity does not hold as a string"
                        ))
                    }
                },
            };
            out.push((name.clone(), value));
        }
        Ok(out)
    }

    /// The values the Plugin chooses, one line each: every header bound to
    /// a pattern, as `exchange <request>: header <name>`. The approval
    /// screen flags them, since core checks only that each matches.
    pub fn plugin_chosen_values(&self) -> Vec<String> {
        self.exchange
            .requests
            .iter()
            .flat_map(|(name, rule)| {
                rule.headers
                    .iter()
                    .filter(|(_, b)| matches!(b, ValueBinding::Pattern(_)))
                    .map(move |(header, _)| format!("exchange {name}: header {header}"))
            })
            .collect()
    }

    /// The registration as the approval screen shows it, one line per
    /// setting, host template, exchange request and environment variable. Two
    /// registrations with the same lines are the same approval.
    pub fn describe(&self) -> Vec<String> {
        let quoted = |s: &str| serde_json::to_string(s).unwrap_or_default();
        let mut lines = Vec::new();
        for (name, rule) in &self.settings {
            let optional = if rule.optional { " (optional)" } else { "" };
            lines.push(format!(
                "setting {name}{optional} matches {}",
                quoted(&rule.pattern)
            ));
        }
        if let (Some(url), Some(setting)) = (
            self.exchange.base_url_template(),
            self.exchange.host_setting(),
        ) {
            lines.push(format!(
                "exchange host = {url}, {{{setting}}} = setting {setting} (one DNS label)"
            ));
        }
        for (name, rule) in &self.exchange.requests {
            let mut line = format!(
                "exchange {name}: {} {} on connection {}",
                rule.method, rule.path, self.exchange.connection
            );
            for (header, binding) in &rule.headers {
                line.push_str(&format!("; header {header} = {}", binding.describe()));
            }
            for (field, binding) in &rule.body {
                line.push_str(&format!(
                    "; body {} = {}",
                    quoted(field),
                    binding.describe()
                ));
            }
            for header in &rule.response_headers {
                line.push_str(&format!("; returns header {header}"));
            }
            if let Some(header) = &rule.error_type_header {
                line.push_str(&format!(
                    "; the Run page shows the error type in header {header}"
                ));
            }
            lines.push(line);
        }
        for (name, binding) in &self.env {
            let what = match binding {
                EnvBinding::Setting(s) => format!("setting {s}"),
                EnvBinding::CredentialServerUrl => "the credential server's address".to_string(),
                EnvBinding::CredentialServerTokenFile => {
                    "the credential server's token file".to_string()
                }
            };
            lines.push(format!("env {name} = {what}"));
        }
        lines
    }
}

impl ValueBinding {
    /// As an approval line shows it.
    fn describe(&self) -> String {
        match self {
            ValueBinding::Setting(s) => format!("setting {s}"),
            ValueBinding::IssuedCertificate => "the issued certificate".to_string(),
            ValueBinding::Constant(v) => v.to_string(),
            ValueBinding::Pattern(p) => {
                format!("pattern {}", serde_json::to_string(p).unwrap_or_default())
            }
        }
    }

    fn validate(
        &self,
        at: &str,
        in_header: bool,
        settings: &BTreeMap<String, SettingRule>,
    ) -> Result<(), PluginError> {
        let invalid = |m: String| Err(PluginError::InvalidManifest(m));
        match self {
            ValueBinding::Setting(s) if !settings.contains_key(s) => {
                invalid(format!("{at}: names setting `{s}`, which is not declared"))
            }
            ValueBinding::Setting(_) | ValueBinding::IssuedCertificate => Ok(()),
            ValueBinding::Constant(v) => {
                let text = match v {
                    Value::String(s) => s.clone(),
                    Value::Number(n) if !in_header => n.to_string(),
                    Value::Bool(b) if !in_header => b.to_string(),
                    _ => {
                        return invalid(format!(
                            "{at}: a constant is {}",
                            if in_header {
                                "a string in a header"
                            } else {
                                "a string, number or boolean"
                            }
                        ))
                    }
                };
                if text.chars().count() > MAX_EXCHANGE_CONSTANT_CHARS
                    || text.chars().any(char::is_control)
                {
                    return invalid(format!(
                        "{at}: a constant is one line of at most {MAX_EXCHANGE_CONSTANT_CHARS} \
                         characters"
                    ));
                }
                Ok(())
            }
            ValueBinding::Pattern(_) if !in_header => invalid(format!(
                "{at}: a body field is bound to a setting, the issued certificate or a \
                 constant; a pattern binds a header only"
            )),
            ValueBinding::Pattern(p) => {
                exchange_pattern_refusal(p).map_or(Ok(()), |e| invalid(format!("{at}: {e}")))
            }
        }
    }

    /// Does `value` hold what the binding says, with `bindings` resolved?
    fn admits(&self, value: &Value, bindings: &ExchangeBindings<'_>) -> Result<(), String> {
        match self {
            ValueBinding::Setting(s) => match (bindings.settings.get(s), value) {
                (Some(Value::String(want)), Value::String(got)) if want == got => Ok(()),
                (Some(_), _) => Err(format!("does not hold the identity's setting `{s}`")),
                (None, _) => Err(format!(
                    "is bound to setting `{s}`, which the identity leaves out"
                )),
            },
            ValueBinding::IssuedCertificate => match (bindings.issued_certificate, value) {
                (Some(want), Value::String(got)) if want == got => Ok(()),
                (Some(_), _) => {
                    Err("does not hold the certificate core issued for this exchange".into())
                }
                (None, _) => Err(
                    "is bound to the issued certificate, and none is issued yet; \
                                  sign a CSR first"
                        .into(),
                ),
            },
            ValueBinding::Constant(want) if want == value => Ok(()),
            ValueBinding::Constant(_) => Err("does not hold the declared constant".into()),
            ValueBinding::Pattern(p) => {
                let Value::String(got) = value else {
                    return Err("is not a string, which a pattern needs".into());
                };
                let pattern = compile_pattern(p)?;
                if pattern.is_match(got) {
                    Ok(())
                } else {
                    Err("does not match its pattern".into())
                }
            }
        }
    }
}

impl ExchangeRequestRule {
    fn validate(
        &self,
        name: &str,
        settings: &BTreeMap<String, SettingRule>,
    ) -> Result<(), PluginError> {
        let invalid = |m: String| Err(PluginError::InvalidManifest(m));
        let at = format!("step_credential: exchange request `{name}`");
        if !matches!(self.method.as_str(), "POST" | "PUT" | "GET") {
            return invalid(format!(
                "{at}: method `{}` is not POST, PUT or GET",
                self.method.escape_debug()
            ));
        }
        if !is_exchange_path(&self.path) {
            return invalid(format!(
                "{at}: path `{}` must start with `/`, be at most {MAX_EXCHANGE_PATH_CHARS} \
                 characters of `A-Z`, `a-z`, `0-9`, `-`, `.`, `_`, `~` and `/`, with no empty, \
                 `.` or `..` segment",
                self.path.escape_debug()
            ));
        }
        if self.method == "GET" && !self.body.is_empty() {
            return invalid(format!("{at}: a GET request has no body"));
        }
        if self.headers.len() > MAX_EXCHANGE_HEADERS || self.body.len() > MAX_EXCHANGE_BODY_FIELDS {
            return invalid(format!(
                "{at}: at most {MAX_EXCHANGE_HEADERS} headers and {MAX_EXCHANGE_BODY_FIELDS} body \
                 fields"
            ));
        }
        for (header, binding) in &self.headers {
            if !is_header_name(header) {
                return invalid(format!(
                    "{at}: header `{}` must be 1-{MAX_STEP_CREDENTIAL_NAME_CHARS} of `a-z`, \
                     `0-9` and `-`",
                    header.escape_debug()
                ));
            }
            if EXCHANGE_TRANSPORT_HEADERS.contains(&header.as_str())
                || header.starts_with("x-scarab-")
            {
                return invalid(format!(
                    "{at}: header `{header}` is the broker's to set; a rule may not declare it"
                ));
            }
            binding.validate(&format!("{at} header `{header}`"), true, settings)?;
        }
        for (field, binding) in &self.body {
            if field.is_empty()
                || field.chars().count() > MAX_STEP_CREDENTIAL_NAME_CHARS
                || field.chars().any(char::is_control)
            {
                return invalid(format!(
                    "{at}: body field `{}` must be 1-{MAX_STEP_CREDENTIAL_NAME_CHARS} characters \
                     with no control character",
                    field.escape_debug()
                ));
            }
            binding.validate(&format!("{at} body field `{field}`"), false, settings)?;
        }
        if self.response_headers.len() > MAX_EXCHANGE_RESPONSE_HEADERS {
            return invalid(format!(
                "{at}: at most {MAX_EXCHANGE_RESPONSE_HEADERS} response headers"
            ));
        }
        for (i, header) in self.response_headers.iter().enumerate() {
            if let Some(why) = response_header_refusal(header) {
                return invalid(format!(
                    "{at}: response header `{}` {why}",
                    header.escape_debug()
                ));
            }
            if self.response_headers[..i].contains(header) {
                return invalid(format!(
                    "{at}: response header `{header}` is declared twice"
                ));
            }
        }
        if let Some(header) = &self.error_type_header {
            if !self.response_headers.contains(header) {
                return invalid(format!(
                    "{at}: error_type_header `{}` is not one of its response_headers",
                    header.escape_debug()
                ));
            }
        }
        Ok(())
    }

    /// `POST /sessions`, as the journal names it.
    pub fn label(&self) -> String {
        format!("{} {}", self.method, self.path)
    }
}

/// A header name a rule may declare: 1 to
/// [`MAX_STEP_CREDENTIAL_NAME_CHARS`] of `a-z`, `0-9` and `-`.
fn is_header_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= MAX_STEP_CREDENTIAL_NAME_CHARS
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

/// Why a rule may not ask the broker to pass response header `name` back,
/// `None` when it may.
fn response_header_refusal(name: &str) -> Option<String> {
    if !is_header_name(name) {
        return Some(format!(
            "must be 1-{MAX_STEP_CREDENTIAL_NAME_CHARS} of `a-z`, `0-9` and `-`"
        ));
    }
    if EXCHANGE_TRANSPORT_HEADERS.contains(&name) {
        return Some("describes one HTTP hop; the broker never passes it back".into());
    }
    if name.starts_with("x-scarab-") {
        return Some("is the broker's to set; a rule may not declare it".into());
    }
    if REFUSED_RESPONSE_HEADERS.contains(&name) {
        return Some(
            "sets a cookie, redirects or authenticates, or steers an HTTP client; a rule may not \
             declare it"
                .into(),
        );
    }
    CREDENTIAL_HEADER_WORDS
        .iter()
        .find(|word| name.contains(*word))
        .map(|word| {
            format!(
                "holds the word `{word}`; a response header is for an error's name, and a \
                 credential belongs in the JSON body"
            )
        })
}

/// What an exchange rule's bindings resolve to for one exchange.
#[derive(Debug, Clone, Copy)]
pub struct ExchangeBindings<'a> {
    /// The identity's settings, as the exchange started with them.
    pub settings: &'a Map<String, Value>,
    /// Base64 of the DER of the certificate core issued for this exchange;
    /// `None` until the Plugin's CSR is signed.
    pub issued_certificate: Option<&'a str>,
}

/// An exchange request a rule admits.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExchangeMatch<'a> {
    /// The rule's name.
    pub name: &'a str,
    pub rule: &'a ExchangeRequestRule,
    /// The headers to forward, exactly as sent: every declared one, and
    /// nothing else.
    pub headers: Vec<(String, String)>,
}

/// Why the broker refuses an exchange request. A message names a header or
/// field, never its value.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ExchangeRefusal {
    #[error("no exchange rule admits `{0}`")]
    NoRule(String),
    #[error("an exchange request carries no query")]
    Query,
    #[error("exchange `{rule}`: header `{header}` {why}")]
    Header {
        rule: String,
        header: String,
        why: String,
    },
    #[error("exchange `{rule}`: body {why}")]
    Body { rule: String, why: String },
}

/// Does an exchange rule of `registration` admit `method raw_path` with
/// `headers` (lowercase names, as sent) and `body`, with `bindings`
/// resolved?
///
/// The first rule whose method and path match exactly decides. Then the
/// request must carry no query; every header the rule declares, once,
/// holding what its binding says, and no other header besides
/// [`EXCHANGE_TRANSPORT_HEADERS`], [`PLUGIN_BROKER_TOKEN_HEADER`] and
/// [`PLUGIN_EXCHANGE_TOKEN_HEADER`]; and, when the rule declares a body, a
/// JSON object body with exactly the declared fields, each once, each
/// holding what its binding says (no body otherwise). Because every field
/// is checked and no key may appear twice, the destination reads the same
/// values the broker checked.
pub fn match_exchange_request<'a>(
    registration: &'a StepCredentialRegistration,
    bindings: &ExchangeBindings<'_>,
    method: &str,
    raw_path: &str,
    raw_query: Option<&str>,
    headers: &[(String, String)],
    body: &[u8],
) -> Result<ExchangeMatch<'a>, ExchangeRefusal> {
    let (name, rule) = registration
        .exchange
        .requests
        .iter()
        .find(|(_, r)| r.method == method && r.path == raw_path)
        .ok_or_else(|| {
            let shown: String = raw_path.escape_debug().take(128).collect();
            ExchangeRefusal::NoRule(format!("{method} {shown}"))
        })?;
    if raw_query.is_some() {
        return Err(ExchangeRefusal::Query);
    }
    let header_refusal = |header: &str, why: String| ExchangeRefusal::Header {
        rule: name.clone(),
        header: header.to_string(),
        why,
    };
    let mut forward: Vec<(String, String)> = Vec::new();
    for (header, value) in headers {
        let h = header.as_str();
        if EXCHANGE_TRANSPORT_HEADERS.contains(&h)
            || h == PLUGIN_BROKER_TOKEN_HEADER
            || h == PLUGIN_EXCHANGE_TOKEN_HEADER
        {
            continue;
        }
        let Some(binding) = rule.headers.get(h) else {
            let shown: String = h.escape_debug().take(64).collect();
            return Err(header_refusal(
                &shown,
                "is not one the rule declares".into(),
            ));
        };
        if forward.iter().any(|(n, _)| n == h) {
            return Err(header_refusal(h, "is sent more than once".into()));
        }
        binding
            .admits(&Value::String(value.clone()), bindings)
            .map_err(|why| header_refusal(h, why))?;
        forward.push((header.clone(), value.clone()));
    }
    if let Some(missing) = rule
        .headers
        .keys()
        .find(|h| !forward.iter().any(|(n, _)| n == *h))
    {
        return Err(header_refusal(missing, "is missing".into()));
    }
    let body_refusal = |why: String| ExchangeRefusal::Body {
        rule: name.clone(),
        why,
    };
    if rule.body.is_empty() {
        if !body.is_empty() {
            return Err(body_refusal(
                "is not empty, and the rule declares none".into(),
            ));
        }
    } else {
        if body.len() > MAX_EXCHANGE_BODY_BYTES {
            return Err(body_refusal(format!(
                "is larger than {MAX_EXCHANGE_BODY_BYTES} bytes"
            )));
        }
        let UniqueObject(fields) = serde_json::from_slice(body)
            .map_err(|e| body_refusal(format!("is not a JSON object with each key once: {e}")))?;
        for (field, value) in &fields {
            let shown: String = field.escape_debug().take(64).collect();
            let Some(binding) = rule.body.get(field) else {
                return Err(body_refusal(format!(
                    "field `{shown}` is not one the rule declares"
                )));
            };
            binding
                .admits(value, bindings)
                .map_err(|why| body_refusal(format!("field `{shown}` {why}")))?;
        }
        if let Some(missing) = rule.body.keys().find(|f| !fields.contains_key(*f)) {
            return Err(body_refusal(format!("field `{missing}` is missing")));
        }
    }
    Ok(ExchangeMatch {
        name,
        rule,
        headers: forward,
    })
}

/// A JSON object read with every key at most once: `serde_json`'s own map
/// keeps the last of two, which another reader may not.
struct UniqueObject(BTreeMap<String, Value>);

impl<'de> Deserialize<'de> for UniqueObject {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct Fields;
        impl<'de> Visitor<'de> for Fields {
            type Value = UniqueObject;
            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("a JSON object")
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<UniqueObject, A::Error> {
                let mut out = BTreeMap::new();
                while let Some((key, value)) = map.next_entry::<String, Value>()? {
                    if out.contains_key(&key) {
                        return Err(serde::de::Error::custom(format!(
                            "key `{}` given more than once",
                            key.escape_debug()
                        )));
                    }
                    out.insert(key, value);
                }
                Ok(UniqueObject(out))
            }
        }
        d.deserialize_map(Fields)
    }
}

/// `pattern` anchored (`^(?:…)$`), so it matches only a whole value, and
/// compiled within a size limit.
///
/// The pattern must also compile on its own. Its parentheses then balance,
/// so it cannot close core's group and leave a part of itself without an
/// anchor: `a)|(?:b` would match any value that starts with `a`. Nothing
/// else in a pattern reaches the anchors. A flag it sets (`(?m)`, `(?x)`)
/// ends with core's group; a `(?x)` comment that swallows the `)$`, like a
/// trailing `\`, leaves an expression that does not compile; and `$` without
/// `(?m)` is the end of the value, never before a final newline.
fn compile_pattern(pattern: &str) -> Result<regex::Regex, String> {
    if pattern.is_empty() || pattern.chars().count() > MAX_STEP_CREDENTIAL_PATTERN_CHARS {
        return Err(format!(
            "a pattern is 1-{MAX_STEP_CREDENTIAL_PATTERN_CHARS} characters"
        ));
    }
    let compile = |expression: &str| {
        regex::RegexBuilder::new(expression)
            .size_limit(PATTERN_SIZE_LIMIT)
            .build()
            .map_err(|e| {
                format!("pattern `{pattern}` is not a regular expression core can use: {e}")
            })
    };
    compile(pattern)?;
    compile(&format!("^(?:{pattern})$"))
}

/// Why an exchange header's `pattern` is refused, or `None`: it does not
/// compile ([`compile_pattern`]), or it admits any value, so the binding
/// would pin nothing. A pattern admits any value when it matches the empty
/// string, or a printable ASCII string of 16, 256 or 4096 characters drawn
/// from a fixed pseudo-random sequence: `.*`, `.+`, `^.*$`, `[ -~]{1,300}`
/// and the like. A pattern for a signature or a date matches none of them.
fn exchange_pattern_refusal(pattern: &str) -> Option<String> {
    let compiled = match compile_pattern(pattern) {
        Ok(compiled) => compiled,
        Err(e) => return Some(e),
    };
    // xorshift64, seeded once: the same strings on every server, so a
    // manifest is valid everywhere or nowhere.
    let mut state: u64 = 0x9e37_79b9_7f4a_7c15;
    let mut printable = |len: usize| -> String {
        (0..len)
            .map(|_| {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                char::from(b' ' + (state % 95) as u8)
            })
            .collect()
    };
    let admits_anything = compiled.is_match("")
        || [16, 256, 4096]
            .into_iter()
            .any(|len| compiled.is_match(&printable(len)));
    admits_anything.then(|| {
        format!(
            "pattern `{pattern}` admits any value (it matches an empty or a random string), so \
             it pins nothing; write one that matches only the value's form"
        )
    })
}

fn is_setting_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= MAX_STEP_CREDENTIAL_NAME_CHARS
        && name.starts_with(|c: char| c.is_ascii_lowercase())
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
}

/// An exchange path: absolute, unreserved characters and `/` only, no empty,
/// `.` or `..` segment. Compared byte for byte with the request's raw path,
/// so there is nothing to decode.
fn is_exchange_path(path: &str) -> bool {
    let Some(rest) = path.strip_prefix('/') else {
        return false;
    };
    path.len() <= MAX_EXCHANGE_PATH_CHARS
        && path
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~' | b'/'))
        && (rest.is_empty()
            || rest
                .split('/')
                .all(|s| !s.is_empty() && s != "." && s != ".."))
}

#[cfg(test)]
mod tests;
