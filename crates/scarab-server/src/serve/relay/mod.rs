//! The event relay: sends what the three logs say happened to the one webhook
//! the operator set, and keeps in Postgres how far it is.
//!
//! One replica sends at a time, under a lease. Two that send for a moment
//! repeat events and skip none: a place moves only from where its reader found
//! it, and only onto a row that is still there. A repeat has the same id, so
//! the receiver can drop it.
//!
//! Nothing here is held while the receiver is waited for: each statement takes
//! a connection of the server's pool and gives it back, and no transaction is
//! open. Nothing else in the server waits for this loop.

mod deliver;
mod envelope;

use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use rand::Rng;
use tokio::sync::watch;
use tokio::task::JoinHandle;
use tokio::time::Instant;

use scarab_db_postgres::event_log::{
    EventCursors, EventLog, EventLogMark, LogPlace, LogPoint, LogRow, NextRows, Passed,
};
use scarab_db_postgres::PostgresDb;
use scarab_engine::stores::LeaseStore;
use scarab_engine::{Clock, DbError};
use scarab_identity::IdentityStore;

use crate::base::config::EventWebhook;
use crate::base::metrics;
use deliver::{Answer, Receiver};
use envelope::{choose, About, Choice, Draft, Envelope, Event, Known, Names, RUN_ENTRIES};

/// Held by the replica that sends.
pub const EVENT_RELAY_LEASE: &str = "event-relay";
const LEASE_TTL_MS: i64 = 30_000;
/// The lease is renewed when it is this old, and asked for before each
/// request: what is left then is longer than a request takes.
const LEASE_RENEWED_AFTER: Duration = Duration::from_secs(10);

/// Between two passes with nothing left to do, and with more to read.
const PASS_EVERY: Duration = Duration::from_secs(2);
const PASS_AGAIN: Duration = Duration::from_millis(250);
/// Between two tries to take the lease, and after a database error.
const ASK_EVERY: Duration = Duration::from_secs(10);

/// How many rows one read goes through.
const WINDOW: i64 = 2_000;
/// How long one log is sent from before its place is written and the others
/// get their turn. After a crash, what was sent in it is sent again.
const TURN: Duration = Duration::from_secs(10);

const LONGEST_WAIT_MS: i64 = 5 * 60 * 1000;
const LONGEST_RETRY_AFTER_MS: i64 = 60 * 60 * 1000;
/// How often an event is refused, each time by a receiver that takes a check
/// event right after, before a stand-in goes in its place: about a minute.
/// People choose the names in an event, so a longer wait is one that they can
/// cause.
const REFUSALS_BEFORE_STAND_IN: u32 = 7;
/// Within an hour of a stand-in, the receiver is known to refuse what some
/// events hold. Then two refusals are enough, or a hundred crafted names would
/// hold a log for two hours.
const REFUSALS_AFTER_STAND_IN: u32 = 2;
const AFTER_STAND_IN_MS: i64 = 60 * 60 * 1000;
/// The same for an event that gets another failure than a refusal, such as a
/// 500 or no answer. That is what a receiver that is down looks like too, so
/// this takes a day in which every check was taken.
const FAILING_ALONE_MS: i64 = 24 * 60 * 60 * 1000;
/// How long a write may hold a log back before the log lines say so.
const HELD_BACK_AFTER_MS: i64 = 60 * 1000;
const TELL_EVERY_MS: i64 = 60 * 60 * 1000;

pub struct EventRelay {
    pg: Arc<PostgresDb>,
    clock: Arc<dyn Clock>,
    /// This replica, as the lease names it.
    owner: String,
    webhook: EventWebhook,
    receiver: Receiver,
    envelope: Envelope,
    cursors: EventCursors,
    /// When this replica was last known to hold the lease.
    lead: Option<Instant>,
    /// Whether the receiver was asked if it works, since this process started.
    checked: bool,
    logs: HashMap<EventLog, LogState>,
    /// When the receiver last took a stand-in.
    stand_in_at: Option<i64>,
    /// The kinds this build does not know that were logged.
    unknown: HashSet<String>,
    stopping: watch::Receiver<bool>,
}

/// What is remembered of a log between two passes. All of it can be lost:
/// where the log is read from is asked of Postgres each time.
#[derive(Default)]
struct LogState {
    /// Up to where the log can be read, and when that was asked.
    mark: Option<(EventLogMark, i64)>,
    held_back: Option<HeldBack>,
    trouble: Option<Trouble>,
}

/// A write that was open before the mark is still open.
struct HeldBack {
    since: i64,
    told_at: Option<i64>,
}

/// The next event of the log does not get through.
struct Trouble {
    since: i64,
    tries: u32,
    /// `None` while the receiver takes nothing at all.
    alone: Option<FailingAlone>,
    next_try: i64,
    told_at: i64,
}

/// The receiver has taken the check event after each failed try.
struct FailingAlone {
    since: i64,
    refusals: u32,
}

/// What came of offering one event.
enum Offer {
    /// It needs no more work.
    Settled(Passed),
    Wait,
}

impl EventRelay {
    pub fn new(
        pg: Arc<PostgresDb>,
        clock: Arc<dyn Clock>,
        owner: String,
        webhook: EventWebhook,
        public_url: &str,
    ) -> Result<Self, String> {
        metrics::set_event_relay_leader(false);
        // Without a sender it never says "stop"; `spawn_until` has one.
        let (_, stopping) = watch::channel(false);
        Ok(Self {
            cursors: pg.event_cursors(&webhook.name),
            receiver: Receiver::new(&webhook)?,
            envelope: Envelope::new(public_url),
            pg,
            clock,
            owner,
            webhook,
            lead: None,
            checked: false,
            logs: HashMap::new(),
            stand_in_at: None,
            unknown: HashSet::new(),
            stopping,
        })
    }

    /// Send until `stop` resolves. The request under way is then finished, the
    /// places are written and the lease is given up, so another replica goes
    /// on at once.
    pub fn spawn_until(
        mut self,
        stop: impl Future<Output = ()> + Send + 'static,
    ) -> JoinHandle<()> {
        let (tell, stopping) = watch::channel(false);
        self.stopping = stopping;
        tokio::spawn(async move {
            stop.await;
            let _ = tell.send(true);
        });
        tokio::spawn(self.run())
    }

    async fn run(mut self) {
        tracing::info!(host = %self.webhook.host, name = %self.webhook.name, "event relay started");
        let mut stopping = self.stopping.clone();
        while !self.is_stopping() {
            let wait = self.pass().await.unwrap_or_else(|e| {
                tracing::warn!(error = %e, "event relay: a pass failed; events wait");
                ASK_EVERY
            });
            tokio::select! {
                _ = stopping.changed() => break,
                () = tokio::time::sleep(wait) => {}
            }
        }
        metrics::set_event_relay_leader(false);
        // Nothing happens when another replica holds it.
        if let Err(e) = self.pg.release_lease(EVENT_RELAY_LEASE, &self.owner).await {
            tracing::warn!(error = %e, "event relay: could not release the lease");
        }
    }

    fn is_stopping(&self) -> bool {
        *self.stopping.borrow()
    }

    /// Go through each log once, as far as the time for one turn goes. How long
    /// to wait before the next pass.
    pub async fn pass(&mut self) -> Result<Duration, DbError> {
        if !self.leads().await? {
            return Ok(ASK_EVERY);
        }
        if !self.checked {
            self.checked = true;
            self.check_at_start().await;
        }
        let now = self.now().await;
        let (mut more, mut failed) = (false, false);
        for place in self.cursors.places().await? {
            if self.is_stopping() || !self.leads().await? {
                break;
            }
            let log = place.log.name();
            match self.turn(place, now).await {
                Ok(again) => more |= again,
                // The other logs go on.
                Err(e) => {
                    failed = true;
                    tracing::warn!(log, error = %e, "event relay: a log could not be read or \
                                   its place written; its events wait");
                }
            }
        }
        Ok(match (failed, more) {
            (true, _) => ASK_EVERY,
            (false, true) => PASS_AGAIN,
            (false, false) => PASS_EVERY,
        })
    }

    /// Whether this replica may send now. Asks for the lease when it is due.
    async fn leads(&mut self) -> Result<bool, DbError> {
        let fresh = |at: Instant| at.elapsed() < LEASE_RENEWED_AFTER;
        if self.lead.is_some_and(fresh) {
            return Ok(true);
        }
        let led = self.lead.is_some();
        // Until Postgres says otherwise, another replica may have it.
        let asked = Instant::now();
        let lease = self.pg.lease(EVENT_RELAY_LEASE, &self.owner, LEASE_TTL_MS);
        let held = match lease.await {
            Ok(lease) => lease.owner == self.owner,
            Err(e) => {
                self.lose_lead();
                return Err(e);
            }
        };
        if held && !led {
            let now = self.now().await;
            let new = self.cursors.start(self.webhook.from_beginning, now).await?;
            metrics::set_event_relay_leader(true);
            if new {
                let from = if self.webhook.from_beginning {
                    "with the first event stored"
                } else {
                    "with the next event"
                };
                tracing::info!(name = %self.webhook.name, "event relay: a new name starts {from}");
            }
            tracing::info!(host = %self.webhook.host, "event relay: this replica sends the events");
        }
        if held {
            self.lead = Some(asked);
        } else if led {
            tracing::info!("event relay: another replica sends the events now");
            self.lose_lead();
        }
        Ok(held)
    }

    /// Forget all that holds only for the replica that sends, and show in the
    /// metrics that this one does not.
    fn lose_lead(&mut self) {
        self.lead = None;
        self.logs.clear();
        metrics::set_event_relay_leader(false);
    }

    /// Send an event that says nothing, so whoever set the webhook up sees
    /// whether it works before anything happens.
    async fn check_at_start(&self) {
        let host = &self.webhook.host;
        match self.check().await {
            Answer::Accepted => tracing::info!(%host, "the event webhook took the check event"),
            Answer::Refused { status, .. } => tracing::warn!(
                %host,
                status,
                "the event webhook refused the check event: check its address and its key. \
                 Events wait until it takes them"
            ),
            Answer::None(error) => tracing::warn!(
                %host,
                error,
                "the event webhook did not answer the check event; events wait until it does"
            ),
        }
    }

    async fn check(&self) -> Answer {
        let now = self.now().await;
        self.send(&self.envelope.check(now)).await
    }

    /// Send from one log. `true` when there is more to do at once.
    async fn turn(&mut self, place: LogPlace, now: i64) -> Result<bool, DbError> {
        let log = place.log;
        if place.end < place.seq {
            self.logs.remove(&log);
            if self.cursors.step_back(log, place.seq, now).await? {
                tracing::warn!(
                    log = log.name(),
                    sent = place.seq,
                    end = place.end,
                    "event relay: the log ends before the last event sent, so its rows were \
                     deleted or restored without the relay's own tables. The relay goes on from \
                     the last row that is older than what it sent"
                );
            }
            return Ok(true);
        }
        let first_look = !self.logs.contains_key(&log);
        let state = self.logs.entry(log).or_default();
        if place.end == place.seq {
            *state = LogState::default();
            metrics::set_event_relay_done_until(log.name(), now);
            return Ok(false);
        }
        if first_look {
            // The replica that sent before may have left it far behind.
            let until = place.next_at.map_or(now, |at| at.min(now));
            metrics::set_event_relay_done_until(log.name(), until);
        }
        // Further ahead than any wait: the clock was set back meanwhile.
        let waits = |t: &Trouble| (1..=LONGEST_RETRY_AFTER_MS).contains(&(t.next_try - now));
        if state.trouble.as_ref().is_some_and(waits) {
            return Ok(false);
        }
        let (mark, marked_at) = match state.mark.take() {
            Some(marked) => marked,
            None => match self.cursors.mark(log).await? {
                Some(mark) => (mark, now),
                None => return Ok(false),
            },
        };
        let next = self
            .cursors
            .next_rows(&mark, place.seq, WINDOW, RUN_ENTRIES)
            .await?;
        let rows = match next {
            NextRows::Writing(pids) => {
                state.mark = Some((mark, marked_at));
                state.tell_held_back(log, &pids, now);
                return Ok(false);
            }
            // Without a mark, the next pass takes a new one.
            NextRows::Gone => return Ok(true),
            NextRows::Rows(rows) if rows.is_empty() => return Ok(true),
            NextRows::Rows(rows) => rows,
        };
        state.held_back = None;
        match self.send_rows(place, rows).await? {
            Sent::UpTo(seq) if seq >= mark.seq() => {
                metrics::set_event_relay_done_until(log.name(), marked_at);
                Ok(false)
            }
            Sent::UpTo(_) => {
                self.remember(log, mark, marked_at);
                Ok(true)
            }
            Sent::Waiting => {
                self.remember(log, mark, marked_at);
                Ok(false)
            }
            Sent::Moved => Ok(true),
        }
    }

    fn remember(&mut self, log: EventLog, mark: EventLogMark, marked_at: i64) {
        // Not after the lease was lost: another replica reads the log now.
        if self.lead.is_some() {
            self.logs.entry(log).or_default().mark = Some((mark, marked_at));
        }
    }

    /// Send the events among `rows`, the ones after `place`, until one has to
    /// wait or the turn is over, and write how far that went.
    async fn send_rows(&mut self, place: LogPlace, rows: Vec<LogRow>) -> Result<Sent, DbError> {
        let log = place.log;
        let mut drafts: Vec<(LogPoint, Option<Draft>)> = Vec::with_capacity(rows.len());
        for row in rows {
            let point = row.point;
            let draft = match choose(log, row) {
                Choice::Send(draft) => Some(draft),
                Choice::Leave => None,
                Choice::Unknown(kind) => {
                    self.note_unknown(log, kind);
                    None
                }
            };
            drafts.push((point, draft));
        }
        let names = self.names(&drafts).await?;
        let started = Instant::now();
        let mut at = place.seq;
        // Where the place moves at the next write.
        let mut done: Option<LogPoint> = None;
        let mut waiting = false;
        for (point, draft) in &drafts {
            if let Some(draft) = draft {
                if self.is_stopping() || started.elapsed() > TURN || !self.leads().await? {
                    break;
                }
                match self.offer(log, draft, &names).await? {
                    Offer::Settled(Passed::Done) => {}
                    // A write of its own: it holds which event was refused.
                    Offer::Settled(stand_in) => {
                        if !self.move_place(log, at, *point, stand_in).await? {
                            return Ok(Sent::Moved);
                        }
                        at = point.seq;
                        done = None;
                        continue;
                    }
                    Offer::Wait => {
                        waiting = true;
                        break;
                    }
                }
            }
            done = Some(*point);
        }
        if let Some(point) = done {
            if !self.move_place(log, at, point, Passed::Done).await? {
                return Ok(Sent::Moved);
            }
            at = point.seq;
        }
        Ok(if waiting {
            Sent::Waiting
        } else {
            Sent::UpTo(at)
        })
    }

    /// Write that `log` is done up to `to`. `false`: another replica moved the
    /// place, or a failover took the row back. Then nothing remembered holds,
    /// the lease among it.
    async fn move_place(
        &mut self,
        log: EventLog,
        from: i64,
        to: LogPoint,
        passed: Passed,
    ) -> Result<bool, DbError> {
        let now = self.now().await;
        let moved = self.cursors.advance(log, from, to, passed, now).await?;
        if !moved {
            tracing::info!(
                log = log.name(),
                "event relay: the place in the log moved meanwhile; it is read again"
            );
            self.lose_lead();
        }
        Ok(moved)
    }

    /// Try once to send `draft`, the next event of `log`, or the stand-in that
    /// takes its place when the receiver refuses it for what it holds.
    async fn offer(
        &mut self,
        log: EventLog,
        draft: &Draft,
        names: &Names,
    ) -> Result<Offer, DbError> {
        let event = self.envelope.finish(draft, names);
        let answer = self.send(&event).await;
        let now = self.now().await;
        let (status, retry_after, why) = match &answer {
            Answer::Accepted => {
                metrics::record_event_sent();
                if let Some(trouble) = self.logs.entry(log).or_default().trouble.take() {
                    tracing::info!(
                        log = log.name(),
                        tries = trouble.tries,
                        seconds = (now - trouble.since) / 1000,
                        "event relay: the event webhook takes events again"
                    );
                }
                return Ok(Offer::Settled(Passed::Done));
            }
            Answer::Refused {
                status,
                retry_after,
            } => (Some(*status), *retry_after, format!("status {status}")),
            Answer::None(error) => (None, None, error.clone()),
        };
        metrics::record_event_failure();
        if self.is_stopping() || !self.leads().await? {
            return Ok(Offer::Wait);
        }
        // Is it this event, or everything?
        let takes_others = matches!(self.check().await, Answer::Accepted);
        let trouble = self
            .logs
            .entry(log)
            .or_default()
            .trouble
            .get_or_insert_with(|| Trouble::new(now));
        let lately = |at: i64| now - at < AFTER_STAND_IN_MS;
        let enough = if self.stand_in_at.is_some_and(lately) {
            REFUSALS_AFTER_STAND_IN
        } else {
            REFUSALS_BEFORE_STAND_IN
        };
        let refusals = trouble.tried(now, answer.is_refusal(), takes_others, retry_after);
        let stand_in = refusals >= enough || trouble.fails_alone_for(now) >= FAILING_ALONE_MS;
        if trouble.tell(now) {
            tracing::warn!(
                log = log.name(),
                host = %self.webhook.host,
                event = %event.id,
                tries = trouble.tries,
                takes_others,
                "event relay: the event webhook did not take an event ({why}). It is tried again; \
                 later ones of this log wait"
            );
        }
        if !stand_in || self.is_stopping() || !self.leads().await? {
            return Ok(Offer::Wait);
        }
        self.offer_stand_in(log, draft, names, status).await
    }

    /// Tell the receiver that something happened without what it refuses, so
    /// that nobody keeps an action from it by the names they choose.
    async fn offer_stand_in(
        &mut self,
        log: EventLog,
        draft: &Draft,
        names: &Names,
        status: Option<u16>,
    ) -> Result<Offer, DbError> {
        let event = self.envelope.stand_in(draft, names, status);
        let taken = matches!(self.send(&event).await, Answer::Accepted);
        if !taken {
            tracing::warn!(
                log = log.name(),
                event = %event.id,
                status,
                "event relay: the event webhook takes the check event, but neither this event nor \
                 its stand-in, so the log waits until it does"
            );
            return Ok(Offer::Wait);
        }
        metrics::record_event_stand_in();
        tracing::warn!(
            log = log.name(),
            event = %event.id,
            kind = %event.kind,
            status,
            "event relay: the event webhook refuses this event and takes others, so a stand-in \
             without its names was sent. The event is kept in its log, and its number in \
             event_relay_refused"
        );
        self.stand_in_at = Some(self.now().await);
        if let Some(state) = self.logs.get_mut(&log) {
            state.trouble = None;
        }
        Ok(Offer::Settled(Passed::StandIn(status)))
    }

    async fn send(&self, event: &Event) -> Answer {
        let now = self.now().await;
        self.receiver.send(&event.id, &event.body, now).await
    }

    /// The Runs and the people that `drafts` name.
    async fn names(&self, drafts: &[(LogPoint, Option<Draft>)]) -> Result<Names, DbError> {
        let (mut runs, mut people) = (HashSet::new(), HashSet::new());
        for draft in drafts.iter().filter_map(|(_, draft)| draft.as_ref()) {
            if let About::Run { id, .. } = &draft.about {
                runs.insert(id.clone());
            }
            people.extend(draft.person.clone());
            people.extend(draft.ended_by.clone());
        }
        let runs: Vec<String> = runs.into_iter().collect();
        let people: Vec<String> = people.into_iter().collect();
        let found = self
            .pg
            .lookup_many(&people)
            .await
            .map_err(|e| DbError::Other(e.to_string()))?;
        let mut names = Names {
            runs: self.cursors.run_labels(&runs).await?,
            ..Names::default()
        };
        for principal in found {
            for name in [&principal.id, &principal.handle] {
                let known = Known {
                    id: principal.id.clone(),
                    handle: principal.handle.clone(),
                };
                names.people.insert(name.clone(), known);
            }
        }
        Ok(names)
    }

    fn note_unknown(&mut self, log: EventLog, kind: String) {
        if !self.unknown.contains(&kind) {
            tracing::warn!(
                log = log.name(),
                kind,
                "event relay: events of a kind this server does not know are not sent. A newer \
                 server wrote them, during an upgrade or before a rollback"
            );
            self.unknown.insert(kind);
        }
    }

    async fn now(&self) -> i64 {
        self.clock.now().await.0
    }
}

/// How far [`EventRelay::send_rows`] came.
enum Sent {
    /// The row up to which nothing is left to do.
    UpTo(i64),
    /// The receiver did not take one.
    Waiting,
    /// The place is not where this replica left it.
    Moved,
}

impl Trouble {
    fn new(now: i64) -> Self {
        Self {
            since: now,
            tries: 0,
            alone: None,
            next_try: now,
            // Never yet.
            told_at: now - TELL_EVERY_MS,
        }
    }

    /// Note a failed try, whether it was `refused`, and whether the receiver
    /// took a check event right after. How often it has now refused this event
    /// while it took others.
    fn tried(
        &mut self,
        now: i64,
        refused: bool,
        takes_others: bool,
        retry_after: Option<Duration>,
    ) -> u32 {
        self.tries += 1;
        if !takes_others {
            self.alone = None;
            self.next_try = now + wait_ms(self.tries, retry_after);
            return 0;
        }
        let alone = self.alone.get_or_insert(FailingAlone {
            since: now,
            refusals: 0,
        });
        alone.refusals += u32::from(refused);
        // The waits start short again after an outage.
        let tries = if refused { alone.refusals } else { self.tries };
        self.next_try = now + wait_ms(tries, retry_after);
        alone.refusals
    }

    /// For how long the receiver has taken every check, and not this event.
    fn fails_alone_for(&self, now: i64) -> i64 {
        self.alone.as_ref().map_or(0, |alone| now - alone.since)
    }

    /// Whether it is time for a log line.
    fn tell(&mut self, now: i64) -> bool {
        let due = now - self.told_at >= TELL_EVERY_MS;
        if due {
            self.told_at = now;
        }
        due
    }
}

impl LogState {
    /// Name the sessions whose write keeps the log from being read, once it
    /// takes long.
    fn tell_held_back(&mut self, log: EventLog, pids: &[Option<i32>], now: i64) {
        let held = self.held_back.get_or_insert(HeldBack {
            since: now,
            told_at: None,
        });
        let told_lately = held.told_at.is_some_and(|at| now - at < HELD_BACK_AFTER_MS);
        if now - held.since < HELD_BACK_AFTER_MS || told_lately {
            return;
        }
        held.told_at = Some(now);
        let sessions: Vec<String> = pids
            .iter()
            .map(|pid| pid.map_or("a prepared transaction".to_string(), |pid| pid.to_string()))
            .collect();
        tracing::warn!(
            seconds = (now - held.since) / 1000,
            "event relay: events are held back by a write to `{}` that is still open in Postgres \
             session {}. See it with SELECT * FROM pg_stat_activity WHERE pid = <session>; for a \
             prepared transaction, SELECT * FROM pg_prepared_xacts",
            log.table(),
            sessions.join(", "),
        );
    }
}

/// How long to wait after the try number `tries`: a second, doubled each time
/// up to five minutes, and a fifth more or less, so that several senders do
/// not come back together. Longer when the receiver asks for it.
fn wait_ms(tries: u32, retry_after: Option<Duration>) -> i64 {
    let doubled = 1_000_i64 << tries.saturating_sub(1).min(20);
    let wait = doubled.min(LONGEST_WAIT_MS);
    let wait = wait + rand::thread_rng().gen_range(-wait / 5..=wait / 5);
    let asked = retry_after.map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX));
    wait.max(asked.min(LONGEST_RETRY_AFTER_MS))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Kills: no wait at all after a 429, and a receiver that can stop its own
    /// events for longer than an hour.
    #[test]
    fn a_wait_doubles_up_to_five_minutes_and_takes_the_receivers_word_for_an_hour() {
        let minute = 60 * 1000;
        for (tries, asked_seconds, shortest, longest) in [
            (1, None, 800, 1_200),
            (4, None, 6_400, 9_600),
            (60, None, 4 * minute, 6 * minute),
            (1, Some(90), 90_000, 90_000),
            (1, Some(u64::MAX), 60 * minute, 60 * minute),
        ] {
            let wait = wait_ms(tries, asked_seconds.map(Duration::from_secs));
            assert!((shortest..=longest).contains(&wait), "{tries}: {wait}");
        }
    }
}
