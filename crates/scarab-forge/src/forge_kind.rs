//! Which forge vendor a connection targets.

use serde::{Deserialize, Serialize};

/// The kind of forge a [`ForgeConnection`] targets — the vendor discriminator
/// that selects the adapter crate. Adding a kind = adding an adapter.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ForgeKind {
    GitHub,
    Forgejo,
}

impl ForgeKind {
    /// The canonical lowercase token (matches the serde representation and the
    /// stored TEXT column).
    pub fn as_str(&self) -> &'static str {
        match self {
            ForgeKind::GitHub => "github",
            ForgeKind::Forgejo => "forgejo",
        }
    }

    /// Parse the canonical token back to a kind.
    pub fn from_str_token(s: &str) -> Option<ForgeKind> {
        Some(match s {
            "github" => ForgeKind::GitHub,
            "forgejo" => ForgeKind::Forgejo,
            _ => return None,
        })
    }
}
