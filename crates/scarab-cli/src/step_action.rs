//! `scarab rerun` and `scarab retry`: send the request, and send it again
//! when its answer was lost.
//!
//! The Run is read first, and its `rerun_etag` goes with the request as
//! `If-Match`: the server accepts it only while the Run is as it was read,
//! so the same request sent again after a lost answer is accepted once
//! (git-bug 1fc77ae). A server that answers no tag gets one try.

use std::time::Duration;

use clap::Args;
use serde_json::Value;

use crate::{api_client, security, sse, with_auth};

/// How many times one request is sent.
const MAX_SENDS: u32 = 3;

/// How long one try waits for its answer. Only a request with a tag has a
/// limit: without one, a try given up could not be sent again.
const ANSWER_TIMEOUT: Duration = Duration::from_secs(60);

/// The exit code when the server may have accepted the request and the CLI
/// cannot tell. A refusal is 1.
const EXIT_UNKNOWN: i32 = 3;

/// The journal's records of a person's request on a Run.
const REQUESTS: [&str; 3] = [
    "RunRerunRequested",
    "StepRetryRequested",
    "RunCancelRequested",
];

/// `scarab rerun|retry <run> <step>`.
#[derive(Debug, Args)]
#[command(after_help = "Exit codes:\n  \
    0  accepted\n  \
    1  refused or not sent: the message says which\n  \
    3  no answer, and the server may have accepted it: look at the Run before you send it again")]
pub struct RerunArgs {
    /// The run id.
    pub run: String,
    /// The step: rerun runs its descendants again too (ADR-0027); retry
    /// tries the failed step again.
    pub step: String,
    #[arg(
        long,
        env = "SCARAB_SERVER",
        hide_env_values = true,
        default_value = "http://localhost:8080"
    )]
    server: String,
    #[arg(long, env = "SCARAB_TOKEN", hide_env_values = true)]
    token: Option<String>,
    /// The pause before the request is sent again, twice as long before the
    /// third try. For the tests.
    #[arg(long, hide = true, default_value_t = 1_000)]
    retry_pause_ms: u64,
}

/// What `scarab rerun` and `scarab retry` ask of a step.
#[derive(Debug, Clone, Copy)]
pub enum StepAction {
    /// Re-arm the step and its dependents (ADR-0027).
    Rerun,
    /// A new attempt of the failed step.
    Retry,
}

impl StepAction {
    fn as_str(self) -> &'static str {
        match self {
            StepAction::Rerun => "rerun",
            StepAction::Retry => "retry",
        }
    }

    /// The journal's record of it.
    fn event(self) -> &'static str {
        match self {
            StepAction::Rerun => "RunRerunRequested",
            StepAction::Retry => "StepRetryRequested",
        }
    }
}

/// `scarab rerun|retry <run> <step>`: `POST /v1/runs/{run}/steps/{step}/rerun`
/// or `…/retry`, with no body, as the Run page sends it.
pub async fn run(args: RerunArgs, action: StepAction) -> i32 {
    let base = args.server.trim_end_matches('/');
    let client = api_client();
    let run = RunReader {
        client: &client,
        url: format!(
            "{base}/v1/runs/{}",
            scarab_pipeline::url_path_segment(&args.run)
        ),
        token: &args.token,
    };
    // The URL names the step by its key, read from the run: a Step id can
    // hold `/`, `[`, `]`, `,` or `=` (an invoked library's Steps, a matrix
    // Step), and a proxy may turn an encoded `/` back into a path separator.
    // Without a key (the run's read failed, or a server from before keys)
    // the id goes as one encoded path segment.
    let read = run.detail().await;
    let step = step_segment(&read, &args.step);
    let tag = read["rerun_etag"].as_str();
    let verb = action.as_str();
    let url = format!("{}/steps/{step}/{verb}", run.url);

    // Whether a request may have reached the server without its answer
    // reaching us.
    let mut lost = false;
    let mut sent = 0;
    let answer = loop {
        sent += 1;
        let mut req = with_auth(client.post(&url), &args.token);
        if let Some(tag) = tag {
            req = req.header("if-match", tag).timeout(ANSWER_TIMEOUT);
        }
        let answer = req.send().await;
        let why = match &answer {
            // A 500 also answers a commit whose own answer the server lost;
            // the others are a proxy's, for a server that did not answer it.
            Ok(r) if matches!(r.status().as_u16(), 500 | 502..=504) => {
                lost = true;
                format!("the answer was {}", r.status().as_u16())
            }
            Ok(_) => break answer,
            Err(e) => {
                lost |= !e.is_connect() && !e.is_builder();
                e.to_string()
            }
        };
        if tag.is_none() || sent == MAX_SENDS {
            break answer;
        }
        eprintln!("{verb}: not known to be accepted ({why}); sending the same request again");
        tokio::time::sleep(Duration::from_millis(args.retry_pause_ms) * sent).await;
    };
    let unknown = || {
        eprintln!(
            "error: the server may have accepted the {verb}. Look at Run {} before you run the \
             command again.",
            args.run
        );
        EXIT_UNKNOWN
    };

    let resp = match answer {
        Ok(r) => r,
        Err(e) => {
            eprintln!("error: request to {url} failed: {e}");
            return if tag.is_some() && lost { unknown() } else { 1 };
        }
    };
    if resp.status().is_success() {
        println!("{verb} accepted: {}/{}", args.run, args.step);
        return 0;
    }
    let status = resp.status().as_u16();
    let text = resp.text().await.unwrap_or_default();
    match status {
        _ if tag.is_none() => {
            security::print_failure(verb, base, status, &text);
            1
        }
        412 if lost => {
            if run.shows(&read, action, &args.step).await {
                println!(
                    "{verb} accepted: {}/{} (its first answer was lost)",
                    args.run, args.step
                );
                0
            } else {
                unknown()
            }
        }
        412 => {
            eprintln!(
                "{verb} refused: {}\nLook at the Run, then run the command again.",
                security::sanitize(text.trim())
            );
            1
        }
        // The server compares the tag before it answers a 409, so no
        // request before this one was accepted.
        409 => {
            security::print_failure(verb, base, status, &text);
            1
        }
        _ => {
            security::print_failure(verb, base, status, &text);
            if lost {
                unknown()
            } else {
                1
            }
        }
    }
}

/// Reads one Run. A read that fails is JSON `null` or no events, never an
/// error: the caller then knows less and says so.
struct RunReader<'a> {
    client: &'a reqwest::Client,
    /// `…/v1/runs/{run}`.
    url: String,
    token: &'a Option<String>,
}

impl RunReader<'_> {
    async fn get(&self, url: &str) -> Option<reqwest::Response> {
        let req = with_auth(self.client.get(url), self.token).timeout(ANSWER_TIMEOUT);
        req.send().await.ok().filter(|r| r.status().is_success())
    }

    /// The Run's detail.
    async fn detail(&self) -> Value {
        match self.get(&self.url).await {
            Some(r) => r.json().await.unwrap_or_default(),
            None => Value::Null,
        }
    }

    /// The Run's journal, oldest first.
    async fn events(&self) -> Vec<Value> {
        let body = match self.get(&format!("{}/events", self.url)).await {
            Some(r) => r.bytes().await.unwrap_or_default(),
            None => return Vec::new(),
        };
        sse::SseParser::default()
            .feed(&body)
            .iter()
            .filter_map(|e| serde_json::from_str(&e.data).ok())
            .collect()
    }

    /// Whether the Run, whose detail was `read` before the request was sent,
    /// shows that request accepted: one intervention since, and the journal's
    /// newest is `action` on `step`.
    async fn shows(&self, read: &Value, action: StepAction, step: &str) -> bool {
        let now = self.detail().await;
        let (Some(before), Some(after)) = (interventions(read), interventions(&now)) else {
            return false;
        };
        let step = find_step(read, step)
            .and_then(|s| s["id"].as_str())
            .unwrap_or(step);
        let was_over = ["succeeded", "failed", "cancelled", "dead_lettered"]
            .contains(&read["status"].as_str().unwrap_or_default());
        before.checked_add(1) == Some(after)
            && newest_request_is(&self.events().await, action, step, was_over)
    }
}

/// How many interventions the Run had when `detail` was read: the number in
/// its tag.
fn interventions(detail: &Value) -> Option<u64> {
    detail["rerun_etag"]
        .as_str()?
        .trim_matches('"')
        .parse()
        .ok()
}

/// Whether the newest request in `events` is `action` on `step`, and is the
/// Run's one intervention since it was read. An intervention of the server
/// itself (a budget failure, a cancel by concurrency) leaves no request, but
/// ends the Run. So when the Run was not over at the read (`was_over`) and
/// ended after that request, the request may be an older one, and the answer
/// is no.
fn newest_request_is(events: &[Value], action: StepAction, step: &str, was_over: bool) -> bool {
    let Some(at) = events
        .iter()
        .rposition(|e| REQUESTS.iter().any(|r| !e["kind"][*r].is_null()))
    else {
        return false;
    };
    let ended_after = events[at + 1..].iter().any(|e| {
        matches!(
            e["kind"]["RunTransitioned"]["to"].as_str(),
            Some("Succeeded" | "Failed" | "Cancelled" | "DeadLettered")
        )
    });
    events[at]["kind"][action.event()]["target"].as_str() == Some(step)
        && (was_over || !ended_after)
}

/// The step of a run's detail that `name` names, by its id or its key.
fn find_step<'a>(detail: &'a Value, name: &str) -> Option<&'a Value> {
    let steps = detail["steps"].as_array()?;
    ["id", "key"]
        .iter()
        .find_map(|field| steps.iter().find(|s| s[*field].as_str() == Some(name)))
}

/// The `{step}` path segment for the step `name` of a run: its key from the
/// run's detail (`GET /v1/runs/{id}`), or `name` percent-encoded when the
/// detail is missing or has no key for it.
fn step_segment(detail: &Value, name: &str) -> String {
    let key = find_step(detail, name)
        .and_then(|s| s["key"].as_str())
        .filter(|k| !k.is_empty());
    scarab_pipeline::url_path_segment(key.unwrap_or(name))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rerun_names_the_step_by_its_key() {
        let detail = serde_json::json!({
            "id": "r1",
            "steps": [
                {"id": "build", "key": "b2qzk7aamx3d"},
                {"id": "amd64/image", "key": "q4mmz2c7eh5a"},
                {"id": "test[os=linux]"}
            ]
        });
        assert_eq!(step_segment(&detail, "amd64/image"), "q4mmz2c7eh5a");
        // No key for the step, or no detail: the id, encoded.
        assert_eq!(
            step_segment(&detail, "test[os=linux]"),
            "test%5Bos%3Dlinux%5D"
        );
        assert_eq!(step_segment(&Value::Null, "amd64/image"), "amd64%2Fimage");
    }
}
