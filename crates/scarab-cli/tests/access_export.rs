//! `scarab access export` and `scarab config differences`: the real binary against a stub that answers as the
//! server does. What the review holds is in scarab-server's `leavers::review`.

mod stub;

use std::process::Command;
use std::sync::{Arc, Mutex};

use stub::Reply;

/// Kills: an export that changes the file the server wrote, asks for another
/// org or format than was typed, prints one that was cut off, or ends well with an error in the file, which
/// a cron job would keep as its review.
#[tokio::test]
async fn it_prints_the_file_of_the_server_or_fails() {
    const FILE: &str =
        "\"kind\",\"handle\"\r\n\"org_role\",\"'=cmd()\"\r\n\"end_of_review\",\"\"\r\n";
    const CUT_OFF: &str = "\"kind\",\"handle\"\r\n\"org_role\",\"'=cmd()\"\r\n";
    let asked = Arc::new(Mutex::new(Vec::new()));
    let seen = asked.clone();
    let (url, task) = stub::serve(move |request| {
        let token = request.header("authorization");
        seen.lock().unwrap().push((request.path.clone(), token));
        if request.path.contains("org=long") {
            Reply::new(200, "text/csv", CUT_OFF)
        } else if request.path.contains("org=") {
            Reply::new(200, "text/csv", FILE)
        } else {
            Reply::new(403, "text/plain", "only an install-wide owner, signed in")
        }
    })
    .await;
    let run = |args: &[&str]| {
        let mut command = Command::new(env!("CARGO_BIN_EXE_scarab"));
        command.args(["access", "export"]).args(args);
        command.args(["--server", &url, "--token", "t"]);
        tokio::task::spawn_blocking(move || command.output().unwrap())
    };
    let done = run(&["--org", "a&b", "--format", "csv"]).await.unwrap();
    assert!(done.status.success(), "{done:?}");
    assert_eq!(String::from_utf8(done.stdout).unwrap(), FILE);

    let cut = run(&["--org", "long", "--format", "csv"]).await.unwrap();
    assert_eq!(cut.status.code(), Some(1));
    assert!(cut.stdout.is_empty(), "{cut:?}");
    let said = String::from_utf8(cut.stderr).unwrap();
    assert!(said.contains("cut off"), "{said}");

    let refused = run(&[]).await.unwrap();
    assert_eq!(refused.status.code(), Some(1));
    assert!(refused.stdout.is_empty(), "{refused:?}");
    let said = String::from_utf8(refused.stderr).unwrap();
    assert!(said.contains("install-wide owner"), "{said}");

    let token = Some("Bearer t".to_string());
    let wanted = [
        (
            "/v1/access-review?format=csv&org=a%26b".to_string(),
            token.clone(),
        ),
        (
            "/v1/access-review?format=csv&org=long".to_string(),
            token.clone(),
        ),
        ("/v1/access-review?format=json".to_string(), token),
    ];
    assert_eq!(*asked.lock().unwrap(), wanted);
    task.abort();
}

/// Kills: a list of another org or repository than was typed, one that was cut
/// off taken for all there is, and an org the server does not have that ends as
/// if nothing differed.
#[tokio::test]
async fn the_differences_are_printed_whole_or_not_at_all() {
    const FILE: &str = "\"kind\",\"name\"\r\n\"end_of_differences\",\"0\"\r\n";
    let asked = Arc::new(Mutex::new(Vec::new()));
    let seen = asked.clone();
    let (url, task) = stub::serve(move |request| {
        seen.lock().unwrap().push(request.path.clone());
        if request.path.contains("/nowhere/") {
            return Reply::new(404, "text/plain", "this server has no org `nowhere`");
        }
        let whole = request.path.contains("repository=");
        let file = if whole { FILE } else { "\"kind\",\"name\"\r\n" };
        Reply::new(200, "text/csv", file)
    })
    .await;
    let run = |args: &[&str]| {
        let mut command = Command::new(env!("CARGO_BIN_EXE_scarab"));
        command.args(["config", "differences"]).args(args);
        command.args(["--server", &url, "--token", "t"]);
        tokio::task::spawn_blocking(move || command.output().unwrap())
    };
    let done = run(&["a&b", "--repository", "w&b"]).await.unwrap();
    assert!(done.status.success(), "{done:?}");
    assert_eq!(String::from_utf8(done.stdout).unwrap(), FILE);
    let cut = run(&["acme"]).await.unwrap();
    assert_eq!(cut.status.code(), Some(1));
    assert!(cut.stdout.is_empty(), "{cut:?}");
    let unknown = run(&["nowhere"]).await.unwrap();
    assert_eq!(unknown.status.code(), Some(1));
    assert!(unknown.stdout.is_empty(), "{unknown:?}");
    let said = String::from_utf8(unknown.stderr).unwrap();
    assert!(said.contains("no org `nowhere`"), "{said}");
    let wanted = [
        "/v1/orgs/a%26b/repository-differences?format=csv&repository=w%26b",
        "/v1/orgs/acme/repository-differences?format=csv",
        "/v1/orgs/nowhere/repository-differences?format=csv",
    ];
    assert_eq!(*asked.lock().unwrap(), wanted);
    task.abort();
}
