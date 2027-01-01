//! Whether signing in gives Reader on every org (ADR-0111 §1): the value the
//! operator sets, the one the database holds, and which of them counts.

use scarab_identity::Role;

use crate::base::config::error::ConfigError;

/// What a person who signs in may read before somebody gives them a role.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SignInReads {
    /// Every org.
    Everyone,
    /// Nothing: reading needs a role, in an org, in a repository or on all
    /// orgs.
    Roles,
}

/// Which [`SignInReads`] a server uses, and what its start writes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SignInReadsChoice {
    pub in_use: SignInReads,
    /// Store [`SignInReads::Roles`], and record it. `everyone` is never
    /// stored: an operator who sets it and later loses the line goes back to
    /// what the database says, and so never opens an install by leaving a
    /// line out.
    pub store_roles: bool,
}

impl SignInReads {
    pub fn as_str(self) -> &'static str {
        match self {
            SignInReads::Everyone => "everyone",
            SignInReads::Roles => "roles",
        }
    }

    pub fn parse(word: &str) -> Option<Self> {
        match word {
            "everyone" => Some(SignInReads::Everyone),
            "roles" => Some(SignInReads::Roles),
            _ => None,
        }
    }

    /// Read `SCARAB_SIGN_IN_READS`: unset or blank is the database's to say,
    /// and any word but the two refuses the boot.
    pub(super) fn from_env(raw: Option<String>) -> Result<Option<Self>, ConfigError> {
        match raw.as_deref().map(str::trim).filter(|v| !v.is_empty()) {
            None => Ok(None),
            Some(word) => Self::parse(word)
                .map(Some)
                .ok_or_else(|| ConfigError::InvalidSignInReads(word.to_string())),
        }
    }

    /// What a server whose operator set `set` uses over the `stored` word. A
    /// word that is missing or unknown reads as `roles`, which opens nothing.
    pub fn choose(set: Option<Self>, stored: Option<&str>) -> SignInReadsChoice {
        let stored = stored.and_then(Self::parse);
        SignInReadsChoice {
            in_use: set.or(stored).unwrap_or(SignInReads::Roles),
            store_roles: set == Some(SignInReads::Roles) && stored != Some(SignInReads::Roles),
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

    /// Kills: a line lost from the values that opens an install (`everyone`
    /// stored, or `roles` not stored); a missing or misspelt row read as open;
    /// and `roles` recorded again at every start.
    #[test]
    fn a_lost_line_never_widens_who_can_read() {
        for (set, stored, in_use, store_roles) in [
            (None, Some("everyone"), Everyone, false),
            (None, Some("roles"), Roles, false),
            (None, None, Roles, false),
            (None, Some("nobody"), Roles, false),
            (Some(Roles), Some("everyone"), Roles, true),
            (Some(Roles), Some("roles"), Roles, false),
            (Some(Roles), None, Roles, true),
            (Some(Everyone), Some("everyone"), Everyone, false),
            (Some(Everyone), Some("roles"), Everyone, false),
            (Some(Everyone), None, Everyone, false),
        ] {
            assert_eq!(
                SignInReads::choose(set, stored),
                SignInReadsChoice {
                    in_use,
                    store_roles
                },
                "{set:?} over {stored:?}"
            );
        }
    }

    /// Kills: a typo that starts the server as if nothing were set.
    #[test]
    fn a_word_that_is_neither_refuses_the_start() {
        for unset in [None, Some(""), Some("  ")] {
            assert_eq!(
                SignInReads::from_env(unset.map(str::to_string)).unwrap(),
                None
            );
        }
        for (raw, want) in [("everyone", Everyone), (" roles ", Roles)] {
            assert_eq!(SignInReads::from_env(Some(raw.into())).unwrap(), Some(want));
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
