//! `scarab run` when the answer to the dispatch is lost: the real `scarab`
//! binary against a stub server that answers, or closes the connection, as
//! each case says. What the real server does with the key is in
//! scarab-server's tests.

mod stub;

use std::process::{Command, Output, Stdio};
use std::sync::{Arc, Mutex};

use serde_json::{json, Value};
use stub::{Reply, Request};

/// 2026-10-24 12:34:56 UTC.
const CREATED_AT: i64 = 1_792_845_296_000;

struct Case {
    name: &'static str,
    /// The answers to `GET /v1/about`; one more read than listed fails.
    about: Vec<Reply>,
    /// The answers to the dispatches, in order.
    posts: Vec<Reply>,
    /// The pause before a further try, in ms, for an answer that names none.
    pause: &'static str,
    /// Expected: the exit code, the dispatches sent, stdout, text of stderr.
    exit: i32,
    sent: usize,
    prints: &'static str,
    says: &'static str,
}

/// One dispatch the stub got: its `Idempotency-Key`, and its body.
type Sent = (Option<String>, String);

fn takes_keys() -> Reply {
    Reply::json(
        200,
        json!({ "version": "0.31.0", "idempotent_starts": true }),
    )
}

fn new_run() -> Reply {
    Reply::json(201, json!({ "id": "r1", "status": "pending" }))
}

/// The Run `r1`, started by an earlier request with the key.
fn repeat(status: &str) -> Reply {
    Reply::json(
        200,
        json!({
            "id": "r1",
            "status": status,
            "created_at": CREATED_AT,
            "already_started": true,
        }),
    )
}

fn refused(status: u16) -> Reply {
    Reply::new(status, "text/plain", "the server's words")
}

fn refusal(code: &str, message: &str) -> Value {
    json!({ "code": code, "message": message })
}

/// The key's Run is still being created; ask again after `after` seconds.
fn in_progress(after: &str) -> Reply {
    let body = refusal("idempotency_key_in_progress", "the Run is being created");
    Reply::with_header(
        409,
        "application/json",
        &format!("retry-after: {after}\r\n"),
        &body.to_string(),
    )
}

/// Run `scarab run acme/web deploy <extra>` against a stub with the answers
/// of `about` and `posts`: its output, and the dispatches it sent.
async fn run(
    about: Vec<Reply>,
    posts: Vec<Reply>,
    pause: &'static str,
    extra: &'static [&'static str],
) -> (Output, Vec<Sent>) {
    let sent = Arc::new(Mutex::new(Vec::<Sent>::new()));
    let seen = sent.clone();
    let (mut about, mut posts) = (about.into_iter(), posts.into_iter());
    let (server, stub) = stub::serve(move |request: Request| {
        match (request.method.as_str(), request.path.as_str()) {
            ("GET", "/v1/about") => about.next().expect("no more reads than the case lists"),
            ("POST", "/v1/repos/acme/web/dispatch") => {
                let key = request.header("idempotency-key");
                seen.lock().unwrap().push((key, request.body));
                posts
                    .next()
                    .expect("no more dispatches than the case lists")
            }
            other => panic!("the stub serves no {other:?}"),
        }
    })
    .await;
    let out = scarab_run(server, pause, extra).await;
    stub.abort();
    let sent = sent.lock().unwrap().clone();
    (out, sent)
}

async fn scarab_run(server: String, pause: &'static str, extra: &'static [&'static str]) -> Output {
    let mut c = Command::new(env!("CARGO_BIN_EXE_scarab"));
    c.args(["run", "acme/web", "deploy", "--retry-pause-ms", pause])
        .args(["--server", &server])
        .args(extra)
        .env_remove("SCARAB_SERVER")
        .env_remove("SCARAB_TOKEN")
        .stdin(Stdio::null());
    tokio::task::spawn_blocking(move || c.output().expect("run scarab"))
        .await
        .unwrap()
}

/// Kills: a second Run started on a server that does not take keys, or one
/// that did not say so; a further try with another key or body; a Run an
/// earlier request started reported as new, or a failed one as a success; an
/// answer that was cut off or names no Run taken for a start; exit 1 for a
/// Run that may have started, so a script starts it again.
#[tokio::test(flavor = "multi_thread")]
async fn a_start_whose_answer_is_lost() {
    // The command would sit out its test's time limit with this pause.
    const NEVER: &str = "3600000";
    let login_page = || Reply::new(200, "text/html", "<html>sign in</html>");
    let cases = [
        Case {
            name: "a proxy's 502, and the Run was started",
            about: vec![takes_keys()],
            posts: vec![refused(502), repeat("running")],
            pause: "0",
            exit: 0,
            sent: 2,
            prints: "r1\n",
            says: "already started on 2026-10-24 12:34:56 UTC, now running\n",
        },
        Case {
            name: "a closed connection, and the first request never arrived",
            about: vec![takes_keys()],
            posts: vec![Reply::close(), new_run()],
            pause: "0",
            exit: 0,
            sent: 2,
            prints: "r1\n",
            says: "sending the same request again",
        },
        Case {
            name: "an answer that was cut off",
            about: vec![takes_keys()],
            posts: vec![Reply::cut_off(201), repeat("pending")],
            pause: "0",
            exit: 0,
            sent: 2,
            prints: "r1\n",
            says: "already started",
        },
        Case {
            name: "the Run has failed since",
            about: vec![takes_keys()],
            posts: vec![refused(504), repeat("failed")],
            pause: "0",
            exit: 1,
            sent: 2,
            prints: "r1\n",
            says: "now failed\n",
        },
        Case {
            name: "the server is away, then back",
            about: vec![refused(503), takes_keys()],
            posts: vec![refused(502), new_run()],
            pause: "0",
            exit: 0,
            sent: 2,
            prints: "r1\n",
            says: "sending the same request again",
        },
        Case {
            name: "the Run is being created: the answer's wait, and no read of about",
            about: vec![],
            posts: vec![in_progress("0"), repeat("pending")],
            pause: NEVER,
            exit: 0,
            sent: 2,
            prints: "r1\n",
            says: "the Run is being created",
        },
        Case {
            name: "the Run is being created at every try",
            about: vec![],
            posts: vec![in_progress("0"), in_progress("0"), in_progress("0")],
            pause: NEVER,
            exit: 3,
            sent: 3,
            prints: "",
            says: "without starting a second Run",
        },
        Case {
            name: "a server from before keys",
            about: vec![Reply::json(200, json!({ "version": "0.30.0" }))],
            posts: vec![refused(502)],
            pause: "0",
            exit: 3,
            sent: 1,
            prints: "",
            says: "Look at the repository's Runs before you run the command again",
        },
        Case {
            name: "a token that may not read about",
            about: vec![refused(403)],
            posts: vec![Reply::close()],
            pause: "0",
            exit: 3,
            sent: 1,
            prints: "",
            says: "`server.read`",
        },
        Case {
            name: "a proxy's login page, for about too",
            about: vec![login_page(), login_page()],
            posts: vec![login_page()],
            pause: "0",
            exit: 3,
            sent: 1,
            prints: "",
            says: "with no Run in it",
        },
        Case {
            name: "no answer to any try",
            about: vec![takes_keys()],
            posts: vec![refused(504), Reply::close(), refused(500)],
            pause: "0",
            exit: 3,
            sent: 3,
            prints: "",
            says: "without starting a second Run",
        },
        Case {
            name: "a refusal the server makes after it looked for the key",
            about: vec![takes_keys()],
            posts: vec![refused(502), refused(400)],
            pause: "0",
            exit: 1,
            sent: 2,
            prints: "",
            says: "dispatch failed (400): the server's words",
        },
        Case {
            name: "a refusal the server makes before it looks for the key",
            about: vec![takes_keys()],
            posts: vec![refused(502), refused(403)],
            pause: "0",
            exit: 3,
            sent: 2,
            prints: "",
            says: "may have started the Run",
        },
        Case {
            name: "refused on the first try",
            about: vec![],
            posts: vec![refused(403)],
            pause: "0",
            exit: 1,
            sent: 1,
            prints: "",
            says: "dispatch failed (403): the server's words",
        },
    ];
    for case in cases {
        let (name, says) = (case.name, case.says);
        let (out, sent) = run(case.about, case.posts, case.pause, &[]).await;
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(case.exit), "{name}: {stderr}");
        assert_eq!(sent.len(), case.sent, "{name}: {stderr}");
        assert_eq!(
            String::from_utf8_lossy(&out.stdout),
            case.prints,
            "{name}: {stderr}"
        );
        assert!(stderr.contains(says), "{name}: {stderr}");
        // The same request each time, and the key to send it with once more.
        let key = sent[0].0.as_deref().expect("the dispatch has a key");
        assert!(sent.iter().all(|s| *s == sent[0]), "{name}: {sent:?}");
        assert_eq!(
            stderr.contains(&format!("--idempotency-key {key}")),
            case.exit == 3,
            "{name}: {stderr}"
        );
    }
}

/// Kills: a key that is not the one given, and one key for two commands, of
/// which the second would then start nothing.
#[tokio::test(flavor = "multi_thread")]
async fn a_command_has_the_key_it_is_given_or_one_of_its_own() {
    let key = |sent: Vec<Sent>| sent[0].0.clone().expect("the dispatch has a key");
    let given = &["--idempotency-key", "release-1.4"];
    let (_, sent) = run(vec![], vec![new_run()], "0", given).await;
    assert_eq!(key(sent), "release-1.4");
    let (_, first) = run(vec![], vec![new_run()], "0", &[]).await;
    let (_, second) = run(vec![], vec![new_run()], "0", &[]).await;
    assert_ne!(key(first), key(second));
}

/// The first answer decides: a key that an earlier command used, or a server
/// that cannot take one now.
/// Kills: a failed Run reported as a success, a missing status taken for
/// one, a key of another request that starts or repeats something, and a 503
/// that says nothing was started taken for a gateway's.
#[tokio::test(flavor = "multi_thread")]
async fn a_key_the_first_answer_decides_on() {
    let reused = refusal("idempotency_key_reused", "the key started run `r0`");
    let unavailable = refusal("idempotency_unavailable", "no run was started");
    let id_only = json!({ "id": "r1", "already_started": true });
    for (answer, exit, prints, says) in [
        (repeat("succeeded"), 0, "r1\n", "now succeeded\n"),
        (repeat("cancelled"), 1, "r1\n", "now cancelled\n"),
        (repeat("dead_lettered"), 1, "r1\n", "now dead_lettered\n"),
        // A caller who may start a Run and not read it.
        (Reply::json(200, id_only), 0, "r1\n", "already started\n"),
        (
            Reply::json(409, reused),
            1,
            "",
            "refused: the key started run `r0`\n",
        ),
        // The server cannot keep a key to one Run now.
        (
            Reply::json(503, unavailable),
            1,
            "",
            "refused: no run was started\n",
        ),
    ] {
        let given = &["--idempotency-key", "release-1.4"];
        let (out, sent) = run(vec![], vec![answer], "0", given).await;
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(exit), "{says}: {stderr}");
        assert_eq!(sent.len(), 1, "{says}: {stderr}");
        assert_eq!(String::from_utf8_lossy(&out.stdout), prints, "{says}");
        assert!(stderr.contains(says), "{says}: {stderr}");
    }
}

/// A server that is down got no request, so no Run may have started.
/// Kills: exit 3 for it, which tells a script to go and look.
#[tokio::test(flavor = "multi_thread")]
async fn a_server_that_is_down_is_exit_1() {
    let (server, stub) = stub::serve(|_| Reply::close()).await;
    stub.abort();
    assert!(stub.await.unwrap_err().is_cancelled());
    let out = scarab_run(server, "0", &[]).await;
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "{stderr}");
    assert!(!stderr.contains("may have started"), "{stderr}");
}
