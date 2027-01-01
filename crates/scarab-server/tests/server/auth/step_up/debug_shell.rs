//! The debug shell's route: a GET that is a crown jewel, and a WebSocket.

use axum::http::StatusCode;

use scarab_engine::stores::*;
use scarab_identity::{Role, Scope};

use crate::step_up_harness::*;

/// git-bug 606102b: the debug shell is a GET (a WebSocket upgrade) but a
/// crown jewel: a shell into a step Pod reads its environment and acts with
/// its credentials. An Owner is asked for a window step-up, for GET and for
/// HEAD (which the GET route serves); with a live window the guard lets the
/// request through to the handler.
#[tokio::test]
async fn the_debug_shell_needs_a_step_up() {
    let h = harness();
    h.grant("amy", Scope::Org("acme".into()), Role::Owner).await;
    let s = h.browser_session(owner("amy")).await;
    let mut soft = passkey();
    h.enroll(&s, &mut soft, "Laptop").await;
    let shells = [
        ("/v1/runs/r1/steps/build/attach", "step.attach"),
        ("/v1/runs/r1/steps/build/debug-pod", "step.debug_pod"),
    ];
    for (uri, op) in shells {
        for method in ["GET", "HEAD"] {
            let (st, b) = h.send(cookie_req(method, uri, None, &s)).await;
            if method == "GET" {
                assert_step_up(st, &b, "window");
                assert_eq!(b["op"], op, "{b}");
            } else {
                // A HEAD response has no body to read the code from.
                assert_eq!(st, StatusCode::FORBIDDEN, "{method} {uri}");
            }
        }
    }
    h.open_window(&s, &mut soft).await;
    for (uri, _) in shells {
        let (st, b) = h.cookie("GET", uri, None, &s).await;
        assert!(!is_step_up(st, &b), "a live window satisfies it: {st} {b}");
    }
}

/// A step route named by its step key: the guard asks for the same step-up
/// as for the authored id, and the summary the person confirms names the
/// step by its authored id, not the key.
#[tokio::test]
async fn the_debug_shell_through_a_step_key_names_the_step_by_its_id() {
    use scarab_engine::{RunId, StepId, Timestamp};
    let h = harness();
    h.grant("amy", Scope::Org("acme".into()), Role::Owner).await;
    let s = h.browser_session(owner("amy")).await;
    let mut soft = passkey();
    h.enroll(&s, &mut soft, "Laptop").await;
    let (run, step) = (RunId("r1".into()), StepId("amd64/image".into()));
    h.db.create_run(&run, 1, 1, Timestamp(0)).await.unwrap();
    h.db.create_step_run(&run, &step, None, &[], Timestamp(0))
        .await
        .unwrap();
    let key = h.db.step_key(&run, &step).await.unwrap().unwrap();
    for (path, op) in [("attach", "step.attach"), ("debug-pod", "step.debug_pod")] {
        let uri = format!("/v1/runs/r1/steps/{key}/{path}");
        let (st, b) = h.cookie("GET", &uri, None, &s).await;
        assert_step_up(st, &b, "window");
        assert_eq!(b["op"], op, "{b}");
        assert_eq!(b["summary"]["target"], "r1/amd64/image", "{b}");
    }
}

/// The status of a WebSocket handshake to `path` on `app`, served on a
/// loopback socket so the upgrade is real. `protocols` is the
/// `Sec-WebSocket-Protocol` list a browser's `new WebSocket(url, protocols)`
/// sends; a browser cannot send `x-csrf-token` on a handshake.
async fn ws_handshake(app: axum::Router, path: &str, s: &Sess, protocols: Option<&str>) -> u16 {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let mut conn = tokio::net::TcpStream::connect(addr).await.unwrap();
    let protocols = protocols
        .map(|p| format!("Sec-WebSocket-Protocol: {p}\r\n"))
        .unwrap_or_default();
    let req = format!(
        "GET {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: Upgrade\r\nUpgrade: websocket\r\n\
         Sec-WebSocket-Version: 13\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\
         Origin: {ORIGIN}\r\nCookie: scarab_session={}\r\n{protocols}\r\n",
        s.id
    );
    conn.write_all(req.as_bytes()).await.unwrap();
    let mut buf = vec![0u8; 1024];
    let n = conn.read(&mut buf).await.unwrap();
    let head = String::from_utf8_lossy(&buf[..n]);
    head.split_whitespace().nth(1).unwrap().parse().unwrap()
}

/// git-bug aeba20a: a browser's WebSocket cannot send `x-csrf-token`, so the
/// debug shell presents the session's CSRF token as a `scarab.csrf.<token>`
/// subprotocol. Without it, or with another token, a cookie handshake is
/// refused; with it, the request reaches the handler, which answers 404
/// because this server has no attacher.
#[tokio::test]
async fn the_debug_shell_handshake_carries_its_csrf_token_as_a_subprotocol() {
    let h = harness();
    h.grant("amy", Scope::Org("acme".into()), Role::Owner).await;
    let s = h.browser_session(owner("amy")).await;
    let mut soft = passkey();
    h.enroll(&s, &mut soft, "Laptop").await;
    h.open_window(&s, &mut soft).await;
    for path in [
        "/v1/runs/r1/steps/build/attach",
        "/v1/runs/r1/steps/build/debug-pod",
    ] {
        let good = format!("scarab.v1, scarab.csrf.{}", s.csrf);
        assert_eq!(
            ws_handshake(h.app.clone(), path, &s, None).await,
            403,
            "{path}"
        );
        assert_eq!(
            ws_handshake(
                h.app.clone(),
                path,
                &s,
                Some("scarab.v1, scarab.csrf.not-the-token")
            )
            .await,
            403,
            "{path}"
        );
        assert_eq!(
            ws_handshake(h.app.clone(), path, &s, Some(&good)).await,
            404,
            "{path}"
        );
    }
}
