//! Login providers (ADR-0049, ADR-0069) and the OAuth authorization server
//! for plugin endpoints (ADR-0086 §7).

use serde::Deserialize;

use crate::base::config::connections::is_provider_id;
use crate::base::config::error::ConfigError;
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

/// `RawOAuthProvider` fields that take a string, required or optional; the
/// optional ones also take `null`.
const REQUIRED_STRING_FIELDS: &[&str] = &[
    "id",
    "client_id",
    "authorize_url",
    "token_url",
    "userinfo_url",
];
const OPTIONAL_STRING_FIELDS: &[&str] = &[
    "name",
    "client_secret",
    "client_secret_env",
    "issuer",
    "forge_url",
];
/// `RawOAuthProvider` fields that take a string or are left out, never `null`.
const DEFAULTED_STRING_FIELDS: &[&str] = &["scopes"];
/// `RawOAuthProvider` fields that take `true` or `false`.
const BOOL_FIELDS: &[&str] = &["unqualified_ids", "login"];

/// Parse the provider list without putting any of its text in an error.
///
/// The list can hold client secrets inline, and a boot error goes to the Pod
/// log. serde_yaml's messages quote the value they choke on: a list quoted by
/// mistake parses as one string, and the message then repeats the whole
/// document, secrets included. So a syntax error reports only its line and
/// column, and the shape is checked here field by field: an error names the
/// entry and the field, never a value. YAML is a superset of JSON, so one
/// parser accepts both shapes.
fn parse_providers(raw: &str, source: &str) -> Result<Vec<RawOAuthProvider>, String> {
    let doc: serde_yaml::Value = serde_yaml::from_str(raw).map_err(|e| match e.location() {
        Some(at) => format!(
            "{source}: not valid YAML or JSON (line {}, column {})",
            at.line(),
            at.column()
        ),
        None => format!("{source}: not valid YAML or JSON"),
    })?;
    let serde_yaml::Value::Sequence(entries) = doc else {
        return Err(format!(
            "{source}: want a list of providers, found {}",
            yaml_kind(&doc)
        ));
    };
    entries
        .into_iter()
        .enumerate()
        .map(|(i, entry)| {
            parse_provider(entry).map_err(|m| format!("{source}: provider {} {m}", i + 1))
        })
        .collect()
}

/// One entry of the list; the error is a phrase that follows "provider <n>".
fn parse_provider(entry: serde_yaml::Value) -> Result<RawOAuthProvider, String> {
    let serde_yaml::Value::Mapping(fields) = &entry else {
        return Err(format!(
            "is {}, want a mapping of fields",
            yaml_kind(&entry)
        ));
    };
    for (key, value) in fields {
        let Some(key) = key.as_str() else {
            return Err(format!("has {} as a field name", yaml_kind(key)));
        };
        let (fits, want) = if BOOL_FIELDS.contains(&key) {
            (value.is_bool(), "true or false")
        } else if OPTIONAL_STRING_FIELDS.contains(&key) {
            (value.is_string() || value.is_null(), "a string")
        } else if REQUIRED_STRING_FIELDS.contains(&key) || DEFAULTED_STRING_FIELDS.contains(&key) {
            (value.is_string(), "a string")
        } else {
            // A field name is echoed only when it reads like a misspelt one;
            // anything else could be a value written where a key belongs.
            let looks_like_a_field =
                key.len() <= 40 && key.chars().all(|c| c.is_ascii_lowercase() || c == '_');
            return Err(if looks_like_a_field {
                format!("has an unknown field `{key}`")
            } else {
                "has an unknown field".to_string()
            });
        };
        if !fits {
            return Err(format!(
                "field `{key}` is {}, want {want}",
                yaml_kind(value)
            ));
        }
    }
    if let Some(missing) = REQUIRED_STRING_FIELDS
        .iter()
        .find(|f| !fields.contains_key(**f))
    {
        return Err(format!("is missing field `{missing}`"));
    }
    // Every field was checked above, so this is not expected to fail; if it
    // does, its message is dropped because it would quote a value.
    serde_yaml::from_value(entry).map_err(|_| "does not match the provider fields".to_string())
}

/// What a YAML value is, in words, without its content.
fn yaml_kind(value: &serde_yaml::Value) -> &'static str {
    match value {
        serde_yaml::Value::Null => "empty",
        serde_yaml::Value::Bool(_) => "true or false",
        serde_yaml::Value::Number(_) => "a number",
        serde_yaml::Value::String(_) => "a string",
        serde_yaml::Value::Sequence(_) => "a list",
        serde_yaml::Value::Mapping(_) => "a mapping",
        serde_yaml::Value::Tagged(_) => "a tagged value",
    }
}

/// Every configured login provider (ADR-0069 §4): the legacy single-provider
/// `SCARAB_OAUTH_*` set (if any) first, then `SCARAB_OAUTH_PROVIDERS` (inline
/// YAML/JSON list, wins) or `SCARAB_OAUTH_PROVIDERS_FILE`. The install-wide
/// `SCARAB_OAUTH_OWNERS` is attached to each. Refuses what would make one
/// typed string mean two people: duplicate ids, two `unqualified_ids`
/// providers, two providers claiming one forge, or a bare-email owner entry
/// that more than one provider could satisfy. Refuses, too, what nobody
/// could sign in under: no provider people sign in with, or an email owner
/// entry only a link-only provider could match.
pub(super) fn oauth_providers(
    legacy: Option<OAuthConfig>,
    env: &impl Fn(&str) -> Option<String>,
) -> Result<Vec<OAuthConfig>, ConfigError> {
    let bad = |m: String| ConfigError::InvalidOAuthProviders(m);
    let mut out: Vec<OAuthConfig> = legacy.into_iter().collect();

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
        for e in entries {
            if !is_provider_id(&e.id) {
                return Err(bad(format!(
                    "{source}: provider id `{}` — want lowercase letters, digits and `-`, \
                     and not `plugin` (reserved for PluginPrincipals, ADR-0072 §3)",
                    e.id
                )));
            }
            let client_secret = match (e.client_secret, e.client_secret_env) {
                (Some(s), None) if !s.is_empty() => s,
                (None, Some(var)) => env(&var).filter(|v| !v.is_empty()).ok_or_else(|| {
                    bad(format!(
                        "{source}: provider `{}` names client_secret_env `{var}`, which is unset",
                        e.id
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
                    "`{}` and `{}` both claim forge_url {} — an imported forge account \
                     must resolve to exactly one provider",
                    q.provider_id,
                    p.provider_id,
                    p.forge_url.as_deref().unwrap_or_default()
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
    Ok(out)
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
            Some(other) => Err(ConfigError::InvalidOAuthServer(format!(
                "SCARAB_OAUTH_SERVER must be `on` or `off`, got {other:?}"
            ))),
        }
    }
}
