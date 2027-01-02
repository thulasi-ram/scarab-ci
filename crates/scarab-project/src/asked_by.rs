//! Who asked for what an Environment approval gate releases (ADR 0112 §2):
//! whoever started the Run, and whoever's Rerun made the gate wait again or
//! made the Step run again. Where an Environment refuses self-approval,
//! [`ApproverRules`](crate::ApproverRules) leaves them out of the count.

use std::collections::BTreeSet;

/// One person who asked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Asker {
    /// Every id an approval of theirs may be recorded under: their own, and
    /// those of the accounts linked to it.
    pub ids: BTreeSet<String>,
    /// What messages call them.
    pub shown: String,
}

/// Who asked. Nobody did for a Run a schedule started.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AskedBy {
    pub people: Vec<Asker>,
    /// Somebody asked and Scarab does not know who, such as a push by an
    /// account that is linked to nobody. Any one approver may be them, so two
    /// different people must approve, unless the Environment says otherwise
    /// ([`UnknownStarter`](crate::UnknownStarter)).
    pub unknown: bool,
}

impl AskedBy {
    /// Somebody, and not known who.
    pub fn unknown() -> Self {
        Self {
            people: Vec::new(),
            unknown: true,
        }
    }

    /// Whether `who` (an id) is one of the people known to have asked.
    pub fn includes(&self, who: &str) -> bool {
        self.people.iter().any(|p| p.ids.contains(who))
    }
}
