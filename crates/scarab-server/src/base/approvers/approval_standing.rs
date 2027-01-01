//! Whether an approval recorded on an Environment approval gate still
//! counts when it is counted: at an approval, and when the wait timer
//! releases the gate (flow audit 0.14.0 L9). A launch behind a gate whose
//! rules name a group asks the same, so that who approved is counted by one
//! list at both.
//!
//! An approval counts while its approver holds Write or higher on the Run's
//! Project, read from the live role bindings (the Project's name matched
//! ignoring case, an Org role inherited) and from the owners entries that
//! name them by id or handle. An owners entry that matches only a verified
//! email is matched at sign-in and can't be checked here: while the
//! install has one, an approver with no binding still counts. An approval
//! given before the org's security log recorded that its approver left the
//! org and was kept on the Environment's approver list does not count; one
//! given again after that is judged by the Write rule alone, at the
//! approval and at the timer release (pre-release verification 0.14.0 F4).
//! An approval of a person whose access was removed never counts.

use std::sync::Arc;

use scarab_engine::{DeployContext, EventKind, EventPayload, StepId};
use scarab_identity::{
    Action, IdentityStore, OrgSecurityEventLog, RbacStore, Scope, SecurityEventFilter,
};

use crate::base::approvers::Approvers;

/// Why an approval does not count.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Uncounted {
    /// No binding or owners entry gives the approver Write on the Project.
    NoWrite,
    /// The approver left the org after approving, and stays on the
    /// approver list only so the list is not emptied or lowered.
    LeftOrg,
    /// An install-wide Owner removed the approver's access.
    Removed,
}

/// The stores an approver's standing is read from.
#[derive(Clone, Copy)]
pub(crate) struct ApproverStanding<'a> {
    pub rbac: Option<&'a dyn RbacStore>,
    pub identities: Option<&'a dyn IdentityStore>,
    /// The configured owners entries of every login provider.
    pub owners: &'a [String],
    pub security_events: Option<&'a dyn OrgSecurityEventLog>,
}

/// The stores of an [`ApproverStanding`], as a launch decorator holds them.
#[derive(Clone)]
pub(crate) struct ApproverStandingStores {
    pub rbac: Arc<dyn RbacStore>,
    /// The configured owners entries of every login provider.
    pub owners: Vec<String>,
    pub security_events: Arc<dyn OrgSecurityEventLog>,
}

/// What a launch and a wait timer's release judge recorded approvals by: who
/// the approvers are, and whether each one who approved still counts.
#[derive(Clone, Copy)]
pub(crate) struct RecordedApprovals<'a> {
    pub approvers: Approvers<'a>,
    /// `None` (authentication off, or a hand-built executor) counts every
    /// approval of an approver on the list.
    pub standing: Option<&'a ApproverStandingStores>,
}

impl RecordedApprovals<'_> {
    /// The approvals of gate `step`'s current wait in `events` that still
    /// count (ids), and why each other one does not, naming its approver by
    /// handle. A store error is an error: nobody is counted on a guess.
    pub(crate) async fn counted(
        &self,
        events: &[EventKind],
        step: &StepId,
        ctx: &DeployContext,
    ) -> Result<(Vec<String>, Vec<String>), String> {
        let identities = self.approvers.identities;
        let mut counted = crate::base::people::canonical_ids(
            identities,
            &scarab_engine::gate_approvers(events, step),
        )
        .await;
        let Some(stores) = self.standing else {
            return Ok((counted, Vec::new()));
        };
        let standing = ApproverStanding {
            rbac: Some(stores.rbac.as_ref()),
            identities,
            owners: &stores.owners,
            security_events: Some(stores.security_events.as_ref()),
        };
        let uncounted = standing
            .uncounted(events, step, &ctx.org, &ctx.project, &ctx.environment)
            .await?;
        counted.retain(|a| !uncounted.iter().any(|u| &u.approver == a));
        let people = crate::base::people::People::lookup(
            identities,
            uncounted.iter().map(|u| u.approver.as_str()),
        )
        .await;
        let reasons = uncounted
            .iter()
            .map(|u| u.reason(&people.handle(&u.approver), &ctx.org, &ctx.project))
            .collect();
        Ok((counted, reasons))
    }
}

/// One approval of the gate's current wait that does not count.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct UncountedApproval {
    /// The approver's id.
    pub approver: String,
    pub why: Uncounted,
}

impl UncountedApproval {
    /// Why, in words naming the approver by `handle`: what a refusal and a
    /// decision show.
    pub fn reason(&self, handle: &str, org: &str, project: &str) -> String {
        match self.why {
            Uncounted::NoWrite => format!(
                "the approval of `{handle}` does not count: `{handle}` no longer holds Write on \
                 `{org}/{project}`"
            ),
            Uncounted::LeftOrg => format!(
                "the approval of `{handle}` does not count: `{handle}` left the org `{org}` after \
                 approving"
            ),
            Uncounted::Removed => format!(
                "the approval of `{handle}` does not count: their access to this Scarab was removed"
            ),
        }
    }
}

impl ApproverStanding<'_> {
    /// The approvals of gate `step`'s current wait in `events` that do not
    /// count, for the Run's `org`, `project` and `environment`. A store
    /// error is an error: an approval is not counted on a guess.
    pub async fn uncounted(
        &self,
        events: &[EventKind],
        step: &StepId,
        org: &str,
        project: &str,
        environment: &str,
    ) -> Result<Vec<UncountedApproval>, String> {
        let current = scarab_engine::gate_approvers(events, step);
        let people = crate::base::people::People::lookup(
            self.identities,
            current.iter().map(String::as_str),
        )
        .await;
        let removed = self.removed(&current).await?;
        let mut out: Vec<UncountedApproval> = Vec::new();
        for by in &current {
            let approver = people.id(by);
            if out.iter().any(|u| u.approver == approver) {
                continue;
            }
            // When this approval was given: its latest record in the
            // current wait. An approval is recorded once per wait, and
            // again when one that stopped counting is given again
            // (`record_gate_approval_again`).
            let approved_at = events
                .iter()
                .rev()
                .find_map(|e| match &e.kind {
                    EventPayload::GateApproved { step: s, by: b, .. } if s == step && b == by => {
                        Some(e.at.0)
                    }
                    _ => None,
                })
                .unwrap_or(i64::MIN);
            // Before the rule on owners entries, one of which passes anybody
            // when it names an email.
            let why = if removed.contains(&approver) {
                Some(Uncounted::Removed)
            } else if self
                .left_org_after(org, environment, &approver, approved_at)
                .await?
            {
                Some(Uncounted::LeftOrg)
            } else if !self.holds_write(org, project, &approver).await? {
                Some(Uncounted::NoWrite)
            } else {
                None
            };
            if let Some(why) = why {
                out.push(UncountedApproval { approver, why });
            }
        }
        Ok(out)
    }

    /// The ids among `approvers` of people whose access was removed.
    async fn removed(&self, approvers: &[String]) -> Result<Vec<String>, String> {
        let Some(store) = self.identities.filter(|_| !approvers.is_empty()) else {
            return Ok(Vec::new());
        };
        let people = store
            .lookup_many(approvers)
            .await
            .map_err(|e| format!("identities: {e}"))?;
        Ok(people
            .into_iter()
            .filter(|p| p.removed_at.is_some())
            .map(|p| p.id)
            .collect())
    }

    /// Whether `approver` holds Write or higher on `org/project` now.
    async fn holds_write(&self, org: &str, project: &str, approver: &str) -> Result<bool, String> {
        if self
            .owners
            .iter()
            .any(|o| crate::base::config::is_email_owner_entry(o))
        {
            return Ok(true);
        }
        let names = crate::base::people::principal_names(self.identities, approver)
            .await
            .map_err(|e| format!("identities: {e}"))?;
        if self.owners.iter().any(|o| names.iter().any(|n| n == o)) {
            return Ok(true);
        }
        let Some(rbac) = self.rbac else {
            return Ok(false);
        };
        let scope = Scope::Project {
            org: org.to_string(),
            name: project.to_string(),
        };
        let role = rbac
            .role_of(approver, &scope)
            .await
            .map_err(|e| format!("role bindings: {e}"))?;
        Ok(role.is_some_and(|r| r.allows(Action::Write)))
    }

    /// Whether the org's security log recorded, after `approved_at`, that
    /// `approver` left `org` and was kept on `environment`'s approvers.
    async fn left_org_after(
        &self,
        org: &str,
        environment: &str,
        approver: &str,
        approved_at: i64,
    ) -> Result<bool, String> {
        let Some(log) = self.security_events else {
            return Ok(false);
        };
        let names = crate::base::people::principal_names(self.identities, approver)
            .await
            .map_err(|e| format!("identities: {e}"))?;
        let filter = SecurityEventFilter {
            org: Some(org.to_string()),
            subject: Some(approver.to_string()),
            subject_aliases: names.into_iter().filter(|n| n != approver).collect(),
            kinds: vec![scarab_identity::security_event_kind::LEFT_ORG_APPROVER_KEPT.to_string()],
            from_at: Some(approved_at.saturating_add(1)),
            to_at: None,
            target_contains: Some(environment.to_string()),
            before_seq: None,
            limit: 100,
        };
        let events = log
            .list(&filter)
            .await
            .map_err(|e| format!("security log: {e}"))?;
        Ok(events
            .iter()
            .any(|e| e.target.as_deref() == Some(environment)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use scarab_identity::{Placeholder, ProviderIdentity};

    /// Pre-release verification 0.14.0 F5: carol holds Write only through
    /// an owners entry naming her handle, and the identity store cannot be
    /// read. Whether she holds Write, and whether she left the org, are
    /// errors, not a verdict: the approve route answers 503 and the timer
    /// release tries again at its next tick.
    /// Kills: a store error read as "no names", which fails the gate for
    /// good (no Write) or hides a kept leaver's event (counts her).
    #[tokio::test]
    async fn an_identity_store_error_is_an_error_not_a_verdict() {
        let store = scarab_testkit::InMemoryIdentities::new();
        let carol = store
            .sign_in(
                &ProviderIdentity {
                    provider: "github".into(),
                    external_id: "3".into(),
                    handle: "carol".into(),
                    email: None,
                    email_verified: false,
                    display_name: None,
                },
                "github:carol",
                Placeholder::Never,
                0,
            )
            .await
            .unwrap();
        let log = scarab_testkit::InMemorySecurityEvents::new();
        let owners = vec!["github:carol".to_string()];
        let standing = ApproverStanding {
            rbac: None,
            identities: Some(&store),
            owners: &owners,
            security_events: Some(&log),
        };
        assert_eq!(
            standing.holds_write("acme", "web", &carol.id).await,
            Ok(true)
        );
        store.fail_reads(true);
        assert!(standing
            .holds_write("acme", "web", &carol.id)
            .await
            .is_err());
        assert!(standing
            .left_org_after("acme", "prod", &carol.id, 0)
            .await
            .is_err());
    }
}
