//! Whether an approval recorded on an Environment approval gate still
//! counts when it is counted: at an approval, and when the wait timer
//! releases the gate (flow audit 0.14.0 L9).
//!
//! An approval counts while its approver holds Write or higher on the Run's
//! Project, read from the live role bindings (the Project's name matched
//! ignoring case, an Org role inherited) and from the owners entries that
//! name them by id or handle. An owners entry that matches only a verified
//! email is matched at sign-in and can't be checked here: while the
//! install has one, an approver with no binding still counts. An approval
//! given before the org's security log recorded that its approver left the
//! org and was kept on the Environment's approver list does not count.

use scarab_engine::{EventKind, EventPayload, StepId};
use scarab_identity::{
    Action, IdentityStore, OrgSecurityEventLog, RbacStore, Scope, SecurityEventFilter,
};

/// Why an approval does not count.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Uncounted {
    /// No binding or owners entry gives the approver Write on the Project.
    NoWrite,
    /// The approver left the org after approving, and stays on the
    /// approver list only so the list is not emptied or lowered.
    LeftOrg,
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
        let mut out: Vec<UncountedApproval> = Vec::new();
        for by in &current {
            let approver = people.id(by);
            if out.iter().any(|u| u.approver == approver) {
                continue;
            }
            // When this approval was given: its latest record is in the
            // current wait, an approval being recorded once per wait.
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
            let why = if self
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

    /// Whether `approver` holds Write or higher on `org/project` now.
    async fn holds_write(&self, org: &str, project: &str, approver: &str) -> Result<bool, String> {
        if self
            .owners
            .iter()
            .any(|o| crate::base::oauth::is_email_owner_entry(o))
        {
            return Ok(true);
        }
        let names = principal_names(self.identities, approver).await;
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
        let names = principal_names(self.identities, approver).await;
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

/// `subject`'s names: its id, its handle, and the ids and handles of the
/// Principals merged into it. An owners entry is typed as a handle and may
/// be an id (ADR-0080 §4). A store failure leaves the names it could not
/// read out, which only ever costs authority.
pub(crate) async fn principal_names(
    identities: Option<&dyn IdentityStore>,
    subject: &str,
) -> Vec<String> {
    let mut names = vec![subject.to_string()];
    if let Some(store) = identities {
        if let Ok(Some(p)) = store.principal(subject).await {
            names.push(p.handle);
        }
        for a in store.aliases_of(subject).await.unwrap_or_default() {
            names.push(a.id);
            names.push(a.handle);
        }
    }
    names
}
