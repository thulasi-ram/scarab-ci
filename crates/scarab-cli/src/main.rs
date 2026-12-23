//! # scarab-cli — the `scarab` developer CLI.
//!
//! `scarab run` is a working manual/API dispatch (ADR-0043 slice 3): it eats the
//! **same** dispatch API the UI does (invariant #5, one validator) — it sends
//! each `--param k=v` as a raw string and lets the server's
//! `resolve_params`/`coerce` do the typing, so there is no second, client-side
//! validator to drift. `--file n=path` uploads a file input's file first, and
//! `--file n=run:<id>` reuses a Run's file (`files`). `lint` and `validate` are offline compile/semantic
//! checks over a pipeline file; `validate --server` also dry-runs the
//! `run.create` Policies through the policy test API (ADR-0075 §2); `logs` replays + tails a run's logs over SSE;
//! `rerun` reruns a step and its dependents, `retry` tries a failed step
//! again — all wired, not stubs.
//! `security setup|status` enroll and inspect passkeys (ADR-0073 §10);
//! `identity export` prints the cloud identity trust material (ADR-0090);
//! `config export` prints an org's settings as YAML; `api` calls any endpoint. Every command reports a `403 step_up_required` as the
//! one-time browser link its human confirms the operation at.

mod config_export;
mod files;
mod identity;
mod security;
mod sse;
mod validate;

use clap::{Args, Parser, Subcommand};

#[derive(Debug, Parser)]
#[command(name = "scarab", about = "Scarab durable CI — developer CLI")]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Trigger a pipeline run (manual/API dispatch, ADR-0043).
    Run(RunArgs),
    /// Lint a pipeline file (compile-time lints, e.g. a missing checkout).
    Lint(FileArgs),
    /// Validate a pipeline file: compile + semantic checks offline, with the
    /// libraries it invokes read from the repository. With `--server`, also
    /// dry-run the `run.create` Policies for a trigger (ADR-0075 §2).
    Validate(validate::ValidateArgs),
    /// Stream a run's logs (replay + live tail via SSE).
    Logs(LogsArgs),
    /// Rerun a step (and its dependents) of a run.
    Rerun(RerunArgs),
    /// Retry a failed step of a run: a new attempt of the step.
    Retry(RerunArgs),
    /// Passkeys and step-up confirmation (ADR-0073).
    #[command(subcommand)]
    Security(security::SecurityCommand),
    /// Cloud identities (ADR-0090): `export` prints what a cloud is given
    /// to trust this install's credentials.
    #[command(subcommand)]
    Identity(identity::IdentityCommand),
    /// An org's settings: `export` prints them as YAML, to keep and compare.
    #[command(subcommand)]
    Config(config_export::ConfigCommand),
    /// Call any API endpoint (`scarab api /v1/me`), printing the answer.
    ///
    /// A crown-jewel operation answers with a one-time link its human
    /// confirms it at in a browser (ADR-0073 §6).
    Api(ApiArgs),
}

/// `scarab api <path> [-X method] [-d json|@file|@-]`.
#[derive(Debug, Args)]
struct ApiArgs {
    /// The API path, e.g. `/v1/me` (query string included).
    path: String,
    /// The HTTP method. Default `GET`, or `POST` when `--data` is given.
    #[arg(long, short = 'X')]
    method: Option<String>,
    /// A JSON request body; `@file` reads it from a file, `@-` from stdin.
    #[arg(long, short = 'd')]
    data: Option<String>,
    #[command(flatten)]
    conn: security::Conn,
}

/// A local pipeline file (offline — no server needed).
#[derive(Debug, Args)]
struct FileArgs {
    /// Path to the pipeline YAML (e.g. `.scarab/ci.yaml`).
    file: String,
}

#[derive(Debug, Args)]
struct LogsArgs {
    /// The run id.
    run: String,
    #[arg(
        long,
        env = "SCARAB_SERVER",
        hide_env_values = true,
        default_value = "http://localhost:8080"
    )]
    server: String,
    #[arg(long, env = "SCARAB_TOKEN", hide_env_values = true)]
    token: Option<String>,
}

/// `scarab rerun|retry <run> <step>`.
#[derive(Debug, Args)]
struct RerunArgs {
    /// The run id.
    run: String,
    /// The step: rerun runs its descendants again too (ADR-0027); retry
    /// tries the failed step again.
    step: String,
    #[arg(
        long,
        env = "SCARAB_SERVER",
        hide_env_values = true,
        default_value = "http://localhost:8080"
    )]
    server: String,
    #[arg(long, env = "SCARAB_TOKEN", hide_env_values = true)]
    token: Option<String>,
}

/// `scarab run <org>/<repo> <pipeline> [--ref] [--sha] [--param k=v]... [--file n=path]... [--reason] [--api] [--describe]`.
#[derive(Debug, Args)]
struct RunArgs {
    /// The repository, `org/repo` (e.g. `acme/web`).
    repo: String,
    /// The pipeline to dispatch: a bare name (`deploy`), a file name
    /// (`deploy.yml`) or a `.scarab/` path. Must declare the matching
    /// `on: manual`/`on: api`.
    pipeline: String,
    /// The ref to dispatch at (branch/tag/sha). The server resolves it to a
    /// concrete commit and pins the run to it. Default `HEAD`.
    #[arg(long, default_value = "HEAD")]
    r#ref: String,
    /// The commit `--ref` must still point at, 40 hex characters: the server
    /// refuses the dispatch (409) when the ref has moved since.
    #[arg(long)]
    sha: Option<String>,
    /// Why this Run is started, shown as its title. An Environment may
    /// require one.
    #[arg(long)]
    reason: Option<String>,
    /// A launch parameter, `key=value`. Repeatable. Values are sent **as raw
    /// strings** — the server coerces + validates them against the pipeline's
    /// declared interface (no client-side typing, so the validator lives in one
    /// place). A value may itself contain `=` (only the first `=` splits).
    #[arg(long = "param", value_name = "KEY=VALUE", value_parser = parse_param)]
    param: Vec<(String, String)>,
    /// A file input, `name=path` or `name=run:<run id>`. Repeatable. A path
    /// is uploaded before the dispatch; `run:<id>` reuses that Run's file for
    /// the same input. A value that does not start with `run:` is a path, so
    /// a file named `run:x` is `./run:x`.
    #[arg(long = "file", value_name = "NAME=PATH|NAME=run:ID", value_parser = files::parse_file_arg)]
    file: Vec<(String, files::FileSource)>,
    /// Dispatch the `api` trigger instead of `manual`.
    #[arg(long)]
    api: bool,
    /// Print the pipeline's typed parameter schema (calls the interface describe
    /// endpoint) instead of dispatching.
    #[arg(long)]
    describe: bool,
    /// Base URL of the Scarab server.
    #[arg(
        long,
        env = "SCARAB_SERVER",
        hide_env_values = true,
        default_value = "http://localhost:8080"
    )]
    server: String,
    /// Bearer token for authentication: an issued API token (`scarab_pat_…`),
    /// minted at `POST /v1/orgs/{org}/tokens`. A browser session id also works.
    /// When unset, no `Authorization` header is sent (a dev server with no
    /// session store treats callers as Owner).
    #[arg(long, env = "SCARAB_TOKEN", hide_env_values = true)]
    token: Option<String>,
}

/// Split a `--param key=value` on the **first** `=`. A value may contain further
/// `=` (e.g. a base64 or query string); only the first separates key from value.
fn parse_param(s: &str) -> Result<(String, String), String> {
    match s.split_once('=') {
        Some(("", _)) => Err(format!("empty parameter name in `{s}`")),
        Some((k, v)) => Ok((k.to_string(), v.to_string())),
        None => Err(format!("expected `key=value`, got `{s}`")),
    }
}

/// Split `org/repo` into its two parts.
fn parse_repo(repo: &str) -> Result<(&str, &str), String> {
    match repo.split_once('/') {
        Some((org, name)) if !org.is_empty() && !name.is_empty() && !name.contains('/') => {
            Ok((org, name))
        }
        _ => Err(format!("expected `org/repo`, got `{repo}`")),
    }
}

/// Build the dispatch request body (ADR-0043). Params are carried as raw JSON
/// **strings**; the server's `coerce`/`validate` turns them into the declared
/// types — the CLI never types them itself (invariant #5). `files` are the
/// file inputs' values (`{upload}` or `{from_run, param}`). `sha` is
/// `--sha`, else `checked_sha`, the commit whose interface the CLI read;
/// a non-blank `reason` is sent when given.
fn build_dispatch_body(
    args: &RunArgs,
    files: Vec<(String, serde_json::Value)>,
    checked_sha: Option<&str>,
) -> serde_json::Value {
    let params: serde_json::Map<String, serde_json::Value> = args
        .param
        .iter()
        .map(|(k, v)| (k.clone(), serde_json::Value::String(v.clone())))
        .chain(files)
        .collect();
    let mut body = serde_json::json!({
        "ref": args.r#ref,
        "pipeline": args.pipeline,
        "params": params,
        "kind": if args.api { "api" } else { "manual" },
    });
    if let Some(sha) = args.sha.as_deref().or(checked_sha) {
        body["sha"] = serde_json::json!(sha.trim());
    }
    if let Some(reason) = args
        .reason
        .as_deref()
        .map(str::trim)
        .filter(|r| !r.is_empty())
    {
        body["reason"] = serde_json::json!(reason);
    }
    body
}

#[tokio::main]
async fn main() {
    let cli = Cli::parse();
    let code = match cli.command {
        Command::Run(args) => run(args).await,
        Command::Lint(args) => lint(&args),
        Command::Validate(args) => validate::run(args).await,
        Command::Logs(args) => logs(args).await,
        Command::Rerun(args) => step_action(args, StepAction::Rerun).await,
        Command::Retry(args) => step_action(args, StepAction::Retry).await,
        Command::Security(cmd) => security::run(cmd).await,
        Command::Identity(cmd) => identity::run(cmd).await,
        Command::Config(cmd) => config_export::run(cmd).await,
        Command::Api(args) => api(args).await,
    };
    std::process::exit(code);
}

/// Compile a pipeline file offline (the same compiler the server runs —
/// invariant #5, one validator), with the libraries it invokes read from
/// the repository. Errors print one diagnostic per line.
fn compile_file(path: &str) -> Result<scarab_pipeline::PipelineIr, i32> {
    let sources = validate::read_sources(path)?;
    validate::compile(&sources).map_err(|()| 1)
}

/// `scarab lint <file>`: the compile-time lints (e.g. a push/PR pipeline with
/// no checkout, ADR-0076 §9). Lint findings exit 1.
fn lint(args: &FileArgs) -> i32 {
    match compile_file(&args.file) {
        Ok(ir) => {
            let findings = scarab_pipeline::lint(&ir);
            if findings.is_empty() {
                println!("ok: no lint findings");
                0
            } else {
                for f in &findings {
                    eprintln!("lint: {f}");
                }
                1
            }
        }
        Err(code) => code,
    }
}

/// `scarab logs <run>`: replay + live-tail the run's logs (the same SSE the
/// UI streams), printing each event's payload as it arrives until the server
/// closes the stream. An `error` event goes to stderr and exits 1.
/// The client every API call goes through. It follows no redirect: a 307
/// or 308 would resend a request body, an uploaded file among them, to
/// wherever the answer points (flow audit 0.24.0 L6). A redirect is shown
/// as the status it is.
fn api_client() -> reqwest::Client {
    reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        // As `reqwest::Client::new()`, which panics where this fails.
        .expect("the HTTP client builds")
}

async fn logs(args: LogsArgs) -> i32 {
    let base = args.server.trim_end_matches('/');
    let url = format!(
        "{base}/v1/runs/{}/logs",
        scarab_pipeline::url_path_segment(&args.run)
    );
    let client = api_client();
    let resp = match with_auth(client.get(&url), &args.token).send().await {
        Ok(r) => r,
        Err(e) => {
            eprintln!("error: request to {url} failed: {e}");
            return 1;
        }
    };
    if !resp.status().is_success() {
        let status = resp.status().as_u16();
        let text = resp.text().await.unwrap_or_default();
        security::print_failure("logs", base, status, &text);
        return 1;
    }
    let mut resp = resp;
    let mut parser = sse::SseParser::default();
    loop {
        match resp.chunk().await {
            Ok(Some(chunk)) => {
                for ev in parser.feed(&chunk) {
                    match ev.event.as_deref() {
                        // A log read failed on the server: the stream ends here.
                        Some("error") => {
                            eprintln!("error: {}", ev.data);
                            return 1;
                        }
                        // Each payload is a run of log bytes; print it as is.
                        // A reader that went away (`scarab logs <run> | head`)
                        // ends the command; any other write error fails it.
                        None | Some("message") => {
                            use std::io::Write;
                            let mut out = std::io::stdout().lock();
                            let written =
                                out.write_all(ev.data.as_bytes()).and_then(|()| out.flush());
                            match written {
                                Ok(()) => {}
                                Err(e) if e.kind() == std::io::ErrorKind::BrokenPipe => return 0,
                                Err(e) => {
                                    eprintln!("error: writing the log to stdout: {e}");
                                    return 1;
                                }
                            }
                        }
                        // The server's note about the log (a restarted
                        // source, a part not stored): on stderr, so stdout
                        // holds the step output only.
                        Some("marker") => {
                            let text = serde_json::from_str::<serde_json::Value>(&ev.data)
                                .ok()
                                .and_then(|v| v["text"].as_str().map(str::to_string))
                                .unwrap_or(ev.data.clone());
                            eprintln!("[scarab] {text}");
                        }
                        Some(_) => {}
                    }
                }
            }
            Ok(None) => return 0, // run settled; server closed the stream
            Err(e) => {
                eprintln!("error: log stream: {e}");
                return 1;
            }
        }
    }
}

/// What `scarab rerun` and `scarab retry` ask of a step.
#[derive(Debug, Clone, Copy)]
enum StepAction {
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
}

/// `scarab rerun|retry <run> <step>`: `POST /v1/runs/{run}/steps/{step}/rerun`
/// or `…/retry`, with no body, as the Run page sends it.
async fn step_action(args: RerunArgs, action: StepAction) -> i32 {
    let base = args.server.trim_end_matches('/');
    let client = api_client();
    let run = scarab_pipeline::url_path_segment(&args.run);
    // The URL names the step by its key, read from the run: a Step id can
    // hold `/`, `[`, `]`, `,` or `=` (an invoked library's Steps, a matrix
    // Step), and a proxy may turn an encoded `/` back into a path separator.
    // Without a key (the run's read failed, or a server from before keys)
    // the id goes as one encoded path segment.
    let run_url = format!("{base}/v1/runs/{run}");
    let detail = match with_auth(client.get(&run_url), &args.token).send().await {
        Ok(r) if r.status().is_success() => r.json::<serde_json::Value>().await.ok(),
        _ => None,
    };
    let step = step_segment(detail.as_ref(), &args.step);
    let verb = action.as_str();
    let url = format!("{base}/v1/runs/{run}/steps/{step}/{verb}");
    let resp = match with_auth(client.post(&url), &args.token).send().await {
        Ok(r) => r,
        Err(e) => {
            eprintln!("error: request to {url} failed: {e}");
            return 1;
        }
    };
    if resp.status().is_success() {
        println!("{verb} accepted: {}/{}", args.run, args.step);
        0
    } else {
        let status = resp.status().as_u16();
        let text = resp.text().await.unwrap_or_default();
        security::print_failure(verb, base, status, &text);
        1
    }
}

/// The `{step}` path segment for the step `id` of a run: its key from the
/// run's detail (`GET /v1/runs/{id}`), or the id percent-encoded when the
/// detail is missing or names no key for it.
fn step_segment(detail: Option<&serde_json::Value>, id: &str) -> String {
    detail
        .and_then(|d| d["steps"].as_array())
        .and_then(|steps| steps.iter().find(|s| s["id"].as_str() == Some(id)))
        .and_then(|s| s["key"].as_str())
        .filter(|k| !k.is_empty())
        .map(scarab_pipeline::url_path_segment)
        .unwrap_or_else(|| scarab_pipeline::url_path_segment(id))
}

/// Attach the bearer token, when one is configured, to a request.
fn with_auth(req: reqwest::RequestBuilder, token: &Option<String>) -> reqwest::RequestBuilder {
    match token {
        Some(t) => req.bearer_auth(t),
        None => req,
    }
}

async fn run(args: RunArgs) -> i32 {
    let (org, repo) = match parse_repo(&args.repo) {
        Ok(x) => x,
        Err(e) => {
            eprintln!("error: {e}");
            return 2;
        }
    };
    let base = args.server.trim_end_matches('/');
    let client = api_client();

    let at = args.sha.as_deref().map(str::trim).unwrap_or(&args.r#ref);
    let target = files::Repo::new(&client, base, org, repo, &args.token);
    if args.describe {
        return match target.interface(&args.pipeline, at, "describe").await {
            Ok(doc) => describe(&doc, &args),
            Err(code) => code,
        };
    }

    // With parameters, read the interface first: a file input given through
    // `--param`, a `--file` that is not a file input, or a local file that
    // cannot be sent is refused before any upload or dispatch. The dispatch
    // then pins the commit whose interface was checked. A token that may not
    // read the interface (`repo.read`) and gives no `--file` dispatches as
    // before, unchecked and unpinned: the server refuses a file input given
    // as text before any Run row. With `--file` the read is required, since
    // an upload needs it too.
    let (file_values, checked_sha) = if args.param.is_empty() && args.file.is_empty() {
        (Vec::new(), None)
    } else {
        let read = if args.file.is_empty() {
            target
                .interface_if_granted(&args.pipeline, at, "interface")
                .await
        } else {
            target
                .interface(&args.pipeline, at, "interface")
                .await
                .map(Some)
        };
        match read {
            Ok(Some(iface)) => {
                let ready = match files::prepare(&iface, &args.param, &args.file) {
                    Ok(r) => r,
                    Err(e) => {
                        eprintln!("error: {e}");
                        return 2;
                    }
                };
                match target.send(ready).await {
                    Ok(values) => (values, iface["sha"].as_str().map(str::to_string)),
                    Err(code) => return code,
                }
            }
            Ok(None) => (Vec::new(), None),
            Err(code) => return code,
        }
    };

    // A dispatch with files takes the same slot an upload does; a busy
    // server's 429 or 503 then created nothing, and is tried again.
    let retry = !file_values.is_empty();
    let body = build_dispatch_body(&args, file_values, checked_sha.as_deref());
    let url = format!("{base}/v1/repos/{org}/{repo}/dispatch");
    let req = || with_auth(client.post(&url).json(&body), &args.token);
    let sent = if retry {
        files::send_retrying(req).await
    } else {
        req().send().await
    };

    let resp = match sent {
        Ok(r) => r,
        Err(e) => {
            eprintln!("error: request to {url} failed: {e}");
            return 1;
        }
    };
    let status = resp.status();
    let text = resp.text().await.unwrap_or_default();
    if status.is_success() {
        // Print the created run id (the server returns `{ id, status }`).
        match serde_json::from_str::<serde_json::Value>(&text)
            .ok()
            .and_then(|v| v["id"].as_str().map(str::to_string))
        {
            Some(id) => println!("{id}"),
            None => println!("{text}"),
        }
        0
    } else {
        // The server's structured per-parameter / fail-closed message (unknown,
        // invalid, missing param, not-dispatchable, disallowed ref).
        security::print_failure("dispatch", base, status.as_u16(), &text);
        1
    }
}

/// Print the pipeline's typed parameter schema, read from the interface
/// describe endpoint (ADR-0043 §4) — the exact schema the UI form renders.
fn describe(doc: &serde_json::Value, args: &RunArgs) -> i32 {
    println!("{} @ {}", args.pipeline, doc["sha"].as_str().unwrap_or("?"));
    println!("  manual: {}  api: {}", doc["manual"], doc["api"]);
    match doc["inputs"].as_array() {
        Some(inputs) if !inputs.is_empty() => {
            println!("parameters:");
            for p in inputs {
                let name = p["name"].as_str().unwrap_or("?");
                let ty = p["type"].as_str().unwrap_or("string");
                let required = p["required"].as_bool().unwrap_or(true);
                let flag = if required { "required" } else { "optional" };
                print!("  - {name} ({ty}, {flag})");
                if let Some(def) = p.get("default") {
                    if !def.is_null() {
                        print!(" default={def}");
                    }
                }
                if let Some(opts) = p["options"].as_array() {
                    let opts: Vec<&str> = opts.iter().filter_map(|o| o.as_str()).collect();
                    print!(" options=[{}]", opts.join(", "));
                }
                if let Some(path) = p["path"].as_str() {
                    print!(" path={path}");
                }
                if let Some(max) = p["max_size"].as_u64() {
                    print!(" max_size={}", files::byte_size_text(max));
                }
                if let Some(desc) = p["description"].as_str() {
                    print!(" — {desc}");
                }
                println!();
            }
        }
        _ => println!("parameters: (none)"),
    }
    0
}

/// `scarab api`: one raw API call. The answer's body goes to stdout (pretty
/// JSON when it is JSON); a failure is reported like every other command's.
async fn api(args: ApiArgs) -> i32 {
    let path = if args.path.starts_with('/') {
        args.path.clone()
    } else {
        format!("/{}", args.path)
    };
    let body = match args.data.as_deref() {
        None => None,
        Some(d) => match read_data(d) {
            Ok(b) => Some(b),
            Err(e) => {
                eprintln!("error: --data: {e}");
                return 2;
            }
        },
    };
    let method = match args.method.as_deref() {
        Some(m) => m.to_ascii_uppercase(),
        None if body.is_some() => "POST".into(),
        None => "GET".into(),
    };
    let method = match reqwest::Method::from_bytes(method.as_bytes()) {
        Ok(m) => m,
        Err(_) => {
            eprintln!("error: not an HTTP method: {method}");
            return 2;
        }
    };
    let api = security::Api::new(&args.conn.server, &args.conn.token);
    let url = api.url(&path);
    let mut req = with_auth(api_client().request(method.clone(), &url), &args.conn.token);
    if let Some(b) = body {
        req = req.header("content-type", "application/json").body(b);
    }
    let resp = match req.send().await {
        Ok(r) => r,
        Err(e) => {
            eprintln!("error: request to {url} failed: {e}");
            return 1;
        }
    };
    let status = resp.status().as_u16();
    let text = resp.text().await.unwrap_or_default();
    if !(200..300).contains(&status) {
        security::print_failure(&format!("{method} {path}"), api.base(), status, &text);
        return 1;
    }
    match serde_json::from_str::<serde_json::Value>(&text) {
        Ok(v) => println!("{}", serde_json::to_string_pretty(&v).unwrap_or(text)),
        Err(_) if text.is_empty() => {}
        Err(_) => println!("{text}"),
    }
    0
}

/// `--data`: literal JSON, `@file`, or `@-` (stdin).
fn read_data(d: &str) -> Result<String, String> {
    match d.strip_prefix('@') {
        Some("-") => {
            let mut s = String::new();
            std::io::Read::read_to_string(&mut std::io::stdin(), &mut s)
                .map_err(|e| format!("stdin: {e}"))?;
            Ok(s)
        }
        Some(path) => std::fs::read_to_string(path).map_err(|e| format!("{path}: {e}")),
        None => Ok(d.to_string()),
    }
}

#[cfg(test)]
mod tests {
    /// `--help` prints an env-backed arg as `[env: NAME=value]` unless its
    /// value is hidden, and `SCARAB_TOKEN` is a credential. Every env-backed
    /// arg on every subcommand hides its value.
    #[test]
    fn help_never_prints_env_values() {
        fn walk(cmd: &clap::Command, path: &str, leaks: &mut Vec<String>) {
            for arg in cmd.get_arguments() {
                if arg.get_env().is_some() && !arg.is_hide_env_values_set() {
                    leaks.push(format!("{path} --{}", arg.get_id()));
                }
            }
            for sub in cmd.get_subcommands() {
                walk(sub, &format!("{path} {}", sub.get_name()), leaks);
            }
        }
        let mut leaks = Vec::new();
        walk(
            &<super::Cli as clap::CommandFactory>::command(),
            "scarab",
            &mut leaks,
        );
        assert!(leaks.is_empty(), "env values shown in --help: {leaks:?}");
    }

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
        assert_eq!(
            super::step_segment(Some(&detail), "amd64/image"),
            "q4mmz2c7eh5a"
        );
        // No key for the step, or no detail: the id, encoded.
        assert_eq!(
            super::step_segment(Some(&detail), "test[os=linux]"),
            "test%5Bos%3Dlinux%5D"
        );
        assert_eq!(super::step_segment(None, "amd64/image"), "amd64%2Fimage");
    }

    use super::*;

    #[test]
    fn parse_param_splits_on_first_equals() {
        assert_eq!(
            parse_param("region=us-east-1").unwrap(),
            ("region".into(), "us-east-1".into())
        );
    }

    #[test]
    fn parse_param_value_may_contain_equals() {
        // Only the FIRST `=` splits — a value with `=` (base64, query string) is
        // preserved verbatim so the server sees exactly what was typed.
        assert_eq!(
            parse_param("data=a=b=c").unwrap(),
            ("data".into(), "a=b=c".into())
        );
    }

    #[test]
    fn parse_param_rejects_missing_equals_and_empty_key() {
        assert!(parse_param("noequals").is_err());
        assert!(parse_param("=value").is_err());
    }

    #[test]
    fn parse_repo_splits_org_and_name() {
        assert_eq!(parse_repo("acme/web").unwrap(), ("acme", "web"));
        assert!(parse_repo("noslash").is_err());
        assert!(parse_repo("a/b/c").is_err());
        assert!(parse_repo("/web").is_err());
    }

    /// The `run` arguments `argv` (after `scarab`) parse to.
    fn run_args(argv: &[&str]) -> RunArgs {
        let cli = <Cli as clap::Parser>::try_parse_from(
            std::iter::once("scarab").chain(argv.iter().copied()),
        )
        .expect("the arguments parse");
        match cli.command {
            Command::Run(args) => args,
            other => panic!("not `run`: {other:?}"),
        }
    }

    #[test]
    fn build_dispatch_body_sends_string_params_and_kind() {
        let body = build_dispatch_body(
            &run_args(&[
                "run",
                "acme/web",
                "deploy",
                "--ref",
                "refs/heads/main",
                "--param",
                "region=eu-west-1",
                "--param",
                "replicas=5",
            ]),
            Vec::new(),
            None,
        );
        assert_eq!(body["ref"], "refs/heads/main");
        assert_eq!(body["pipeline"], "deploy");
        assert_eq!(body["kind"], "manual");
        // Raw strings — no client-side coercion (the server types them).
        assert_eq!(body["params"]["region"], serde_json::json!("eu-west-1"));
        assert_eq!(body["params"]["replicas"], serde_json::json!("5"));
        assert!(
            body["params"]["replicas"].is_string(),
            "params stay strings client-side"
        );
        assert!(
            body.get("sha").is_none() && body.get("reason").is_none(),
            "{body}"
        );
    }

    /// The bodies the CLI sends are in the dispatch fixture the server suite
    /// posts (`dispatch_contract.rs`, flow audit 0.14.0 L6, L8): `--api`,
    /// `--sha` and `--reason` included.
    #[test]
    fn the_cli_sends_the_fixtures_dispatch_bodies() {
        const CONTRACT: &str = include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../ui/scarab-web-ui/src/fixtures/dispatch-requests.json"
        ));
        let contract: serde_json::Value = serde_json::from_str(CONTRACT).unwrap();
        let cases = contract["cli"]
            .as_array()
            .expect("the fixture has CLI cases");
        assert!(!cases.is_empty());
        for case in cases {
            let argv: Vec<&str> = case["argv"]
                .as_array()
                .unwrap()
                .iter()
                .map(|a| a.as_str().unwrap())
                .collect();
            assert_eq!(
                build_dispatch_body(&run_args(&argv), Vec::new(), None),
                case["body"],
                "{}",
                case["name"]
            );
        }
    }

    /// A file input's value is the upload id or the Run to reuse it from,
    /// under the input's own name; the commit whose interface was checked is
    /// pinned unless `--sha` names one.
    #[test]
    fn build_dispatch_body_sends_file_values_and_pins_the_checked_commit() {
        const CHECKED: &str = "1234567890abcdef1234567890abcdef12345678";
        let args = run_args(&[
            "run",
            "acme/web",
            "release",
            "--param",
            "version=1.2",
            "--file",
            "notes=./notes.md",
            "--file",
            "data=run:r-41",
        ]);
        assert_eq!(
            args.file,
            vec![
                ("notes".into(), files::FileSource::Path("./notes.md".into())),
                ("data".into(), files::FileSource::Run("r-41".into())),
            ]
        );
        let values = vec![
            ("notes".to_string(), serde_json::json!({"upload": "u-1"})),
            (
                "data".to_string(),
                serde_json::json!({"from_run": "r-41", "param": "data"}),
            ),
        ];
        let body = build_dispatch_body(&args, values.clone(), Some(CHECKED));
        assert_eq!(
            body["params"],
            serde_json::json!({
                "version": "1.2",
                "notes": {"upload": "u-1"},
                "data": {"from_run": "r-41", "param": "data"},
            })
        );
        assert_eq!(body["sha"], CHECKED);
        // A given `--sha` is kept.
        let given = "abcdefabcdefabcdefabcdefabcdefabcdefabcd";
        let pinned = run_args(&["run", "acme/web", "release", "--sha", given]);
        assert_eq!(
            build_dispatch_body(&pinned, values, Some(CHECKED))["sha"],
            given
        );
    }

    #[test]
    fn retry_is_a_command() {
        let cli =
            <Cli as clap::Parser>::try_parse_from(["scarab", "retry", "r1", "build"]).unwrap();
        assert!(matches!(cli.command, Command::Retry(ref a) if a.run == "r1" && a.step == "build"));
    }
}
