//! `scarab rerun` and `scarab retry` when the answer to the request is lost
//! (git-bug 1fc77ae): the real `scarab` binary against a stub server that
//! answers, or closes the connection, as each case says. What the real
//! server does with the tag is in scarab-server's
//! `runs::rerun::confirm_body`.

use std::process::{Command, Output, Stdio};
use std::sync::{Arc, Mutex};

use scarab_engine::{EventPayload, RunStatus, StepId};
use serde_json::{json, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

/// What the stub does with one POST.
#[derive(Debug, Clone, Copy)]
enum Post {
    Answer(u16),
    /// Read the request, then close the connection without an answer.
    Close,
}

struct Case {
    name: &'static str,
    /// The command, and the last segment of the path it posts to.
    verb: &'static str,
    /// The Run's detail at each read; the last one from then on.
    details: Vec<Value>,
    /// The Run's journal, oldest first.
    events: Vec<EventPayload>,
    posts: Vec<Post>,
    /// Expected: the exit code, the POSTs sent, and text of stderr.
    exit: i32,
    sent: usize,
    says: &'static str,
}

/// The Run `r1`, as its detail shows it with `count` interventions.
fn detail(count: u64, status: &str) -> Value {
    json!({
        "id": "r1",
        "status": status,
        "rerun_etag": format!("\"{count}\""),
        "steps": [{ "id": "build", "key": "k1" }],
    })
}

/// The Run as a server from before the tag shows it.
fn untagged() -> Value {
    let mut detail = detail(3, "failed");
    detail.as_object_mut().unwrap().remove("rerun_etag");
    detail
}

fn rerun_of(step: &str) -> EventPayload {
    let step = StepId(step.into());
    EventPayload::RunRerunRequested {
        target: step.clone(),
        invalidated: vec![step],
        by: Some("wes".into()),
        widened: vec![],
        via: None,
    }
}

fn retry_of(step: &str) -> EventPayload {
    let step = StepId(step.into());
    EventPayload::StepRetryRequested {
        target: step.clone(),
        invalidated: vec![step],
        by: Some("wes".into()),
        widened: vec![],
        via: None,
    }
}

/// Serve one connection of `case`: one request, one answer.
async fn answer(
    mut stream: TcpStream,
    case: &Case,
    reads: &Mutex<usize>,
    tags: &Mutex<Vec<Option<String>>>,
) {
    let mut request = Vec::new();
    let mut buf = [0; 4096];
    while !request.windows(4).any(|w| w == b"\r\n\r\n") {
        match stream.read(&mut buf).await {
            Ok(n) if n > 0 => request.extend_from_slice(&buf[..n]),
            _ => return,
        }
    }
    let request = String::from_utf8(request).unwrap();
    let mut words = request.split_whitespace();
    let (method, path) = (words.next().unwrap(), words.next().unwrap());
    let (status, kind, body) = match (method, path) {
        ("GET", "/v1/runs/r1") => {
            let mut reads = reads.lock().unwrap();
            let detail = &case.details[(*reads).min(case.details.len() - 1)];
            *reads += 1;
            (200, "application/json", detail.to_string())
        }
        ("GET", "/v1/runs/r1/events") => {
            let events = case.events.iter().map(|kind| {
                let event = json!({ "version": 1, "run": "r1", "kind": kind, "at": 1 });
                format!("data: {event}\n\n")
            });
            (200, "text/event-stream", events.collect())
        }
        ("POST", path) if path == format!("/v1/runs/r1/steps/k1/{}", case.verb) => {
            let tag = request.lines().find_map(|line| {
                let (name, value) = line.split_once(':')?;
                name.eq_ignore_ascii_case("if-match")
                    .then(|| value.trim().to_string())
            });
            let mut tags = tags.lock().unwrap();
            let post = case.posts.get(tags.len()).copied();
            tags.push(tag);
            match post.expect("no more POSTs than the case lists") {
                Post::Answer(status) => (status, "text/plain", "the server's words".into()),
                Post::Close => return,
            }
        }
        other => panic!("the stub serves no {other:?}"),
    };
    let head = format!(
        "HTTP/1.1 {status} x\r\ncontent-type: {kind}\r\ncontent-length: {}\r\n\
         connection: close\r\n\r\n",
        body.len()
    );
    let _ = stream.write_all((head + &body).as_bytes()).await;
}

/// Run `scarab {verb} r1 build` against a stub for `case`: its output, and
/// the `If-Match` of each POST it sent.
async fn run(case: Case) -> (Output, Vec<Option<String>>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let server = format!("http://{}", listener.local_addr().unwrap());
    let tags = Arc::new(Mutex::new(Vec::new()));
    let seen = tags.clone();
    let verb = case.verb;
    let stub = tokio::spawn(async move {
        let reads = Mutex::new(0);
        loop {
            let (stream, _) = listener.accept().await.unwrap();
            answer(stream, &case, &reads, &seen).await;
        }
    });
    let mut c = Command::new(env!("CARGO_BIN_EXE_scarab"));
    c.args([verb, "r1", "build", "--retry-pause-ms", "0"])
        .args(["--server", &server])
        .env_remove("SCARAB_SERVER")
        .env_remove("SCARAB_TOKEN")
        .stdin(Stdio::null());
    let out = tokio::task::spawn_blocking(move || c.output().expect("run scarab"))
        .await
        .unwrap();
    stub.abort();
    let tags = tags.lock().unwrap().clone();
    (out, tags)
}

/// Kills: a lost answer reported as a refusal; a request sent again without
/// the tag it was first sent with, or on a Run that changed or has no tag
/// now; a change by something else taken for the request, and one by the
/// request taken for a refusal; an answer that is no 202 taken for one.
#[tokio::test(flavor = "multi_thread")]
async fn a_rerun_whose_answer_is_lost() {
    use Post::{Answer, Close};
    let cancel = || EventPayload::RunCancelRequested {
        by: Some("ann".into()),
        via: None,
    };
    let failed = || EventPayload::RunTransitioned {
        from: RunStatus::Running,
        to: RunStatus::Failed,
    };
    let (read, rerun) = (|| detail(3, "failed"), || detail(4, "running"));
    let cases = [
        Case {
            name: "a proxy's 502, and the Rerun lands after the Run is read again",
            verb: "rerun",
            details: vec![read(), read(), rerun()],
            events: vec![cancel(), rerun_of("build")],
            posts: vec![Answer(502), Answer(412)],
            exit: 0,
            sent: 2,
            says: "sending the same request again",
        },
        Case {
            name: "a Retry, the same way",
            verb: "retry",
            details: vec![read(), read(), rerun()],
            events: vec![retry_of("build")],
            posts: vec![Answer(502), Answer(412)],
            exit: 0,
            sent: 2,
            says: "sending the same request again",
        },
        Case {
            name: "the server lost the answer to its commit",
            verb: "rerun",
            details: vec![read(), rerun()],
            events: vec![rerun_of("build")],
            posts: vec![Answer(500)],
            exit: 0,
            sent: 1,
            says: "not known to be accepted",
        },
        Case {
            name: "the Run read again has no tag",
            verb: "rerun",
            details: vec![read(), untagged()],
            events: vec![rerun_of("build")],
            posts: vec![Answer(502)],
            exit: 3,
            sent: 1,
            says: "may have accepted",
        },
        Case {
            name: "a closed connection, and the first request never arrived",
            verb: "rerun",
            details: vec![read()],
            events: vec![],
            posts: vec![Close, Answer(202)],
            exit: 0,
            sent: 2,
            says: "sending the same request again",
        },
        Case {
            name: "the Run was cancelled instead",
            verb: "rerun",
            details: vec![detail(3, "running"), detail(4, "cancelled")],
            events: vec![rerun_of("build"), cancel()],
            posts: vec![Close],
            exit: 3,
            sent: 1,
            says: "may have accepted",
        },
        Case {
            name: "a Rerun of another step instead",
            verb: "rerun",
            details: vec![read(), read(), rerun()],
            events: vec![rerun_of("test")],
            posts: vec![Close, Answer(412)],
            exit: 3,
            sent: 2,
            says: "may have accepted",
        },
        Case {
            name: "two interventions since the read",
            verb: "rerun",
            details: vec![read(), detail(5, "running")],
            events: vec![rerun_of("build"), rerun_of("build")],
            posts: vec![Close],
            exit: 3,
            sent: 1,
            says: "may have accepted",
        },
        Case {
            name: "the server ended the Run, after an older Rerun of the step",
            verb: "rerun",
            details: vec![detail(3, "running"), detail(4, "failed")],
            events: vec![rerun_of("build"), failed()],
            posts: vec![Close],
            exit: 3,
            sent: 1,
            says: "may have accepted",
        },
        Case {
            name: "no answer to any try",
            verb: "rerun",
            details: vec![read()],
            events: vec![],
            posts: vec![Answer(504), Close, Answer(503)],
            exit: 3,
            sent: 3,
            says: "may have accepted",
        },
        Case {
            name: "refused on the first try",
            verb: "rerun",
            details: vec![read(), rerun()],
            events: vec![rerun_of("build")],
            posts: vec![Answer(412)],
            exit: 1,
            sent: 1,
            says: "Look at the Run, then run the command again.",
        },
        Case {
            name: "a proxy's login page",
            verb: "rerun",
            details: vec![read()],
            events: vec![],
            posts: vec![Answer(200)],
            exit: 3,
            sent: 1,
            says: "answered 200",
        },
    ];
    for case in cases {
        let (name, verb) = (case.name, case.verb);
        let (exit, sent, says) = (case.exit, case.sent, case.says);
        let (out, tags) = run(case).await;
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(exit), "{name}: {stderr}");
        assert_eq!(tags, vec![Some("\"3\"".to_string()); sent], "{name}");
        assert!(stderr.contains(says), "{name}: {stderr}");
        assert_eq!(
            String::from_utf8_lossy(&out.stdout).starts_with(&format!("{verb} accepted: ")),
            exit == 0,
            "{name}"
        );
    }
}

/// A server from before the tag: one request, without the header, and a lost
/// answer is not a refusal.
/// Kills: a request sent again with nothing to stop a second Rerun; exit 1
/// for a Rerun that may have landed, so a script sends it again.
#[tokio::test(flavor = "multi_thread")]
async fn without_a_tag_the_request_is_sent_once() {
    for (post, exit) in [
        (Post::Answer(502), 3),
        (Post::Close, 3),
        (Post::Answer(409), 1),
    ] {
        let (out, tags) = run(Case {
            name: "no tag",
            verb: "rerun",
            details: vec![untagged()],
            events: vec![],
            posts: vec![post],
            exit,
            sent: 1,
            says: "",
        })
        .await;
        assert_eq!(out.status.code(), Some(exit), "{post:?}");
        assert_eq!(tags, vec![None], "{post:?}");
    }
}
