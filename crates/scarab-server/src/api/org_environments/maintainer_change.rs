//! What a maintainer of an Environment does (ADR-0103): replace its baseline
//! protection rules, approvers included, and nothing else.
//!
//! A maintainer acts from a browser session only. No API token, connected
//! app, plugin or CLI session carries it. Each change is confirmed on its
//! own, also when it tightens, and is written with one event in the org's
//! security log.

use scarab_identity::security_event_kind as kind;
use scarab_identity::{names_a_group, Action, SecurityEvent};
use scarab_project::{
    EnvironmentMaintainerStore, EnvironmentProtectionRules, Loosening, OrgEnvironment,
    ReplaceWaitingRuns, SelfApproval, UnknownStarter, WritePrecondition,
};

use super::EnvironmentProtectionRulesDto;
use crate::auth::{authorize_caller, Caller};
use crate::base::error::ApiError;
use crate::base::orgs::rbac_scope;
use crate::base::people::People;
use crate::govern::state::GovernState;
use crate::step_up::ops::{self, Op};
use crate::step_up::GuardCtx;

/// What lets a caller replace an Environment's baseline.
pub(super) enum BaselineAuthority<'a> {
    /// They administer the Org.
    Admin,
    /// They maintain this Environment, as the store said a moment ago. The
    /// write asks again.
    Maintainer(&'a dyn EnvironmentMaintainerStore),
}

/// Why `caller` may replace the baseline of `org`'s `env`, or the same 403
/// for everyone else, whether the Environment exists or not. The admin
/// question comes first: an admin who is also a maintainer acts as one.
pub(super) async fn baseline_authority<'a>(
    st: &'a GovernState,
    caller: &Caller,
    org: &str,
    env: &str,
) -> Result<BaselineAuthority<'a>, ApiError> {
    let scope = rbac_scope(org, None);
    match authorize_caller(st, caller, Action::Administer, Some(&scope)).await {
        Ok(()) => return Ok(BaselineAuthority::Admin),
        Err(ApiError::Forbidden) => {}
        Err(e) => return Err(e),
    }
    let Some(store) = st.environment_maintainers.as_deref() else {
        return Err(ApiError::Forbidden);
    };
    if !caller.is_browser_session() || !store.maintains(org, env, &caller.principal.subject).await?
    {
        return Err(ApiError::Forbidden);
    }
    Ok(BaselineAuthority::Maintainer(store))
}

/// A maintainer says which rules they read, by their tag: what they confirm
/// is a change from those. `If-Match: *` names none.
pub(super) fn names_rules_read(precondition: &WritePrecondition) -> Result<(), ApiError> {
    match precondition {
        WritePrecondition::Matches(tags) if tags.iter().all(|t| t != "*") => Ok(()),
        _ => Err(ApiError::Coded {
            status: axum::http::StatusCode::PRECONDITION_REQUIRED,
            code: "if_match_required",
            message: "send `If-Match` with the Environment's `ETag`, as you read it: a \
                      maintainer changes the rules they have seen"
                .into(),
        }),
    }
}

/// An event of `caller`'s about `org`'s Environment `env`.
pub(super) fn environment_event(
    caller: &Caller,
    kind: &str,
    op: &Op,
    (org, env): (&str, &str),
    now: i64,
    detail: serde_json::Value,
) -> SecurityEvent {
    let mut event = crate::step_up::caller_event(caller, kind, op, Some(org.to_string()), env, now);
    event.detail = detail;
    event
}

/// A maintainer's replacement of the baseline of `current` with `rules`:
/// `loosenings` and `people` are what the handler found of the change.
pub(super) struct MaintainerChange<'a> {
    pub caller: &'a Caller,
    pub current: &'a OrgEnvironment,
    pub rules: &'a EnvironmentProtectionRules,
    pub loosenings: Vec<Loosening>,
    pub people: &'a People,
}

impl MaintainerChange<'_> {
    /// Confirm and write it. Saving what is stored asks for nothing and
    /// writes nothing.
    pub(super) async fn make(
        self,
        st: &GovernState,
        guard: &GuardCtx,
        store: &dyn EnvironmentMaintainerStore,
    ) -> Result<OrgEnvironment, ApiError> {
        let (current, rules) = (self.current, self.rules);
        if *rules == current.protection {
            guard.unchanged("nothing changes");
            return Ok(current.clone());
        }
        self.added_groups_were_read()?;
        let changes = self.changes();
        guard.require_for_this_change(changes.clone()).await?;
        let now = st.clock.now().await.0;
        let shown = |rules: &EnvironmentProtectionRules| {
            let mut dto: EnvironmentProtectionRulesDto = rules.into();
            for a in &mut dto.approvers {
                *a = self.people.name(a);
            }
            dto
        };
        let mut event = environment_event(
            self.caller,
            kind::ENVIRONMENT_MAINTAINER_RULES_CHANGED,
            &ops::PROTECTION_PUT,
            (&current.org, &current.name),
            now,
            serde_json::json!({
                "changes": changes,
                "old": shown(&current.protection),
                "new": shown(rules),
                "old_approver_ids": current.protection.approvers,
                "new_approver_ids": rules.approvers,
            }),
        );
        event.confirmation_id = guard.confirmation_id();
        store
            .change_baseline_as_maintainer(
                &current.org,
                &current.name,
                &self.caller.principal.subject,
                rules,
                &current.protection,
                now,
                &event,
            )
            .await?
            .ok_or(ApiError::Forbidden)
    }

    /// The prompt says whether they are in a group they add, so each must
    /// have been read. The handler found every one of them in the org
    /// already: one that is missing here is a read that failed.
    fn added_groups_were_read(&self) -> Result<(), ApiError> {
        let before = &self.current.protection.approvers;
        let mut added = self.rules.approvers.iter().filter(|a| !before.contains(a));
        if added.any(|a| names_a_group(a) && !self.people.knows_group(a)) {
            return Err(ApiError::Unavailable(
                "could not read a group you add as an approver; try again".into(),
            ));
        }
        Ok(())
    }

    /// What the maintainer confirms: each way the change loosens, each
    /// approver it adds, themselves and a group they are in said so, and every other setting it
    /// changes. Never empty for a change.
    fn changes(&self) -> Vec<String> {
        let (old, new) = (&self.current.protection, self.rules);
        let me = &self.caller.principal.subject;
        let mut out: Vec<String> = self.loosenings.iter().map(|l| l.what.clone()).collect();
        let before = self.people.ids(&old.approvers);
        for a in &new.approvers {
            let id = self.people.id(a);
            if before.contains(&id) {
                continue;
            }
            let name = self.people.name(a);
            out.push(if id == *me {
                format!("adds you, `{name}`, as an approver")
            } else if self.people.in_group(a, me) {
                format!("adds group `{name}`, which you are in")
            } else {
                format!("adds approver `{name}`")
            });
        }
        if old.allowed_refs != new.allowed_refs {
            let refs: Vec<String> = new.allowed_refs.iter().map(|r| format!("`{r}`")).collect();
            out.push(match refs.is_empty() {
                true => "sets the allowed refs to any ref".to_string(),
                false => format!("sets the allowed refs to {}", refs.join(", ")),
            });
        }
        if old.wait_timer_s != new.wait_timer_s {
            out.push(format!("sets the wait timer to {} s", new.wait_timer_s));
        }
        if !old.require_reason && new.require_reason {
            out.push("requires a reason".to_string());
        }
        let (o, n) = (&old.approval_gate, &new.approval_gate);
        if o.required_approvals != n.required_approvals {
            out.push(match n.required_approvals {
                Some(count) => format!("sets the approvals needed to {count}"),
                None => "needs an approval for every entry of the approver list".to_string(),
            });
        }
        if o.max_approval_age_s != n.max_approval_age_s {
            out.push(format!(
                "sets the maximum approval age to {} s",
                n.max_approval_age_s
            ));
        }
        if o.added_gate_expiry_s != n.added_gate_expiry_s {
            out.push(match n.added_gate_expiry_s {
                Some(s) => format!("sets the added gate's expiry to {s} s"),
                None => "sets no expiry on the added gate".to_string(),
            });
        }
        if o.missing_gate != n.missing_gate {
            out.push(format!(
                "sets what happens to a Run without an approval gate to `{}`",
                n.missing_gate.as_str()
            ));
        }
        if o.replace_waiting_runs != n.replace_waiting_runs
            && n.replace_waiting_runs == ReplaceWaitingRuns::Refuse
        {
            out.push("no longer lets a newer Run replace waiting Runs".to_string());
        }
        if o.self_approval != n.self_approval && n.self_approval == SelfApproval::Refuse {
            out.push("no longer lets the person who started a Run approve it".to_string());
        }
        if o.unknown_starter != n.unknown_starter
            && n.unknown_starter == UnknownStarter::TwoApprovals
        {
            out.push("needs two approvals when it is not known who started a Run".to_string());
        }
        if out.is_empty() {
            out.push("changes the order or the spelling of the approvers".to_string());
        }
        out
    }
}
