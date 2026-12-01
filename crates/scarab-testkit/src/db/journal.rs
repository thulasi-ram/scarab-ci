//! `impl JournalStore for InMemoryDb`: the event log and the outbox.

use async_trait::async_trait;
use scarab_engine::stores::JournalStore;
use scarab_engine::{DbError, EventKind, OutboxId, OutboxMessage, RunId};

use super::{enqueue_outbox_locked, take_event_append_failure, InMemoryDb};

#[async_trait]
impl JournalStore for InMemoryDb {
    async fn events(&self, run: &RunId) -> Result<Vec<EventKind>, DbError> {
        Ok(self
            .state
            .lock()
            .unwrap()
            .events
            .iter()
            .filter(|e| &e.run == run)
            .cloned()
            .collect())
    }

    async fn run_trigger_record(&self, run: &RunId) -> Result<Option<serde_json::Value>, DbError> {
        Ok(self
            .state
            .lock()
            .unwrap()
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

    async fn append_event(&self, event: &EventKind) -> Result<(), DbError> {
        self.interleave_point("append_event").await;
        let mut st = self.state.lock().unwrap();
        take_event_append_failure(&mut st, std::slice::from_ref(event))?;
        st.events.push(event.clone());
        Ok(())
    }

    async fn enqueue_outbox(&self, msg: &OutboxMessage) -> Result<(), DbError> {
        let mut st = self.state.lock().unwrap();
        enqueue_outbox_locked(&mut st, msg);
        Ok(())
    }

    async fn claim_outbox(
        &self,
        owner: &str,
        kind: Option<&str>,
        limit: u32,
        visibility_ms: i64,
    ) -> Result<Vec<OutboxMessage>, DbError> {
        let mut st = self.state.lock().unwrap();
        let mut out = Vec::new();
        // Claim-lease expiry is a property of the STORED claim (mirrors the
        // postgres `claimed_until` column), not of the reclaiming call: a
        // message claimed with a positive visibility window is hidden from
        // every drainer until that instant; a zero (or negative) window
        // writes an already-expired claim, so the message is immediately
        // reclaimable — how tests drive crash/restart re-polls of in-flight
        // work (ADR-0047).
        let now = std::time::Instant::now();
        for entry in st.outbox.iter_mut() {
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
        Ok(out)
    }

    async fn renew_outbox_claim(
        &self,
        id: OutboxId,
        owner: &str,
        visibility_ms: i64,
    ) -> Result<bool, DbError> {
        let mut st = self.state.lock().unwrap();
        let Some(e) = st.outbox.iter_mut().find(|e| e.msg.id == id) else {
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

    async fn mark_dispatched(&self, id: OutboxId) -> Result<(), DbError> {
        let mut st = self.state.lock().unwrap();
        if let Some(e) = st.outbox.iter_mut().find(|e| e.msg.id == id) {
            e.dispatched = true;
        }
        Ok(())
    }

    async fn outbox_key_pending(&self, idempotency_key: &str) -> Result<bool, DbError> {
        let st = self.state.lock().unwrap();
        Ok(st
            .outbox
            .iter()
            .any(|e| e.msg.idempotency_key == idempotency_key && !e.dispatched && !e.dead_lettered))
    }

    async fn record_outbox_failure(&self, id: OutboxId) -> Result<u32, DbError> {
        let mut st = self.state.lock().unwrap();
        Ok(st
            .outbox
            .iter_mut()
            .find(|e| e.msg.id == id)
            .map(|e| {
                e.delivery_attempts += 1;
                e.delivery_attempts
            })
            .unwrap_or(0))
    }

    async fn dead_letter_outbox(&self, id: OutboxId) -> Result<(), DbError> {
        let mut st = self.state.lock().unwrap();
        if let Some(e) = st.outbox.iter_mut().find(|e| e.msg.id == id) {
            e.dead_lettered = true;
        }
        Ok(())
    }

    async fn outbox_depth(&self) -> Result<u64, DbError> {
        let st = self.state.lock().unwrap();
        Ok(st
            .outbox
            .iter()
            .filter(|e| !e.dispatched && !e.dead_lettered)
            .count() as u64)
    }
}
