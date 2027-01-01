//! The declarative `connections:` block (ADR-0060 part D): config-owned forge
//! connections read from `SCARAB_CONNECTIONS` or its file, and their
//! credentials.

use scarab_yaml as yaml;
use serde::Deserialize;

use crate::base::config::error::{
    env_var_name_shown, serde_message_without_values, yaml_kind, ConfigError,
};
use crate::base::config::Redacted;

/// One declaratively-provisioned forge connection (ADR-0060 part D): the
/// `connections:` block is **authoritative** for the connections it declares,
/// which are therefore read-only in the UI.
///
/// A spec is fully resolved: `credential.env` / `credential.file` material is
/// read and checked at boot, so if a `ConnectionSpec` exists its credential is
/// either present in hand or is a `SecretProvider` handle to look up at use-time.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConnectionSpec {
    /// Stable identity — the `forge_connections` primary key. Changing it in
    /// config provisions a *new* connection; it is not a rename.
    pub id: String,
    pub kind: scarab_forge::ForgeKind,
    /// The API base URL the adapter talks to.
    pub base_url: String,
    /// The `_forge`-scoped handle recorded on the connection row. For an
    /// env/file credential there is nothing to look up, so the id doubles as
    /// the handle — the readout then names the *config* as the source.
    pub credential_ref: String,
    /// Deployment-supplied credential material (`credential.env` /
    /// `credential.file`) — the **override** half of the one resolution path
    /// (ADR-0060 part D), generalizing `SCARAB_GITHUB_APP_PEM[_FILE]` from "just
    /// the PEM" to any connection. `None` = resolve `credential_ref` from
    /// `SecretProvider` instead.
    pub credential_material: Option<Redacted>,
    /// Where the credential comes from, for the startup report: `env VAR`,
    /// `file PATH`, or `secret VAR`. Never the value.
    pub credential_source: String,
    /// Repos this connection owns — each binding *is* a Project (ADR-0046), so
    /// declaring repos here is the declarative Project-onboarding path.
    pub repos: Vec<scarab_forge::RepoRef>,
    /// The Org the connection serves (git-bug 19b0a45): `org:`, or the one
    /// owner of its `repos:`. Every declared repo is owned by it.
    pub org: String,
    /// The GitHub App installation the connection mints from and lists
    /// (git-bug 19b0a45): `installation_id:`, or the `<id>` of a
    /// `github-install-<id>` id. In App mode a `kind: github` connection
    /// must have one, or its repository listing would walk every
    /// installation of the App. `None` for every other connection.
    pub installation_id: Option<u64>,
}

/// The `connections:` document, as written in `SCARAB_CONNECTIONS` /
/// `SCARAB_CONNECTIONS_FILE` (or a Helm `scarab.connections` value, which is
/// passed through verbatim).
///
/// `deny_unknown_fields` throughout: a typo in a declarative block that is
/// silently ignored is exactly the "silent facade" ADR-0048 refuses. A misspelled
/// key fails the boot; the message gives its place, not its name, which could
/// be a value written where a key belongs.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawConnectionsDoc {
    #[serde(default)]
    connections: Option<Vec<RawConnection>>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawConnection {
    id: String,
    kind: String,
    base_url: String,
    credential: RawCredential,
    /// `owner/name` coordinates to bind. Org = owner, Project = name — the same
    /// 1:1 mapping the installation webhook and re-sync use, so a config-bound
    /// Project is indistinguishable from a webhook-registered one.
    #[serde(default)]
    repos: Vec<String>,
    /// The Org the connection serves (git-bug 19b0a45). Absent = the one
    /// owner of `repos`; a block with no repos, or repos of several owners,
    /// must name it.
    #[serde(default)]
    org: Option<String>,
    /// The GitHub App installation id (App mode, git-bug 19b0a45). Required
    /// for a `kind: github` connection in App mode unless the id is
    /// `github-install-<id>`.
    #[serde(default)]
    installation_id: Option<u64>,
}

/// Exactly one of the three sources. Two would make "which one wins?" a config
/// question, which is the ambiguity part D exists to remove.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawCredential {
    /// Name of an env var holding the material (an override).
    #[serde(default)]
    env: Option<String>,
    /// Path to a mounted file holding the material (an override).
    #[serde(default)]
    file: Option<String>,
    /// A `SecretProvider` handle under the `_forge` org — no override; the
    /// material is fetched at use-time as it is for a DB-owned connection.
    #[serde(default)]
    secret_ref: Option<String>,
}

/// Read, parse, validate and credential-resolve the declarative `connections:`
/// block (ADR-0060 part D).
///
/// Inline `SCARAB_CONNECTIONS` wins over `SCARAB_CONNECTIONS_FILE`, mirroring
/// `SCARAB_GITHUB_APP_PEM` vs `..._FILE` — the precedent this generalizes.
/// Every failure mode is a boot refusal (ADR-0048): an unreadable file, a parse
/// error, an unknown field, an invalid entry, or credential material the
/// deployment promised (`env:`/`file:`) but did not deliver.
///
/// `None` when no list is given: neither variable is set, or the document is
/// empty or has no `connections:`. The start then changes nothing, because
/// values that lost the key look the same. Only a list that is there and empty
/// releases the connections configuration owned.
///
/// Public with an injectable environment so the block can be exercised end-to-end
/// (YAML → specs → registry → API) without mutating the process environment.
pub fn connections_from_env(
    env: &impl Fn(&str) -> Option<String>,
) -> Result<Option<Vec<ConnectionSpec>>, ConfigError> {
    read_connections(env, Material::Required)
}

/// The same block with its credentials unread, for `scarab-server config
/// check`: it runs where they are not, and compares names and orgs.
pub fn connections_without_credentials(
    env: &impl Fn(&str) -> Option<String>,
) -> Result<Option<Vec<ConnectionSpec>>, ConfigError> {
    read_connections(env, Material::NotRead)
}

/// Whether the material a `credential.env` or `credential.file` names is
/// read, and required.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Material {
    Required,
    NotRead,
}

fn read_connections(
    env: &impl Fn(&str) -> Option<String>,
    material: Material,
) -> Result<Option<Vec<ConnectionSpec>>, ConfigError> {
    let (raw, source) = match env("SCARAB_CONNECTIONS").filter(|v| !v.trim().is_empty()) {
        Some(inline) => (inline, "SCARAB_CONNECTIONS".to_string()),
        None => match env("SCARAB_CONNECTIONS_FILE").filter(|v| !v.is_empty()) {
            Some(path) => {
                let raw = std::fs::read_to_string(&path).map_err(|e| {
                    ConfigError::InvalidConnections(format!(
                        "cannot read SCARAB_CONNECTIONS_FILE {path}: {e}"
                    ))
                })?;
                (raw, format!("SCARAB_CONNECTIONS_FILE {path}"))
            }
            None => return Ok(None),
        },
    };

    // An empty document, or one with every line commented out, gives no list:
    // an install that mounts an empty placeholder file boots.
    // The YAML reader refuses a text with no document, so this is checked
    // first.
    if yaml::holds_no_document(&raw) {
        return Ok(None);
    }
    // YAML is a superset of JSON, so one reader accepts both shapes. The shape
    // is checked before the reader reports on fields: a block quoted by
    // mistake parses as one string, and a message about it could repeat it
    // whole into the Pod log. A syntax error reports its place only.
    let shape: serde_json::Value = yaml::from_str(&raw).map_err(|e| {
        ConfigError::InvalidConnections(match e.location() {
            Some((line, column)) => {
                format!("{source}: not valid YAML or JSON (line {line}, column {column})")
            }
            None => format!("{source}: not valid YAML or JSON"),
        })
    })?;
    if shape.is_null() {
        return Ok(None);
    }
    if !shape.is_object() {
        return Err(ConfigError::InvalidConnections(format!(
            "{source}: want a mapping with a `connections:` list, found {}",
            yaml_kind(&shape)
        )));
    }
    let doc: RawConnectionsDoc = yaml::from_str(&raw).map_err(|e| {
        ConfigError::InvalidConnections(format!(
            "{source}: {}",
            serde_message_without_values(&e.to_string())
        ))
    })?;

    let Some(declared) = doc.connections else {
        return Ok(None);
    };

    // Errors name the entry by its place in the list and the field, never a
    // value: a value written in the wrong field can be a secret, and a boot
    // error goes to the Pod log.
    let mut out: Vec<ConnectionSpec> = Vec::with_capacity(declared.len());
    for (n, raw_conn) in declared.into_iter().enumerate() {
        let app_mode = env("SCARAB_GITHUB_APP_ID").is_some_and(|v| !v.is_empty());
        let spec = resolve_connection(raw_conn, env, app_mode, material).map_err(|e| {
            ConfigError::InvalidConnections(format!("{source}: connection {}: {e}", n + 1))
        })?;
        // Duplicate ids would race each other into the same row on every boot,
        // with the last one silently winning.
        if let Some(first) = out.iter().position(|s| s.id == spec.id) {
            return Err(ConfigError::InvalidConnections(format!(
                "{source}: connections {} and {} have the same `id`",
                first + 1,
                n + 1
            )));
        }
        out.push(spec);
    }
    Ok(Some(out))
}

/// Validate one raw entry into a fully-resolved [`ConnectionSpec`]. Errors are
/// plain messages that name fields, never values; the caller prefixes the
/// source and the entry.
fn resolve_connection(
    raw: RawConnection,
    env: &impl Fn(&str) -> Option<String>,
    github_app_mode: bool,
    material: Material,
) -> Result<ConnectionSpec, String> {
    let id = raw.id.trim().to_string();
    if id.is_empty() {
        return Err("`id` is empty".into());
    }
    // The id is a durable primary key that also appears in URLs and log fields.
    if id.chars().any(|c| c.is_whitespace()) {
        return Err("`id` must not contain whitespace".into());
    }
    let kind = scarab_forge::ForgeKind::from_str_token(raw.kind.trim()).ok_or(
        "`kind` must be `github` or `forgejo` (a kind selects the adapter crate, ADR-0046)",
    )?;
    let base_url = forge_base_url(&raw.base_url)?;

    // Exactly one credential source. Zero means the connection can never
    // authenticate; more than one reintroduces a precedence question.
    let declared: Vec<&str> = [
        raw.credential.env.as_ref().map(|_| "env"),
        raw.credential.file.as_ref().map(|_| "file"),
        raw.credential.secret_ref.as_ref().map(|_| "secret_ref"),
    ]
    .into_iter()
    .flatten()
    .collect();
    if declared.len() != 1 {
        return Err(format!(
            "credential must declare exactly one of \
             `env` / `file` / `secret_ref` (found {})",
            if declared.is_empty() {
                "none".to_string()
            } else {
                declared.join(" + ")
            }
        ));
    }

    let (credential_ref, credential_material, credential_source) = match (
        raw.credential.env,
        raw.credential.file,
        raw.credential.secret_ref,
    ) {
        (Some(var), _, _) if material == Material::NotRead => {
            (id.clone(), None, format!("env {}", var.trim()))
        }
        (None, Some(path), _) if material == Material::NotRead => {
            (id.clone(), None, format!("file {}", path.trim()))
        }
        // env-override: the deployment supplies the material directly. An empty
        // or absent var is a broken promise, so it refuses the boot rather than
        // authenticating with "" at first use.
        (Some(var), _, _) => {
            let var = var.trim().to_string();
            let material = env(&var).filter(|v| !v.trim().is_empty()).ok_or_else(|| {
                format!(
                    "credential env var{} is not set (or empty). \
                     The config promises this connection's credential comes from the \
                     environment; booting without it would fail at the first webhook.",
                    env_var_name_shown(&var)
                )
            })?;
            (
                id.clone(),
                Some(Redacted::new(material)),
                format!("env {var}"),
            )
        }
        // file-override: same contract, mounted-file shape (external-secrets /
        // sealed-secrets / SOPS), mirroring SCARAB_GITHUB_APP_PEM_FILE.
        (None, Some(path), _) => {
            let path = path.trim().to_string();
            let material = std::fs::read_to_string(&path)
                .map_err(|e| format!("cannot read credential file: {e}"))?;
            if material.trim().is_empty() {
                return Err("credential file is empty".into());
            }
            (
                id.clone(),
                Some(Redacted::new(material)),
                format!("file {path}"),
            )
        }
        // No override: a `SecretProvider` handle, resolved at use-time exactly
        // as a DB-owned connection's is. Deliberately NOT a boot failure when
        // absent — the running server is the only way to PUT it, so refusing
        // here would deadlock a fresh database. The startup audit reports it
        // DEGRADED instead.
        (None, None, Some(secret_ref)) => {
            let secret_ref = secret_ref.trim().to_string();
            if secret_ref.is_empty() {
                return Err("credential secret_ref is empty".into());
            }
            let source = format!("secret {secret_ref}");
            (secret_ref, None, source)
        }
        (None, None, None) => unreachable!("guarded by the exactly-one check above"),
    };

    let mut repos = Vec::with_capacity(raw.repos.len());
    for (m, entry) in raw.repos.iter().enumerate() {
        let bad = || format!("`repos` entry {} must be written `owner/name`", m + 1);
        let (owner, name) = entry.trim().split_once('/').ok_or_else(bad)?;
        if owner.is_empty() || name.is_empty() || name.contains('/') {
            return Err(bad());
        }
        repos.push(scarab_forge::RepoRef {
            owner: owner.to_string(),
            name: name.to_string(),
        });
    }

    // The Org it serves: declared, or the one owner of its repos. A repo of
    // another owner would bind outside that Org (git-bug 19b0a45).
    let org = match raw.org.as_deref().map(str::trim) {
        Some("") => return Err("`org` is empty".into()),
        Some(org) => org.to_string(),
        None => {
            let owners: std::collections::BTreeSet<&str> =
                repos.iter().map(|r| r.owner.as_str()).collect();
            match owners.len() {
                1 => owners.into_iter().next().unwrap_or_default().to_string(),
                0 => {
                    return Err("set `org`, the org this connection serves \
                                (it declares no repos to take it from)"
                        .into())
                }
                _ => {
                    return Err("`repos` have several owners; a connection serves one \
                                org, so split it or set `org`"
                        .into())
                }
            }
        }
    };
    // The API's rule for an org name, so config cannot make an Org the API
    // would refuse. The API's message quotes the name, and what was written
    // here can be a pasted secret, so the field is named instead.
    if let Some(problem) = crate::base::orgs::org_name_problem(&org) {
        return Err(problem.replace(&format!("`{org}`"), "`org`"));
    }
    if let Some(m) = repos.iter().position(|r| r.owner != org) {
        return Err(format!(
            "`repos` entry {} is not owned by `org`; every repo of a connection is owned by \
             its org",
            m + 1
        ));
    }

    // The installation it is (git-bug 19b0a45). Unpinned, an App-mode
    // GitHub connection would list every installation's repositories, other
    // accounts' included, so App mode needs one.
    let named = scarab_forge::installation_id_of(&id);
    let installation_id = match (kind, raw.installation_id, named) {
        (scarab_forge::ForgeKind::GitHub, Some(declared), Some(named)) if declared != named => {
            return Err("`installation_id` is not the installation its `id` names".into())
        }
        (scarab_forge::ForgeKind::GitHub, declared, named) => declared.or(named),
        (_, Some(_), _) => {
            return Err("`installation_id` is for `kind: github` connections only".into())
        }
        (_, None, _) => None,
    };
    if github_app_mode && kind == scarab_forge::ForgeKind::GitHub && installation_id.is_none() {
        return Err(
            "set `installation_id`, the GitHub App installation this connection \
                    is (SCARAB_GITHUB_APP_ID is set, so GitHub connections use the App). \
                    Without it the connection would list every installation's repositories"
                .into(),
        );
    }

    Ok(ConnectionSpec {
        id,
        kind,
        base_url,
        credential_ref,
        credential_material,
        credential_source,
        repos,
        org,
        installation_id,
    })
}

/// A forge connection's base URL, checked the same for one declared in
/// configuration and one created through the API: an absolute http(s) URL
/// with a host, and no credentials, query or fragment, which a base URL
/// never has and which would ride along on every request the adapter builds
/// from it. A path is kept (a Forgejo served under one). Returned trimmed,
/// without a trailing `/`. Which hosts it may name is not limited: an
/// in-cluster Forgejo over `http` is a common setup. The refusal does not
/// quote the URL, which may carry a password.
pub(crate) fn forge_base_url(raw: &str) -> Result<String, String> {
    let base_url = raw.trim().trim_end_matches('/').to_string();
    let bad = |why: &str| {
        format!(
            "base_url must be an absolute http(s) URL of the forge, e.g. \
             https://codeberg.org: {why}"
        )
    };
    let url = reqwest::Url::parse(&base_url).map_err(|e| bad(&e.to_string()))?;
    if !matches!(url.scheme(), "http" | "https") {
        return Err(bad("the scheme is not http or https"));
    }
    if url.host_str().is_none_or(str::is_empty) {
        return Err(bad("it names no host"));
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err(bad("it carries credentials; put the token in `credential`"));
    }
    if url.query().is_some() || url.fragment().is_some() {
        return Err(bad("it has a query or a fragment"));
    }
    Ok(base_url)
}

/// Redact the password in a connection URL for logging
/// (`postgres://user:***@host/db`).
/// A login provider id (ADR-0069): `[a-z0-9-]+`, and never `plugin`: a
/// provider mints Principal ids `<provider>:<login>`, and `plugin:<name>` is
/// a PluginPrincipal's (ADR-0072 §3) — a provider by that id could mint a
/// human id indistinguishable from an installation's. Nor `service`, the
/// provider part of a service account's handle (ADR-0110 §2).
pub(in crate::base::config) fn is_provider_id(id: &str) -> bool {
    id != "plugin"
        && id != scarab_identity::SERVICE_ACCOUNT_HANDLE_PROVIDER
        && !id.is_empty()
        && id
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
}

pub(in crate::base::config) fn redact_url(url: &str) -> String {
    let Some((scheme, rest)) = url.split_once("://") else {
        return url.to_string();
    };
    let Some((userinfo, host)) = rest.split_once('@') else {
        return url.to_string();
    };
    match userinfo.split_once(':') {
        Some((user, _pw)) => format!("{scheme}://{user}:***@{host}"),
        None => url.to_string(),
    }
}
