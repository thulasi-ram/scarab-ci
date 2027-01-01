//! Removing a person from the whole install, and letting them back in
//! (ADR-0111 §3).
//!
//! Their access ends in one transaction
//! ([`PostgresDb::remove_access`]): sessions, API tokens, connected apps,
//! roles and passkeys. Then each org that still names them on an approver
//! list, in a group or as a maintainer takes them off it, as it does for
//! someone who left the org on the forge ([`LeftOrg::off_lists`]). What of that
//! failed is done by asking again; nobody signs in or approves as them
//! meanwhile.

use std::collections::BTreeSet;
use std::sync::Arc;

use scarab_db_postgres::{
    AccessChange, AccessEnded, AccessHeld, AccessRemoval, AccessReview, AccessReviewOf, NamedIn,
    OrgAccessEnded, OwnerCandidate, Place, PostgresDb, RemovedPerson,
};
use scarab_identity::security_event_kind as kind;
use scarab_identity::{IdentityError, SecurityEvent};
use tokio::sync::{mpsc, SemaphorePermit};

use super::left_org::{LeftOrg, REMOVED_BY_OWNER_CALLER};

/// Who an event about a person the owners list brought back names as its
/// caller.
const OWNERS_LIST_CALLER: &str = "server:owners_list";

/// Ends and restores a person's access. On Postgres: the change and its
/// events are one transaction.
pub struct PersonAccess {
    db: Arc<PostgresDb>,
    left_org: LeftOrg,
}

/// What removing somebody did.
pub(crate) struct Removal {
    pub ended: AccessEnded,
    /// Where they are named now: what was kept on purpose, and what is not
    /// done yet. `None` when that could not be read.
    pub named_in: Option<Vec<NamedIn>>,
}

impl PersonAccess {
    pub fn new(db: Arc<PostgresDb>) -> Self {
        Self {
            left_org: LeftOrg::new(db.clone()),
            db,
        }
    }

    /// What `principal` holds at `now_ms`, and every list that names them.
    pub(crate) async fn held(
        &self,
        principal: &str,
        now_ms: i64,
    ) -> Result<(AccessHeld, Vec<NamedIn>), IdentityError> {
        let held = self.db.access_held(principal, now_ms).await?;
        let named_in = self.db.named_in(&[principal.to_string()]).await?;
        Ok((held, named_in))
    }

    /// Remove `principal`. `asked` is the event of the person who asked, its
    /// kind, subject and time filled in; each event here is made from it.
    pub(crate) async fn remove(
        &self,
        principal: &str,
        asked: &SecurityEvent,
    ) -> Result<Removal, IdentityError> {
        let install_wide = |ended: &AccessEnded| with_detail(asked, ended.detail());
        // In the org's own log it is an event about the person, as the other
        // events of somebody who left are.
        let in_org = |org: &str, ended: OrgAccessEnded| SecurityEvent {
            id: uuid::Uuid::new_v4().simple().to_string(),
            org: Some(org.to_string()),
            kind: kind::LEFT_ORG_ACCESS_REMOVED.to_string(),
            subject: principal.to_string(),
            caller: REMOVED_BY_OWNER_CALLER.to_string(),
            target: Some(org.to_string()),
            confirmation_id: None,
            session_hash: None,
            detail: serde_json::json!({ "roles": ended.roles, "tokens": ended.tokens }),
            ..asked.clone()
        };
        let change = AccessChange {
            principal,
            by: &asked.subject,
            at: asked.at,
            event: &install_wide,
        };
        let AccessRemoval { ended, since } = self.db.remove_access(&change, &in_org).await?;
        // From here on they have no access, so a failure is an answer and not
        // an error, and asking again does what is left.
        let named_in = self.off_every_list(principal, since, asked.at).await;
        let named_in = named_in
            .inspect_err(|e| {
                tracing::warn!(principal, error = %e, "a person's access was removed, and the lists that name them could not be read")
            })
            .ok();
        Ok(Removal { ended, named_in })
    }

    /// Take `principal`, removed at `since`, off each org's lists. Where they
    /// are named after that.
    async fn off_every_list(
        &self,
        principal: &str,
        since: i64,
        now_ms: i64,
    ) -> Result<Vec<NamedIn>, IdentityError> {
        let person = [principal.to_string()];
        let orgs: BTreeSet<String> = self
            .db
            .named_in(&person)
            .await?
            .into_iter()
            .filter(|n| n.place != Place::Contact)
            .map(|n| n.org)
            .collect();
        for org in &orgs {
            self.left_org.off_lists(org, principal, since, now_ms).await;
        }
        self.db.named_in(&person).await
    }

    /// Let `principal` sign in again with nothing of what they had. `false`
    /// when they were not removed.
    pub(crate) async fn restore(
        &self,
        principal: &str,
        asked: &SecurityEvent,
    ) -> Result<bool, IdentityError> {
        let install_wide = |ended: &AccessEnded| with_detail(asked, ended.detail());
        let change = AccessChange {
            principal,
            by: &asked.subject,
            at: asked.at,
            event: &install_wide,
        };
        Ok(self.db.restore_access(&change).await?.is_some())
    }

    /// The owners list names the removed `principal`, who is signing in: the
    /// operator's list wins over the mark, or an install could be left with no
    /// owner who can sign in.
    pub(super) async fn readmit_owner(
        &self,
        principal: &str,
        now_ms: i64,
    ) -> Result<(), IdentityError> {
        tracing::warn!(
            principal,
            "login: a person whose access was removed is on scarab.oauth.owners now; they can \
             sign in again"
        );
        let asked = SecurityEvent {
            seq: 0,
            id: uuid::Uuid::new_v4().simple().to_string(),
            org: None,
            at: now_ms,
            kind: kind::PERSON_RESTORED.to_string(),
            subject: principal.to_string(),
            caller: OWNERS_LIST_CALLER.to_string(),
            op: None,
            target: Some(principal.to_string()),
            confirmation_id: None,
            request_id: None,
            passkey_id: None,
            session_hash: None,
            detail: serde_json::json!({}),
        };
        self.restore(principal, &asked).await.map(|_| ())
    }

    /// Who has access, a batch at a time. `slot` is held while the database is
    /// read.
    pub(crate) fn review(
        &self,
        of: AccessReviewOf,
        slot: SemaphorePermit<'static>,
    ) -> mpsc::Receiver<Result<AccessReview, IdentityError>> {
        self.db.access_review(of, slot)
    }

    /// Who the owners `entries` may name.
    pub(crate) async fn owner_candidates(
        &self,
        entries: &[String],
    ) -> Result<Vec<OwnerCandidate>, IdentityError> {
        self.db.owner_candidates(entries).await
    }

    /// Say at the start which approver lists name a removed person: a chart's
    /// values or a clean-up that did not finish can leave one there.
    pub(crate) async fn warn_still_named(&self) {
        match self.removed().await {
            Ok((_, named_in)) => {
                for n in named_in
                    .iter()
                    .filter(|n| n.place == Place::Approver && !n.kept)
                {
                    tracing::warn!(org = %n.org, environment = %n.name, principal = %n.principal, "an approver list names a person whose access was removed; their approval never counts");
                }
            }
            Err(e) => {
                tracing::warn!(error = %e, "could not check whether approver lists name people whose access was removed")
            }
        }
    }

    /// Everyone removed, and every list that still names one of them.
    pub(crate) async fn removed(
        &self,
    ) -> Result<(Vec<RemovedPerson>, Vec<NamedIn>), IdentityError> {
        let people = self.db.removed_people().await?;
        let ids: Vec<String> = people.iter().map(|p| p.id.clone()).collect();
        let named_in = self.db.named_in(&ids).await?;
        Ok((people, named_in))
    }
}

/// `asked`, its detail joined with `counts`.
fn with_detail(asked: &SecurityEvent, counts: serde_json::Value) -> SecurityEvent {
    let mut event = asked.clone();
    if let (Some(into), serde_json::Value::Object(counts)) = (event.detail.as_object_mut(), counts)
    {
        into.extend(counts);
    }
    event
}
