//! Login providers (ADR-0049, ADR-0069) and the OAuth authorization server
//! for plugin endpoints (ADR-0086 §7).

pub(super) mod credential_limits;

use scarab_identity::Role;
use scarab_yaml as yaml;
use serde::Deserialize;

use crate::base::config::declared::connections::is_provider_id;
use crate::base::config::error::{env_var_name_shown, yaml_kind, ConfigError};
use crate::base::config::Redacted;

/// The forge-agnostic OAuth/OIDC login provider (ADR-0049): explicit
/// endpoints work identically for GitHub, Forgejo, and any OIDC issuer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OAuthConfig {
    pub client_id: String,
    pub client_secret: String,
    /// The provider's authorization endpoint the browser is redirected to.
    pub authorize_url: String,
    /// The token endpoint the code is exchanged at.
    pub token_url: String,
    /// The userinfo endpoint the access token is presented to; its `sub` (or
    /// `login`/`id`) becomes the Principal subject.
    pub userinfo_url: String,
    /// The OIDC issuer (`iss`) this provider mints `id_token`s as, if it is one
    /// (`SCARAB_OAUTH_ISSUER`). `Some` = **OIDC mode**: a returned `id_token` is
    /// verified against the issuer's JWKS (found via `{issuer}/.well-known/
    /// openid-configuration`) plus `iss`/`aud`/`exp`/`nonce`, and its claims win
    /// over userinfo; an invalid one fails the login. `None` = plain OAuth2
    /// (GitHub/Forgejo token mode): `id_token` is neither expected nor trusted,
    /// userinfo is the identity.
    pub oidc_issuer: Option<String>,
    /// Space-separated scopes for the authorize redirect (may be empty).
    pub scopes: String,
    /// Entries granted `Owner` at login (bootstrap until scoped RBAC, C2);
    /// everyone else authenticates as `Viewer`. An entry matches the Principal
    /// subject **or** a provider-VERIFIED `email` claim — with a real OIDC
    /// issuer `sub` is an opaque per-client id, so subject-only bootstrap would
    /// mean pasting UUIDs before anyone can administer anything.
    pub owners: Vec<String>,
    /// This provider's stable id (ADR-0069): the prefix of the Principal ids it
    /// mints and the key its identities are stored under. Changing it orphans
    /// every identity already pinned, so it is a deliberate, named knob
    /// (`SCARAB_OAUTH_PROVIDER_ID`, default `default`).
    pub provider_id: String,
    /// Mint ids exactly as before ADR-0069 — the bare `sub` → `login` → `id`
    /// string — so an upgraded deployment's bindings, tokens and approver
    /// entries keep resolving. The single-provider `SCARAB_OAUTH_*` variables
    /// set it; at most one provider may.
    pub unqualified_ids: bool,
    /// What the login page's button says.
    pub name: String,
    /// The forge instance this provider's identities ARE accounts on
    /// (ADR-0069 §5): equal to that forge's `ForgeConnection.base_url`
    /// (`https://api.github.com`, or a Forgejo web host), trailing `/` trimmed.
    /// `None` = not a forge (an OIDC IdP); a forge import can then never be
    /// signed into through it.
    pub forge_url: Option<String>,
    /// Whether people sign in with this provider (default `true`). `false`
    /// = **link-only**: a signed-in person can link an account on it, and a
    /// webhook naming that account then names them, but a sign-in through
    /// it is refused and it never mints a Principal or a session.
    pub login: bool,
}

/// One bootstrap owners entry read as an email matcher (the grammar the
/// login providers' owners matcher applies): `<provider>:<email>` matches
/// `<email>` from `<provider>` only; a bare entry matches from any provider.
/// Returns `(provider, address)`.
pub(crate) fn owner_entry_email(entry: &str) -> (Option<&str>, &str) {
    match entry.split_once(':') {
        Some((provider, addr)) => (Some(provider), addr),
        None => (None, entry),
    }
}

/// Whether an owners entry can match by email at all — its address is
/// email-shaped (`a@b`, `<provider>:a@b`). Such an entry that names no
/// Principal is only ever a login-time matcher.
pub(crate) fn is_email_owner_entry(entry: &str) -> bool {
    owner_entry_email(entry).1.contains('@')
}

/// Whether `url` is plain `http` to a host that is not loopback
/// (`localhost`, 127.0.0.0/8, `::1`). A login provider's endpoints carry the
/// client secret, the authorization code and people's access tokens, so they
/// must be `https` unless the host is this machine or the operator opted out
/// with `SCARAB_OAUTH_ALLOW_HTTP`. A value that does not parse as a URL, or
/// has another scheme, is not plain http: no request can be sent to it.
pub(crate) fn is_plain_http_off_loopback(url: &str) -> bool {
    let Ok(url) = reqwest::Url::parse(url) else {
        return false;
    };
    if url.scheme() != "http" {
        return false;
    }
    let Some(host) = url.host_str() else {
        return true;
    };
    let host = host.trim_start_matches('[').trim_end_matches(']');
    if host.eq_ignore_ascii_case("localhost") {
        return false;
    }
    match host.parse::<std::net::IpAddr>() {
        Ok(ip) => !ip.is_loopback(),
        Err(_) => true,
    }
}

/// Whether `url` is an absolute `http` or `https` URL with a host. The
/// authorize URL is sent to the browser as a redirect, where a relative one
/// would resolve against Scarab's own origin, and the others are fetched.
fn is_absolute_http_url(url: &str) -> bool {
    reqwest::Url::parse(url)
        .is_ok_and(|u| matches!(u.scheme(), "http" | "https") && u.host_str().is_some())
}

/// `SCARAB_OAUTH_ALLOW_HTTP`: `1`, `true`, `yes` or `on` accepts plain
/// `http` login endpoints off loopback; unset, empty, `0`, `false`, `no` or
/// `off` refuses them, in any case. That is every spelling the other
/// `SCARAB_*` switches take, so a value written as for another switch works
/// here too. Any other value refuses the boot.
fn allow_plain_http(env: &impl Fn(&str) -> Option<String>) -> Result<bool, ConfigError> {
    match env("SCARAB_OAUTH_ALLOW_HTTP")
        .map(|v| v.trim().to_ascii_lowercase())
        .as_deref()
    {
        None | Some("" | "0" | "false" | "no" | "off") => Ok(false),
        Some("1" | "true" | "yes" | "on") => Ok(true),
        Some(_) => Err(ConfigError::InvalidOAuthProviders(
            "SCARAB_OAUTH_ALLOW_HTTP must be `1`, `true`, `yes` or `on`, or `0`, `false`, \
             `no` or `off`"
                .into(),
        )),
    }
}

/// Check each provider's URLs and return the ids of the providers with a
/// plain `http` URL off loopback, in order. The authorize, token, userinfo
/// and issuer URLs must be absolute http(s) URLs. Without `allow_http` the
/// first plain-http URL off loopback refuses the boot. `forge_url` counts
/// too: the person's access token is sent to it at sign-in. Errors name the
/// provider and the field (`fields` gives each URL's name as the operator
/// wrote it) but never the URL.
fn check_endpoints(
    providers: &[(&OAuthConfig, [&'static str; 5])],
    allow_http: bool,
) -> Result<Vec<String>, ConfigError> {
    let mut out = Vec::new();
    for (p, fields) in providers {
        let endpoints = [
            Some(p.authorize_url.as_str()),
            Some(p.token_url.as_str()),
            Some(p.userinfo_url.as_str()),
            p.oidc_issuer.as_deref(),
        ];
        if let Some((_, field)) = endpoints
            .iter()
            .zip(fields)
            .find(|(url, _)| url.is_some_and(|u| !is_absolute_http_url(u)))
        {
            return Err(ConfigError::OAuthEndpointNotUrl {
                provider: p.provider_id.clone(),
                field,
            });
        }
        let Some(field) = endpoints
            .iter()
            .chain([&p.forge_url.as_deref()])
            .zip(fields)
            .find(|(url, _)| url.is_some_and(is_plain_http_off_loopback))
            .map(|(_, field)| *field)
        else {
            continue;
        };
        if !allow_http {
            return Err(ConfigError::OAuthEndpointNotHttps {
                provider: p.provider_id.clone(),
                field,
            });
        }
        out.push(p.provider_id.clone());
    }
    Ok(out)
}

/// The URL names of the single provider set by `SCARAB_OAUTH_*`.
const LEGACY_ENDPOINT_FIELDS: [&str; 5] = [
    "SCARAB_OAUTH_AUTHORIZE_URL",
    "SCARAB_OAUTH_TOKEN_URL",
    "SCARAB_OAUTH_USERINFO_URL",
    "SCARAB_OAUTH_ISSUER",
    "SCARAB_OAUTH_FORGE_URL",
];
/// The URL names of a `SCARAB_OAUTH_PROVIDERS` entry.
const LISTED_ENDPOINT_FIELDS: [&str; 5] = [
    "authorize_url",
    "token_url",
    "userinfo_url",
    "issuer",
    "forge_url",
];

/// One entry of `SCARAB_OAUTH_PROVIDERS[_FILE]` (ADR-0069 §4), as written.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawOAuthProvider {
    id: String,
    name: Option<String>,
    client_id: String,
    /// The secret inline, or…
    client_secret: Option<String>,
    /// …the name of the env var holding it (how Helm injects a `secretKeyRef`
    /// without the secret ever entering a ConfigMap).
    client_secret_env: Option<String>,
    authorize_url: String,
    token_url: String,
    userinfo_url: String,
    issuer: Option<String>,
    #[serde(default)]
    scopes: String,
    forge_url: Option<String>,
    #[serde(default)]
    unqualified_ids: bool,
    #[serde(default = "sign_in_by_default")]
    login: bool,
}

fn sign_in_by_default() -> bool {
    true
}

/// `RawOAuthProvider` fields that must be present.
const REQUIRED_FIELDS: &[&str] = &[
    "id",
    "client_id",
    "authorize_url",
    "token_url",
    "userinfo_url",
];
/// `RawOAuthProvider` fields that take `true` or `false`; every other field
/// takes a scalar.
const BOOL_FIELDS: &[&str] = &["unqualified_ids", "login"];
/// Every `RawOAuthProvider` field, in the order the docs list them.
const ALL_FIELDS: &[&str] = &[
    "id",
    "name",
    "client_id",
    "client_secret",
    "client_secret_env",
    "authorize_url",
    "token_url",
    "userinfo_url",
    "issuer",
    "scopes",
    "forge_url",
    "unqualified_ids",
    "login",
];

/// Parse the provider list without putting any of its text in an error.
///
/// The list can hold client secrets inline, and a boot error goes to the Pod
/// log. The YAML reader's messages can quote the value they fail on: a list
/// quoted by mistake parses as one string, and a message about it would
/// repeat the whole document, secrets included. So the typed read decides
/// what is accepted, and when it refuses, [`describe_refusal`] says why in
/// terms of entries and fields, never values. YAML is a superset of JSON, so
/// one reader accepts both shapes.
fn parse_providers(raw: &str, source: &str) -> Result<Vec<RawOAuthProvider>, String> {
    yaml::from_str(raw).map_err(|e| format!("{source}: {}", describe_refusal(raw, &e)))
}

/// Why the typed read refused the provider list, naming the line, the entry
/// and the field but no value. The checks here only explain a refusal; they
/// never refuse anything the typed read accepted.
fn describe_refusal(raw: &str, e: &yaml::Error) -> String {
    let at = e
        .location()
        .map(|(line, column)| format!(" (line {line}, column {column})"))
        .unwrap_or_default();
    let doc: serde_json::Value = match yaml::from_str(raw) {
        Ok(doc) => doc,
        Err(_) => return format!("not valid YAML or JSON{at}"),
    };
    let serde_json::Value::Array(entries) = &doc else {
        return format!("want a list of providers, found {}", yaml_kind(&doc));
    };
    for (n, entry) in entries.iter().enumerate() {
        if let Some(why) = describe_entry(entry) {
            return format!("provider {} {why}", n + 1);
        }
    }
    format!("a provider does not match the provider fields{at}")
}

/// What is wrong with one entry, as a phrase that follows "provider <n>", or
/// `None` when nothing here explains the refusal. Fields are checked in
/// name order.
fn describe_entry(entry: &serde_json::Value) -> Option<String> {
    let serde_json::Value::Object(fields) = entry else {
        return Some(format!("is {}, want a mapping of fields", yaml_kind(entry)));
    };
    for (key, value) in fields {
        // An unknown key is not repeated: it could be a value written where
        // a key belongs.
        if !ALL_FIELDS.contains(&key.as_str()) {
            return Some(format!(
                "has a field that is not one of {}",
                ALL_FIELDS.join(", ")
            ));
        }
        // The typed read takes `true` and `false` quoted as well.
        let boolean = match value {
            serde_json::Value::Bool(_) => true,
            serde_json::Value::String(s) => {
                s.eq_ignore_ascii_case("true") || s.eq_ignore_ascii_case("false")
            }
            _ => false,
        };
        if BOOL_FIELDS.contains(&key.as_str()) && !boolean {
            return Some(format!(
                "field `{key}` is {}, want true or false",
                yaml_kind(value)
            ));
        }
        if value.is_array() || value.is_object() {
            return Some(format!(
                "field `{key}` is {}, want a string",
                yaml_kind(value)
            ));
        }
    }
    REQUIRED_FIELDS
        .iter()
        .find(|f| !fields.contains_key(**f))
        .map(|missing| format!("is missing field `{missing}`"))
}

/// Every configured login provider (ADR-0069 §4): the legacy single-provider
/// `SCARAB_OAUTH_*` set (if any) first, then `SCARAB_OAUTH_PROVIDERS` (inline
/// YAML/JSON list, wins) or `SCARAB_OAUTH_PROVIDERS_FILE`. The install-wide
/// `SCARAB_OAUTH_OWNERS` is attached to each. Refuses what would make one
/// typed string mean two people: duplicate ids, two `unqualified_ids`
/// providers, two providers claiming one forge, or a bare-email owner entry
/// that more than one provider could satisfy. Refuses, too, what nobody
/// could sign in under: no provider people sign in with, or an email owner
/// entry only a link-only provider could match, an authorize, token,
/// userinfo or issuer value that is not an absolute http(s) URL, and a plain
/// `http` URL off loopback unless `SCARAB_OAUTH_ALLOW_HTTP` is set.
///
/// Returns the providers and the ids of those the opt-out let through.
pub(super) fn oauth_providers(
    legacy: Option<OAuthConfig>,
    env: &impl Fn(&str) -> Option<String>,
) -> Result<(Vec<OAuthConfig>, Vec<String>), ConfigError> {
    let bad = |m: String| ConfigError::InvalidOAuthProviders(m);
    let mut out: Vec<OAuthConfig> = legacy.into_iter().collect();
    let legacy_count = out.len();

    let raw = match env("SCARAB_OAUTH_PROVIDERS").filter(|v| !v.trim().is_empty()) {
        Some(inline) => Some((inline, "SCARAB_OAUTH_PROVIDERS".to_string())),
        None => match env("SCARAB_OAUTH_PROVIDERS_FILE").filter(|v| !v.is_empty()) {
            Some(path) => Some((
                std::fs::read_to_string(&path).map_err(|e| {
                    bad(format!(
                        "cannot read SCARAB_OAUTH_PROVIDERS_FILE {path}: {e}"
                    ))
                })?,
                format!("SCARAB_OAUTH_PROVIDERS_FILE {path}"),
            )),
            None => None,
        },
    };
    if let Some((raw, source)) = raw {
        let entries = parse_providers(&raw, &source).map_err(bad)?;
        for (n, e) in entries.into_iter().enumerate() {
            // The id is not repeated: a value written in the wrong field
            // could be a secret.
            if !is_provider_id(&e.id) {
                return Err(bad(format!(
                    "{source}: provider {}: `id` must be lowercase letters, digits and `-`, \
                     and not `plugin` (reserved for PluginPrincipals, ADR-0072 §3)",
                    n + 1
                )));
            }
            let client_secret = match (e.client_secret, e.client_secret_env) {
                (Some(s), None) if !s.is_empty() => s,
                (None, Some(var)) => env(&var).filter(|v| !v.is_empty()).ok_or_else(|| {
                    bad(format!(
                        "{source}: provider `{}`: client_secret_env names a variable{} that is unset",
                        e.id,
                        env_var_name_shown(&var)
                    ))
                })?,
                _ => {
                    return Err(bad(format!(
                        "{source}: provider `{}` needs exactly one of client_secret / client_secret_env",
                        e.id
                    )))
                }
            };
            out.push(OAuthConfig {
                name: e.name.unwrap_or_else(|| e.id.clone()),
                provider_id: e.id,
                client_id: e.client_id,
                client_secret,
                authorize_url: e.authorize_url,
                token_url: e.token_url,
                userinfo_url: e.userinfo_url,
                oidc_issuer: e.issuer.filter(|v| !v.is_empty()),
                scopes: e.scopes,
                owners: Vec::new(),
                forge_url: e
                    .forge_url
                    .filter(|v| !v.is_empty())
                    .map(|u| u.trim_end_matches('/').to_string()),
                unqualified_ids: e.unqualified_ids,
                login: e.login,
            });
        }
    }

    let endpoints: Vec<_> = out
        .iter()
        .enumerate()
        .map(|(i, p)| {
            let fields = if i < legacy_count {
                LEGACY_ENDPOINT_FIELDS
            } else {
                LISTED_ENDPOINT_FIELDS
            };
            (p, fields)
        })
        .collect();
    let plain_http = check_endpoints(&endpoints, allow_plain_http(env)?)?;

    for (i, p) in out.iter().enumerate() {
        for q in &out[..i] {
            if q.provider_id == p.provider_id {
                return Err(bad(format!(
                    "provider id `{}` is configured twice",
                    p.provider_id
                )));
            }
            if q.unqualified_ids && p.unqualified_ids {
                return Err(bad(format!(
                    "`{}` and `{}` are both unqualified_ids — two providers minting bare ids \
                     could each produce `alice` for a different person",
                    q.provider_id, p.provider_id
                )));
            }
            if p.forge_url.is_some() && q.forge_url == p.forge_url {
                return Err(bad(format!(
                    "`{}` and `{}` both claim the same forge_url — an imported forge account \
                     must resolve to exactly one provider",
                    q.provider_id, p.provider_id
                )));
            }
        }
    }

    if !out.is_empty() && !out.iter().any(|p| p.login) {
        return Err(bad(format!(
            "every login provider ({}) is `login: false` — nobody could sign in; set \
             `login: true` on the one people sign in with",
            out.iter()
                .map(|p| p.provider_id.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        )));
    }

    let owners: Vec<String> = env("SCARAB_OAUTH_OWNERS")
        .unwrap_or_default()
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from)
        .collect();
    // Only a person owns an install, and no provider can have this id.
    let service = format!("{}:", scarab_identity::SERVICE_ACCOUNT_HANDLE_PROVIDER);
    if let Some(o) = owners.iter().find(|o| o.starts_with(&service)) {
        return Err(bad(format!(
            "SCARAB_OAUTH_OWNERS entry `{o}` names a service account; only a person can be an \
             owner"
        )));
    }
    // An email entry matches only at sign-in, which a link-only provider
    // never does: such an entry would quietly grant nothing. An entry naming
    // a Principal handle (`github:alice`) still means that person. An OIDC
    // provider's handles are emails, so `<provider>:<email>` can also be a
    // handle: the operator keeps that person with the Principal id (`p_…`)
    // or the qualifier of a provider people sign in with.
    for o in owners.iter().filter(|o| is_email_owner_entry(o)) {
        if let (Some(provider), _) = owner_entry_email(o) {
            if out.iter().any(|p| p.provider_id == provider && !p.login) {
                return Err(bad(format!(
                    "SCARAB_OAUTH_OWNERS entry `{o}` matches a verified email from `{provider}`, \
                     which is link-only and never signs anyone in. An OIDC provider's handles \
                     are emails, so the entry may also name a person's handle: to keep that \
                     person an Owner, write their Principal id (`p_` and 32 hex characters, \
                     the end of their member page's address), or qualify the email with a provider people \
                     sign in with (`<that provider>:{addr}`)",
                    addr = owner_entry_email(o).1
                )));
            }
        }
    }
    if out.len() > 1 {
        if let Some(o) = owners.iter().find(|o| o.contains('@') && !o.contains(':')) {
            return Err(bad(format!(
                "SCARAB_OAUTH_OWNERS entry `{o}` is a bare email, but {} providers are \
                 configured — any of them asserting it verified would mint an Owner. \
                 Qualify it as `<provider>:{o}`",
                out.len()
            )));
        }
    }
    for p in &mut out {
        p.owners = owners.clone();
    }
    Ok((out, plain_http))
}

/// The OAuth authorization server's settings (ADR-0086 §7).
#[derive(Debug, Clone)]
pub struct OAuthServerConfig {
    /// `SCARAB_OAUTH_REFRESH_KEY`: the HMAC key refresh secrets are derived
    /// with, the same on every replica, at least [`MIN_OAUTH_REFRESH_KEY_BYTES`].
    pub refresh_key: Redacted,
}

/// The shortest refresh key accepted.
pub const MIN_OAUTH_REFRESH_KEY_BYTES: usize = 32;

impl OAuthServerConfig {
    /// `SCARAB_OAUTH_SERVER` (`on` | `off`, default off) and, when on,
    /// `SCARAB_OAUTH_REFRESH_KEY`.
    pub(super) fn resolve(
        env: &impl Fn(&str) -> Option<String>,
    ) -> Result<Option<Self>, ConfigError> {
        let set = |k: &str| {
            env(k)
                .map(|v| v.trim().to_string())
                .filter(|v| !v.is_empty())
        };
        match set("SCARAB_OAUTH_SERVER").as_deref() {
            None | Some("off") => Ok(None),
            Some("on") => {
                let key = set("SCARAB_OAUTH_REFRESH_KEY").ok_or_else(|| {
                    ConfigError::InvalidOAuthServer(
                        "SCARAB_OAUTH_SERVER=on needs SCARAB_OAUTH_REFRESH_KEY".into(),
                    )
                })?;
                if key.len() < MIN_OAUTH_REFRESH_KEY_BYTES {
                    return Err(ConfigError::InvalidOAuthServer(format!(
                        "SCARAB_OAUTH_REFRESH_KEY must be at least {MIN_OAUTH_REFRESH_KEY_BYTES} \
                         bytes"
                    )));
                }
                Ok(Some(OAuthServerConfig {
                    refresh_key: Redacted::new(&key),
                }))
            }
            // The value is not named: it may be the refresh key, set in the
            // wrong variable, and this error is logged.
            Some(_) => Err(ConfigError::InvalidOAuthServer(
                "SCARAB_OAUTH_SERVER must be `on` or `off`".into(),
            )),
        }
    }
}

/// What a person who signs in may read before somebody gives them a role
/// (ADR-0111 §1).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SignInReads {
    /// Every org.
    Everyone,
    /// Nothing: reading needs a role, in an org, in a repository or on all
    /// orgs.
    #[default]
    Roles,
}

impl SignInReads {
    pub fn as_str(self) -> &'static str {
        match self {
            SignInReads::Everyone => "everyone",
            SignInReads::Roles => "roles",
        }
    }

    /// Read `SCARAB_SIGN_IN_READS`: unset or blank needs a role, and any word
    /// but the two refuses the boot.
    pub(super) fn from_env(raw: Option<String>) -> Result<Self, ConfigError> {
        match raw.as_deref().map(str::trim) {
            None | Some("" | "roles") => Ok(SignInReads::Roles),
            Some("everyone") => Ok(SignInReads::Everyone),
            Some(word) => Err(ConfigError::InvalidSignInReads(word.to_string())),
        }
    }

    /// The global roles of a person who is not on the owners list and whose
    /// session was stored with `stored`. Never more than the session holds.
    pub(crate) fn of_a_reader(self, mut stored: Vec<Role>) -> Vec<Role> {
        match self {
            SignInReads::Everyone => stored,
            SignInReads::Roles => {
                stored.retain(|r| *r > Role::Viewer);
                stored
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use SignInReads::{Everyone, Roles};

    /// Kills: a lost line or a typo that opens every org to whoever signs in.
    #[test]
    fn only_the_word_everyone_opens_an_install() {
        for (raw, want) in [
            (None, Roles),
            (Some(""), Roles),
            (Some("  "), Roles),
            (Some(" roles "), Roles),
            (Some("everyone"), Everyone),
        ] {
            let read = SignInReads::from_env(raw.map(str::to_string)).unwrap();
            assert_eq!(read, want, "{raw:?}");
        }
        for bad in ["role", "Everyone", "viewer", "true"] {
            let err = SignInReads::from_env(Some(bad.into())).unwrap_err();
            let said = err.to_string();
            assert!(
                said.contains(bad) && said.contains("`everyone`") && said.contains("`roles`"),
                "{said}"
            );
        }
    }
}
