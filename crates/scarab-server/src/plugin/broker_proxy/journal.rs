//! The broker journal: one row per request, written off the request path by
//! a batching writer, and the drain that stops it at shutdown.

use std::sync::Arc;
use std::time::Duration;

use axum::http::StatusCode;
use tokio::sync::{mpsc, oneshot};
// Tokio's clock, so a test can pause and advance it past a cache's limits.
use tokio::time::Instant;

use scarab_plugin::{BrokerJournalEntry, BrokerJournalPhase, PluginStore};

use crate::plugin::broker_proxy::{
    JOURNAL_BATCH, MAX_JOURNAL_PATH_CHARS, MAX_JOURNAL_QUERY_CHARS, MAX_JOURNAL_SLOT_CHARS,
};

/// Stops the journal writer at shutdown, once it has written what is
/// queued. Dropping it stops nothing: the writer then runs until the proxy
/// is gone.
pub struct BrokerJournalDrain {
    pub(super) stop: oneshot::Sender<()>,
    pub(super) writer: tokio::task::JoinHandle<()>,
}

impl BrokerJournalDrain {
    /// Write every journal entry queued so far, then stop the writer. An
    /// entry queued after this is called is not written. Waits at most
    /// `limit`; `false` if the writer had not finished by then.
    pub async fn finish(self, limit: Duration) -> bool {
        let _ = self.stop.send(());
        tokio::time::timeout(limit, self.writer).await.is_ok()
    }
}

/// Drain the journal queue into the store, a batch per round trip, until
/// the proxy is gone or `stop` fires. On `stop` the queue is closed and
/// what it holds is written before the writer returns; a dropped `stop`
/// changes nothing.
pub(super) async fn write_journal(
    store: Arc<dyn PluginStore>,
    mut rx: mpsc::Receiver<BrokerJournalEntry>,
    mut stop: oneshot::Receiver<()>,
) {
    let mut batch = Vec::with_capacity(JOURNAL_BATCH);
    let mut stoppable = true;
    loop {
        let first = tokio::select! {
            stopped = &mut stop, if stoppable => {
                if stopped.is_ok() {
                    break;
                }
                stoppable = false;
                continue;
            }
            next = rx.recv() => match next {
                Some(entry) => entry,
                None => return,
            },
        };
        batch.push(first);
        fill_batch(&mut rx, &mut batch);
        write_batch(store.as_ref(), &mut batch).await;
    }
    // Shutdown: refuse new entries, then write what the queue holds. A
    // read that reserved its slot before the close (it may be waiting on
    // its upstream, credential already sent) still sends its row: `recv`
    // returns `None` only once the queue is empty and every reserved slot
    // has sent or been dropped. `try_recv` would answer `Empty` while one
    // is outstanding, and that row would be lost.
    rx.close();
    while let Some(entry) = rx.recv().await {
        batch.push(entry);
        fill_batch(&mut rx, &mut batch);
        write_batch(store.as_ref(), &mut batch).await;
    }
}

/// Top `batch` up from the queue without waiting.
fn fill_batch(rx: &mut mpsc::Receiver<BrokerJournalEntry>, batch: &mut Vec<BrokerJournalEntry>) {
    while batch.len() < JOURNAL_BATCH {
        match rx.try_recv() {
            Ok(entry) => batch.push(entry),
            Err(_) => break,
        }
    }
}

/// Write `batch` and empty it. A failed write is retried once; then the
/// batch is logged and counted as lost.
async fn write_batch(store: &dyn PluginStore, batch: &mut Vec<BrokerJournalEntry>) {
    if let Err(first) = store.append_broker_journal(batch).await {
        tokio::time::sleep(Duration::from_secs(1)).await;
        if let Err(again) = store.append_broker_journal(batch).await {
            crate::base::metrics::record_plugin_journal_lost(batch.len());
            tracing::error!(
                lost = batch.len(),
                first = %first,
                error = %again,
                "broker: journal write failed twice; entries lost"
            );
        }
    }
    batch.clear();
}

/// One request's journal rows in the making.
pub(super) struct Draft {
    request_id: String,
    installation_id: String,
    pub(super) slot: String,
    /// The connection the request named (ADR 0097 §6): `default` on the
    /// short route and the exchange route, the name as sent on the long
    /// one, and empty when the path did not parse (with the slot).
    pub(super) connection: String,
    method: String,
    path: String,
    upstream_path: Option<String>,
    query: Option<String>,
    rule: Option<String>,
    started_at: i64,
    started: Instant,
}

impl Draft {
    /// The query as sent, bounded: what a refused query is journaled with.
    pub(super) fn note_query(&mut self, query: Option<&str>) {
        self.query = query.map(|q| bounded(q, MAX_JOURNAL_QUERY_CHARS));
    }

    /// The read rule a request matched, and the upstream path and query it
    /// is forwarded as, bounded.
    pub(super) fn note_match(&mut self, matched: &scarab_plugin::ReadRequestMatch<'_>) {
        self.rule = Some(matched.rule_label.clone());
        self.upstream_path = Some(bounded(&matched.upstream_path, MAX_JOURNAL_PATH_CHARS));
        self.note_query(matched.upstream_query.as_deref());
    }

    /// The exchange rule a request matched (`create_session: POST
    /// /sessions`), and the path it is forwarded to
    /// ([`Self::note_destination`] adds the host).
    pub(super) fn note_rule(&mut self, label: &str, upstream_path: &str) {
        self.rule = Some(bounded(label, MAX_JOURNAL_PATH_CHARS));
        self.upstream_path = Some(bounded(upstream_path, MAX_JOURNAL_PATH_CHARS));
    }

    /// The host an exchange request goes to, before the path
    /// [`Self::note_rule`] noted: under a host template it differs between
    /// exchanges, and the binding does not record which one this was.
    pub(super) fn note_destination(&mut self, authority: &str) {
        let path = self.upstream_path.take().unwrap_or_default();
        self.upstream_path = Some(bounded(
            &format!("{authority}{path}"),
            MAX_JOURNAL_PATH_CHARS,
        ));
    }

    pub(super) fn new(
        installation_id: &str,
        slot: &str,
        connection: &str,
        method: &str,
        raw_path: &str,
        started_at: i64,
        started: Instant,
    ) -> Self {
        Self {
            request_id: uuid::Uuid::new_v4().to_string(),
            installation_id: installation_id.to_string(),
            slot: bounded(slot, MAX_JOURNAL_SLOT_CHARS),
            connection: bounded(connection, MAX_JOURNAL_SLOT_CHARS),
            method: bounded(method, 16),
            path: bounded(raw_path, MAX_JOURNAL_PATH_CHARS),
            upstream_path: None,
            query: None,
            rule: None,
            started_at,
            started,
        }
    }

    fn row(
        &self,
        phase: BrokerJournalPhase,
        status: StatusCode,
        bytes: Option<u64>,
        denied_reason: Option<String>,
    ) -> BrokerJournalEntry {
        BrokerJournalEntry {
            request_id: self.request_id.clone(),
            phase,
            installation_id: self.installation_id.clone(),
            slot: self.slot.clone(),
            connection: self.connection.clone(),
            method: self.method.clone(),
            path: self.path.clone(),
            upstream_path: self.upstream_path.clone(),
            query: self.query.clone(),
            rule: self.rule.clone(),
            status: Some(status.as_u16()),
            bytes,
            started_at: self.started_at,
            duration_ms: Some(self.started.elapsed().as_millis().min(u64::MAX as u128) as u64),
            denied_reason,
        }
    }

    pub(super) fn refused(&self, status: StatusCode, reason: &str) -> BrokerJournalEntry {
        self.row(
            BrokerJournalPhase::Refused,
            status,
            None,
            Some(reason.to_string()),
        )
    }

    pub(super) fn head(&self, status: StatusCode) -> BrokerJournalEntry {
        self.row(BrokerJournalPhase::Head, status, None, None)
    }

    pub(super) fn end(
        &self,
        status: StatusCode,
        bytes: u64,
        why: Option<&str>,
    ) -> BrokerJournalEntry {
        self.row(
            BrokerJournalPhase::End,
            status,
            Some(bytes),
            why.map(str::to_string),
        )
    }
}

/// Bounded journal text: at most `max` characters, no NUL (Postgres TEXT
/// refuses it).
fn bounded(s: &str, max: usize) -> String {
    s.chars().filter(|c| *c != '\0').take(max).collect()
}
