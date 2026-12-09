//! The credential server (ADR-0090): serves files over HTTP on `127.0.0.1`
//! to a caller presenting a token.
//!
//! The k8s executor runs it as the first native sidecar of a Step Pod whose
//! cloud identity is read through it, and names on its command line
//! ([`Served::from_args`]) the port, the file holding the token, and one
//! file per name. `GET /<name>` with the token as the `Authorization`
//! header returns that file's bytes as JSON. The file is read again on
//! every request: the kubelet replaces it when Scarab refreshes the
//! credential. A container credential provider of a cloud SDK speaks this
//! (the AWS SDKs' `AWS_CONTAINER_CREDENTIALS_FULL_URI` with
//! `AWS_CONTAINER_AUTHORIZATION_TOKEN_FILE` is one); the server does not
//! know which.
//!
//! The answers, in the order they are decided ([`respond`]):
//!
//! - [`HEALTH_PATH`]: `200` to a `GET` without a token, for the Pod's
//!   startup probe.
//! - a missing or wrong token: `401`. The token is compared in constant
//!   time, and read from its file on every request too.
//! - a path that is not exactly `/` and a served name (no query, no more
//!   segments, no encoding): `404`.
//! - a method other than `GET`: `405`.
//! - a served file that cannot be read, or is empty (Scarab empties the
//!   file of an identity it stopped renewing): `503`.
//!
//! Nothing it logs names the token or a file's contents. [`serve`] bounds
//! what callers can make it hold (see [`Limits`]).

mod serve;

pub use serve::{serve, Limits, MAX_BUF_SIZE};

use std::collections::BTreeMap;
use std::path::PathBuf;

use http_body_util::Full;
use hyper::body::Bytes;
use hyper::header::{HeaderValue, AUTHORIZATION, CACHE_CONTROL, CONTENT_TYPE};
use hyper::{Method, Request, Response, StatusCode};

/// The path the startup probe asks. It starts with `.`, which a served name
/// may not ([`is_served_name`]), so no name can take it.
pub const HEALTH_PATH: &str = "/.healthz";

/// What the server serves, from its command line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Served {
    /// The port it listens on, on `127.0.0.1` only.
    pub port: u16,
    /// The file the token a caller presents is in.
    pub token_file: PathBuf,
    /// The file each name serves.
    pub files: BTreeMap<String, PathBuf>,
}

impl Served {
    /// Parse `--port <port> --token-file <path> --serve <name>=<path>...`
    /// (each `--serve` once per name). Every flag is required; a name must
    /// be [`is_served_name`] and appear once.
    pub fn from_args(args: impl IntoIterator<Item = String>) -> Result<Self, String> {
        let mut port = None;
        let mut token_file = None;
        let mut files = BTreeMap::new();
        let mut args = args.into_iter();
        while let Some(flag) = args.next() {
            let mut value = || args.next().ok_or_else(|| format!("{flag} needs a value"));
            match flag.as_str() {
                "--port" => {
                    let v = value()?;
                    port = Some(
                        v.parse::<u16>()
                            .ok()
                            .filter(|p| *p != 0)
                            .ok_or_else(|| format!("--port {v} is not a port"))?,
                    );
                }
                "--token-file" => token_file = Some(PathBuf::from(value()?)),
                "--serve" => {
                    let v = value()?;
                    let (name, path) = v
                        .split_once('=')
                        .filter(|(_, path)| !path.is_empty())
                        .ok_or_else(|| format!("--serve {v} is not <name>=<path>"))?;
                    if !is_served_name(name) {
                        return Err(format!(
                            "--serve: `{name}` is not a name (letters, digits, `.`, `_` and `-`, \
                             not starting with `.`)"
                        ));
                    }
                    if files
                        .insert(name.to_string(), PathBuf::from(path))
                        .is_some()
                    {
                        return Err(format!("--serve: `{name}` is given twice"));
                    }
                }
                other => return Err(format!("unknown argument `{other}`")),
            }
        }
        Ok(Self {
            port: port.ok_or("--port is required")?,
            token_file: token_file.ok_or("--token-file is required")?,
            files,
        })
    }
}

/// Whether `name` may be served at `/<name>`: one path segment of ASCII
/// letters, digits, `.`, `_` and `-`, not starting with `.` (so never `.`,
/// `..` or [`HEALTH_PATH`]), at most 253 bytes.
pub fn is_served_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 253
        && !name.starts_with('.')
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

/// Whether `given` is `want`, comparing every byte whatever the first
/// difference. A token of another length differs at once: the token's
/// length is not a secret. An empty `want` (an empty or missing token file)
/// matches nothing.
pub fn same_token(given: &[u8], want: &[u8]) -> bool {
    if want.is_empty() || given.len() != want.len() {
        return false;
    }
    let diff = given
        .iter()
        .zip(want)
        .fold(0u8, |acc, (a, b)| acc | (a ^ b));
    std::hint::black_box(diff) == 0
}

/// The answer to `req`. See the module docs for the order of the checks.
pub async fn respond<B>(served: &Served, req: &Request<B>) -> Response<Full<Bytes>> {
    let uri = req.uri();
    if uri.path() == HEALTH_PATH && uri.query().is_none() {
        return if req.method() == Method::GET {
            plain(StatusCode::OK, "ok\n")
        } else {
            plain(StatusCode::METHOD_NOT_ALLOWED, "only GET\n")
        };
    }
    if !authorized(served, req.headers().get(AUTHORIZATION)).await {
        return plain(StatusCode::UNAUTHORIZED, "a valid token is required\n");
    }
    let file = uri
        .path()
        .strip_prefix('/')
        .filter(|_| uri.query().is_none())
        .and_then(|name| served.files.get(name));
    let Some(file) = file else {
        return plain(StatusCode::NOT_FOUND, "not served here\n");
    };
    if req.method() != Method::GET {
        return plain(StatusCode::METHOD_NOT_ALLOWED, "only GET\n");
    }
    match tokio::fs::read(file).await {
        Ok(bytes) if !bytes.is_empty() => {
            let mut res = Response::new(Full::new(Bytes::from(bytes)));
            let headers = res.headers_mut();
            headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
            headers.insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
            res
        }
        Ok(_) | Err(_) => plain(
            StatusCode::SERVICE_UNAVAILABLE,
            "the credential is not available\n",
        ),
    }
}

/// Whether `header` holds the token in [`Served::token_file`], read now.
/// Trailing whitespace in the file (a newline an editor added) is not part
/// of the token.
async fn authorized(served: &Served, header: Option<&HeaderValue>) -> bool {
    let Some(given) = header else {
        return false;
    };
    let Ok(file) = tokio::fs::read(&served.token_file).await else {
        return false;
    };
    let end = file
        .iter()
        .rposition(|b| !b.is_ascii_whitespace())
        .map_or(0, |i| i + 1);
    same_token(given.as_bytes(), &file[..end])
}

fn plain(status: StatusCode, body: &'static str) -> Response<Full<Bytes>> {
    let mut res = Response::new(Full::new(Bytes::from_static(body.as_bytes())));
    *res.status_mut() = status;
    res.headers_mut().insert(
        CONTENT_TYPE,
        HeaderValue::from_static("text/plain; charset=utf-8"),
    );
    res
}

#[cfg(test)]
mod tests;
