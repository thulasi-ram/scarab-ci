//! `scarab run --file`: the value of a `type: file` input.
//!
//! `--file notes=./notes.md` uploads the local file
//! (`POST /v1/repos/{org}/{repo}/uploads`) and dispatches `{"upload": id}`;
//! `--file notes=run:<id>` dispatches `{"from_run": id, "param": "notes"}`,
//! which reuses that Run's file for the same input. A value that does not
//! start with `run:` is a path, so a local file named `run:x` is `./run:x`.
//!
//! Every check that can fail on the client runs before the first upload and
//! the dispatch: a file input given through `--param`, a `--file` naming an
//! input that is not a file, a local file that cannot be read or is larger
//! than the input takes. Only the interface read (`GET …/interface`) comes
//! first, because the CLI learns which inputs are files from it.
//!
//! The bytes are read once into memory (at most 10 MiB): the sha256 the CLI
//! checks the server's answer against is of the same buffer it sends.

use std::io::Read;
use std::path::PathBuf;
use std::time::Duration;

use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use crate::security;

/// Where a `--file` input's file comes from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FileSource {
    /// A local file, uploaded before the dispatch.
    Path(PathBuf),
    /// The file a Run already holds for the same input (`run:<id>`).
    Run(String),
}

/// Parse `--file <name>=<path>` or `--file <name>=run:<run id>`. Only the
/// first `=` splits, so a path may contain `=`.
pub fn parse_file_arg(s: &str) -> Result<(String, FileSource), String> {
    let Some((name, value)) = s.split_once('=') else {
        return Err(format!(
            "expected `name=path` or `name=run:<run id>`, got `{s}`"
        ));
    };
    if name.is_empty() {
        return Err(format!("empty input name in `{s}`"));
    }
    if value.is_empty() {
        return Err(format!("`{name}`: give a path or `run:<run id>`"));
    }
    let source = match value.strip_prefix("run:") {
        Some("") => {
            return Err(format!(
                "`{name}`: `run:` needs a Run id; for a file named `run:`, write `./run:`"
            ))
        }
        Some(id) => FileSource::Run(id.to_string()),
        None => FileSource::Path(PathBuf::from(value)),
    };
    Ok((name.to_string(), source))
}

/// A byte count as a file input's `max_size` is written: whole MiB or KiB
/// when it is one, bytes otherwise (`5 MiB`, `512 KiB`, `1000 B`).
pub fn byte_size_text(bytes: u64) -> String {
    const KIB: u64 = 1024;
    const MIB: u64 = 1024 * KIB;
    if bytes >= MIB && bytes.is_multiple_of(MIB) {
        format!("{} MiB", bytes / MIB)
    } else if bytes >= KIB && bytes.is_multiple_of(KIB) {
        format!("{} KiB", bytes / KIB)
    } else {
        format!("{bytes} B")
    }
}

/// Minimal percent-encoding for a query-string **value** — enough for a git ref
/// (which may contain `/`, and rarely reserved chars). Unreserved chars and `/`
/// pass through; everything else is `%XX`-encoded so the ref survives transit.
pub fn encode_query(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' | b'/' => {
                out.push(b as char);
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

/// The most tries of one upload or file dispatch the server asks to wait for.
const MAX_ATTEMPTS: u32 = 5;
/// The most time spent waiting between those tries, in all.
const MAX_WAIT: Duration = Duration::from_secs(30);

/// How long to wait before trying again, when the server answered `status`
/// with `retry_after` (the `Retry-After` header, in seconds) to try number
/// `attempt` (from 1), after `waited` in all so far. Only a 429 or a 503 that
/// asks for a wait is tried again: the server says so when it is busy with
/// other files (an upload slot), not when the person holds too many
/// Uploads. The wait is clamped to 1..=10 s; `None` once `MAX_ATTEMPTS`
/// tries were made or the wait would pass `MAX_WAIT`.
pub fn retry_wait(
    status: u16,
    retry_after: Option<&str>,
    attempt: u32,
    waited: Duration,
) -> Option<Duration> {
    if status != 429 && status != 503 {
        return None;
    }
    let secs: u64 = retry_after?.trim().parse().ok()?;
    let wait = Duration::from_secs(secs.clamp(1, 10));
    if attempt >= MAX_ATTEMPTS || waited + wait > MAX_WAIT {
        return None;
    }
    Some(wait)
}

/// Send the request `build` makes, again while the server answers with a
/// wait ([`retry_wait`]), printing one line to stderr per wait. `build` is
/// called once per try, over the same bytes. The last answer is returned
/// as it came.
pub async fn send_retrying(
    build: impl Fn() -> reqwest::RequestBuilder,
) -> reqwest::Result<reqwest::Response> {
    let mut waited = Duration::ZERO;
    let mut attempt = 1;
    loop {
        let resp = build().send().await?;
        let header = resp
            .headers()
            .get(reqwest::header::RETRY_AFTER)
            .and_then(|v| v.to_str().ok());
        let Some(wait) = retry_wait(resp.status().as_u16(), header, attempt, waited) else {
            return Ok(resp);
        };
        eprintln!(
            "server busy with another file; retrying in {}s",
            wait.as_secs()
        );
        tokio::time::sleep(wait).await;
        waited += wait;
        attempt += 1;
    }
}

/// One `--file` input, checked and ready to send.
#[derive(Debug)]
pub struct Ready {
    name: String,
    source: ReadySource,
}

#[derive(Debug)]
enum ReadySource {
    Local(LocalFile),
    Run(String),
}

/// A local file read into memory, with the sha256 of those bytes.
#[derive(Debug)]
struct LocalFile {
    filename: String,
    bytes: Vec<u8>,
    sha256: String,
    max_size: u64,
}

/// The declared input `name` of the interface answer `iface`.
pub(crate) fn input<'a>(iface: &'a Value, name: &str) -> Option<&'a Value> {
    iface["inputs"]
        .as_array()?
        .iter()
        .find(|p| p["name"].as_str() == Some(name))
}

pub(crate) fn type_of(p: &Value) -> &str {
    p["type"].as_str().unwrap_or("string")
}

/// Whether the input is secret. A server of 0.35 describes one by its type.
pub(crate) fn is_secret(p: &Value) -> bool {
    p["secret"] == true || type_of(p) == "secret"
}

/// Check `--param` and `--file` against the interface answer `iface`, and
/// read every local file. Nothing has been sent when this fails; the error
/// is the line to print after `error: `.
pub fn prepare(
    iface: &Value,
    params: &[(String, String)],
    files: &[(String, FileSource)],
) -> Result<Vec<Ready>, String> {
    for (name, _) in params {
        if input(iface, name).is_some_and(|p| type_of(p) == "file" && !is_secret(p)) {
            return Err(format!(
                "`{name}` is a file input; give it with `--file {name}=<path>` or \
                 `--file {name}=run:<run id>`"
            ));
        }
    }
    let mut ready: Vec<Ready> = Vec::with_capacity(files.len());
    for (name, source) in files {
        let Some(p) = input(iface, name) else {
            return Err(format!("the pipeline has no input `{name}`"));
        };
        if is_secret(p) {
            return Err(format!(
                "`{name}` is a secret input; give it with `--secret {name}`"
            ));
        }
        if type_of(p) != "file" {
            return Err(format!(
                "`{name}` is a `{}` input; give it with `--param {name}=<value>`",
                type_of(p)
            ));
        }
        if ready.iter().any(|r| &r.name == name) {
            return Err(format!("`--file {name}` is given more than once"));
        }
        // The server's answer never raises the fixed ceiling: a server that
        // names a larger `max_size` does not make the CLI read a larger file
        // into memory (flow audit 0.24.0 L5).
        let max_size = p["max_size"]
            .as_u64()
            .map_or(scarab_pipeline::FILE_PARAM_MAX_BYTES, |m| {
                m.min(scarab_pipeline::FILE_PARAM_MAX_BYTES)
            });
        let source = match source {
            FileSource::Run(id) => ReadySource::Run(id.clone()),
            FileSource::Path(path) => ReadySource::Local(read_local(name, path, max_size)?),
        };
        ready.push(Ready {
            name: name.clone(),
            source,
        });
    }
    Ok(ready)
}

/// Read `path` for the input `name`: only a regular file, refused when it is
/// larger than `max_size` before reading it, and never read past one byte
/// more than `max_size` (a file that grew in between).
fn read_local(name: &str, path: &std::path::Path, max_size: u64) -> Result<LocalFile, String> {
    let shown = path.display();
    let cannot = |e: std::io::Error| format!("`{name}`: cannot read `{shown}`: {e}");
    let too_large = |size: u64| {
        format!(
            "`{name}`: `{shown}` is {}, more than the {} this input takes",
            byte_size_text(size),
            byte_size_text(max_size)
        )
    };
    let meta = std::fs::metadata(path).map_err(cannot)?;
    if !meta.is_file() {
        return Err(format!("`{name}`: `{shown}` is not a regular file"));
    }
    if meta.len() > max_size {
        return Err(too_large(meta.len()));
    }
    let mut bytes = Vec::new();
    std::fs::File::open(path)
        .and_then(|f| f.take(max_size.saturating_add(1)).read_to_end(&mut bytes))
        .map_err(cannot)?;
    if bytes.len() as u64 > max_size {
        return Err(too_large(bytes.len() as u64));
    }
    let filename = path
        .file_name()
        .map(|f| f.to_string_lossy().into_owned())
        .unwrap_or_else(|| name.to_string());
    let sha256 = format!("{:x}", Sha256::digest(&bytes));
    Ok(LocalFile {
        filename,
        bytes,
        sha256,
        max_size,
    })
}

/// Whether a 403 body is `operation_not_granted`: a token limited to a list
/// of operations that lacks the route's.
fn not_granted(body: &str) -> bool {
    serde_json::from_str::<Value>(body).is_ok_and(|v| v["code"] == "operation_not_granted")
}

/// The repository a `scarab run` talks to.
pub struct Repo<'a> {
    client: &'a reqwest::Client,
    base: &'a str,
    org: &'a str,
    repo: &'a str,
    token: &'a Option<String>,
}

impl<'a> Repo<'a> {
    pub fn new(
        client: &'a reqwest::Client,
        base: &'a str,
        org: &'a str,
        repo: &'a str,
        token: &'a Option<String>,
    ) -> Self {
        Repo {
            client,
            base,
            org,
            repo,
            token,
        }
    }

    fn authed(&self, req: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
        match self.token {
            Some(t) => req.bearer_auth(t),
            None => req,
        }
    }

    /// `GET …/pipelines/{pipeline}/interface?ref=<at>`: the pipeline's
    /// typed inputs and the commit they were read at. A failure is printed
    /// as `what` and answers the exit code.
    pub async fn interface(&self, pipeline: &str, at: &str, what: &str) -> Result<Value, i32> {
        // Not tolerated, a refusal is always an error: never `Ok(None)`.
        self.read_interface(pipeline, at, what, false)
            .await?
            .ok_or(1)
    }

    /// [`Repo::interface`], answering `Ok(None)` (and printing nothing) when
    /// the token may not read it (403 `operation_not_granted`): a token
    /// limited to `repo.dispatch` still dispatches text parameters, and the
    /// server refuses a file input given as text.
    pub async fn interface_if_granted(
        &self,
        pipeline: &str,
        at: &str,
        what: &str,
    ) -> Result<Option<Value>, i32> {
        self.read_interface(pipeline, at, what, true).await
    }

    async fn read_interface(
        &self,
        pipeline: &str,
        at: &str,
        what: &str,
        tolerate_not_granted: bool,
    ) -> Result<Option<Value>, i32> {
        // One path segment: a `.scarab/` path's `/` is encoded.
        let url = format!(
            "{}/v1/repos/{}/{}/pipelines/{}/interface?ref={}",
            self.base,
            self.org,
            self.repo,
            scarab_pipeline::url_path_segment(pipeline),
            encode_query(at),
        );
        let resp = match self.authed(self.client.get(&url)).send().await {
            Ok(r) => r,
            Err(e) => {
                eprintln!("error: request to {url} failed: {e}");
                return Err(1);
            }
        };
        let status = resp.status();
        let text = resp.text().await.unwrap_or_default();
        if tolerate_not_granted && status.as_u16() == 403 && not_granted(&text) {
            return Ok(None);
        }
        if !status.is_success() {
            security::print_failure(what, self.base, status.as_u16(), &text);
            return Err(1);
        }
        serde_json::from_str(&text).map(Some).map_err(|e| {
            eprintln!("error: could not parse interface response: {e}");
            1
        })
    }

    /// Upload each local file and answer every input's dispatch value:
    /// `{"upload": id}` or `{"from_run": id, "param": name}`. Each upload
    /// prints one line to stderr; stdout stays the Run id.
    pub async fn send(&self, ready: Vec<Ready>) -> Result<Vec<(String, Value)>, i32> {
        let mut values = Vec::with_capacity(ready.len());
        for r in ready {
            let value = match r.source {
                ReadySource::Run(id) => json!({ "from_run": id, "param": r.name }),
                ReadySource::Local(file) => {
                    let id = self.upload(&r.name, file).await?;
                    json!({ "upload": id })
                }
            };
            values.push((r.name, value));
        }
        Ok(values)
    }

    /// `POST …/uploads` with the bytes of `file`; the Upload's id once the
    /// server's size and sha256 match what was sent.
    async fn upload(&self, name: &str, file: LocalFile) -> Result<String, i32> {
        let url = format!(
            "{}/v1/repos/{}/{}/uploads?filename={}&max_size={}",
            self.base,
            self.org,
            self.repo,
            encode_query(&file.filename),
            file.max_size,
        );
        let sent = file.bytes.len() as u64;
        // Each try sends the bytes read once, which `file.sha256` is of.
        let resp = match send_retrying(|| {
            self.authed(
                self.client
                    .post(&url)
                    .header("content-type", "application/octet-stream")
                    .body(file.bytes.clone()),
            )
        })
        .await
        {
            Ok(r) => r,
            Err(e) => {
                eprintln!("error: `{name}`: upload to {url} failed: {e}");
                return Err(1);
            }
        };
        let status = resp.status();
        let text = resp.text().await.unwrap_or_default();
        if !status.is_success() {
            security::print_failure(
                &format!("upload of `{name}`"),
                self.base,
                status.as_u16(),
                &text,
            );
            return Err(1);
        }
        let answer: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
        let (Some(id), Some(size), Some(sha256)) = (
            answer["id"].as_str(),
            answer["size"].as_u64(),
            answer["sha256"].as_str(),
        ) else {
            eprintln!(
                "error: `{name}`: the upload answer has no id, size or sha256: {}",
                security::sanitize(text.trim())
            );
            return Err(1);
        };
        if size != sent || !sha256.eq_ignore_ascii_case(&file.sha256) {
            eprintln!(
                "error: `{name}`: the server stored {size} bytes with sha256 {}, not the {sent} \
                 bytes with sha256 {} that were sent",
                security::sanitize(sha256),
                file.sha256
            );
            return Err(1);
        }
        let filename = answer["filename"].as_str().unwrap_or(&file.filename);
        eprintln!(
            "uploaded {name}: {}, {}, sha256 {}",
            security::sanitize(filename),
            byte_size_text(size),
            file.sha256
        );
        Ok(id.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_file_arg_cases() {
        let ok = |s: &str| parse_file_arg(s).unwrap();
        assert_eq!(
            ok("notes=run:abc"),
            ("notes".into(), FileSource::Run("abc".into()))
        );
        // `./` makes any value a path, `run:` included.
        assert_eq!(
            ok("notes=./run:x"),
            ("notes".into(), FileSource::Path("./run:x".into()))
        );
        assert_eq!(
            ok("notes=./notes.md"),
            ("notes".into(), FileSource::Path("./notes.md".into()))
        );
        // Only the first `=` splits.
        assert_eq!(
            ok("notes=a=b.md"),
            ("notes".into(), FileSource::Path("a=b.md".into()))
        );
        assert_eq!(
            parse_file_arg("notes=run:").unwrap_err(),
            "`notes`: `run:` needs a Run id; for a file named `run:`, write `./run:`"
        );
        assert_eq!(
            parse_file_arg("=x").unwrap_err(),
            "empty input name in `=x`"
        );
        assert_eq!(
            parse_file_arg("notes=").unwrap_err(),
            "`notes`: give a path or `run:<run id>`"
        );
        assert_eq!(
            parse_file_arg("notes").unwrap_err(),
            "expected `name=path` or `name=run:<run id>`, got `notes`"
        );
    }

    fn iface() -> Value {
        json!({
            "sha": "1234567890abcdef1234567890abcdef12345678",
            "inputs": [
                {"name": "notes", "type": "file", "path": "notes/release.md", "max_size": 4},
                {"name": "version", "type": "string"}
            ]
        })
    }

    #[test]
    fn prepare_refuses_a_file_through_param_and_text_through_file() {
        let err = prepare(&iface(), &[("notes".into(), "x".into())], &[]).unwrap_err();
        assert_eq!(
            err,
            "`notes` is a file input; give it with `--file notes=<path>` or \
             `--file notes=run:<run id>`"
        );
        let run = |name: &str| (name.to_string(), FileSource::Run("r1".into()));
        assert_eq!(
            prepare(&iface(), &[], &[run("version")]).unwrap_err(),
            "`version` is a `string` input; give it with `--param version=<value>`"
        );
        assert_eq!(
            prepare(&iface(), &[], &[run("nope")]).unwrap_err(),
            "the pipeline has no input `nope`"
        );
        // A text `--param` and a `run:` file pass, and nothing is read.
        let ready = prepare(&iface(), &[("version".into(), "1".into())], &[run("notes")]).unwrap();
        assert_eq!(ready.len(), 1);
    }

    #[test]
    fn a_busy_server_is_tried_again_after_the_wait_it_asks_for() {
        let none = Duration::ZERO;
        // The header's seconds, on a 429 or a 503.
        assert_eq!(
            retry_wait(429, Some("2"), 1, none),
            Some(Duration::from_secs(2))
        );
        assert_eq!(
            retry_wait(503, Some(" 3 "), 1, none),
            Some(Duration::from_secs(3))
        );
        // No header, or one that is not a number of seconds (an HTTP date):
        // not tried again, the answer is reported as it came.
        assert_eq!(retry_wait(429, None, 1, none), None);
        assert_eq!(retry_wait(429, Some("soon"), 1, none), None);
        assert_eq!(
            retry_wait(429, Some("Wed, 21 Oct 2026 07:28:00 GMT"), 1, none),
            None
        );
        // Another status is never tried again.
        assert_eq!(retry_wait(413, Some("2"), 1, none), None);
        assert_eq!(retry_wait(500, Some("2"), 1, none), None);
        // Clamped to 1..=10 s.
        assert_eq!(
            retry_wait(429, Some("0"), 1, none),
            Some(Duration::from_secs(1))
        );
        assert_eq!(
            retry_wait(429, Some("120"), 1, none),
            Some(Duration::from_secs(10))
        );
        // At most five tries, and about 30 s of waiting in all.
        assert_eq!(
            retry_wait(429, Some("1"), 4, none),
            Some(Duration::from_secs(1))
        );
        assert_eq!(retry_wait(429, Some("1"), 5, none), None);
        assert_eq!(
            retry_wait(429, Some("10"), 2, Duration::from_secs(25)),
            None
        );
        assert_eq!(
            retry_wait(429, Some("5"), 2, Duration::from_secs(25)),
            Some(Duration::from_secs(5))
        );
    }

    #[test]
    fn byte_size_text_names_whole_units() {
        assert_eq!(byte_size_text(5 * 1024 * 1024), "5 MiB");
        assert_eq!(byte_size_text(512 * 1024), "512 KiB");
        assert_eq!(byte_size_text(1000), "1000 B");
    }
}
