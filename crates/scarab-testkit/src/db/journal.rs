//! `impl JournalStore for InMemoryDb`: the event log and the outbox.

use std::collections::HashMap;
use std::sync::atomic::Ordering;

use async_trait::async_trait;
use scarab_engine::stores::JournalStore;
use scarab_engine::{
    DbError, EventKind, OutboxId, OutboxMessage, ProjectCommit, RunId, StepId, Timestamp,
    REFUSAL_STATUS,
};

use super::{InMemoryDb, InMemoryState};

impl InMemoryState {
    fn newest_refusal_statuses(
        &self,
        commit: ProjectCommit<'_>,
        context: &str,
    ) -> Vec<OutboxMessage> {
        let id_of = |project: &str| {
            let repo = (commit.org.to_string(), project.to_string());
            self.forge_repo_ids.get(&repo).map(|(id, _)| *id)
        };
        let of_the_repository = |project: &str| {
            let id = id_of(commit.project);
            project == commit.project || (id.is_some() && id == id_of(project))
        };
        let newest = |fork: bool| {
            self.outbox
                .iter()
                .map(|e| &e.msg)
                .filter(|m| m.kind == REFUSAL_STATUS)
                .filter(|m| {
                    let p = &m.payload;
                    p["sha"] == commit.sha
                        && p["repo"]["owner"] == commit.org
                        && p["repo"]["name"].as_str().is_some_and(of_the_repository)
                        && p["context"] == context
                        && p["fork"].as_bool().unwrap_or(false) == fork
                })
                .max_by_key(|m| (m.at, m.id.0))
                .cloned()
        };
        [newest(false), newest(true)]
            .into_iter()
            .flatten()
            .collect()
    }

    fn events(&mut self, run: &RunId) -> Result<Vec<EventKind>, DbError> {
        Ok(self
            .events
            .iter()
            .filter(|e| &e.run == run)
            .cloned()
            .collect())
    }

    fn run_trigger_record(&mut self, run: &RunId) -> Result<Option<serde_json::Value>, DbError> {
        if self.unreadable_triggers.contains(run) {
            return Err(DbError::Other(format!(
                "injected: the trigger of run {} cannot be read",
                run.0
            )));
        }
        Ok(self
            .events
            .iter()
            .filter(|e| &e.run == run)
            .find_map(|e| match &e.kind {
                scarab_engine::EventPayload::Raw(v) if v["trigger"]["event"].is_object() => {
                    Some(v.clone())
                }
                _ => None,
            }))
    }

    fn asks_of_gates(
        &mut self,
        gates: &[(RunId, StepId)],
    ) -> Result<HashMap<RunId, Vec<EventKind>>, DbError> {
        let steps: Vec<&StepId> = gates.iter().map(|(_, step)| step).collect();
        let mut out = HashMap::<RunId, Vec<EventKind>>::new();
        for (run, _) in gates {
            self.run_trigger_record(run)?;
            let told = self.events.iter().filter(|e| &e.run == run);
            let told: Vec<EventKind> = told
                .filter(|e| e.kind.tells_who_asked(&steps))
                .cloned()
                .collect();
            if !told.is_empty() {
                out.insert(run.clone(), told);
            }
        }
        Ok(out)
    }

    pub(super) fn append_event(&mut self, event: &EventKind) -> Result<(), DbError> {
        self.take_event_append_failure(std::slice::from_ref(event))?;
        self.events.push(event.clone());
        Ok(())
    }

    fn claim_outbox(
        &mut self,
        owner: &str,
        kind: Option<&str>,
        limit: u32,
        visibility_ms: i64,
    ) -> Result<Vec<OutboxMessage>, DbError> {
        let mut out = Vec::new();
        // Claim-lease expiry is a property of the STORED claim (mirrors the
        // postgres `claimed_until` column), not of the reclaiming call: a
        // message claimed with a positive visibility window is hidden from
        // every drainer until that instant; a zero (or negative) window
        // writes an already-expired claim, so the message is immediately
        // reclaimable — how tests drive crash/restart re-polls of in-flight
        // work (ADR-0047).
        let now = std::time::Instant::now();
        // Two classes share the batch (mirrors the postgres claim): never-
        // claimed messages and lapsed re-claims alternate, each in id order,
        // and a class with fewer rows leaves its slots to the other.
        let eligible = |e: &crate::db::OutboxEntry| {
            !e.dispatched
                && !e.dead_lettered
                && e.claimed_until.is_none_or(|until| now >= until)
                && kind.is_none_or(|k| e.msg.kind == k)
        };
        let (fresh, mut lapsed): (Vec<usize>, Vec<usize>) = (0..self.outbox.len())
            .filter(|&i| eligible(&self.outbox[i]))
            .partition(|&i| self.outbox[i].claimed_by.is_none());
        // Re-claims go oldest lapse first, as the postgres claim orders them.
        lapsed.sort_by_key(|&i| (self.outbox[i].claimed_until, i));
        let mut order = Vec::new();
        for n in 0..fresh.len().max(lapsed.len()) {
            order.extend(fresh.get(n).copied());
            order.extend(lapsed.get(n).copied());
        }
        for i in order {
            let entry = &mut self.outbox[i];
            if out.len() as u32 >= limit {
                break;
            }
            let kind_ok = kind.is_none_or(|k| entry.msg.kind == k);
            let claim_free = entry.claimed_until.is_none_or(|until| now >= until);
            if !entry.dispatched && !entry.dead_lettered && claim_free && kind_ok {
                entry.claimed_until =
                    Some(now + std::time::Duration::from_millis(visibility_ms.max(0) as u64));
                entry.claimed_by = Some(owner.to_string());
                out.push(entry.msg.clone());
            }
        }
        // Id order, as the postgres claim returns it.
        out.sort_by_key(|m| m.id.0);
        Ok(out)
    }

    fn renew_outbox_claim(
        &mut self,
        id: OutboxId,
        owner: &str,
        visibility_ms: i64,
    ) -> Result<bool, DbError> {
        let Some(e) = self.outbox.iter_mut().find(|e| e.msg.id == id) else {
            return Ok(false);
        };
        if e.dispatched || e.dead_lettered || e.claimed_by.as_deref() != Some(owner) {
            return Ok(false);
        }
        e.claimed_until = Some(
            std::time::Instant::now()
                + std::time::Duration::from_millis(visibility_ms.max(0) as u64),
        );
        Ok(true)
    }

    fn expedite_outbox_claims(&mut self, owner: &str, kind: &str, keys: &[String]) -> u64 {
        let now = std::time::Instant::now();
        let mut changed = 0;
        for e in self.outbox.iter_mut() {
            if !e.dispatched
                && !e.dead_lettered
                && e.msg.kind == kind
                && e.claimed_by.as_deref() == Some(owner)
                && e.delivery_attempts == 0
                && e.claimed_until.is_some_and(|until| until > now)
                && keys.contains(&e.msg.idempotency_key)
            {
                e.claimed_until = Some(now);
                changed += 1;
            }
        }
        changed
    }

    fn mark_dispatched(&mut self, id: OutboxId) -> Result<(), DbError> {
        if let Some(e) = self.outbox.iter_mut().find(|e| e.msg.id == id) {
            e.dispatched = true;
        }
        Ok(())
    }

    fn outbox_key_pending(&self, idempotency_key: &str) -> Result<bool, DbError> {
        Ok(self
            .outbox
            .iter()
            .any(|e| e.msg.idempotency_key == idempotency_key && !e.dispatched && !e.dead_lettered))
    }

    fn record_outbox_failure(&mut self, id: OutboxId) -> Result<u32, DbError> {
        Ok(self
            .outbox
            .iter_mut()
            .find(|e| e.msg.id == id)
            .map(|e| {
                e.delivery_attempts += 1;
                e.delivery_attempts
            })
            .unwrap_or(0))
    }

    fn outbox_failures(&self, id: OutboxId) -> u32 {
        let entry = self.outbox.iter().find(|e| e.msg.id == id);
        entry.map_or(0, |e| e.delivery_attempts)
    }

    fn clear_outbox_failures(&mut self, id: OutboxId) -> Result<(), DbError> {
        if let Some(e) = self.outbox.iter_mut().find(|e| e.msg.id == id) {
            e.delivery_attempts = 0;
        }
        Ok(())
    }

    fn dead_letter_outbox(&mut self, id: OutboxId) -> Result<(), DbError> {
        if let Some(e) = self.outbox.iter_mut().find(|e| e.msg.id == id) {
            e.dead_lettered = true;
        }
        Ok(())
    }

    fn outbox_depth(&self) -> Result<u64, DbError> {
        Ok(self
            .outbox
            .iter()
            .filter(|e| !e.dispatched && !e.dead_lettered)
            .count() as u64)
    }
}

#[async_trait]
impl JournalStore for InMemoryDb {
    async fn events(&self, run: &RunId) -> Result<Vec<EventKind>, DbError> {
        self.state().events(run)
    }

    async fn run_trigger_record(&self, run: &RunId) -> Result<Option<serde_json::Value>, DbError> {
        self.state().run_trigger_record(run)
    }

    async fn asks_of_gates(
        &self,
        gates: &[(RunId, StepId)],
    ) -> Result<HashMap<RunId, Vec<EventKind>>, DbError> {
        self.ask_reads.fetch_add(1, Ordering::Relaxed);
        self.state().asks_of_gates(gates)
    }

    async fn append_event(&self, event: &EventKind) -> Result<(), DbError> {
        self.interleave_point("append_event").await;
        self.state().append_event(event)
    }

    async fn enqueue_outbox(&self, msg: &OutboxMessage) -> Result<(), DbError> {
        self.outbox_enqueues.fetch_add(1, Ordering::Relaxed);
        self.state().enqueue_outbox(msg);
        Ok(())
    }

    async fn claim_outbox(
        &self,
        owner: &str,
        kind: Option<&str>,
        limit: u32,
        visibility_ms: i64,
    ) -> Result<Vec<OutboxMessage>, DbError> {
        self.state().claim_outbox(owner, kind, limit, visibility_ms)
    }

    async fn newest_refusal_statuses(
        &self,
        commit: ProjectCommit<'_>,
        context: &str,
    ) -> Result<Vec<OutboxMessage>, DbError> {
        self.interleave_point("newest_refusal_statuses").await;
        Ok(self.state().newest_refusal_statuses(commit, context))
    }

    async fn renew_outbox_claim(
        &self,
        id: OutboxId,
        owner: &str,
        visibility_ms: i64,
    ) -> Result<bool, DbError> {
        self.state().renew_outbox_claim(id, owner, visibility_ms)
    }

    async fn expedite_outbox_claims(
        &self,
        owner: &str,
        kind: &str,
        keys: &[String],
    ) -> Result<u64, DbError> {
        Ok(self.state().expedite_outbox_claims(owner, kind, keys))
    }

    async fn mark_dispatched(&self, id: OutboxId) -> Result<(), DbError> {
        self.state().mark_dispatched(id)
    }

    async fn outbox_key_pending(&self, idempotency_key: &str) -> Result<bool, DbError> {
        self.state().outbox_key_pending(idempotency_key)
    }

    async fn record_outbox_failure(&self, id: OutboxId) -> Result<u32, DbError> {
        self.state().record_outbox_failure(id)
    }

    async fn outbox_failures(&self, id: OutboxId) -> Result<u32, DbError> {
        Ok(self.state().outbox_failures(id))
    }

    async fn clear_outbox_failures(&self, id: OutboxId) -> Result<(), DbError> {
        self.state().clear_outbox_failures(id)
    }

    async fn dead_letter_outbox(&self, id: OutboxId) -> Result<(), DbError> {
        self.state().dead_letter_outbox(id)
    }

    async fn outbox_depth(&self) -> Result<u64, DbError> {
        self.state().outbox_depth()
    }

    async fn oldest_pending_outbox(&self, kinds: &[&str]) -> Result<Option<Timestamp>, DbError> {
        let state = self.state();
        // The outbox is in id order.
        let first = |kind: &&str| {
            let pending = |e: &&crate::db::OutboxEntry| {
                e.msg.kind == **kind && !e.dispatched && !e.dead_lettered
            };
            state.outbox.iter().find(pending).map(|e| e.msg.at)
        };
        Ok(kinds.iter().filter_map(first).min_by_key(|at| at.0))
    }
}
