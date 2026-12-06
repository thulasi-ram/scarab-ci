//! A library's `requires:`: the Scarab versions it works with.
//!
//! A library written for a newer Scarab may use syntax this build cannot
//! parse, so `requires:` is read on its own, before the rest of the file
//! ([`refusal`]): a server outside the library's range refuses it by version
//! rather than with a parse error.

use serde::{Deserialize, Serialize};

/// The version of Scarab this build is: the workspace version, the same in
/// every crate. A development build reports the version in Cargo.toml.
const SCARAB_VERSION: &str = env!("CARGO_PKG_VERSION");

/// `requires:` as the strict parse of a library file accepts it. Its
/// content is checked by [`refusal`], which runs first; this type only
/// lets the strict parse admit the key.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Requires {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    scarab: Option<String>,
}

/// Why the library `src` cannot be used on this server, read from its
/// `requires:` alone: its `scarab` range excludes this version, or
/// `requires:` is malformed. The text follows the library's name ("library
/// `x` needs Scarab >=0.14.0; this server is 0.13.2").
///
/// `None` when the file has no `requires:`, when it is in range, or when the
/// file is not YAML at all (the strict parse reports that). The version is
/// checked before the other keys under `requires:`, so a library that adds
/// a key a later Scarab knows still gets the version message here.
pub(crate) fn refusal(src: &str) -> Option<String> {
    #[derive(Deserialize)]
    struct Shallow {
        #[serde(default)]
        requires: Option<serde_yaml::Value>,
    }
    let requires = serde_yaml::from_str::<Shallow>(src).ok()?.requires?;
    let serde_yaml::Value::Mapping(map) = requires else {
        return Some(
            "has a `requires` that is not a map; write `requires: { scarab: \">=0.14.0\" }`"
                .to_string(),
        );
    };
    if let Some(range) = map.get("scarab") {
        if let Some(why) = out_of_range(range) {
            return Some(why);
        }
    }
    map.keys()
        .find(|k| k.as_str() != Some("scarab"))
        .map(|key| {
            let key = serde_yaml::to_string(key).unwrap_or_default();
            format!(
                "has `requires.{}`, which Scarab does not know; the only key is `scarab`",
                key.trim()
            )
        })
}

/// Why `requires.scarab: <range>` refuses this build, or `None` when it
/// matches.
fn out_of_range(range: &serde_yaml::Value) -> Option<String> {
    let Some(written) = range.as_str() else {
        return Some(
            "has a `requires.scarab` that is not a string; quote the requirement: \
             `scarab: \">=0.14.0\"`"
                .to_string(),
        );
    };
    let written = written.trim();
    let req = match semver::VersionReq::parse(written) {
        Ok(req) => req,
        Err(e) => {
            return Some(format!(
                "has `requires.scarab: {written}`, which is not a version requirement ({e}); \
                 write one such as \">=0.14.0\""
            ))
        }
    };
    let this = semver::Version::parse(SCARAB_VERSION).expect("a Cargo package version is semver");
    (!req.matches(&this))
        .then(|| format!("needs Scarab {written}; this server is {SCARAB_VERSION}"))
}
