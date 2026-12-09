use super::*;
use http_body_util::BodyExt;

const TOKEN: &str = "0123456789abcdef0123456789abcdef";

/// A token file and one served file, `aws`, in a temporary directory.
struct Fixture {
    _dir: tempfile::TempDir,
    served: Served,
    document: PathBuf,
}

fn fixture() -> Fixture {
    let dir = tempfile::tempdir().unwrap();
    let token_file = dir.path().join(".server-token");
    std::fs::write(&token_file, TOKEN).unwrap();
    let document = dir.path().join("credentials.json");
    std::fs::write(&document, br#"{"AccessKeyId":"one"}"#).unwrap();
    Fixture {
        served: Served {
            port: 29090,
            token_file,
            files: BTreeMap::from([("aws".to_string(), document.clone())]),
        },
        document,
        _dir: dir,
    }
}

fn get(path: &str, token: Option<&str>) -> Request<()> {
    let mut req = Request::builder().method(Method::GET).uri(path);
    if let Some(t) = token {
        req = req.header(AUTHORIZATION, t);
    }
    req.body(()).unwrap()
}

async fn body(res: Response<Full<Bytes>>) -> Vec<u8> {
    res.into_body().collect().await.unwrap().to_bytes().to_vec()
}

#[tokio::test]
async fn the_health_path_answers_without_a_token() {
    let f = fixture();
    let res = respond(&f.served, &get(HEALTH_PATH, None)).await;
    assert_eq!(res.status(), StatusCode::OK);
}

#[tokio::test]
async fn a_served_name_with_the_token_returns_the_file_read_on_each_request() {
    let f = fixture();
    let res = respond(&f.served, &get("/aws", Some(TOKEN))).await;
    assert_eq!(res.status(), StatusCode::OK);
    assert_eq!(res.headers()[CONTENT_TYPE], "application/json");
    assert_eq!(body(res).await, br#"{"AccessKeyId":"one"}"#);

    // The kubelet replaced the file: the next request reads the new one.
    std::fs::write(&f.document, br#"{"AccessKeyId":"two"}"#).unwrap();
    let res = respond(&f.served, &get("/aws", Some(TOKEN))).await;
    assert_eq!(body(res).await, br#"{"AccessKeyId":"two"}"#);
}

#[tokio::test]
async fn a_missing_or_wrong_token_is_refused_before_the_path_is_looked_at() {
    let f = fixture();
    let wrong_byte = format!("{}0", &TOKEN[..TOKEN.len() - 1]);
    for token in [
        None,
        Some(""),
        Some("nope"),
        Some(wrong_byte.as_str()),
        Some(&TOKEN[..TOKEN.len() - 1]),
    ] {
        for path in ["/aws", "/unknown"] {
            let res = respond(&f.served, &get(path, token)).await;
            assert_eq!(res.status(), StatusCode::UNAUTHORIZED, "{path} {token:?}");
        }
    }
}

#[tokio::test]
async fn an_empty_or_missing_token_file_lets_no_one_in() {
    let mut f = fixture();
    std::fs::write(&f.served.token_file, "\n").unwrap();
    let res = respond(&f.served, &get("/aws", Some(""))).await;
    assert_eq!(res.status(), StatusCode::UNAUTHORIZED);
    f.served.token_file = f.served.token_file.with_file_name("gone");
    let res = respond(&f.served, &get("/aws", Some(TOKEN))).await;
    assert_eq!(res.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn a_trailing_newline_in_the_token_file_is_not_part_of_the_token() {
    let f = fixture();
    std::fs::write(&f.served.token_file, format!("{TOKEN}\n")).unwrap();
    let res = respond(&f.served, &get("/aws", Some(TOKEN))).await;
    assert_eq!(res.status(), StatusCode::OK);
}

#[tokio::test]
async fn only_exactly_a_served_name_is_found() {
    let f = fixture();
    for path in [
        "/",
        "/unknown",
        "/aws/",
        "/aws/credentials.json",
        "/../aws",
        "/%61ws",
        "/aws?x=1",
        "/AWS",
        "/.healthz/aws",
    ] {
        let res = respond(&f.served, &get(path, Some(TOKEN))).await;
        assert_eq!(res.status(), StatusCode::NOT_FOUND, "{path}");
    }
}

#[tokio::test]
async fn another_method_is_refused() {
    let f = fixture();
    for method in [Method::POST, Method::PUT, Method::DELETE, Method::HEAD] {
        let req = Request::builder()
            .method(method.clone())
            .uri("/aws")
            .header(AUTHORIZATION, TOKEN)
            .body(())
            .unwrap();
        let res = respond(&f.served, &req).await;
        assert_eq!(res.status(), StatusCode::METHOD_NOT_ALLOWED, "{method}");
    }
}

#[tokio::test]
async fn a_served_file_that_cannot_be_read_is_unavailable() {
    let f = fixture();
    std::fs::remove_file(&f.document).unwrap();
    let res = respond(&f.served, &get("/aws", Some(TOKEN))).await;
    assert_eq!(res.status(), StatusCode::SERVICE_UNAVAILABLE);
}

/// Kills: an emptied file (an identity a refresh stopped) served as an
/// empty `200`, which an SDK reads as a malformed credential.
#[tokio::test]
async fn an_emptied_file_is_unavailable() {
    let f = fixture();
    std::fs::write(&f.document, b"").unwrap();
    let res = respond(&f.served, &get("/aws", Some(TOKEN))).await;
    assert_eq!(res.status(), StatusCode::SERVICE_UNAVAILABLE);
}

#[test]
fn the_command_line_names_the_port_the_token_file_and_each_file() {
    let args = |s: &str| s.split(' ').map(String::from).collect::<Vec<_>>();
    let served = Served::from_args(args(
        "--port 29090 --token-file /t --serve aws=/a/credentials.json --serve gcp=/g",
    ))
    .unwrap();
    assert_eq!(served.port, 29090);
    assert_eq!(served.token_file, PathBuf::from("/t"));
    assert_eq!(served.files.len(), 2);

    for bad in [
        "--token-file /t",
        "--port 29090",
        "--port 0 --token-file /t",
        "--port 29090 --token-file /t --serve aws",
        "--port 29090 --token-file /t --serve aws=",
        "--port 29090 --token-file /t --serve .healthz=/x",
        "--port 29090 --token-file /t --serve ../x=/x",
        "--port 29090 --token-file /t --serve a/b=/x",
        "--port 29090 --token-file /t --serve aws=/a --serve aws=/b",
        "--port 29090 --token-file /t --verbose",
        "--port",
    ] {
        assert!(Served::from_args(args(bad)).is_err(), "{bad}");
    }
}

#[test]
fn tokens_compare_whole() {
    assert!(same_token(b"abc", b"abc"));
    assert!(!same_token(b"abd", b"abc"));
    assert!(!same_token(b"ab", b"abc"));
    assert!(!same_token(b"", b""));
}

/// The server under `limits` on a free loopback port, until the test ends.
async fn listening(served: Served, limits: Limits) -> std::net::SocketAddr {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(serve(
        listener,
        std::sync::Arc::new(served),
        limits,
        std::future::pending(),
    ));
    addr
}

/// Everything the server sends on `stream` until it closes it, or `None`
/// when it is still open after `within`.
async fn until_closed(
    stream: &mut tokio::net::TcpStream,
    within: std::time::Duration,
) -> Option<Vec<u8>> {
    use tokio::io::AsyncReadExt;
    let mut got = Vec::new();
    match tokio::time::timeout(within, stream.read_to_end(&mut got)).await {
        Ok(_) => Some(got),
        Err(_) => None,
    }
}

async fn ask(addr: std::net::SocketAddr, request: &[u8]) -> Vec<u8> {
    use tokio::io::AsyncWriteExt;
    let mut stream = tokio::net::TcpStream::connect(addr).await.unwrap();
    stream.write_all(request).await.unwrap();
    until_closed(&mut stream, std::time::Duration::from_secs(5))
        .await
        .expect("the server closes the connection after one answer")
}

const HEALTH: &[u8] = b"GET /.healthz HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n";

/// Kills: a service container in the Pod holding every connection the
/// server can take, so the Step's SDK finds port 29090 dead.
#[tokio::test]
async fn idle_connections_are_capped_and_closed_when_their_head_is_late() {
    use std::time::Duration;
    let f = fixture();
    let addr = listening(
        f.served.clone(),
        Limits {
            max_connections: 2,
            header_read_timeout: Duration::from_millis(300),
            connection_deadline: Duration::from_secs(30),
        },
    )
    .await;
    let mut idle = Vec::new();
    for _ in 0..2 {
        idle.push(tokio::net::TcpStream::connect(addr).await.unwrap());
    }
    // Let the server accept both before the third arrives.
    tokio::time::sleep(Duration::from_millis(50)).await;
    let mut third = tokio::net::TcpStream::connect(addr).await.unwrap();
    let refused = until_closed(&mut third, Duration::from_millis(250)).await;
    assert_eq!(
        refused,
        Some(Vec::new()),
        "one past the cap is closed at once"
    );

    for stream in &mut idle {
        let closed = until_closed(stream, Duration::from_secs(2)).await;
        assert!(
            closed.is_some(),
            "a connection that sends no head is closed"
        );
    }
    let answer = ask(addr, HEALTH).await;
    assert!(
        answer.starts_with(b"HTTP/1.1 200"),
        "{}",
        String::from_utf8_lossy(&answer)
    );
}

/// Kills: keep-alive, which lets one caller hold a connection across
/// requests, and an unbounded request head.
#[tokio::test]
async fn one_request_per_connection_and_a_small_head() {
    let f = fixture();
    let addr = listening(f.served.clone(), Limits::default()).await;
    let two = [HEALTH, HEALTH].concat();
    let answer = ask(addr, &two).await;
    let text = String::from_utf8_lossy(&answer);
    assert_eq!(text.matches("HTTP/1.1 ").count(), 1, "{text}");

    let big = format!(
        "GET /aws HTTP/1.1\r\nHost: 127.0.0.1\r\nX-Pad: {}\r\n\r\n",
        "a".repeat(MAX_BUF_SIZE * 2)
    );
    let answer = ask(addr, big.as_bytes()).await;
    let text = String::from_utf8_lossy(&answer);
    assert!(
        !text.starts_with("HTTP/1.1 2") && !text.starts_with("HTTP/1.1 401"),
        "{text}"
    );
}
