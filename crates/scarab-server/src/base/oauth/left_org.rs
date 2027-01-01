//! What the server takes away from someone the forge says has left an org
//! (flow audit 0.14.0 M9).
//!
//! A person leaves an org when a real answer from the forge drops their
//! membership row for it: the background listing of a busy host
//! ([`super::org_listing`]) no longer lists them, or a sign-in's check says
//! they are not a member ([`super::forge_orgs`]). An answer that is not
//! one (a failed listing, an org whose members nothing can check, an empty
//! listing) takes nothing away. Someone who never had a row (an outside
//! collaborator a forge import seeded) never leaves.
//!
//! When they leave, and hold no row for the org through another login
//! provider, the server:
//!
//! - deletes the role bindings in the org that a forge import seeded for
//!   them. Bindings an admin granted stay;
//! - removes them from the approver lists of the org's Environments: each
//!   baseline, and each Project's overlay. It does not empty a baseline,
//!   nor an overlay over an empty baseline: an Environment with no
//!   approvers lets anyone with write approve. Nor does it leave a baseline
//!   with fewer approvers than its `required_approvals`: 2 of `[alice,
//!   bob]` would become alice alone. Those entries stay, and the log says
//!   which and why. A list that still names a group is shortened all the
//!   same: its count is one of people, whom the group may supply;
//! - removes them from the org's groups, also as a group's last member: a
//!   group with no members is met by nobody, so its gates hold;
//! - ends their grants as a maintainer of the org's Environments;
//! - revokes their live API tokens scoped to the org or one of its
//!   Projects.
//!
//! Each removal, and each entry kept, is one event in the org's security
//! log naming the person. A removal commits with its event in one
//! transaction, so a removal the log cannot record is not made. A removal
//! or an event that fails is logged; the caller keeps the person's
//! membership row, so the next listing or sign-in tries again.
//!
//! When an install-wide Owner removes a person ([`super::person_access`]),
//! their roles and tokens are gone already, and [`LeftOrg::off_lists`] takes
//! them off the lists by the same rules.

use std::collections::HashMap;
use std::sync::Arc;

use scarab_db_postgres::{ApproverList, PostgresDb};
use scarab_identity::security_event_kind as kind;
use scarab_identity::{
    names_a_group, ApiTokenStore, ChangeRecord, IdentityStore, OrgSecurityEventLog, Scope,
    SecurityEvent,
};
use scarab_project::{
    EnvironmentGovernanceStore, EnvironmentProjectOverlay, OrgEnvironmentError, OrgEnvironmentStore,
};

/// The `caller` of every event this writes, and who an Environment it
/// changes was last updated by.
pub const LEFT_ORG_CALLER: &str = "server:forge_membership";

/// The same, for a person an install-wide Owner removed.
pub(super) const REMOVED_BY_OWNER_CALLER: &str = "server:access_removed";

/// How often a governance write is tried again when an admin's write lands
/// between its read and its write.
const ATTEMPTS: usize = 3;

/// What found that the person left.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FoundBy {
    /// The background listing of the org's members.
    Listing,
    /// The forge's answer at the person's sign-in.
    SignIn,
    /// No forge: an install-wide Owner removed the person, at `since`. Asked
    /// again, an entry that is kept is recorded once.
    RemovedByOwner { since: i64 },
}

impl FoundBy {
    fn as_str(self) -> &'static str {
        match self {
            FoundBy::Listing => "listing",
            FoundBy::SignIn => "sign_in",
            FoundBy::RemovedByOwner { .. } => "removed_by_owner",
        }
    }

    fn caller(self) -> &'static str {
        match self {
            FoundBy::Listing | FoundBy::SignIn => LEFT_ORG_CALLER,
            FoundBy::RemovedByOwner { .. } => REMOVED_BY_OWNER_CALLER,
        }
    }
}

/// Takes away what a person who left an org held there. On Postgres: each
/// removal and its security event are one transaction.
pub struct LeftOrg {
    db: Arc<PostgresDb>,
}

/// The person who left, and how that was found, for each event.
struct Leaver<'a> {
    org: &'a str,
    principal: &'a str,
    /// The login provider whose forge said so; `None` for one removed here.
    provider: Option<&'a str>,
    found_by: FoundBy,
    now_ms: i64,
}

impl Leaver<'_> {
    /// The event, in the org's log, of one thing taken from (or kept for)
    /// the person.
    fn event(&self, kind: &str, target: String, mut detail: serde_json::Value) -> SecurityEvent {
        detail["found_by"] = self.found_by.as_str().into();
        if let Some(provider) = self.provider {
            detail["provider"] = provider.into();
        }
        SecurityEvent {
            seq: 0,
            id: uuid::Uuid::new_v4().simple().to_string(),
            org: Some(self.org.to_string()),
            at: self.now_ms,
            kind: kind.to_string(),
            subject: self.principal.to_string(),
            caller: self.found_by.caller().to_string(),
            op: None,
            target: Some(target),
            confirmation_id: None,
            request_id: None,
            passkey_id: None,
            session_hash: None,
            detail,
        }
    }
}

impl LeftOrg {
    pub fn new(db: Arc<PostgresDb>) -> Self {
        Self { db }
    }

    /// `principal` left `org`, as `provider`'s forge said through
    /// `found_by`: delete their imported bindings in it, remove them from its
    /// Environments' approver lists and its groups, end what they maintain
    /// there and revoke their API tokens scoped to it.
    /// `false` when any part failed (each failure is logged): the caller
    /// keeps the membership row, so a later answer tries again.
    pub async fn left(
        &self,
        org: &str,
        principal: &str,
        provider: &str,
        found_by: FoundBy,
        now_ms: i64,
    ) -> bool {
        let who = Leaver {
            org,
            principal,
            provider: Some(provider),
            found_by,
            now_ms,
        };
        tracing::warn!(org, principal, provider, found_by = found_by.as_str(), "the forge says a person left the org; removing their imported roles, approver entries, group memberships, maintained Environments and API tokens there");
        // A person stored by handle (before Principal ids) is the same one.
        let names = match self.db.principal(principal).await {
            Ok(Some(p)) => vec![p.id, p.handle],
            Ok(None) => vec![principal.to_string()],
            Err(e) => {
                tracing::warn!(org, principal, error = %e, "left org: could not read the person");
                return false;
            }
        };
        let bindings = self.bindings(&who, &names).await;
        let lists = self.lists(&who).await;
        let tokens = self.tokens(&who).await;
        bindings && lists && tokens
    }

    /// An install-wide Owner removed `principal` at `since`: take them off
    /// `org`'s approver lists and groups, and end what they maintain there.
    /// What fails is logged, and is done by asking again.
    pub(super) async fn off_lists(&self, org: &str, principal: &str, since: i64, now_ms: i64) {
        let who = Leaver {
            org,
            principal,
            provider: None,
            found_by: FoundBy::RemovedByOwner { since },
            now_ms,
        };
        self.lists(&who).await;
    }

    async fn lists(&self, who: &Leaver<'_>) -> bool {
        let approvers = self.approvers(who).await;
        let groups = self.groups(who).await;
        let maintains = self.maintains(who).await;
        approvers && groups && maintains
    }

    async fn bindings(&self, who: &Leaver<'_>, names: &[String]) -> bool {
        let event = |b: &scarab_identity::Binding| {
            let target = match &b.scope {
                Scope::Org(o) => o.clone(),
                Scope::Project { org, name } => format!("{org}/{name}"),
            };
            who.event(
                kind::LEFT_ORG_BINDING_REMOVED,
                target,
                serde_json::json!({ "role": b.role.as_str() }),
            )
        };
        let mut ok = true;
        for name in names {
            if let Err(e) = self
                .db
                .drop_org_imports_recorded(name, who.org, &event)
                .await
            {
                tracing::warn!(org = who.org, principal = who.principal, error = %e, "left org: could not delete the person's imported role bindings with their events");
                ok = false;
            }
        }
        ok
    }

    async fn groups(&self, who: &Leaver<'_>) -> bool {
        let event = |id: &str, name: &str| {
            who.event(
                kind::LEFT_ORG_GROUP_MEMBER_REMOVED,
                name.to_string(),
                serde_json::json!({ "group": id }),
            )
        };
        match self
            .db
            .leave_org_groups_recorded(who.org, who.principal, &event)
            .await
        {
            Ok(_) => true,
            Err(e) => {
                tracing::warn!(org = who.org, principal = who.principal, error = %e, "left org: could not remove the person from the org's groups with their events");
                false
            }
        }
    }

    async fn maintains(&self, who: &Leaver<'_>) -> bool {
        let event = |environment: &str| {
            who.event(
                kind::LEFT_ORG_ENVIRONMENT_MAINTAINER_REMOVED,
                environment.to_string(),
                serde_json::json!({}),
            )
        };
        match self
            .db
            .leave_org_maintainers_recorded(who.org, who.principal, &event)
            .await
        {
            Ok(_) => true,
            Err(e) => {
                tracing::warn!(org = who.org, principal = who.principal, error = %e, "left org: could not end what the person maintains with its events");
                false
            }
        }
    }

    async fn approvers(&self, who: &Leaver<'_>) -> bool {
        let environments = match self.db.list_org_environments(who.org).await {
            Ok(all) => all,
            Err(e) => {
                tracing::warn!(org = who.org, error = %e, "left org: could not list the org's Environments");
                return false;
            }
        };
        let mut ok = true;
        for env in environments {
            ok &= self.baseline(who, &env.name).await;
            ok &= self.overlays(who, &env.name).await;
        }
        ok
    }

    /// Remove the person from `environment`'s baseline approvers, unless
    /// they are its only one or the list would be shorter than its
    /// `required_approvals`.
    async fn baseline(&self, who: &Leaver<'_>, environment: &str) -> bool {
        for _ in 0..ATTEMPTS {
            let env = match self.db.org_environment(who.org, environment).await {
                Ok(Some(env)) => env,
                Ok(None) => return true,
                Err(e) => {
                    tracing::warn!(org = who.org, environment, error = %e, "left org: could not read an Environment");
                    return false;
                }
            };
            let from = &env.protection.approvers;
            let Some(kept) = self.without(who, from).await else {
                return false;
            };
            if kept.len() == from.len() {
                return true;
            }
            // An empty list lets anyone with write approve, and a list
            // shorter than `required_approvals` is released by fewer
            // approvals than the admin asked for (gate counting caps the
            // count at the list's length) and is a baseline the API
            // refuses. Either way the person stays. With a group in the
            // list the count is not capped.
            let required = env.protection.approval_gate.required_approvals;
            let reason = if kept.is_empty() {
                Some("no_approver_left")
            } else if required.is_some_and(|n| kept.len() < n as usize)
                && !kept.iter().any(|a| names_a_group(a))
            {
                Some("below_required_approvals")
            } else {
                None
            };
            if let Some(reason) = reason {
                let detail = serde_json::json!({
                    "list": "baseline",
                    "reason": reason,
                    "required_approvals": required,
                    "approvers": from.len(),
                });
                return self.kept(who, environment, detail).await;
            }
            let list = ApproverList::Baseline {
                org: who.org,
                environment,
                required_approvals: required,
            };
            let event = who.event(
                kind::LEFT_ORG_APPROVER_REMOVED,
                environment.to_string(),
                serde_json::json!({ "list": "baseline" }),
            );
            match self.rewrite(who, list, from, &kept, &event).await {
                Ok(true) => return true,
                Ok(false) => continue,
                Err(()) => return false,
            }
        }
        tracing::warn!(org = who.org, environment, "left org: the Environment's baseline kept changing; the person stays one of its approvers until the next try");
        false
    }

    /// Remove the person from each Project overlay's approvers in
    /// `environment`, unless that empties an overlay over a baseline with
    /// no approvers.
    async fn overlays(&self, who: &Leaver<'_>, environment: &str) -> bool {
        let projects = match self.db.environment_projects(who.org, environment).await {
            Ok(p) => p,
            Err(OrgEnvironmentError::NotFound { .. }) => return true,
            Err(e) => {
                tracing::warn!(org = who.org, environment, error = %e, "left org: could not list an Environment's Project overlays");
                return false;
            }
        };
        let mut ok = true;
        for record in projects {
            if let Some(overlay) = record.overlay {
                ok &= self.overlay(who, environment, overlay).await;
            }
        }
        ok
    }

    async fn overlay(
        &self,
        who: &Leaver<'_>,
        environment: &str,
        mut overlay: EnvironmentProjectOverlay,
    ) -> bool {
        for attempt in 0..ATTEMPTS {
            if attempt > 0 {
                // Read again after a conflict.
                match self
                    .db
                    .deploy_governance(who.org, &overlay.project, environment)
                    .await
                {
                    Ok(Some(g)) => match g.overlay {
                        Some(o) => overlay = o,
                        None => return true,
                    },
                    Ok(None) => return true,
                    Err(e) => {
                        tracing::warn!(org = who.org, environment, project = %overlay.project, error = %e, "left org: could not read an overlay");
                        return false;
                    }
                }
            }
            let from = &overlay.rules.approvers;
            let Some(kept) = self.without(who, from).await else {
                return false;
            };
            if kept.len() == from.len() {
                return true;
            }
            let detail = serde_json::json!({ "list": "overlay", "project": overlay.project });
            // An overlay's approvers are each required and never counted
            // toward the baseline's `required_approvals`, so removing one
            // lowers no count. Only an empty overlay over a baseline with
            // no approvers loosens the gate; the write below is made only
            // while the baseline still names one.
            if kept.is_empty() && !self.baseline_has_approvers(who, environment).await {
                let mut detail = detail;
                detail["reason"] = "no_approver_left".into();
                return self.kept(who, environment, detail).await;
            }
            let list = ApproverList::Overlay {
                org: who.org,
                environment,
                project: &overlay.project,
                while_baseline_names_approvers: kept.is_empty(),
            };
            let event = who.event(
                kind::LEFT_ORG_APPROVER_REMOVED,
                environment.to_string(),
                detail,
            );
            match self.rewrite(who, list, from, &kept, &event).await {
                Ok(true) => return true,
                Ok(false) => continue,
                Err(()) => return false,
            }
        }
        tracing::warn!(org = who.org, environment, project = %overlay.project, "left org: the overlay kept changing; the person stays one of its approvers until the next try");
        false
    }

    /// Whether `environment`'s baseline names any approver. A failed read
    /// answers no, so the overlay entry stays.
    async fn baseline_has_approvers(&self, who: &Leaver<'_>, environment: &str) -> bool {
        matches!(
            self.db.org_environment(who.org, environment).await,
            Ok(Some(env)) if !env.protection.approvers.is_empty()
        )
    }

    /// Write `list`'s approvers `kept` in place of `from`, with `event`.
    /// `Ok(false)` when what is stored changed since it was read.
    async fn rewrite(
        &self,
        who: &Leaver<'_>,
        list: ApproverList<'_>,
        from: &[String],
        kept: &[String],
        event: &SecurityEvent,
    ) -> Result<bool, ()> {
        match self
            .db
            .rewrite_approvers_recorded(list, from, kept, who.found_by.caller(), who.now_ms, event)
            .await
        {
            Ok(written) => Ok(written),
            Err(OrgEnvironmentError::Conflict(_)) => Ok(false),
            Err(e) => {
                tracing::warn!(error = %e, "left org: could not write an Environment's approvers with their event");
                Err(())
            }
        }
    }

    /// Record that the person stays on `environment`'s list. Nothing was
    /// changed, so an event that cannot be recorded is tried again with
    /// the membership row the caller keeps.
    async fn kept(&self, who: &Leaver<'_>, environment: &str, detail: serde_json::Value) -> bool {
        let event = who.event(
            kind::LEFT_ORG_APPROVER_KEPT,
            environment.to_string(),
            detail,
        );
        if let FoundBy::RemovedByOwner { since } = who.found_by {
            match self.db.recorded_since(&event, since).await {
                Ok(true) => return true,
                Ok(false) => {}
                Err(e) => {
                    tracing::warn!(org = who.org, principal = who.principal, environment, error = %e, "left org: could not read whether an approver kept is recorded");
                    return false;
                }
            }
        }
        match OrgSecurityEventLog::append(self.db.as_ref(), &event).await {
            Ok(_) => true,
            Err(e) => {
                tracing::warn!(org = who.org, principal = who.principal, environment, error = %e, "left org: could not record an approver kept");
                false
            }
        }
    }

    /// `approvers` without the person, whatever form each entry names them
    /// in (an id or a handle; a merge is not followed, as approval counting
    /// does not follow it). `None` when the names could not be read.
    async fn without(&self, who: &Leaver<'_>, approvers: &[String]) -> Option<Vec<String>> {
        if approvers.is_empty() {
            return Some(Vec::new());
        }
        let ids = match self.ids(approvers).await {
            Ok(ids) => ids,
            Err(e) => {
                tracing::warn!(org = who.org, error = %e, "left org: could not read the people an approver list names");
                return None;
            }
        };
        Some(
            approvers
                .iter()
                .filter(|a| ids.get(a.as_str()).map(String::as_str).unwrap_or(a) != who.principal)
                .cloned()
                .collect(),
        )
    }

    /// Each of `refs` that names a Principal, mapped to its id.
    async fn ids(
        &self,
        refs: &[String],
    ) -> Result<HashMap<String, String>, scarab_identity::IdentityError> {
        let mut out = HashMap::new();
        for p in self.db.lookup_many(refs).await? {
            out.insert(p.handle.clone(), p.id.clone());
            out.insert(p.id.clone(), p.id);
        }
        Ok(out)
    }

    async fn tokens(&self, who: &Leaver<'_>) -> bool {
        let issued = match ApiTokenStore::list(self.db.as_ref(), who.org).await {
            Ok(t) => t,
            Err(e) => {
                tracing::warn!(org = who.org, error = %e, "left org: could not list the org's API tokens");
                return false;
            }
        };
        let owners: Vec<String> = issued.iter().map(|t| t.owner_subject.clone()).collect();
        let ids = match self.ids(&owners).await {
            Ok(ids) => ids,
            Err(e) => {
                tracing::warn!(org = who.org, error = %e, "left org: could not read the owners of the org's API tokens");
                return false;
            }
        };
        let mut ok = true;
        for t in issued {
            let owner = ids
                .get(&t.owner_subject)
                .map(String::as_str)
                .unwrap_or(&t.owner_subject);
            if owner != who.principal || !t.is_live(who.now_ms) {
                continue;
            }
            let event = who.event(
                kind::LEFT_ORG_TOKEN_REVOKED,
                t.id.clone(),
                serde_json::json!({ "name": t.name }),
            );
            // `false`: revoked meanwhile by someone else, nothing recorded.
            let record = ChangeRecord::required(event);
            let revoked =
                ApiTokenStore::revoke(self.db.as_ref(), &t.id, who.now_ms, Some(&record)).await;
            if let Err(e) = revoked {
                tracing::warn!(org = who.org, token = %t.id, error = %e, "left org: could not revoke an API token with its event");
                ok = false;
            }
        }
        ok
    }
}
