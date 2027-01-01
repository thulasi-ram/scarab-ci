//! Whether signing in gives Reader on every org (ADR-0111 §1). It does only
//! where the operator says so.

use scarab_identity::Role;

use crate::base::config::error::ConfigError;

/// What a person who signs in may read before somebody gives them a role.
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
