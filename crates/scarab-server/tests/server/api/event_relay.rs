//! The event relay against real Postgres and a real HTTP receiver in this
//! process. The clock is the test's, so days of waiting take no time; each
//! `pass` is called by hand. Skips when `SCARAB_TEST_DATABASE_URL` is unset.
//!
//! What an event holds is tested beside the code (`serve/relay/envelope.rs`),
//! and the reading order that skips no late commit in scarab-db-postgres
//! (`event_fence`).

use std::collections::HashSet;
use std::io::Write as _;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use axum::extract::{Request, State};
use axum::http::StatusCode;
use serde_json::{json, Value};
use sqlx::PgExecutor;
use tokio::sync::{oneshot, Notify};

use scarab_db_postgres::PostgresDb;
use scarab_engine::Clock;
use scarab_identity::{
    IdentityStore, OrgSecurityEventLog, Placeholder, ProviderIdentity, SecurityEvent, SignInLog,
    SignInRecord,
};
use scarab_server::config::{Cli, Config, EventWebhook, ExecutorKind, Role};
use scarab_server::serve::boot::spawn_event_relay;
use scarab_server::serve::relay::EventRelay;
use scarab_testkit::FakeClock;

use crate::common::{fresh_pg, TestDb};

const PAGE: &str =
    include_str!("../../../../../ui/scarab-docs-ui/src/content/docs/usage/sending-events.mdx");
const KEY: &str = "whsec_MfKQ9r8GKYqrTwjUPD8ILPZIo2LaLaSw";
const HOUR: i64 = 60 * 60 * 1000;
/// Longer than the longest wait between two tries.
const NEXT_TRY: i64 = 6 * 60 * 1000 + 1;

/// One request, as it arrived, and the status it got.
#[derive(Debug, Clone)]
struct Seen {
    path: String,
    headers: Value,
    body: String,
    status: u16,
}

impl Seen {
    fn id(&self) -> String {
        self.headers["webhook-id"].as_str().unwrap().to_string()
    }

    /// The event that only asks whether the receiver works.
    fn is_check(&self) -> bool {
        self.id().contains("-check-")
    }

    fn is_stand_in(&self) -> bool {
        self.body.contains("content_refused")
    }
}

type Answer = Box<dyn Fn(&Seen) -> u16 + Send>;

struct Receiver {
    seen: Mutex<Vec<Seen>>,
    /// The status each request gets. A 302 points at `/elsewhere`.
    answer: Mutex<Answer>,
    /// Told of each request, before it is answered.
    arrived: Notify,
    /// What the next event is answered after.
    hold: Mutex<Option<oneshot::Receiver<()>>>,
}

impl Receiver {
    fn answers(&self, answer: impl Fn(&Seen) -> u16 + Send + 'static) {
        *self.answer.lock().unwrap() = Box::new(answer);
    }

    /// Leave the next event without an answer until the sender is used.
    fn hold_next(&self) -> oneshot::Sender<()> {
        let (release, held) = oneshot::channel();
        *self.hold.lock().unwrap() = Some(held);
        release
    }

    fn seen(&self) -> Vec<Seen> {
        self.seen.lock().unwrap().clone()
    }

    /// Wait until `count` requests with an event have arrived.
    async fn events(&self, count: usize) {
        while self.seen().iter().filter(|s| !s.is_check()).count() < count {
            self.arrived.notified().await;
        }
    }

    /// The ids of the events that got a 200, in the order they came.
    fn taken(&self) -> Vec<String> {
        let seen = self.seen();
        let taken = seen.iter().filter(|s| !s.is_check() && s.status == 200);
        taken.map(Seen::id).collect()
    }
}

async fn receive(
    State(receiver): State<Arc<Receiver>>,
    request: Request,
) -> (StatusCode, [(&'static str, &'static str); 1]) {
    let (parts, body) = request.into_parts();
    let headers: serde_json::Map<String, Value> = parts
        .headers
        .iter()
        .map(|(name, value)| (name.to_string(), value.to_str().unwrap().into()))
        .collect();
    let body = axum::body::to_bytes(body, 1 << 20).await.unwrap();
    let mut seen = Seen {
        path: parts.uri.path().to_string(),
        headers: headers.into(),
        body: String::from_utf8(body.to_vec()).unwrap(),
        status: 0,
    };
    let status = (receiver.answer.lock().unwrap())(&seen);
    seen.status = status;
    let held = match seen.is_check() {
        true => None,
        false => receiver.hold.lock().unwrap().take(),
    };
    receiver.seen.lock().unwrap().push(seen);
    receiver.arrived.notify_one();
    if let Some(held) = held {
        held.await.unwrap();
    }
    (
        StatusCode::from_u16(status).unwrap(),
        [("location", "/elsewhere")],
    )
}

struct World {
    tdb: TestDb,
    pg: Arc<PostgresDb>,
    clock: Arc<FakeClock>,
    receiver: Arc<Receiver>,
    address: String,
}

impl World {
    /// With a receiver that takes everything.
    async fn new() -> Option<Self> {
        let (tdb, pg) = fresh_pg().await?;
        let receiver = Arc::new(Receiver {
            seen: Mutex::new(Vec::new()),
            answer: Mutex::new(Box::new(|_| 200)),
            arrived: Notify::new(),
            hold: Mutex::new(None),
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = format!("http://{}/in", listener.local_addr().unwrap());
        let app = axum::Router::new()
            .fallback(receive)
            .with_state(receiver.clone());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
        Some(Self {
            tdb,
            pg,
            clock: Arc::new(FakeClock::new(now.as_millis() as i64)),
            receiver,
            address,
        })
    }

    /// The relay of the server `owner`, which starts with the first event.
    fn relay(&self, owner: &str) -> EventRelay {
        self.relay_of(owner, "webhook", "beginning")
    }

    fn relay_of(&self, owner: &str, name: &str, start_from: &str) -> EventRelay {
        let env = |setting: &str| {
            let value = match setting {
                "SCARAB_EVENTS_WEBHOOK_URL" => self.address.as_str(),
                "SCARAB_EVENTS_WEBHOOK_SECRET" => KEY,
                "SCARAB_EVENTS_WEBHOOK_NAME" => name,
                "SCARAB_EVENTS_WEBHOOK_START_FROM" => start_from,
                _ => return None,
            };
            Some(value.to_string())
        };
        let webhook = EventWebhook::from_env(&env).unwrap().unwrap();
        EventRelay::new(
            self.pg.clone(),
            self.clock.clone(),
            owner.to_string(),
            webhook,
            "https://ci.acme.example",
        )
        .unwrap()
    }

    /// Let `relay` do what it can, `count` times, with `step` ms in between.
    async fn rounds(&self, relay: &mut EventRelay, count: usize, step: i64) {
        for _ in 0..count {
            drain(relay).await;
            self.clock.advance(step);
        }
    }

    /// Write `count` Run events; the ends of their ids.
    async fn run_events(&self, count: usize) -> Vec<String> {
        let mut ids = Vec::new();
        for _ in 0..count {
            ids.push(run_event(&self.tdb.pool, self.clock.millis()).await);
        }
        ids
    }

    /// Write one event of the audit log; the end of its id.
    async fn audit_event(&self, target: &str) -> String {
        let at = self.clock.millis();
        let event = SecurityEvent {
            seq: 0,
            id: format!("e-{target}"),
            org: Some("acme".into()),
            at,
            kind: "op.completed".into(),
            subject: "github:alice".into(),
            caller: "session:cookie".into(),
            op: Some("token.mint_own".into()),
            target: Some(target.into()),
            confirmation_id: None,
            request_id: None,
            passkey_id: None,
            session_hash: None,
            detail: json!({}),
        };
        let seq = self.pg.append(&event).await.unwrap();
        format!("-security-{seq}-{at}")
    }

    /// Take the Run events after `seq` out of the log, and let Postgres give
    /// their numbers to later ones.
    async fn lose_run_events_after(&self, seq: i64) {
        // A failover to a standby that was behind runs no DELETE, so the
        // trigger that refuses one is off.
        let lose = format!(
            "ALTER TABLE events DISABLE TRIGGER events_append_only;
             DELETE FROM events WHERE seq > {seq};
             ALTER TABLE events ENABLE TRIGGER events_append_only;
             SELECT setval('events_seq_seq', {seq})"
        );
        sqlx::raw_sql(&lose).execute(&self.tdb.pool).await.unwrap();
        self.clock.advance(1_000);
    }

    /// Where the receiver `webhook` stands in the Run log.
    async fn place(&self) -> i64 {
        let place = "SELECT seq FROM event_relay_cursors WHERE sink = 'webhook' AND log = 'run'";
        let place = sqlx::query_scalar(place).fetch_one(&self.tdb.pool);
        place.await.unwrap()
    }

    /// The numbers of the events that got a stand-in, with the receiver's
    /// answer to them.
    async fn refused(&self) -> Vec<(i64, Option<i32>)> {
        sqlx::query_as("SELECT seq, status FROM event_relay_refused ORDER BY seq")
            .fetch_all(&self.tdb.pool)
            .await
            .unwrap()
    }
}

/// Write one Run event; the end of its id.
async fn run_event<'e>(exec: impl PgExecutor<'e>, at: i64) -> String {
    let seq: i64 = sqlx::query_scalar(
        "INSERT INTO events (run_id, version, at, payload)
         VALUES ('run-1', 1, $1, '\"RunCreated\"') RETURNING seq",
    )
    .bind(at)
    .fetch_one(exec)
    .await
    .unwrap();
    format!("-run-{seq}-{at}")
}

/// Let `relay` go on until nothing is left to do at once.
async fn drain(relay: &mut EventRelay) {
    for _ in 0..50 {
        if relay.pass().await.unwrap() >= Duration::from_secs(1) {
            return;
        }
    }
    panic!("the relay finds something to do for ever");
}

/// Do `ids` end with `ends`, one by one and in that order?
fn assert_ids(ids: &[String], ends: &[String]) {
    let same = ids.len() == ends.len() && ids.iter().zip(ends).all(|(id, end)| id.ends_with(end));
    assert!(same, "{ids:?} are not {ends:?}");
}

/// What this process shows for the series `name`, which has no labels.
fn metric(name: &str) -> String {
    let mut shown = String::new();
    scarab_server::metrics::render(&mut shown);
    let mut lines = shown.lines().filter_map(|line| line.split_once(' '));
    let (_, value) = lines.find(|(series, _)| *series == name).unwrap();
    value.to_string()
}

/// The receiver is down for a week, at first with 503 and then with a redirect
/// to somewhere else, and the server restarts meanwhile. Kills: an event lost
/// or replaced, a repeat with another id, one id for two events, a redirect
/// followed, a slow write to one log that holds the others.
#[tokio::test]
async fn a_receiver_down_for_a_week_gets_every_event() {
    let Some(w) = World::new().await else {
        return;
    };
    let now = w.clock.millis();
    let mut runs = w.run_events(2).await;
    let revoked = w.audit_event("acme/tok_1").await;
    let refused = SignInRecord {
        seq: 0,
        at: now,
        kind: "refused".into(),
        principal_id: None,
        provider: Some("github".into()),
        login_kind: Some("browser".into()),
        reason: Some("code_refused".into()),
        count: 1,
        session_hash: None,
        ended_by: None,
        client_address: None,
    };
    w.pg.append_refused(&refused).await.unwrap();

    w.receiver.answers(|_| 503);
    w.rounds(&mut w.relay("server-1"), 14, 6 * HOUR).await;
    w.receiver.answers(|_| 302);
    w.rounds(&mut w.relay("server-1"), 14, 6 * HOUR).await;
    let seen = w.receiver.seen();
    assert!(seen.iter().all(|s| s.path == "/in"));
    let first = seen.iter().find(|s| !s.is_check()).unwrap().id();

    let mut slow = w.tdb.pool.begin().await.unwrap();
    runs.push(run_event(&mut *slow, w.clock.millis()).await);
    runs.extend(w.run_events(1).await);
    w.receiver.answers(|_| 200);
    // A relay that has not marked the log yet, so it finds the open write.
    let mut relay = w.relay("server-1");
    drain(&mut relay).await;
    let others = [revoked, format!("-sign_in-1-{now}")];
    assert_ids(&w.receiver.taken(), &others);
    slow.commit().await.unwrap();
    drain(&mut relay).await;
    let ids = w.receiver.taken();
    assert_ids(&ids[others.len()..], &runs);
    assert!(ids.contains(&first), "{first} came back as another id");
    let different: HashSet<&String> = ids.iter().collect();
    assert_eq!(different.len(), ids.len());
    assert!(w.refused().await.is_empty());

    drain(&mut relay).await;
    assert_eq!(w.receiver.taken(), ids, "nothing is sent twice");
    w.tdb.cleanup().await;
}

/// Kills: the one who ended a session named by id alone, because only the person
/// whose session it was is looked up.
#[tokio::test]
async fn an_ended_session_is_sent_with_the_handle_of_who_ended_it() {
    let Some(w) = World::new().await else {
        return;
    };
    let now = w.clock.millis();
    let mut people = Vec::new();
    for handle in ["alice", "bob"] {
        let account = ProviderIdentity {
            provider: "github".into(),
            external_id: format!("id-of-{handle}"),
            handle: handle.into(),
            email: None,
            email_verified: false,
            display_name: None,
        };
        let handle = format!("github:{handle}");
        let person = w.pg.sign_in(&account, &handle, Placeholder::Never, now);
        people.push(person.await.unwrap().id);
    }
    sqlx::query(
        "INSERT INTO sign_ins (at, kind, principal_id, ended_by)
         VALUES ($1, 'ended', $2, $3)",
    )
    .bind(now)
    .bind(&people[0])
    .bind(&people[1])
    .execute(&w.tdb.pool)
    .await
    .unwrap();
    drain(&mut w.relay("server-1")).await;
    let seen = w.receiver.seen();
    let sent = seen.iter().find(|s| !s.is_check()).unwrap();
    let sent: Value = serde_json::from_str(&sent.body).unwrap();
    let person = |at: usize, handle: &str| json!({ "id": people[at], "handle": handle });
    assert_eq!(sent["type"], "scarab.sign_in.ended", "{sent}");
    assert_eq!(sent["data"]["person"], person(0, "github:alice"));
    assert_eq!(sent["data"]["ended_by"], person(1, "github:bob"));
    w.tdb.cleanup().await;
}

/// `now` is the default: the first start on an old install. Kills: the whole
/// history sent then; what happened while the webhook was off left out; a new
/// name that goes on from the old one's place.
#[tokio::test]
async fn a_new_name_starts_with_the_next_event_and_a_known_one_goes_on() {
    let Some(w) = World::new().await else {
        return;
    };
    w.run_events(2).await;
    let mut relay = w.relay_of("server-1", "siem", "now");
    drain(&mut relay).await;
    assert!(w.receiver.taken().is_empty());
    let mut events = w.run_events(1).await;
    drain(&mut relay).await;
    assert_ids(&w.receiver.taken(), &events);

    // Turned off, and on again.
    events.extend(w.run_events(2).await);
    drain(&mut w.relay_of("server-1", "siem", "now")).await;
    assert_ids(&w.receiver.taken(), &events);

    drain(&mut w.relay_of("server-1", "siem-2", "now")).await;
    assert_eq!(w.receiver.taken().len(), events.len());
    drain(&mut w.relay_of("server-1", "siem-3", "beginning")).await;
    assert_eq!(w.receiver.taken().len(), 2 * events.len() + 2);
    w.tdb.cleanup().await;
}

/// The server is told to stop while a request is under way, and another one
/// goes on. Kills: a place that is not written at a stop, a lease that is kept
/// (the second server would send nothing for 30 s), a gap between the two.
#[tokio::test]
async fn a_stop_in_the_middle_of_a_request_repeats_and_skips_nothing() {
    let Some(w) = World::new().await else {
        return;
    };
    let events = w.run_events(3).await;
    let release = w.receiver.hold_next();
    let (stop, stopped) = oneshot::channel::<()>();
    let first = w.relay("server-1").spawn_until(async {
        let _ = stopped.await;
    });
    w.receiver.events(1).await;
    stop.send(()).unwrap();
    release.send(()).unwrap();
    tokio::time::timeout(Duration::from_secs(15), first)
        .await
        .expect("it stops once the request is answered")
        .unwrap();

    drain(&mut w.relay("server-2")).await;
    assert_ids(&w.receiver.taken(), &events);
    w.tdb.cleanup().await;
}

/// A server freezes in the middle of a request for longer than its lease, and
/// another one takes over. Kills: a place that the first one moves back when it
/// wakes, and a metric that still says that it sends.
#[tokio::test]
async fn a_server_that_lost_its_lease_moves_no_place_and_says_so() {
    let Some(w) = World::new().await else {
        return;
    };
    let mut events = w.run_events(3).await;
    let release = w.receiver.hold_next();
    let mut frozen = w.relay("server-1");
    let frozen = tokio::spawn(async move { frozen.pass().await });
    w.receiver.events(1).await;
    let expired = "UPDATE leases SET expires_at = 0 WHERE resource = 'event-relay'";
    sqlx::raw_sql(expired).execute(&w.tdb.pool).await.unwrap();
    let mut next = w.relay("server-2");
    drain(&mut next).await;
    events.extend(w.run_events(2).await);
    drain(&mut next).await;
    assert_eq!(w.place().await, 5);

    release.send(()).unwrap();
    frozen.await.unwrap().unwrap();
    assert_eq!(w.place().await, 5);
    // The last to write it in this process was the one that lost the lease.
    assert_eq!(metric("scarab_event_relay_leader"), "0");
    let ids: HashSet<String> = w.receiver.taken().into_iter().collect();
    assert_eq!(ids.len(), events.len());
    w.tdb.cleanup().await;
}

/// Rows are taken out of a log and new ones get their numbers: a table
/// restored by hand, or a failover to a standby that was behind while a request
/// is under way. Kills: a relay that trusts its place, one that moves it onto
/// another row, and an id made of the number alone.
#[tokio::test]
async fn events_that_get_the_numbers_of_lost_ones_are_sent() {
    let Some(w) = World::new().await else {
        return;
    };
    let mut events = w.run_events(3).await;
    let mut relay = w.relay("server-1");
    drain(&mut relay).await;

    w.lose_run_events_after(1).await;
    let new = w.run_events(1).await;
    assert!(new[0].starts_with("-run-2-"), "{new:?}");
    events.extend(new);
    drain(&mut relay).await;
    assert_ids(&w.receiver.taken(), &events);

    events.extend(w.run_events(1).await);
    let release = w.receiver.hold_next();
    let pass = tokio::spawn(async move {
        relay.pass().await.unwrap();
        relay
    });
    w.receiver.events(events.len()).await;
    w.lose_run_events_after(2).await;
    let new = w.run_events(1).await;
    assert!(new[0].starts_with("-run-3-"), "{new:?}");
    events.extend(new);
    release.send(()).unwrap();
    let mut relay = pass.await.unwrap();
    drain(&mut relay).await;
    assert_ids(&w.receiver.taken(), &events);
    w.tdb.cleanup().await;
}

/// Someone names three tokens so that the firewall in front of the receiver
/// refuses the events about them. Kills: an action that is hidden by a name, a
/// log that stops or waits minutes for each, and a stand-in that nobody hears
/// of.
#[tokio::test]
async fn a_crafted_name_costs_the_details_and_the_next_event_arrives() {
    let Some(w) = World::new().await else {
        return;
    };
    let mut events = Vec::new();
    for target in [
        "acme/<script>1",
        "acme/<script>2",
        "acme/<script>3",
        "acme/tok",
    ] {
        events.push(w.audit_event(target).await);
    }
    let is_crafted = |s: &Seen| s.body.contains("<script>");
    w.receiver
        .answers(move |s| if is_crafted(s) { 403 } else { 200 });
    let started = w.clock.millis();
    let mut relay = w.relay("server-1");
    for _ in 0..200 {
        relay.pass().await.unwrap();
        if w.receiver.taken().len() == events.len() {
            break;
        }
        w.clock.advance(1_000);
    }
    assert_ids(&w.receiver.taken(), &events);
    let waited = w.clock.millis() - started;
    assert!((30_000..=120_000).contains(&waited), "{waited} ms");

    let seen = w.receiver.seen();
    let body = |s: &Seen| serde_json::from_str::<Value>(&s.body).unwrap();
    let mut whole = body(seen.iter().find(|s| is_crafted(s)).unwrap());
    let stand_in = seen.iter().find(|s| s.is_stand_in()).unwrap();
    whole.as_object_mut().unwrap().remove("subject");
    whole["data"] = json!({
        "org": "acme", "op": "token.mint_own", "status": null, "person": null,
        "content_refused": true, "refused_status": 403,
    });
    assert_eq!(body(stand_in), whole);
    let refused = [(1, Some(403)), (2, Some(403)), (3, Some(403))];
    assert_eq!(w.refused().await, refused);
    assert_eq!(metric("scarab_event_relay_stand_ins_total"), "3");
    w.tdb.cleanup().await;
}

/// The receiver answers 500 to one event and takes the check. That is how one
/// half of a receiver that is down looks too, so it takes a day. Kills: an
/// event replaced because a receiver was in trouble, a day that counts the
/// hours in which it took nothing, and an event that stops its log for ever.
#[tokio::test]
async fn an_event_that_breaks_the_receiver_is_replaced_after_a_day() {
    let Some(w) = World::new().await else {
        return;
    };
    let events = w.run_events(2).await;
    let bad = events[0].clone();
    let breaks = move |s: &Seen| s.id().ends_with(&bad) && !s.is_stand_in();
    let mut relay = w.relay("server-1");
    w.receiver.answers(|_| 503);
    w.rounds(&mut relay, 20, HOUR).await;
    let one = breaks.clone();
    w.receiver.answers(move |s| if one(s) { 503 } else { 200 });
    w.rounds(&mut relay, 20, HOUR).await;
    w.receiver.answers(|_| 503);
    w.rounds(&mut relay, 1, HOUR).await;
    w.receiver
        .answers(move |s| if breaks(s) { 500 } else { 200 });
    w.rounds(&mut relay, 23, HOUR).await;
    assert!(w.receiver.taken().is_empty());

    w.rounds(&mut relay, 2, HOUR).await;
    assert_ids(&w.receiver.taken(), &events);
    assert_eq!(w.refused().await, [(1, Some(500))]);
    w.tdb.cleanup().await;
}

/// A wrong key gets 401 for everything, and a strict receiver 400 for all but
/// the check. Kills: a stand-in where the receiver takes nothing at all, and a
/// place that moves over an event of which the receiver knows nothing.
#[tokio::test]
async fn a_receiver_that_refuses_the_stand_in_too_holds_the_log() {
    let Some(w) = World::new().await else {
        return;
    };
    let events = w.run_events(2).await;
    let mut relay = w.relay("server-1");
    w.receiver.answers(|_| 401);
    w.rounds(&mut relay, 15, NEXT_TRY).await;
    let stand_ins = || w.receiver.seen().iter().filter(|s| s.is_stand_in()).count();
    assert_eq!(stand_ins(), 0);

    w.receiver.answers(|s| if s.is_check() { 200 } else { 400 });
    w.rounds(&mut relay, 6, NEXT_TRY).await;
    assert_eq!(stand_ins(), 0, "the refusals of a wrong key do not count");
    w.rounds(&mut relay, 10, NEXT_TRY).await;
    assert!(stand_ins() > 0);
    assert!(w.refused().await.is_empty());

    w.receiver.answers(|_| 200);
    drain(&mut relay).await;
    assert_ids(&w.receiver.taken(), &events);
    w.tdb.cleanup().await;
}

/// Kills: a page whose example does not check what Scarab sends, or takes a
/// body that was changed on the way.
#[tokio::test]
async fn the_docs_example_checks_the_signature_of_a_sent_event() {
    let Some(w) = World::new().await else {
        return;
    };
    w.run_events(1).await;
    drain(&mut w.relay("server-1")).await;
    let seen = w.receiver.seen().pop().expect("an event was sent");

    let example = PAGE.split("```python\n").nth(1).expect("a python block");
    let example = example.split("```").next().unwrap();
    let program = format!(
        "{example}\nimport json, sys\nsent = json.load(sys.stdin)\n\
         print(verify(sent['secret'], sent['headers'], sent['body'].encode()))\n"
    );
    let run = |body: &str| {
        let sent = json!({ "secret": KEY, "headers": seen.headers, "body": body });
        let mut child = std::process::Command::new("python3")
            .args(["-c", &program])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .expect("python3 runs the example");
        let mut stdin = child.stdin.take().unwrap();
        stdin.write_all(sent.to_string().as_bytes()).unwrap();
        drop(stdin);
        child.wait_with_output().unwrap()
    };
    let checked = run(&seen.body);
    let error = String::from_utf8_lossy(&checked.stderr);
    assert!(checked.status.success(), "{error}");
    assert_eq!(
        String::from_utf8_lossy(&checked.stdout).trim(),
        seen.id(),
        "the example gives the id to drop repeats by"
    );
    let changed = run(&seen.body.replace("run-1", "run-2"));
    let error = String::from_utf8_lossy(&changed.stderr);
    assert!(error.contains("wrong signature"), "{error}");
    w.tdb.cleanup().await;
}

/// Kills: a relay that runs, and asks the database things, on an install that
/// sends no events.
#[tokio::test]
async fn without_an_address_no_relay_starts() {
    let cli = |role| Cli {
        role,
        dry_run: false,
        serve: false,
        addr: "127.0.0.1:0".into(),
        database_url: Some("postgres://127.0.0.1:1/none".into()),
        object_dir: Some("./.scarab/objects".into()),
        namespace: "scarab".into(),
        executor: ExecutorKind::K8s,
        emit_openapi: None,
        command: None,
    };
    let pool = sqlx::PgPool::connect_lazy("postgres://127.0.0.1:1/none").unwrap();
    let pg = Arc::new(PostgresDb::with_pool(pool));
    let clock: Arc<dyn Clock> = Arc::new(FakeClock::new(0));
    let starts = |role, address: Option<&'static str>| {
        let env = move |name: &str| match name {
            "SCARAB_DEV_INSECURE" => Some("1".to_string()),
            "SCARAB_EVENTS_WEBHOOK_URL" => address.map(str::to_string),
            "SCARAB_EVENTS_WEBHOOK_SECRET" => Some(KEY.to_string()),
            _ => None,
        };
        let config = Config::resolve_from(&cli(role), env).unwrap();
        // It is told to stop before its first pass.
        let relay = spawn_event_relay(&config, &pg, &clock, "server-1", async {}).unwrap();
        relay.is_some()
    };
    let address = Some("https://hooks.acme.example/in");
    assert!(!starts(Role::Converged, None));
    assert!(!starts(Role::Api, address), "another role sends them");
    assert!(starts(Role::Converged, address));
}
