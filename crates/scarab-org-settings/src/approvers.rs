//! Approvers the chart names (ADR-0101 §4). A name is looked up once, when
//! its entry is first applied. Found, the entry keeps the id, whatever is
//! renamed later. Not found, it waits: an admin's act binds it, never a
//! later start, because the name may be someone else's by then.

use std::collections::{HashMap, HashSet};

use scarab_identity::{ApproverKind, NamedApproverEntry};
use scarab_project::ApprovalGateRules;
use serde::{Deserialize, Serialize};

/// One approver of a chart Environment, as the record keeps it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecordedApprover {
    pub kind: ApproverKind,
    pub name: String,
    /// The person's or group's id; `None` while nobody of that name is
    /// known.
    pub id: Option<String>,
    /// When the id was found or confirmed (unix ms).
    pub bound_at: i64,
}

impl RecordedApprover {
    /// The approver as the chart's values write it.
    pub fn named(&self) -> NamedApproverEntry {
        NamedApproverEntry {
            kind: self.kind,
            name: self.name.clone(),
        }
    }

    /// The person this was bound to left the Org after that, and `list` no
    /// longer has them: the server's removal stands.
    pub fn left(&self, list: &[String], left_at: impl Fn(&str) -> Option<i64>) -> bool {
        self.id.as_deref().is_some_and(|id| {
            !list.iter().any(|a| a == id) && left_at(id).is_some_and(|at| at >= self.bound_at)
        })
    }
}

/// What the database knows about the approvers the values name.
#[derive(Debug, Clone, Default)]
pub struct KnownApprovers {
    /// The ids each name can stand for, by Org: one, but for a forge team's
    /// path, which two teams have after one was deleted and made again, or
    /// when two forges have it. A name that stands for nobody is not in it.
    pub found: HashMap<(String, NamedApproverEntry), Vec<String>>,
    /// The people among them who are members of the Org now, by Org and id:
    /// they hold a role in the Org itself, or the forge lists them. A role
    /// in a Project is not enough, because that Project's admin gives it.
    pub members: HashSet<(String, String)>,
    /// When each person last left each Org, by Org and id (unix ms).
    pub left: HashMap<(String, String), i64>,
}

impl KnownApprovers {
    pub(crate) fn left_at<'a>(&'a self, org: &'a str) -> impl Fn(&str) -> Option<i64> + 'a {
        move |id| self.left.get(&(org.to_string(), id.to_string())).copied()
    }

    fn is_a_member(&self, org: &str, id: &str) -> bool {
        self.members.contains(&(org.to_string(), id.to_string())) && self.left_at(org)(id).is_none()
    }

    /// `named`'s record, with what `before` knows kept as it is and only
    /// the new names looked up. A login is one name for the whole install,
    /// and whoever signs in first has it. So a person is bound only when
    /// `list` (what is stored now) has them, or when they are a member of
    /// the Org and never left it: otherwise an admin confirms them. Of two
    /// teams with one path the one `list` has is meant.
    pub(crate) fn bind(
        &self,
        org: &str,
        named: &[NamedApproverEntry],
        before: &[RecordedApprover],
        list: &[String],
        now_ms: i64,
    ) -> Vec<RecordedApprover> {
        named
            .iter()
            .map(|n| {
                if let Some(kept) = before.iter().find(|b| b.named() == *n) {
                    return kept.clone();
                }
                let found = self.found.get(&(org.to_string(), n.clone()));
                let id = found
                    .and_then(|ids| the_one(ids, list))
                    .filter(|id| {
                        n.kind != ApproverKind::Person
                            || list.contains(id)
                            || self.is_a_member(org, id)
                    })
                    .cloned();
                RecordedApprover {
                    kind: n.kind,
                    name: n.name.clone(),
                    bound_at: if id.is_some() { now_ms } else { 0 },
                    id,
                }
            })
            .collect()
    }
}

/// The one of `ids` that is meant: the only one, or the only one `list` has.
fn the_one<'a>(ids: &'a [String], list: &[String]) -> Option<&'a String> {
    if let [id] = ids {
        return Some(id);
    }
    let mut listed = ids.iter().filter(|id| list.contains(id));
    listed.next().filter(|_| listed.next().is_none())
}

/// The list an Environment stores for `approvers`: each one's id, or its
/// waiting entry. Someone who left the Org, and whom the server took off
/// `stored` for it, stays off it; when the list would then be empty, or
/// shorter than `gate` asks for, their waiting entry holds the place, so it
/// never reads as "no approvers".
pub fn approver_list(
    approvers: &[RecordedApprover],
    gate: &ApprovalGateRules,
    stored: &[String],
    left_at: impl Fn(&str) -> Option<i64>,
) -> Vec<String> {
    let list = |hold_places: bool| {
        let mut list: Vec<String> = Vec::with_capacity(approvers.len());
        for a in approvers {
            let entry = match &a.id {
                Some(_) if a.left(stored, &left_at) => {
                    if !hold_places {
                        continue;
                    }
                    a.named().waiting()
                }
                Some(id) => id.clone(),
                None => a.named().waiting(),
            };
            if !list.contains(&entry) {
                list.push(entry);
            }
        }
        list
    };
    let without = list(false);
    let holds = approvers.is_empty() || (!without.is_empty() && meets(gate, &without));
    if holds {
        without
    } else {
        list(true)
    }
}

/// Whether `list` can give the approvals `gate` asks for. A person who
/// waits counts as one, not as a group.
fn meets(gate: &ApprovalGateRules, list: &[String]) -> bool {
    let counted: Vec<String> = list
        .iter()
        .map(|a| match NamedApproverEntry::parse_waiting(a) {
            Some(n) if n.kind == ApproverKind::Person => n.name,
            _ => a.clone(),
        })
        .collect();
    gate.validate(&counted).is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn person(name: &str, id: Option<&str>, bound_at: i64) -> RecordedApprover {
        RecordedApprover {
            kind: ApproverKind::Person,
            name: name.into(),
            id: id.map(str::to_string),
            bound_at,
        }
    }

    /// Who left stays off the list, comes back only when confirmed again,
    /// and never leaves a list that reads as "no approvers".
    #[test]
    fn a_leaver_stays_off_and_the_list_never_empties() {
        let gate = ApprovalGateRules::default();
        let left = |id: &str| (id == "p_amy").then_some(50);
        let two = [
            person("amy", Some("p_amy"), 10),
            person("bob", Some("p_bob"), 10),
        ];
        assert_eq!(
            approver_list(&two, &gate, &["p_bob".into()], left),
            ["p_bob"]
        );
        // Still listed: the server kept them, and the start does not undo it.
        let both = ["p_amy".to_string(), "p_bob".into()];
        assert_eq!(approver_list(&two, &gate, &both, left), both);
        // Confirmed again after they left.
        let again = [person("amy", Some("p_amy"), 60)];
        assert_eq!(approver_list(&again, &gate, &[], left), ["p_amy"]);
        // Alone, or needed for the count: their place is held.
        assert_eq!(approver_list(&two[..1], &gate, &[], left), ["~person:amy"]);
        let needs_two = ApprovalGateRules {
            required_approvals: Some(2),
            ..gate
        };
        assert_eq!(
            approver_list(&two, &needs_two, &["p_bob".into()], left),
            ["~person:amy", "p_bob"]
        );
    }
}
