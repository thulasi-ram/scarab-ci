//! [`InMemoryPolicies`]: the `PolicyStore` port (ADR-0075) without Postgres.
//! The parity suite in `scarab-db-postgres/tests/db/contracts/policies.rs` holds
//! it to the Postgres adapter's semantics.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use scarab_engine::stores::RunCreationStore;
use scarab_engine::{RunId, RunStartKey, Timestamp};
use scarab_policy::policy::{Checkpoint, Policy};
use scarab_policy::store::{
    count_decisions, decision_page_limit, DecisionCursor, DecisionFilter, DecisionRecord,
    NewPolicy, PolicyChange, PolicyDecisionCounts, PolicyScope, PolicyStore, PolicyStoreError,
    PolicyVersion, RunCreationClaim, RunCreationRow, StoredPolicy,
};

use crate::InMemoryDb;

#[derive(Default)]
struct State {
    policies: BTreeMap<String, StoredPolicy>,
    versions: BTreeMap<String, Vec<PolicyVersion>>,
    /// In insertion order.
    decisions: Vec<DecisionRecord>,
}

impl State {
    fn name_taken(&self, scope: &PolicyScope, name: &str, except: Option<&str>) -> bool {
        self.policies.values().any(|p| {
            !p.deleted
                && p.scope.same_project_as(scope)
                && p.name == name
                && Some(p.id.as_str()) != except
        })
    }
}

#[derive(Default)]
pub struct InMemoryPolicies {
    state: Mutex<State>,
    /// Where the next Run admitted under an Idempotency key is written, and
    /// whether that is answered. See [`InMemoryPolicies::write_next_run`].
    next_run: Mutex<Option<(Arc<InMemoryDb>, bool)>>,
}

impl InMemoryPolicies {
    pub fn new() -> Self {
        Self::default()
    }

    /// Write the next Run admitted under an Idempotency key to `runs` with
    /// its decision, as Postgres does in one transaction (test seam). Not
    /// `answered`, the write is followed by a store error: a commit whose
    /// answer was lost.
    pub fn write_next_run(&self, runs: Arc<InMemoryDb>, answered: bool) {
        *self.next_run.lock().unwrap() = Some((runs, answered));
    }

    /// `body` and its source as the next version; `None` deletes, keeping
    /// the last body and source.
    fn write_version(
        &self,
        id: &str,
        expected_version: u64,
        body: Option<(&Policy, Option<&str>)>,
        change: &PolicyChange,
    ) -> Result<StoredPolicy, PolicyStoreError> {
        let mut st = self.state.lock().unwrap();
        let current = match st.policies.get(id) {
            Some(p) if !p.deleted => p.clone(),
            _ => return Err(PolicyStoreError::NotFound),
        };
        if current.version != expected_version {
            return Err(PolicyStoreError::Conflict);
        }
        let deleted = body.is_none();
        let (body, source) = match body {
            Some((b, s)) => (b.clone(), s.map(str::to_string)),
            None => (current.body.clone(), current.source.clone()),
        };
        if !deleted
            && body.name != current.name
            && st.name_taken(&current.scope, &body.name, Some(id))
        {
            return Err(PolicyStoreError::NameTaken(body.name.clone()));
        }
        let version = current.version + 1;
        let content_hash = body.content_hash();
        let updated = StoredPolicy {
            name: body.name.clone(),
            version,
            body: body.clone(),
            content_hash: content_hash.clone(),
            source: source.clone(),
            updated_at: change.at,
            deleted,
            ..current
        };
        st.policies.insert(id.to_string(), updated.clone());
        st.versions
            .entry(id.to_string())
            .or_default()
            .push(PolicyVersion {
                policy_id: id.to_string(),
                version,
                body,
                content_hash,
                source,
                author: change.author.clone(),
                reason: change.reason.clone(),
                step_up_ref: change.step_up_ref.clone(),
                deleted,
                at: change.at,
            });
        Ok(updated)
    }
}

#[async_trait]
impl PolicyStore for InMemoryPolicies {
    async fn create(&self, new: &NewPolicy) -> Result<StoredPolicy, PolicyStoreError> {
        let mut st = self.state.lock().unwrap();
        if st.policies.contains_key(&new.id) {
            return Err(PolicyStoreError::Conflict);
        }
        if st.name_taken(&new.scope, &new.body.name, None) {
            return Err(PolicyStoreError::NameTaken(new.body.name.clone()));
        }
        let content_hash = new.body.content_hash();
        let stored = StoredPolicy {
            id: new.id.clone(),
            scope: new.scope.clone(),
            name: new.body.name.clone(),
            version: 1,
            body: new.body.clone(),
            content_hash: content_hash.clone(),
            source: new.source.clone(),
            created_at: new.at,
            updated_at: new.at,
            deleted: false,
        };
        st.policies.insert(new.id.clone(), stored.clone());
        st.versions.insert(
            new.id.clone(),
            vec![PolicyVersion {
                policy_id: new.id.clone(),
                version: 1,
                body: new.body.clone(),
                content_hash,
                source: new.source.clone(),
                author: new.author.clone(),
                reason: new.reason.clone(),
                step_up_ref: new.step_up_ref.clone(),
                deleted: false,
                at: new.at,
            }],
        );
        Ok(stored)
    }

    async fn update(
        &self,
        id: &str,
        expected_version: u64,
        body: &Policy,
        source: Option<&str>,
        change: &PolicyChange,
    ) -> Result<StoredPolicy, PolicyStoreError> {
        self.write_version(id, expected_version, Some((body, source)), change)
    }

    async fn delete(
        &self,
        id: &str,
        expected_version: u64,
        change: &PolicyChange,
    ) -> Result<StoredPolicy, PolicyStoreError> {
        self.write_version(id, expected_version, None, change)
    }

    async fn get(&self, id: &str) -> Result<Option<StoredPolicy>, PolicyStoreError> {
        Ok(self.state.lock().unwrap().policies.get(id).cloned())
    }

    async fn list(&self, scope: &PolicyScope) -> Result<Vec<StoredPolicy>, PolicyStoreError> {
        let st = self.state.lock().unwrap();
        let mut out: Vec<StoredPolicy> = st
            .policies
            .values()
            .filter(|p| !p.deleted && p.scope.same_project_as(scope))
            .cloned()
            .collect();
        out.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(out)
    }

    async fn list_in_org(&self, org: &str) -> Result<Vec<StoredPolicy>, PolicyStoreError> {
        let st = self.state.lock().unwrap();
        let mut out: Vec<StoredPolicy> = st
            .policies
            .values()
            .filter(|p| !p.deleted && p.scope.org() == org)
            .cloned()
            .collect();
        out.sort_by(|a, b| (a.scope.project(), &a.name).cmp(&(b.scope.project(), &b.name)));
        Ok(out)
    }

    async fn versions(&self, id: &str) -> Result<Vec<PolicyVersion>, PolicyStoreError> {
        Ok(self
            .state
            .lock()
            .unwrap()
            .versions
            .get(id)
            .cloned()
            .unwrap_or_default())
    }

    async fn version(
        &self,
        id: &str,
        version: u64,
    ) -> Result<Option<PolicyVersion>, PolicyStoreError> {
        Ok(self
            .state
            .lock()
            .unwrap()
            .versions
            .get(id)
            .and_then(|vs| vs.iter().find(|v| v.version == version).cloned()))
    }

    async fn effective(
        &self,
        org: &str,
        project: Option<&str>,
        checkpoint: Checkpoint,
    ) -> Result<Vec<StoredPolicy>, PolicyStoreError> {
        let st = self.state.lock().unwrap();
        let mut out: Vec<StoredPolicy> = st
            .policies
            .values()
            .filter(|p| {
                !p.deleted
                    && p.scope.org() == org
                    && p.body.checkpoint == checkpoint
                    && p.scope.project().is_none_or(|own| {
                        project.is_some_and(|project| {
                            scarab_forge::project_name_key(own)
                                == scarab_forge::project_name_key(project)
                        })
                    })
            })
            .cloned()
            .collect();
        out.sort_by(|a, b| {
            (a.scope.project().is_some(), &a.name).cmp(&(b.scope.project().is_some(), &b.name))
        });
        Ok(out)
    }

    async fn record_decision(&self, record: &DecisionRecord) -> Result<String, PolicyStoreError> {
        let mut st = self.state.lock().unwrap();
        let step_admit = record.decision.checkpoint == Checkpoint::StepAdmit;
        let clash = st.decisions.iter().any(|d| {
            d.id == record.id
                || (step_admit
                    && d.decision.checkpoint == Checkpoint::StepAdmit
                    && d.run_id == record.run_id
                    && d.step_id == record.step_id
                    && d.attempt == record.attempt
                    // Postgres treats NULLs as distinct in a unique index.
                    && record.run_id.is_some()
                    && record.step_id.is_some()
                    && record.attempt.is_some())
        });
        if clash {
            return Err(PolicyStoreError::Conflict);
        }
        st.decisions.push(record.clone());
        Ok(record.id.clone())
    }

    async fn record_run_create_decision(
        &self,
        record: &DecisionRecord,
        run: &RunCreationRow,
    ) -> Result<(String, bool), PolicyStoreError> {
        let id = self.record_decision(record).await?;
        let RunCreationClaim::StartKey { key, request } = &run.claim else {
            return Ok((id, false));
        };
        let armed = self.next_run.lock().unwrap().take();
        let Some((runs, answered)) = armed else {
            return Ok((id, false));
        };
        let start = RunStartKey {
            key: key.clone(),
            request: request.clone(),
        };
        runs.begin_keyed_run_creation(
            &RunId(run.run_id.clone()),
            run.ir_version,
            run.event_schema_version,
            &start,
            Timestamp(run.created_at),
        )
        .await
        .map_err(|e| PolicyStoreError::Store(e.to_string()))?;
        if !answered {
            return Err(PolicyStoreError::Store("the answer was lost (test)".into()));
        }
        Ok((id, true))
    }

    async fn decision(&self, id: &str) -> Result<Option<DecisionRecord>, PolicyStoreError> {
        let st = self.state.lock().unwrap();
        Ok(st.decisions.iter().find(|d| d.id == id).cloned())
    }

    async fn decisions_for_run(
        &self,
        run_id: &str,
    ) -> Result<Vec<DecisionRecord>, PolicyStoreError> {
        let st = self.state.lock().unwrap();
        let mut out: Vec<DecisionRecord> = st
            .decisions
            .iter()
            .filter(|d| d.run_id.as_deref() == Some(run_id))
            .cloned()
            .collect();
        out.sort_by(|a, b| (a.at, &a.id).cmp(&(b.at, &b.id)));
        Ok(out)
    }

    async fn org_decisions(
        &self,
        org: &str,
        limit: usize,
        before: Option<&DecisionCursor>,
    ) -> Result<Vec<DecisionRecord>, PolicyStoreError> {
        let st = self.state.lock().unwrap();
        let mut out: Vec<DecisionRecord> = st
            .decisions
            .iter()
            .filter(|d| d.org == org)
            .filter(|d| before.is_none_or(|c| (d.at, d.id.as_str()) < (c.at, c.id.as_str())))
            .cloned()
            .collect();
        out.sort_by(|a, b| (b.at, &b.id).cmp(&(a.at, &a.id)));
        out.truncate(decision_page_limit(limit));
        Ok(out)
    }

    async fn filtered_org_decisions(
        &self,
        org: &str,
        limit: usize,
        before: Option<&DecisionCursor>,
        filter: &DecisionFilter,
    ) -> Result<Vec<DecisionRecord>, PolicyStoreError> {
        let st = self.state.lock().unwrap();
        let mut out: Vec<DecisionRecord> = st
            .decisions
            .iter()
            .filter(|d| d.org == org && filter.selects(d))
            .filter(|d| before.is_none_or(|c| (d.at, d.id.as_str()) < (c.at, c.id.as_str())))
            .cloned()
            .collect();
        out.sort_by(|a, b| (b.at, &b.id).cmp(&(a.at, &a.id)));
        out.truncate(decision_page_limit(limit));
        Ok(out)
    }

    async fn org_decision_counts(
        &self,
        org: &str,
        since: i64,
    ) -> Result<Vec<PolicyDecisionCounts>, PolicyStoreError> {
        let st = self.state.lock().unwrap();
        Ok(count_decisions(
            st.decisions
                .iter()
                .filter(|d| d.org == org && d.at >= since),
        ))
    }
}
