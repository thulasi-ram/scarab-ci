//! `impl RunCreationStore for InMemoryDb`: Run creation, delivery outcomes
//! and refused Runs; `impl UploadStore`, the files a Run's creation claims
//! for its file inputs; and `impl RunFileStore`, where it stored them.

use async_trait::async_trait;
use scarab_engine::ports::{Claim, Inserted, RunFileRoot, Upload, UploadOwner, UploadTotals};
use scarab_engine::stores::{RunCreationStore, RunFileStore, UploadStore};
use scarab_engine::{
    DbError, KeyedRunWrite, RunId, RunStartKey, RunStatus, StartKeyHolder, Timestamp,
};

use super::{InMemoryDb, InMemoryState};

mod secret_inputs;
pub(super) use secret_inputs::SecretInputRow;

impl InMemoryState {
    fn create_run(
        &mut self,
        run: &RunId,
        _ir_version: u32,
        _event_schema_version: u32,
        at: Timestamp,
    ) -> Result<(), DbError> {
        self.runs.insert(run.clone(), RunStatus::Pending);
        self.run_created.insert(run.clone(), at);
        self.run_status_claimed.insert(run.clone(), at);
        Ok(())
    }

    fn begin_run_creation(
        &mut self,
        run: &RunId,
        _ir_version: u32,
        _event_schema_version: u32,
        at: Timestamp,
    ) -> Result<(), DbError> {
        // One lock: the run is never visible without its `creating` mark.
        self.runs.insert(run.clone(), RunStatus::Pending);
        self.run_created.insert(run.clone(), at);
        self.run_status_claimed.insert(run.clone(), at);
        self.creating.insert(run.clone());
        Ok(())
    }

    fn begin_keyed_run_creation(
        &mut self,
        run: &RunId,
        ir_version: u32,
        event_schema_version: u32,
        start: &RunStartKey,
        at: Timestamp,
    ) -> Result<KeyedRunWrite, DbError> {
        // One lock: the key is free and taken in the same step (the Postgres
        // unique index).
        self.release_ended_start_key(&start.key);
        if self.start_keys.values().any(|held| held.key == start.key) {
            return Ok(KeyedRunWrite::Held);
        }
        self.begin_run_creation(run, ir_version, event_schema_version, at)?;
        self.start_keys.insert(run.clone(), start.clone());
        if std::mem::take(&mut self.keyed_creation_answer_lost) {
            return Err(DbError::Other("the answer was lost (test)".into()));
        }
        Ok(KeyedRunWrite::Written)
    }

    /// Take `key` from a run that ended before its creation finished
    /// (mirrors the Postgres `release_ended_start_key`).
    fn release_ended_start_key(&mut self, key: &str) {
        let (runs, creating) = (&self.runs, &self.creating);
        self.start_keys.retain(|run, held| {
            held.key != key || !creating.contains(run) || runs.get(run) == Some(&RunStatus::Pending)
        });
    }

    fn start_key_holder(&mut self, key: &str) -> Result<Option<StartKeyHolder>, DbError> {
        if std::mem::take(&mut self.start_key_read_failure) {
            return Err(DbError::Other("the key could not be read (test)".into()));
        }
        self.release_ended_start_key(key);
        let Some((run, held)) = self.start_keys.iter().find(|(_, held)| held.key == key) else {
            return Ok(None);
        };
        Ok(self.run_creation_state(run)?.map(|state| StartKeyHolder {
            run: run.clone(),
            request: held.request.clone(),
            status: state.status,
            creating: state.creating,
            created_at: state.created_at,
        }))
    }

    /// Move `run` into `to`. One that ends before its creation finished
    /// gives its Idempotency key back (the Postgres `cas_run_status`).
    pub(super) fn write_run_status(&mut self, run: &RunId, to: RunStatus) {
        self.runs.insert(run.clone(), to);
        if to.is_terminal() && self.creating.contains(run) {
            self.start_keys.remove(run);
        }
    }

    fn finish_run_creation(&mut self, run: &RunId) -> Result<bool, DbError> {
        let open = self.creating.contains(run)
            && self.runs.get(run) == Some(&RunStatus::Pending)
            && !self.run_replaced_by.contains_key(run);
        if open {
            self.creating.remove(run);
        }
        Ok(open)
    }

    fn begin_delivery_run_creation(
        &mut self,
        run: &RunId,
        _ir_version: u32,
        _event_schema_version: u32,
        claim: &scarab_engine::DeliveryRunClaim,
    ) -> Result<scarab_engine::OutcomeWrite, DbError> {
        // One lock: the outcome, the first row and the replacement mark.
        let k = outcome_key(&claim.key);
        let current = self.delivery_outcomes.get(&k).map(|(_, o)| o.clone());
        let free = match (&claim.replaces, &current) {
            (None, None) => true,
            (Some(old), Some(o)) => {
                o.outcome == scarab_engine::DeliveryOutcomeKind::Run
                    && o.run_id.as_ref() == Some(old)
                    && self.replaceable(old)
            }
            _ => false,
        };
        if !free {
            return Ok(scarab_engine::OutcomeWrite::Claimed(current));
        }
        let at = current.as_ref().map_or(claim.at, |o| o.at);
        self.delivery_outcomes.insert(
            k,
            (
                claim.key.forge.clone(),
                scarab_engine::DeliveryOutcome {
                    pipeline: claim.key.pipeline.clone(),
                    outcome: scarab_engine::DeliveryOutcomeKind::Run,
                    reason_kind: None,
                    run_id: Some(run.clone()),
                    refused_run_id: None,
                    at,
                },
            ),
        );
        if let Some(old) = &claim.replaces {
            self.run_replaced_by.insert(old.clone(), run.clone());
        }
        self.runs.insert(run.clone(), RunStatus::Pending);
        self.run_created.insert(run.clone(), claim.at);
        self.run_status_claimed.insert(run.clone(), claim.at);
        self.creating.insert(run.clone());
        Ok(scarab_engine::OutcomeWrite::Written)
    }

    fn run_creation_state(
        &self,
        run: &RunId,
    ) -> Result<Option<scarab_engine::RunCreationState>, DbError> {
        Ok(self
            .runs
            .get(run)
            .map(|status| scarab_engine::RunCreationState {
                status: *status,
                creating: self.creating.contains(run),
                created_at: self.run_created.get(run).copied().unwrap_or(Timestamp(0)),
                replaced_by: self.run_replaced_by.get(run).cloned(),
            }))
    }

    fn record_delivery_refusal(
        &mut self,
        key: &scarab_engine::DeliveryPipeline,
        refusal: &scarab_engine::DeliveryRefusal,
    ) -> Result<scarab_engine::OutcomeWrite, DbError> {
        // One lock: the outcome, the refused row and the status.
        if std::mem::take(&mut self.delivery_refusal_failure) {
            return Err(DbError::Other("injected delivery refusal failure".into()));
        }
        let k = outcome_key(key);
        let current = self.delivery_outcomes.get(&k).map(|(_, o)| o.clone());
        let free = match (&refusal.replaces, &current) {
            (None, None) => true,
            (Some(old), Some(o)) => {
                o.outcome == scarab_engine::DeliveryOutcomeKind::Run
                    && o.run_id.as_ref() == Some(old)
                    && self.replaceable(old)
            }
            _ => false,
        };
        if !free {
            return Ok(scarab_engine::OutcomeWrite::Claimed(current));
        }
        let refused_run_id = refusal.refused.as_ref().map(|r| {
            let mut r = r.clone();
            r.id = self.refused_runs.len() as i64 + 1;
            let id = r.id;
            self.refused_runs.push(r);
            id
        });
        if let Some(status) = &refusal.status {
            self.enqueue_outbox(status);
        }
        let at = current.as_ref().map_or(refusal.at, |o| o.at);
        self.delivery_outcomes.insert(
            k,
            (
                key.forge.clone(),
                scarab_engine::DeliveryOutcome {
                    pipeline: key.pipeline.clone(),
                    outcome: refusal.outcome,
                    reason_kind: Some(refusal.reason_kind.clone()),
                    run_id: None,
                    refused_run_id,
                    at,
                },
            ),
        );
        Ok(scarab_engine::OutcomeWrite::Written)
    }

    fn record_delivery_outcome(
        &mut self,
        key: &scarab_engine::DeliveryPipeline,
        outcome: scarab_engine::DeliveryOutcomeKind,
        at: Timestamp,
    ) -> Result<scarab_engine::OutcomeWrite, DbError> {
        let k = outcome_key(key);
        if let Some((_, o)) = self.delivery_outcomes.get(&k) {
            return Ok(scarab_engine::OutcomeWrite::Claimed(Some(o.clone())));
        }
        self.delivery_outcomes.insert(
            k,
            (
                key.forge.clone(),
                scarab_engine::DeliveryOutcome {
                    pipeline: key.pipeline.clone(),
                    outcome,
                    reason_kind: None,
                    run_id: None,
                    refused_run_id: None,
                    at,
                },
            ),
        );
        Ok(scarab_engine::OutcomeWrite::Written)
    }

    fn delivery_outcomes(
        &self,
        connection_id: &str,
        delivery_id: &str,
    ) -> Result<Vec<scarab_engine::DeliveryOutcome>, DbError> {
        Ok(self
            .delivery_outcomes
            .iter()
            .filter(|((c, d, _), _)| c == connection_id && d == delivery_id)
            .map(|(_, (_, o))| o.clone())
            .collect())
    }

    fn head_moved(&self, q: &scarab_engine::HeadQuery) -> Result<bool, DbError> {
        let scope = q.scope.key(&q.org, &q.project);
        Ok(self.webhook_deliveries.values().any(|row| {
            row.at > q.after.0
                && row.pins.as_ref().is_some_and(|p| {
                    p.head_scope.as_deref() == Some(scope.as_str())
                        && p.head_sha.as_deref().is_some_and(|s| s != q.head_sha)
                })
        }))
    }

    fn run_creation_unfinished(&self, run: &RunId) -> Result<bool, DbError> {
        Ok(self.creating.contains(run))
    }

    fn unfinished_creations_before(
        &self,
        created_before: Timestamp,
    ) -> Result<Vec<RunId>, DbError> {
        let mut stale: Vec<(Timestamp, RunId)> = self
            .creating
            .iter()
            .filter(|r| self.runs.get(*r) == Some(&RunStatus::Pending))
            .filter_map(|r| {
                let at = *self.run_created.get(r)?;
                (at < created_before).then(|| (at, r.clone()))
            })
            .collect();
        stale.sort_by(|a, b| (a.0, &a.1 .0).cmp(&(b.0, &b.1 .0)));
        Ok(stale.into_iter().map(|(_, r)| r).collect())
    }

    fn record_refused_run(&mut self, r: &scarab_engine::RefusedRun) -> Result<(), DbError> {
        let mut r = r.clone();
        r.id = self.refused_runs.len() as i64 + 1;
        self.refused_runs.push(r);
        Ok(())
    }

    fn refused_runs_for_tenant(
        &self,
        org: &str,
        project: &str,
        limit: u32,
    ) -> Result<Vec<scarab_engine::RefusedRun>, DbError> {
        let mut out: Vec<_> = self
            .refused_runs
            .iter()
            .filter(|r| r.org == org && r.project.eq_ignore_ascii_case(project))
            .cloned()
            .collect();
        out.sort_by_key(|r| std::cmp::Reverse((r.created_at.0, r.id)));
        out.truncate(limit as usize);
        Ok(out)
    }
}

#[async_trait]
impl RunCreationStore for InMemoryDb {
    async fn create_run(
        &self,
        run: &RunId,
        _ir_version: u32,
        _event_schema_version: u32,
        at: Timestamp,
    ) -> Result<(), DbError> {
        self.state()
            .create_run(run, _ir_version, _event_schema_version, at)
    }

    async fn begin_run_creation(
        &self,
        run: &RunId,
        _ir_version: u32,
        _event_schema_version: u32,
        at: Timestamp,
    ) -> Result<(), DbError> {
        self.interleave_point("begin_run_creation").await;
        self.state()
            .begin_run_creation(run, _ir_version, _event_schema_version, at)
    }

    async fn begin_keyed_run_creation(
        &self,
        run: &RunId,
        ir_version: u32,
        event_schema_version: u32,
        start: &RunStartKey,
        at: Timestamp,
    ) -> Result<KeyedRunWrite, DbError> {
        self.interleave_point("begin_run_creation").await;
        self.state()
            .begin_keyed_run_creation(run, ir_version, event_schema_version, start, at)
    }

    async fn start_key_holder(&self, key: &str) -> Result<Option<StartKeyHolder>, DbError> {
        self.state().start_key_holder(key)
    }

    async fn finish_run_creation(&self, run: &RunId) -> Result<bool, DbError> {
        self.interleave_point("finish_run_creation").await;
        self.state().finish_run_creation(run)
    }

    async fn begin_delivery_run_creation(
        &self,
        run: &RunId,
        _ir_version: u32,
        _event_schema_version: u32,
        claim: &scarab_engine::DeliveryRunClaim,
    ) -> Result<scarab_engine::OutcomeWrite, DbError> {
        self.interleave_point("begin_run_creation").await;
        self.state()
            .begin_delivery_run_creation(run, _ir_version, _event_schema_version, claim)
    }

    async fn run_creation_state(
        &self,
        run: &RunId,
    ) -> Result<Option<scarab_engine::RunCreationState>, DbError> {
        self.state().run_creation_state(run)
    }

    async fn record_delivery_refusal(
        &self,
        key: &scarab_engine::DeliveryPipeline,
        refusal: &scarab_engine::DeliveryRefusal,
    ) -> Result<scarab_engine::OutcomeWrite, DbError> {
        self.interleave_point("record_delivery_refusal").await;
        self.state().record_delivery_refusal(key, refusal)
    }

    async fn record_delivery_outcome(
        &self,
        key: &scarab_engine::DeliveryPipeline,
        outcome: scarab_engine::DeliveryOutcomeKind,
        at: Timestamp,
    ) -> Result<scarab_engine::OutcomeWrite, DbError> {
        self.state().record_delivery_outcome(key, outcome, at)
    }

    async fn delivery_outcomes(
        &self,
        connection_id: &str,
        delivery_id: &str,
    ) -> Result<Vec<scarab_engine::DeliveryOutcome>, DbError> {
        self.interleave_point("delivery_outcomes").await;
        self.state().delivery_outcomes(connection_id, delivery_id)
    }

    async fn head_moved(&self, q: &scarab_engine::HeadQuery) -> Result<bool, DbError> {
        self.state().head_moved(q)
    }

    async fn run_creation_unfinished(&self, run: &RunId) -> Result<bool, DbError> {
        self.state().run_creation_unfinished(run)
    }

    async fn unfinished_creations_before(
        &self,
        created_before: Timestamp,
    ) -> Result<Vec<RunId>, DbError> {
        self.state().unfinished_creations_before(created_before)
    }

    async fn record_refused_run(&self, r: &scarab_engine::RefusedRun) -> Result<(), DbError> {
        self.state().record_refused_run(r)
    }

    async fn refused_runs_for_tenant(
        &self,
        org: &str,
        project: &str,
        limit: u32,
    ) -> Result<Vec<scarab_engine::RefusedRun>, DbError> {
        self.state().refused_runs_for_tenant(org, project, limit)
    }
}

/// A delivery outcome's key in the in-memory state.
fn outcome_key(k: &scarab_engine::DeliveryPipeline) -> (String, String, String) {
    (
        k.connection_id.clone(),
        k.delivery_id.clone(),
        k.pipeline.clone(),
    )
}

impl InMemoryState {
    /// Whether a redelivery may replace `run` (ADR-0083 §4; the Postgres
    /// store's `FOR UPDATE` guard): its creation never finished, it has ended
    /// (no try may still finish it), and nothing replaced it yet.
    fn replaceable(&self, run: &RunId) -> bool {
        self.creating.contains(run)
            && self.runs.get(run).is_some_and(|s| *s != RunStatus::Pending)
            && !self.run_replaced_by.contains_key(run)
    }
}

impl InMemoryState {
    /// Count and insert under the one state lock, as Postgres takes the
    /// uploader's advisory lock for both.
    fn insert_upload(&mut self, upload: &Upload, limit: UploadTotals) -> Result<Inserted, DbError> {
        if self.uploads.contains_key(&upload.id) {
            return Err(DbError::Conflict);
        }
        let held = self.unclaimed_uploads_of(&upload.uploader, upload.created_at);
        if held.count >= limit.count || held.bytes.saturating_add(upload.size) > limit.bytes {
            return Ok(Inserted::OverLimit);
        }
        self.uploads.insert(upload.id.clone(), upload.clone());
        Ok(Inserted::Stored)
    }

    fn forget_upload(&mut self, id: &str) {
        if self
            .uploads
            .get(id)
            .is_some_and(|u| u.claimed_by_run.is_none())
        {
            self.uploads.remove(id);
        }
    }

    fn upload(&self, id: &str) -> Option<Upload> {
        self.uploads.get(id).cloned()
    }

    /// `uploader`'s unclaimed Uploads that expire after `now`.
    fn unclaimed_uploads_of(&self, uploader: &str, now: Timestamp) -> UploadTotals {
        let mut totals = UploadTotals::default();
        for u in self.uploads.values() {
            if u.uploader == uploader && u.claimed_by_run.is_none() && u.expires_at.0 > now.0 {
                totals.count += 1;
                totals.bytes += u.size;
            }
        }
        totals
    }

    /// Remove and answer at most `limit` unclaimed Uploads that expired
    /// before `before`, earliest first: under one lock, as the Postgres
    /// statement is atomic per row.
    fn take_expired_unclaimed_uploads(&mut self, before: Timestamp, limit: u32) -> Vec<Upload> {
        let mut doomed: Vec<(i64, String)> = self
            .uploads
            .values()
            .filter(|u| u.claimed_by_run.is_none() && u.expires_at.0 < before.0)
            .map(|u| (u.expires_at.0, u.id.clone()))
            .collect();
        doomed.sort();
        doomed
            .into_iter()
            .take(limit as usize)
            .filter_map(|(_, id)| self.uploads.remove(&id))
            .collect()
    }

    /// Whether `run` is still being created: its `creating` mark set and
    /// still Pending.
    fn being_created(&self, run: &RunId) -> bool {
        self.creating.contains(run) && self.runs.get(run) == Some(&RunStatus::Pending)
    }

    /// Whether `run` ended while being created: marked `creating`, no
    /// longer Pending (a creation the sweep failed).
    fn ended_while_created(&self, run: &RunId) -> bool {
        self.creating.contains(run) && self.runs.get(run).is_some_and(|s| *s != RunStatus::Pending)
    }

    /// All or none, under the one state lock: the Postgres statement's
    /// compare-and-set.
    fn claim_uploads(
        &mut self,
        ids: &[String],
        run: &RunId,
        owner: &UploadOwner,
        now: Timestamp,
    ) -> Claim {
        if ids.is_empty() {
            return Claim::Claimed;
        }
        let distinct: std::collections::BTreeSet<&String> = ids.iter().collect();
        let takes = |u: &Upload| {
            u.claimed_by_run.is_none()
                && u.uploader == owner.uploader
                && u.org.eq_ignore_ascii_case(&owner.org)
                && u.project.eq_ignore_ascii_case(&owner.project)
                && u.expires_at.0 > now.0
        };
        let all = distinct.len() == ids.len()
            && self.being_created(run)
            && ids.iter().all(|id| self.uploads.get(id).is_some_and(takes));
        if !all {
            return Claim::Lost;
        }
        for id in distinct {
            if let Some(u) = self.uploads.get_mut(id) {
                u.claimed_by_run = Some(run.clone());
            }
        }
        Claim::Claimed
    }

    /// `run`'s claims, unless its creation finished: a Run that is running
    /// keeps its Uploads.
    fn release_upload_claims(&mut self, run: &RunId) -> u32 {
        if self.runs.contains_key(run) && !self.creating.contains(run) {
            return 0;
        }
        let mut n = 0;
        for u in self.uploads.values_mut() {
            if u.claimed_by_run.as_ref() == Some(run) {
                u.claimed_by_run = None;
                n += 1;
            }
        }
        n
    }

    /// The release arm: claims of Runs that ended while being created,
    /// among Uploads expiring after `after`, earliest first.
    fn release_claims_of_ended_creations(&mut self, after: Timestamp, limit: u32) -> u32 {
        let mut freed: Vec<(i64, String)> = self
            .uploads
            .values()
            .filter(|u| {
                u.expires_at.0 > after.0
                    && u.claimed_by_run
                        .as_ref()
                        .is_some_and(|r| self.ended_while_created(r))
            })
            .map(|u| (u.expires_at.0, u.id.clone()))
            .collect();
        freed.sort();
        freed.truncate(limit as usize);
        for (_, id) in &freed {
            if let Some(u) = self.uploads.get_mut(id) {
                u.claimed_by_run = None;
            }
        }
        freed.len() as u32
    }

    /// Every row or none; a `(param, path)` already stored for `run` is a
    /// conflict, as the primary key.
    fn insert_run_file_roots(&mut self, run: &RunId, rows: &[RunFileRoot]) -> Result<(), DbError> {
        let stored = self.run_file_roots.entry(run.clone()).or_default();
        let mut keys: std::collections::BTreeSet<(&str, &str)> = stored
            .iter()
            .map(|r| (r.param.as_str(), r.path.as_str()))
            .collect();
        for r in rows {
            if !keys.insert((r.param.as_str(), r.path.as_str())) {
                return Err(DbError::Conflict);
            }
        }
        stored.extend_from_slice(rows);
        Ok(())
    }

    /// `run`'s rows by path then param, byte order as Postgres's `COLLATE "C"`.
    fn run_file_roots(&mut self, run: &RunId) -> Result<Vec<RunFileRoot>, DbError> {
        if self.take_run_file_roots_failure() {
            return Err(DbError::Other("injected run_file_roots failure".into()));
        }
        let mut rows = self.run_file_roots.get(run).cloned().unwrap_or_default();
        rows.sort_by(|a, b| (&a.path, &a.param).cmp(&(&b.path, &b.param)));
        Ok(rows)
    }
}

#[async_trait]
impl UploadStore for InMemoryDb {
    async fn insert_upload(
        &self,
        upload: &Upload,
        limit: UploadTotals,
    ) -> Result<Inserted, DbError> {
        self.state().insert_upload(upload, limit)
    }

    async fn forget_upload(&self, id: &str) -> Result<(), DbError> {
        self.state().forget_upload(id);
        Ok(())
    }

    async fn upload(&self, id: &str) -> Result<Option<Upload>, DbError> {
        Ok(self.state().upload(id))
    }

    async fn unclaimed_uploads_of(
        &self,
        uploader: &str,
        now: Timestamp,
    ) -> Result<UploadTotals, DbError> {
        Ok(self.state().unclaimed_uploads_of(uploader, now))
    }

    async fn take_expired_unclaimed_uploads(
        &self,
        before: Timestamp,
        limit: u32,
    ) -> Result<Vec<Upload>, DbError> {
        Ok(self.state().take_expired_unclaimed_uploads(before, limit))
    }

    async fn claim_uploads(
        &self,
        ids: &[String],
        run: &RunId,
        owner: &UploadOwner,
        now: Timestamp,
    ) -> Result<Claim, DbError> {
        Ok(self.state().claim_uploads(ids, run, owner, now))
    }

    async fn release_upload_claims(&self, run: &RunId) -> Result<u32, DbError> {
        Ok(self.state().release_upload_claims(run))
    }

    async fn release_claims_of_ended_creations(
        &self,
        after: Timestamp,
        limit: u32,
    ) -> Result<u32, DbError> {
        Ok(self.state().release_claims_of_ended_creations(after, limit))
    }
}

#[async_trait]
impl RunFileStore for InMemoryDb {
    async fn insert_run_file_roots(
        &self,
        run: &RunId,
        rows: &[RunFileRoot],
        _now: Timestamp,
    ) -> Result<(), DbError> {
        for source in rows.iter().filter_map(|r| r.from_run.as_ref()) {
            if self.uploaded_files_deleted(source) {
                return Err(DbError::SourceFilesDeleted);
            }
        }
        self.state().insert_run_file_roots(run, rows)
    }

    async fn run_file_roots(&self, run: &RunId) -> Result<Vec<RunFileRoot>, DbError> {
        self.state().run_file_roots(run)
    }
}
