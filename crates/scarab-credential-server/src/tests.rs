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
