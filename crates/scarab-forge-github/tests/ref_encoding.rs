//! The dispatch ref in the forge API URL (red team 2026-10-30).
//!
//! `latest_commit` puts the ref a launcher typed into the request path. Written
//! in raw, a `?`, `#`, `/` or space in it changes which endpoint is asked: the
//! request goes to another path, or carries query parameters the launcher
//! chose. The ref is one path segment, so it is percent-encoded. Served over
//! a real socket, because the request line on the wire is the thing checked.

use std::sync::{Arc, Mutex};

use axum::http::Uri;
use axum::Json;
use scarab_forge::{ForgePort, RepoRef};
use scarab_forge_github::GithubForge;
use serde_json::json;

const SHA: &str = "0123456789abcdef0123456789abcdef01234567";

/// A stub GitHub that answers every request with a commit and records each
/// request target (path and query) as sent.
async fn serve() -> (String, Arc<Mutex<Vec<String>>>) {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let record = seen.clone();
    let app = axum::Router::new().fallback(move |uri: Uri| {
        let record = record.clone();
        async move {
            record.lock().unwrap().push(uri.to_string());
            Json(json!({ "sha": SHA, "commit": { "message": "m" } }))
        }
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (base, seen)
}

#[tokio::test]
async fn the_ref_is_one_encoded_path_segment() {
    let (base, seen) = serve().await;
    let forge = GithubForge::new("ghp_test").with_base_url(&base);
    let repo = RepoRef {
        owner: "acme".into(),
        name: "app".into(),
    };
    for (r#ref, sent) in [
        ("main", "main"),
        ("feature/x", "feature%2Fx"),
        ("main?per_page=100#frag", "main%3Fper_page%3D100%23frag"),
        ("../../../orgs/evil", "..%2F..%2F..%2Forgs%2Fevil"),
        ("a b", "a%20b"),
        ("50%", "50%25"),
    ] {
        seen.lock().unwrap().clear();
        let commit = forge.latest_commit(&repo, r#ref).await.unwrap();
        assert_eq!(commit.sha, SHA);
        assert_eq!(
            seen.lock().unwrap().clone(),
            vec![format!("/repos/acme/app/commits/{sent}")],
            "the ref {ref:?} was not sent as one encoded path segment"
        );
    }
}

/// A file path is read as path segments, each percent-encoded, and the ref
/// as one query value (pre-release review 0.14.0 A1). Written in raw, a `?`
/// in a dispatch's `pipeline` named a second `ref=` (another branch's file
/// read while the Run recorded the requested ref), and a `#` cut the
/// commit off. A path with an empty, `.` or `..` segment names no file of
/// the repository, so nothing is asked of the forge for it.
#[tokio::test]
async fn a_file_path_is_encoded_segments_and_the_ref_one_query_value() {
    let (base, seen) = serve().await;
    let forge = GithubForge::new("ghp_test").with_base_url(&base);
    let repo = RepoRef {
        owner: "acme".into(),
        name: "app".into(),
    };
    for (path, r#ref, sent) in [
        (".scarab/ci.yaml", SHA, format!(".scarab/ci.yaml?ref={SHA}")),
        (
            ".scarab/deploy.yaml?ref=x&y=",
            SHA,
            format!(".scarab/deploy.yaml%3Fref%3Dx%26y%3D?ref={SHA}"),
        ),
        (
            ".scarab/a#b.yaml",
            SHA,
            format!(".scarab/a%23b.yaml?ref={SHA}"),
        ),
        (
            ".scarab/50%.yaml",
            SHA,
            format!(".scarab/50%25.yaml?ref={SHA}"),
        ),
        (
            ".scarab/ci.yaml",
            "refs/tags/v1&ref=evil",
            ".scarab/ci.yaml?ref=refs%2Ftags%2Fv1%26ref%3Devil".to_string(),
        ),
    ] {
        seen.lock().unwrap().clear();
        forge.read_file_at_ref(&repo, r#ref, path).await.unwrap();
        assert_eq!(
            seen.lock().unwrap().clone(),
            vec![format!("/repos/acme/app/contents/{sent}")],
            "{path:?} at {ref:?} was not sent encoded"
        );
    }
    for path in [
        "../other/contents/.scarab/ci.yaml",
        ".scarab/../../other/x.yaml",
        "./.scarab/ci.yaml",
        "/.scarab/ci.yaml",
        ".scarab//ci.yaml",
        "",
    ] {
        seen.lock().unwrap().clear();
        let err = forge.read_file_at_ref(&repo, SHA, path).await.unwrap_err();
        assert!(
            matches!(err, scarab_forge::ForgeError::NotFound(_)),
            "{path:?}: {err:?}"
        );
        assert!(
            seen.lock().unwrap().is_empty(),
            "{path:?} reached the forge"
        );
    }
}
