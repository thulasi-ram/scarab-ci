//! Reading a PluginManifest: is it one this server understands?
//!
//! A manifest may name the oldest Scarab it works with
//! ([`PluginManifest::minimum_scarab_version`]). That is read on its own,
//! from the JSON, before the rest: a manifest written for a newer Scarab may
//! hold a field this one does not know, and the admin should learn which
//! version it needs, not which field was unknown.
//!
//! A manifest already stored is read the same way. One this server cannot
//! read (stored by a newer server, during a rolling upgrade or before a
//! rollback) is an [`UnreadableInstallation`]: never guessed at and never
//! partly read. Nothing acts for it, and nothing takes it for uninstalled.

use serde_json::Value;

use crate::{is_dns1123_label, InstallationState, PluginInstallation, PluginManifest};
use crate::{PluginPrincipal, RuntimeStatus};

/// The version of Scarab this build is: the workspace version, the same in
/// every crate.
pub const SCARAB_VERSION: &str = env!("CARGO_PKG_VERSION");

/// The manifest key [`PluginManifest::from_json`] reads first.
const MINIMUM_VERSION_KEY: &str = "minimum_scarab_version";

/// Why this server does not read a manifest.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ManifestUnreadable {
    /// It names a minimum version above this server's.
    #[error("{who} needs Scarab {minimum} or later; this server is {SCARAB_VERSION}")]
    NeedsNewerScarab {
        /// ``plugin `aws` ``, by the manifest's own name.
        who: String,
        minimum: String,
    },
    #[error(
        "minimum_scarab_version must be a version of three numbers, such as \"0.26.0\"; it is {0}"
    )]
    BadMinimumVersion(String),
    /// A field it does not know, a value it does not take, a missing one.
    #[error("{0}")]
    NotAManifest(String),
}

/// `X.Y.Z` as its three numbers: digits only, no leading zero.
fn version_numbers(version: &str) -> Option<[u64; 3]> {
    let mut parts = version.split('.').map(|part| {
        let plain =
            part.bytes().all(|b| b.is_ascii_digit()) && !(part.len() > 1 && part.starts_with('0'));
        plain.then(|| part.parse::<u64>().ok()).flatten()
    });
    let numbers = [parts.next()??, parts.next()??, parts.next()??];
    parts.next().is_none().then_some(numbers)
}

/// Is `minimum` above the server version `server`? A pre-release of a
/// version (`0.27.0-rc.1`) counts as that version. `None` when `minimum` is
/// not `X.Y.Z`.
fn is_above(minimum: &str, server: &str) -> Option<bool> {
    let released = server.split(['-', '+']).next().unwrap_or(server);
    let server = version_numbers(released).expect("the workspace version is X.Y.Z");
    Some(version_numbers(minimum)? > server)
}

/// `minimum_scarab_version`, as a manifest's rule: well formed, and not
/// above this server.
pub(crate) fn check_minimum_version(
    plugin: Option<&str>,
    minimum: &str,
) -> Result<(), ManifestUnreadable> {
    match is_above(minimum, SCARAB_VERSION) {
        Some(false) => Ok(()),
        Some(true) => Err(ManifestUnreadable::NeedsNewerScarab {
            who: match plugin.filter(|p| is_dns1123_label(p)) {
                Some(plugin) => format!("plugin `{plugin}`"),
                None => "the plugin".to_string(),
            },
            minimum: minimum.to_string(),
        }),
        None => Err(ManifestUnreadable::BadMinimumVersion(shown(&Value::from(
            minimum,
        )))),
    }
}

/// `value` as JSON, cut short.
fn shown(value: &Value) -> String {
    let text: String = value.to_string().escape_debug().take(80).collect();
    text.replace("\\\"", "\"")
}

impl PluginManifest {
    /// Can this server read the manifest `raw`, going by
    /// `minimum_scarab_version` alone? Asked before the rest is read. Also
    /// `Ok` for one that names no minimum version, or that is no JSON
    /// object: reading the rest says what is wrong with it.
    pub fn check_scarab_version(raw: &Value) -> Result<(), ManifestUnreadable> {
        match raw.get(MINIMUM_VERSION_KEY) {
            None => Ok(()),
            Some(Value::String(minimum)) => {
                check_minimum_version(raw.get("plugin").and_then(Value::as_str), minimum)
            }
            Some(other) => Err(ManifestUnreadable::BadMinimumVersion(shown(other))),
        }
    }

    /// The manifest `raw` holds, its `minimum_scarab_version` checked first.
    pub fn from_json(raw: Value) -> Result<Self, ManifestUnreadable> {
        Self::check_scarab_version(&raw)?;
        serde_json::from_value(raw).map_err(|e| ManifestUnreadable::NotAManifest(e.to_string()))
    }
}

/// The version the stored manifest `raw` says it needs, when it says one.
pub fn stated_minimum_version(raw: &Value) -> Option<String> {
    let minimum = raw.get(MINIMUM_VERSION_KEY)?.as_str()?;
    version_numbers(minimum)?;
    Some(minimum.to_string())
}

/// An installation whose stored row this server cannot read, by the columns
/// it can: enough to list it, kill it and uninstall it. It holds no part of
/// the manifest, the config or the storage.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnreadableInstallation {
    pub id: String,
    pub org: String,
    pub name: String,
    pub plugin: String,
    pub image: String,
    pub manifest_sha256: String,
    pub source: Option<String>,
    pub source_connection: Option<String>,
    /// `None` when the state itself is one this server does not know.
    pub state: Option<InstallationState>,
    pub state_version: i64,
    /// `None` when the status is one this server does not know.
    pub runtime_status: Option<RuntimeStatus>,
    pub runtime_message: String,
    pub probe_passed_at: Option<i64>,
    pub approved_by: String,
    pub approved_at: i64,
    pub killed_by: Option<String>,
    pub killed_at: Option<i64>,
    /// The version its manifest says it needs, when it says one.
    pub minimum_scarab_version: Option<String>,
    /// What could not be read and why, for an org admin and the server's
    /// log. It may quote the manifest.
    pub detail: String,
}

impl UnreadableInstallation {
    /// Why nothing acts for it, for anyone: it quotes nothing stored but the
    /// version.
    pub fn reason(&self) -> String {
        match &self.minimum_scarab_version {
            Some(minimum) if is_above(minimum, SCARAB_VERSION) == Some(true) => {
                ManifestUnreadable::NeedsNewerScarab {
                    who: format!("plugin `{}`", self.name),
                    minimum: minimum.clone(),
                }
                .to_string()
            }
            _ => format!(
                "this server ({SCARAB_VERSION}) cannot read the stored manifest of plugin `{}`",
                self.name
            ),
        }
    }

    /// `plugin:<name>`: what it acts as.
    pub fn principal(&self) -> PluginPrincipal {
        PluginPrincipal::of(&self.name)
    }
}

/// A stored installation: one this server reads, or one it cannot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StoredInstallation {
    Readable(Box<PluginInstallation>),
    Unreadable(Box<UnreadableInstallation>),
}

impl StoredInstallation {
    pub fn id(&self) -> &str {
        match self {
            Self::Readable(i) => &i.id,
            Self::Unreadable(u) => &u.id,
        }
    }

    pub fn org(&self) -> &str {
        match self {
            Self::Readable(i) => &i.org,
            Self::Unreadable(u) => &u.org,
        }
    }

    pub fn name(&self) -> &str {
        match self {
            Self::Readable(i) => &i.name,
            Self::Unreadable(u) => &u.name,
        }
    }

    /// The approved manifest; `None` when this server cannot read it.
    pub fn manifest(&self) -> Option<&PluginManifest> {
        match self {
            Self::Readable(i) => Some(&i.manifest),
            Self::Unreadable(_) => None,
        }
    }
}

/// What a list of installations found. The unreadable ones are apart, so a
/// caller that looks for what is installed cannot miss them, and one that
/// acts on a manifest cannot reach theirs.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Installations {
    pub readable: Vec<PluginInstallation>,
    pub unreadable: Vec<UnreadableInstallation>,
}

impl FromIterator<StoredInstallation> for Installations {
    fn from_iter<T: IntoIterator<Item = StoredInstallation>>(rows: T) -> Self {
        let mut out = Self::default();
        for row in rows {
            match row {
                StoredInstallation::Readable(i) => out.readable.push(*i),
                StoredInstallation::Unreadable(u) => out.unreadable.push(*u),
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Kills: versions compared as text (`0.9.0` above `0.26.0`), a
    /// pre-release server refusing a plugin for its own version, and a loose
    /// spelling taken for a version.
    #[test]
    fn versions_compare_by_their_three_numbers() {
        for (minimum, server, above) in [
            ("0.26.0", "0.26.0", Some(false)),
            ("0.26.1", "0.26.0", Some(true)),
            ("0.27.0", "0.26.9", Some(true)),
            ("1.0.0", "0.26.0", Some(true)),
            ("0.9.0", "0.26.0", Some(false)),
            ("0.26.0", "0.100.0", Some(false)),
            ("0.27.0", "0.27.0-rc.1", Some(false)),
            ("0.27", "0.26.0", None),
            ("0.27.0.1", "0.26.0", None),
            ("v0.27.0", "0.26.0", None),
            (">=0.27.0", "0.26.0", None),
            ("0.27.0-rc.1", "0.26.0", None),
            ("0.027.0", "0.26.0", None),
            ("0.+27.0", "0.26.0", None),
            (" 0.27.0", "0.26.0", None),
            ("0..0", "0.26.0", None),
            ("", "0.26.0", None),
            ("0.0.99999999999999999999", "0.26.0", None),
        ] {
            assert_eq!(is_above(minimum, server), above, "{minimum} on {server}");
        }
    }
}
