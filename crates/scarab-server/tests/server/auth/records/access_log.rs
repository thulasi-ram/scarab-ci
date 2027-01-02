//! The access log (`SCARAB_ACCESS_LOG`): one line in the server's own log for
//! each sensitive read. In memory, with the log caught by the test.

use std::io::Write;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};

use axum::extract::connect_info::ConnectInfo;
use axum::http::{Request, StatusCode};
use serde_json::Value;
use tower::ServiceExt;

use scarab_engine::stores::*;
use scarab_engine::{Attempt, AttemptId, AttemptOutcome, RunId, RunStatus, StepId, Timestamp};
use scarab_identity::{Role, Scope};
use scarab_server::config::{AccessLog, ClientAddresses};
use scarab_server::route_table;
use scarab_server::step_up::ops::Access;

use crate::step_up_harness::*;

/// What the server logs to, read back.
#[derive(Clone, Default)]
pub(crate) struct Lines(Arc<Mutex<Vec<u8>>>);

impl Write for Lines {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl Lines {
    /// Catch this thread's log, in the JSON and with the spans the server
    /// writes, until the guard goes.
    pub(crate) fn catch() -> (Self, tracing::subscriber::DefaultGuard) {
        let lines = Self::default();
        let writer = lines.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_env_filter("info")
            .with_writer(move || writer.clone())
            .json()
            .finish();
        (lines, tracing::subscriber::set_default(subscriber))
    }

    /// The access log's lines since the last call, whole.
    fn take_lines(&self) -> Vec<Value> {
        let text = String::from_utf8(std::mem::take(&mut *self.0.lock().unwrap())).unwrap();
        text.lines()
            .map(|line| serde_json::from_str::<Value>(line).unwrap())
            .filter(|line| line["target"] == "scarab_access")
            .collect()
    }

    /// The fields of each of them.
    pub(crate) fn take(&self) -> Vec<Value> {
        let lines = self.take_lines();
        lines.iter().map(|line| line["fields"].clone()).collect()
    }
}

/// [`harness_with`] the access log on, and the settled Run `r1` of `acme/web`
/// with Step `build` and its attempt `a1`.
async fn harness(mode: AccessLog) -> Harness {
    let h = harness_with(|st| st.with_access_log(mode));
    let (run, step) = (RunId("r1".into()), StepId("build".into()));
    h.db.seed_run(&run, RunStatus::Succeeded);
    h.db.set_run_tenant(&run, "acme", "web").await.unwrap();
    h.db.create_step_run(&run, &step, None, &[], Timestamp(0))
        .await
        .unwrap();
    let attempt = Attempt {
        id: AttemptId("a1".into()),
        started_at: Timestamp(1),
        failure: None,
        failure_detail: None,
        outcome: AttemptOutcome::Succeeded,
        exit_code: None,
        allowed_failure: false,
    };
    h.db.record_attempt(&run, &step, &attempt).await.unwrap();
    h
}

/// The answer's status. A stream is opened and not read.
async fn open(h: &Harness, req: Request<axum::body::Body>) -> StatusCode {
    h.app.clone().oneshot(req).await.unwrap().status()
}

/// `path` with its parameters filled in.
fn uri_of(path: &str) -> String {
    [
        ("{org}", "acme"),
        ("{id}", "r1"),
        ("{step}", "build"),
        ("{service}", "db"),
        ("{*name}", "dist/report.html"),
        ("{name}", "notes"),
    ]
    .iter()
    .fold(path.to_string(), |uri, (param, value)| {
        uri.replace(param, value)
    })
}

/// Each read in the route table, asked once by an owner: a sensitive one gives
/// one line with who, what and how it ended, and no other gives any. Off, none
/// does.
/// Kills: a route outside the middleware; two lines for one read; a line for
/// an ordinary read; a line of a Run without its org and repository; the
/// setting ignored.
#[tokio::test]
async fn every_sensitive_route_writes_one_line() {
    let (lines, _guard) = Lines::catch();
    let h = harness(AccessLog::Sensitive).await;
    let off = harness(AccessLog::Off).await;
    let amy = h.browser_session(owner("amy")).await;
    let amy_off = off.browser_session(owner("amy")).await;
    let mut sensitive = 0;
    for route in route_table().iter().filter(|r| r.method == "GET") {
        let uri = uri_of(route.path);
        let status = open(&h, cookie_req("GET", &uri, None, &amy)).await;
        let wrote = lines.take();
        if route.op.access != Access::Sensitive {
            assert!(wrote.is_empty(), "{}: {wrote:?}", route.path);
            continue;
        }
        sensitive += 1;
        assert_eq!(wrote.len(), 1, "{}: {wrote:?}", route.path);
        let line = &wrote[0];
        assert_eq!(line["op"], route.op.id, "{line}");
        assert_eq!(line["route"], route.path, "{line}");
        assert_eq!(line["method"], "GET", "{line}");
        assert_eq!(line["status"], status.as_u16(), "{line}");
        assert_eq!(line["principal"], "amy", "{line}");
        assert_eq!(line["caller"], "session:cookie", "{line}");
        assert_eq!(line["resumed"], false, "{line}");
        assert!(line["request_id"].is_string(), "{line}");
        let of_run = route.path.contains("{id}");
        let value = |is: bool, value: &str| if is { Value::from(value) } else { Value::Null };
        assert_eq!(line["run"], value(of_run, "r1"), "{line}");
        assert_eq!(line["repo"], value(of_run, "acme/web"), "{line}");
        let of_org = of_run || route.path.contains("{org}");
        assert_eq!(line["org"], value(of_org, "acme"), "{line}");
        let of_step = route.path.contains("{step}");
        assert_eq!(line["step"], value(of_step, "build"), "{line}");
        if route.path.contains("{*name}") {
            assert_eq!(line["object"], "dist/report.html", "{line}");
        }

        open(&off, cookie_req("GET", &uri, None, &amy_off)).await;
        assert!(lines.take().is_empty(), "off: {}", route.path);
    }
    assert!(sensitive > 0);
}

/// Kills: a line only for a read that succeeded; a line for each request
/// without a credential, with which anybody could fill the log; one that is
/// not counted either.
#[tokio::test]
async fn a_refused_read_names_the_caller_and_a_401_writes_nothing() {
    let (lines, _guard) = Lines::catch();
    let h = harness(AccessLog::Sensitive).await;
    h.grant("bob", Scope::Org("globex".into()), Role::Admin)
        .await;
    let bob = h.browser_session(scoped("bob")).await;
    let uri = "/v1/runs/r1/steps/build/logs";
    let status = open(&h, cookie_req("GET", uri, None, &bob)).await;
    assert!(!status.is_success(), "{status}");
    let wrote = lines.take();
    assert_eq!(wrote.len(), 1, "{wrote:?}");
    assert_eq!(wrote[0]["principal"], "bob");
    assert_eq!(wrote[0]["status"], status.as_u16());
    assert_eq!(wrote[0]["repo"], "acme/web");

    let before = refused_unauthenticated(&h).await;
    let (status, _) = h.bearer("GET", uri, None, "no-such-session").await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert!(lines.take().is_empty());
    assert!(refused_unauthenticated(&h).await > before);
}

async fn refused_unauthenticated(h: &Harness) -> u64 {
    let (_, text) = h.bearer("GET", "/metrics", None, "").await;
    let text = text.as_str().unwrap().to_string();
    let value = text
        .lines()
        .find_map(|l| l.strip_prefix("scarab_access_refused_unauthenticated_total "));
    value.expect("the counter is on /metrics").parse().unwrap()
}

/// Kills: the request's URI in a line, its own or the one of the request's
/// span; a line break in a file's name that makes a second line; the email address that an OIDC login's Principal id
/// can be, or that a file is named after.
#[tokio::test]
async fn a_line_holds_no_query_and_no_secret() {
    let (lines, _guard) = Lines::catch();
    let h = harness(AccessLog::Sensitive).await;
    let amy = h.browser_session(owner("oidc:amy@example.com")).await;
    for (uri, object) in [
        (
            "/v1/runs/r1/steps/build/workspace/file?path=a%0Ab&token=hunter2",
            "a\nb",
        ),
        (
            "/v1/runs/r1/artifacts/left%0Apad@1.3.0.tgz?token=hunter2",
            "left\npad@1.3.0.tgz",
        ),
    ] {
        open(&h, cookie_req("GET", uri, None, &amy)).await;
        let wrote = lines.take_lines();
        assert_eq!(wrote.len(), 1, "{wrote:?}");
        let text = wrote[0].to_string();
        for leaked in ["hunter2", "example.com", amy.id.as_str(), amy.csrf.as_str()] {
            assert!(!text.contains(leaked), "{leaked} is in {text}");
        }
        assert_eq!(wrote[0]["fields"]["object"], object, "{text}");
        let principal = wrote[0]["fields"]["principal"].as_str().unwrap();
        assert!(principal.starts_with("<address:"), "{text}");
    }
    // A domain can start with a number, as a version does.
    for (id, file) in [
        ("oidc:amy@163.com", "bob@example.com.txt"),
        ("oidc:amy@1.2", "bob@163.com"),
    ] {
        let amy = h.browser_session(owner(id)).await;
        let uri = format!("/v1/runs/r1/artifacts/mail/{file}");
        open(&h, cookie_req("GET", &uri, None, &amy)).await;
        let line = lines.take_lines()[0].to_string();
        assert!(line.contains("mail/<address:"), "{line}");
        assert!(line.contains(r#""principal":"<address:"#), "{line}");
        assert!(!line.contains("bob@") && !line.contains("amy@"), "{line}");
    }
}

/// Kills: a HEAD that is answered like the GET of its route, and leaves no line.
#[tokio::test]
async fn a_head_of_a_sensitive_route_has_its_line() {
    let (lines, _guard) = Lines::catch();
    let h = harness(AccessLog::Sensitive).await;
    let amy = h.browser_session(owner("amy")).await;
    let uri = "/v1/runs/r1/artifacts";
    assert_eq!(
        open(&h, cookie_req("HEAD", uri, None, &amy)).await,
        StatusCode::OK
    );
    let wrote = lines.take();
    assert_eq!(wrote.len(), 1, "{wrote:?}");
    assert_eq!(wrote[0]["method"], "HEAD");
    assert_eq!(wrote[0]["op"], "run.artifacts.read");
    assert_eq!(wrote[0]["principal"], "amy");
}

/// Kills: the client's address in a line although nobody asked for it, or
/// missing when somebody did.
#[tokio::test]
async fn a_line_has_the_client_address_only_when_asked() {
    for keep in [false, true] {
        let (lines, _guard) = Lines::catch();
        let h = harness_with(|st| {
            st.with_access_log(AccessLog::Sensitive)
                .with_client_addresses(match keep {
                    true => ClientAddresses::default().recorded(),
                    false => ClientAddresses::default(),
                })
        });
        let amy = h.browser_session(owner("amy")).await;
        let mut req = cookie_req("GET", "/v1/sign-ins", None, &amy);
        let peer = SocketAddr::from(([203, 0, 113, 9], 41234));
        req.extensions_mut().insert(ConnectInfo(peer));
        open(&h, req).await;
        let wrote = lines.take();
        assert_eq!(wrote.len(), 1, "{wrote:?}");
        let want = keep.then(|| Value::from("203.0.113.9"));
        assert_eq!(wrote[0].get("client_address"), want.as_ref(), "{wrote:?}");
    }
}

/// Amy reads a log and is refused a change, through the ingress (`192.0.2.16/28`)
/// and from a Step's Pod, which writes the header too.
/// Kills: the ingress's address in each line; a Step that picks the address in
/// its line; an address in the security log, which an org's admins read and
/// which is sent on.
#[tokio::test]
async fn the_address_behind_an_ingress_is_in_the_line_and_in_no_security_event() {
    let (lines, _guard) = Lines::catch();
    let h = harness_with(|st| {
        let header = axum::http::HeaderName::from_static("x-real-ip");
        st.with_access_log(AccessLog::Sensitive)
            .with_client_addresses(
                ClientAddresses::from_header(header, ["192.0.2.16/28"])
                    .unwrap()
                    .recorded(),
            )
    });
    let amy = h.browser_session(owner("amy")).await;
    for (peer, want) in [
        ([192, 0, 2, 20], "203.0.113.50"),
        ([10, 42, 3, 9], "10.42.3.9"),
    ] {
        let from = |mut req: Request<axum::body::Body>| {
            let peer = SocketAddr::from((peer, 41234));
            req.extensions_mut().insert(ConnectInfo(peer));
            req.headers_mut()
                .insert("x-real-ip", "203.0.113.50".parse().unwrap());
            req
        };
        open(&h, from(cookie_req("GET", "/v1/sign-ins", None, &amy))).await;
        let wrote = lines.take();
        assert_eq!(wrote.len(), 1, "{wrote:?}");
        assert_eq!(wrote[0]["client_address"], want, "{wrote:?}");

        let secret = serde_json::json!({ "org": "acme", "name": "TOKEN", "value": "v" });
        let refused = from(cookie_req("POST", "/v1/secrets", Some(secret), &amy));
        open(&h, refused).await;
        let login = Request::builder()
            .method("POST")
            .uri("/v1/auth/login")
            .header("content-type", "application/json")
            .body(r#"{"credential":"amy-code"}"#.into());
        assert_eq!(open(&h, from(login.unwrap())).await, StatusCode::OK);
    }
    let every = scarab_identity::SecurityEventFilter {
        limit: 100,
        ..Default::default()
    };
    let events = h.log.list(&every).await.unwrap();
    assert!(!events.is_empty(), "the refused change is recorded");
    let events = format!("{events:?}");
    for address in ["203.0.113.50", "192.0.2.20", "10.42.3.9"] {
        assert!(!events.contains(address), "{address} is in {events}");
    }
}

/// Kills: a stream opened again after a drop that looks like another reader.
#[tokio::test]
async fn a_reconnect_is_marked_resumed() {
    let (lines, _guard) = Lines::catch();
    let h = harness(AccessLog::Sensitive).await;
    let amy = h.browser_session(owner("amy")).await;
    let uri = "/v1/runs/r1/steps/build/logs";
    let by_query = format!("{uri}?from=a1:0");
    let mut by_header = cookie_req("GET", uri, None, &amy);
    by_header
        .headers_mut()
        .insert("last-event-id", "a1:0".parse().unwrap());
    for (req, resumed) in [
        (cookie_req("GET", uri, None, &amy), false),
        (cookie_req("GET", &by_query, None, &amy), true),
        (by_header, true),
    ] {
        assert_eq!(open(&h, req).await, StatusCode::OK);
        let wrote = lines.take();
        assert_eq!(wrote.len(), 1, "{wrote:?}");
        assert_eq!(wrote[0]["resumed"], resumed, "{wrote:?}");
    }
}
