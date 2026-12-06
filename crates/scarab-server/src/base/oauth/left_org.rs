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
//!   which and why;
//! - revokes their live API tokens scoped to the org or one of its
//!   Projects.
//!
//! Each removal, and each entry kept, is one event in the org's security
//! log naming the person. A removal that fails is logged; the caller keeps
//! the person's membership row, so the next listing or sign-in tries again.

use std::collections::HashMap;
use std::sync::Arc;

use scarab_identity::security_event_kind as kind;
use scarab_identity::{
    ApiTokenStore, IdentityStore, OrgSecurityEventLog, RbacStore, Scope, SecurityEvent,
};
use scarab_project::{
    EnvironmentGovernanceChange, EnvironmentGovernanceStore, EnvironmentProjectOverlay,
    OrgEnvironmentError, OrgEnvironmentStore,
};

/// The `caller` of every event this writes, and who an Environment it
/// changes was last updated by.
pub const LEFT_ORG_CALLER: &str = "server:forge_membership";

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
}

impl FoundBy {
    fn as_str(self) -> &'static str {
        match self {
            FoundBy::Listing => "listing",
            FoundBy::SignIn => "sign_in",
        }
    }
}

/// Takes away what a person who left an org held there.
pub struct LeftOrg {
    identities: Arc<dyn IdentityStore>,
    rbac: Arc<dyn RbacStore>,
    environments: Arc<dyn OrgEnvironmentStore>,
    governance: Arc<dyn EnvironmentGovernanceStore>,
    tokens: Arc<dyn ApiTokenStore>,
    events: Arc<dyn OrgSecurityEventLog>,
}

/// The person who left, and how that was found, for each event.
struct Leaver<'a> {
    org: &'a str,
    principal: &'a str,
    provider: &'a str,
    found_by: FoundBy,
    now_ms: i64,
}

impl LeftOrg {
    pub fn new(
        identities: Arc<dyn IdentityStore>,
        rbac: Arc<dyn RbacStore>,
        environments: Arc<dyn OrgEnvironmentStore>,
        governance: Arc<dyn EnvironmentGovernanceStore>,
        tokens: Arc<dyn ApiTokenStore>,
        events: Arc<dyn OrgSecurityEventLog>,
    ) -> Self {
        Self {
            identities,
            rbac,
            environments,
            governance,
            tokens,
            events,
        }
    }

    /// `principal` left `org`, as `provider`'s forge said through
    /// `found_by`: delete their imported bindings in it, remove them from its
    /// Environments' approver lists and revoke their API tokens scoped to it.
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
            provider,
            found_by,
            now_ms,
        };
        tracing::warn!(org, principal, provider, found_by = found_by.as_str(), "the forge says a person left the org; removing their imported roles, approver entries and API tokens there");
        // A person stored by handle (before Principal ids) is the same one.
        let names = match self.identities.principal(principal).await {
            Ok(Some(p)) => vec![p.id, p.handle],
            Ok(None) => vec![principal.to_string()],
            Err(e) => {
                tracing::warn!(org, principal, error = %e, "left org: could not read the person");
                return false;
            }
        };
        let bindings = self.bindings(&who, &names).await;
        let approvers = self.approvers(&who).await;
        let tokens = self.tokens(&who).await;
        bindings && approvers && tokens
    }

    async fn bindings(&self, who: &Leaver<'_>, names: &[String]) -> bool {
        let mut ok = true;
        for name in names {
            match self.rbac.drop_org_imports(name, who.org).await {
                Ok(dropped) => {
                    for b in dropped {
                        let target = match &b.scope {
                            Scope::Org(o) => o.clone(),
                            Scope::Project { org, name } => format!("{org}/{name}"),
                        };
                        self.log(
                            who,
                            kind::LEFT_ORG_BINDING_REMOVED,
                            target,
                            serde_json::json!({ "role": b.role.as_str() }),
                        )
                        .await;
                    }
                }
                Err(e) => {
                    tracing::warn!(org = who.org, principal = who.principal, error = %e, "left org: could not delete the person's imported role bindings");
                    ok = false;
                }
            }
        }
        ok
    }

    async fn approvers(&self, who: &Leaver<'_>) -> bool {
        let environments = match self.environments.list_org_environments(who.org).await {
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
            let env = match self.governance.org_environment(who.org, environment).await {
                Ok(Some(env)) => env,
                Ok(None) => return true,
                Err(e) => {
                    tracing::warn!(org = who.org, environment, error = %e, "left org: could not read an Environment");
                    return false;
                }
            };
            let Some(kept) = self.without(who, &env.protection.approvers).await else {
                return false;
            };
            if kept.len() == env.protection.approvers.len() {
                return true;
            }
            // An empty list lets anyone with write approve, and a list
            // shorter than `required_approvals` is released by fewer
            // approvals than the admin asked for (gate counting caps the
            // count at the list's length) and is a baseline the API
            // refuses. Either way the person stays.
            let required = env.protection.approval_gate.required_approvals;
            let reason = if kept.is_empty() {
                Some("no_approver_left")
            } else if required.is_some_and(|n| kept.len() < n as usize) {
                Some("below_required_approvals")
            } else {
                None
            };
            if let Some(reason) = reason {
                self.log(
                    who,
                    kind::LEFT_ORG_APPROVER_KEPT,
                    environment.to_string(),
                    serde_json::json!({
                        "list": "baseline",
                        "reason": reason,
                        "required_approvals": required,
                        "approvers": env.protection.approvers.len(),
                    }),
                )
                .await;
                return true;
            }
            let mut rules = env.protection.clone();
            rules.approvers = kept;
            let change = EnvironmentGovernanceChange::Baseline {
                org: who.org,
                environment,
                rules: &rules,
                expected: Some(&env.protection),
            };
            match self.change(change, who.now_ms).await {
                Ok(true) => {
                    self.log(
                        who,
                        kind::LEFT_ORG_APPROVER_REMOVED,
                        environment.to_string(),
                        serde_json::json!({ "list": "baseline" }),
                    )
                    .await;
                    return true;
                }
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
        let projects = match self
            .governance
            .environment_projects(who.org, environment)
            .await
        {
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
                    .governance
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
            let Some(kept) = self.without(who, &overlay.rules.approvers).await else {
                return false;
            };
            if kept.len() == overlay.rules.approvers.len() {
                return true;
            }
            let detail = serde_json::json!({ "list": "overlay", "project": overlay.project });
            // An overlay's approvers are each required and never counted
            // toward the baseline's `required_approvals`, so removing one
            // lowers no count. Only an empty overlay over a baseline with
            // no approvers loosens the gate.
            if kept.is_empty() && !self.baseline_has_approvers(who, environment).await {
                let mut detail = detail;
                detail["reason"] = "no_approver_left".into();
                self.log(
                    who,
                    kind::LEFT_ORG_APPROVER_KEPT,
                    environment.to_string(),
                    detail,
                )
                .await;
                return true;
            }
            let mut changed = overlay.clone();
            changed.rules.approvers = kept;
            let change = EnvironmentGovernanceChange::ProjectOverlay {
                overlay: &changed,
                expected: Some(Some(&overlay)),
            };
            match self.change(change, who.now_ms).await {
                Ok(true) => {
                    self.log(
                        who,
                        kind::LEFT_ORG_APPROVER_REMOVED,
                        environment.to_string(),
                        detail,
                    )
                    .await;
                    return true;
                }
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
            self.governance.org_environment(who.org, environment).await,
            Ok(Some(env)) if !env.protection.approvers.is_empty()
        )
    }

    /// Write `change`. `Ok(false)` when what is stored changed since it was
    /// read.
    async fn change(
        &self,
        change: EnvironmentGovernanceChange<'_>,
        now_ms: i64,
    ) -> Result<bool, ()> {
        match self
            .governance
            .change_environment_governance(change, LEFT_ORG_CALLER, now_ms)
            .await
        {
            Ok(_) => Ok(true),
            Err(OrgEnvironmentError::Conflict(_)) => Ok(false),
            Err(e) => {
                tracing::warn!(error = %e, "left org: could not write an Environment's approvers");
                Err(())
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
        for p in self.identities.lookup_many(refs).await? {
            out.insert(p.handle.clone(), p.id.clone());
            out.insert(p.id.clone(), p.id);
        }
        Ok(out)
    }

    async fn tokens(&self, who: &Leaver<'_>) -> bool {
        let issued = match self.tokens.list(who.org).await {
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
            match self.tokens.revoke(&t.id, who.now_ms).await {
                // Revoked meanwhile by someone else: nothing to record.
                Ok(false) => {}
                Ok(true) => {
                    self.log(
                        who,
                        kind::LEFT_ORG_TOKEN_REVOKED,
                        t.id.clone(),
                        serde_json::json!({ "name": t.name }),
                    )
                    .await;
                }
                Err(e) => {
                    tracing::warn!(org = who.org, token = %t.id, error = %e, "left org: could not revoke an API token");
                    ok = false;
                }
            }
        }
        ok
    }

    /// One event in the org's log about the person. Best-effort: the
    /// removal it records is made.
    async fn log(
        &self,
        who: &Leaver<'_>,
        kind: &str,
        target: String,
        mut detail: serde_json::Value,
    ) {
        detail["found_by"] = who.found_by.as_str().into();
        detail["provider"] = who.provider.into();
        let event = SecurityEvent {
            seq: 0,
            id: uuid::Uuid::new_v4().simple().to_string(),
            org: Some(who.org.to_string()),
            at: who.now_ms,
            kind: kind.to_string(),
            subject: who.principal.to_string(),
            caller: LEFT_ORG_CALLER.to_string(),
            op: None,
            target: Some(target),
            confirmation_id: None,
            request_id: None,
            passkey_id: None,
            session_hash: None,
            detail,
        };
        if let Err(e) = self.events.append(&event).await {
            tracing::error!(org = who.org, principal = who.principal, kind, error = %e, "left org: the security event could not be recorded");
        }
    }
}
