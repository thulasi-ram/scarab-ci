//! One line in the server's own log for each sensitive read: who read which
//! log, file or security record (`SCARAB_ACCESS_LOG`). A change has its record
//! in Postgres; a read has none, and this adds no row and no query for one.
//!
//! Which reads are sensitive is each operation's own choice (`Op::access`).
//! [`recorded`] runs such a request
//! with a slot on its task, and what answers the request fills it in on the
//! way: `authenticate` the caller, `authorize_caller` the org and repository, a
//! handler the file or the attempt it found. Afterwards the line is written
//! once, from that slot, with the status.
//!
//! - A stream gets its line when it is opened, before its first byte. The
//!   check every 30 seconds whether it may go on runs outside the slot and adds
//!   none. The line says that access was given, and not what arrived.
//! - A refused read gets one too, when the caller is known. One that presents
//!   no valid credential gets none, or anybody could fill the log; it is
//!   counted.
//! - The query string is never in it: a handler that reads a name from it
//!   passes that one value. No header is in it but the request's id.
//! - An email address is not in it in clear, and a Principal's id can hold one
//!   (`oidc:amy@example.com`): [`hashing_parts`].

use std::future::Future;
use std::sync::{Arc, Mutex, PoisonError};

use axum::http::{Method, StatusCode};
use axum::response::Response;
use scarab_identity::Scope;

use crate::auth::Caller;

/// The target of the lines. The server's log filter keeps it on whatever
/// `RUST_LOG` says.
pub const TARGET: &str = "scarab_access";

/// The most characters of a name in a line. Whoever wrote the pipeline, or
/// whoever asks, chose it.
const MAX_NAME_CHARS: usize = 512;
/// The same for the request's id, which a client can choose.
const MAX_REQUEST_ID_CHARS: usize = 128;

/// The `x-request-id` of a request, its own or the one the server gave it.
#[derive(Debug, Clone)]
pub struct RequestId(pub String);

/// A sensitive read, as its request says it before anything is looked up.
pub(crate) struct SensitiveRead {
    /// The id of the operation.
    pub(crate) op: &'static str,
    /// The route as registered (`/v1/runs/{id}/logs`).
    pub(crate) route: &'static str,
    pub(crate) method: Method,
    /// The route's path parameters, decoded.
    pub(crate) params: Vec<(String, String)>,
    /// It goes on after an event it already has: a stream opened again.
    pub(crate) resumed: bool,
    pub(crate) request_id: Option<String>,
    /// Where it came from, if the operator asked to keep that
    /// (`SCARAB_AUDIT_CLIENT_ADDRESS`).
    pub(crate) client_address: Option<String>,
}

/// What was found while the request was answered.
#[derive(Default)]
struct Noted {
    /// Principal id, and how they came in.
    caller: Option<(String, String)>,
    org: Option<String>,
    repo: Option<String>,
    step: Option<String>,
    attempt: Option<String>,
    object: Option<String>,
    resumed: bool,
}

tokio::task_local! {
    /// The slot of the sensitive read on this task, set by [`recorded`] alone.
    static NOTED: Arc<Mutex<Noted>>;
}

/// Change the slot. Nothing happens outside a sensitive read, and with the
/// setting off.
fn note(change: impl FnOnce(&mut Noted)) {
    let _ =
        NOTED.try_with(|noted| change(&mut noted.lock().unwrap_or_else(PoisonError::into_inner)));
}

/// Who asks. Before the decision whether they may, so that a refusal has it.
pub(crate) fn note_caller(caller: &Caller) {
    note_principal(&caller.principal.subject, || caller.event_label());
}

/// [`note_caller`] where there is no [`Caller`] yet: the Principal's id, and
/// what [`Caller::event_label`] will say.
pub(crate) fn note_principal(principal: &str, label: impl FnOnce() -> String) {
    note(|n| n.caller = Some((principal.to_string(), label())));
}

/// The org, and the repository if there is one, the read is decided in.
pub(crate) fn note_scope(scope: &Scope) {
    note(|n| match scope {
        Scope::Org(org) => n.org = Some(org.clone()),
        Scope::Project { org, name } => {
            n.org = Some(org.clone());
            n.repo = Some(format!("{org}/{name}"));
        }
    });
}

/// The Step, by its id in the pipeline: a path can hold its key.
pub(crate) fn note_step(step: &str) {
    note(|n| n.step = Some(step.to_string()));
}

pub(crate) fn note_attempt(attempt: &str) {
    note(|n| n.attempt = Some(attempt.to_string()));
}

/// The name of what is read, where the path does not have it.
pub(crate) fn note_object(object: impl FnOnce() -> String) {
    note(|n| n.object = Some(object()));
}

/// The stream goes on from a place the query names.
pub(crate) fn note_resumed() {
    note(|n| n.resumed = true);
}

/// Answer a request, and write its line if it is a sensitive `read`. Inside
/// another one it only answers: a plugin's request passes two places that
/// know the route, and the outer one sees more.
pub(crate) async fn recorded(
    read: Option<SensitiveRead>,
    work: impl Future<Output = Response>,
) -> Response {
    let Some(read) = read.filter(|_| NOTED.try_with(|_| ()).is_err()) else {
        return work.await;
    };
    let noted = Arc::new(Mutex::new(Noted::default()));
    let response = NOTED.scope(noted.clone(), work).await;
    let noted = std::mem::take(&mut *noted.lock().unwrap_or_else(PoisonError::into_inner));
    write(&read, noted, response.status());
    response
}

fn write(read: &SensitiveRead, noted: Noted, status: StatusCode) {
    if status == StatusCode::UNAUTHORIZED {
        crate::base::metrics::record_access_refused_unauthenticated();
        return;
    }
    let (principal, caller) = match noted.caller {
        Some((principal, caller)) => (Some(principal), Some(caller)),
        // An answer with nobody behind it must be seen.
        None if status.is_success() => (None, None),
        None => return,
    };
    let param = |names: &[&str]| {
        let named = read
            .params
            .iter()
            .find(|(name, _)| names.contains(&&**name));
        named.map(|(_, value)| value.clone())
    };
    let cut = |value: Option<String>, most: usize| {
        value.map(|v| {
            let v = hashing_parts(&v, has_address);
            v.chars().take(most).collect::<String>()
        })
    };
    let name = |value: Option<String>| cut(value, MAX_NAME_CHARS);
    let org = name(noted.org.or_else(|| param(&["org"])));
    let repo = name(noted.repo);
    let run = name(param(&["id"]));
    let step = name(noted.step.or_else(|| param(&["step"])));
    let attempt = name(noted.attempt);
    let object = name(noted.object.or_else(|| param(&["name", "service"])));
    // No version is in a Principal's id, so any `@` is an address's.
    let principal = principal.map(|id| hashing_parts(&id, |part| part.contains('@')));
    let principal = name(principal);
    let request_id = cut(read.request_id.clone(), MAX_REQUEST_ID_CHARS);
    // Outside the request's span while the line is written: the formatter adds
    // the span, whose path and request id are as the client sent them.
    let span = tracing::Span::current();
    span.with_subscriber(|(id, log)| log.exit(id));
    // A field without a value is left out of the line.
    tracing::info!(
        target: TARGET,
        op = read.op,
        route = read.route,
        method = read.method.as_str(),
        status = status.as_u16(),
        org,
        repo,
        run,
        step,
        attempt,
        object,
        principal,
        caller,
        resumed = read.resumed || noted.resumed,
        request_id,
        client_address = read.client_address.as_deref(),
        "sensitive read"
    );
    span.with_subscriber(|(id, log)| log.enter(id));
}

/// `text` with each part between slashes that `is_address` says is an email
/// address replaced by `<address:…>`: the first 12 hex digits of the part's
/// SHA-256. Two people stay two, and whoever knows an id can find its lines. It
/// keeps an address from being read in passing and from no more: whoever has a
/// list of addresses can try each.
fn hashing_parts(text: &str, is_address: impl Fn(&str) -> bool) -> String {
    let parts: Vec<String> = text
        .split('/')
        .map(|part| match is_address(part) {
            true => format!(
                "<address:{}>",
                &scarab_storage::sha256_hex(part.as_bytes())[..12]
            ),
            false => part.to_string(),
        })
        .collect();
    parts.join("/")
}

/// Is there an `@` with a domain after it? A package's version
/// (`left-pad@1.3.0.tgz`) is not one: it starts with two numbers, where a domain
/// can start with one (`163.com`).
fn has_address(part: &str) -> bool {
    part.match_indices('@').any(|(at, _)| {
        let domain = &part[at + 1..];
        let mut labels = domain.split('.');
        let first = labels.next().unwrap_or_default();
        let is_version = !first.is_empty()
            && first.bytes().all(|b| b.is_ascii_digit())
            && labels
                .next()
                .is_some_and(|second| second.starts_with(|c: char| c.is_ascii_digit()));
        domain.contains('.') && !is_version
    })
}
