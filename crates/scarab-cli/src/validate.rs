//! `scarab validate <file> [--server URL --org O --project P]`.
//!
//! Offline, it compiles the Pipeline file with the same compiler the server
//! runs, after reading every `file:` library it invokes (transitively) from
//! the repository on disk, so a Pipeline with `invoke:` compiles without a
//! server. A `lib:` library is installed on the server: offline it is
//! reported as unresolved and the rest is checked. With `--server`, the
//! server compiles it against `--org`'s installed libraries, and the step
//! count printed is the server's.
//!
//! With `--server`, it also asks the server's policy test API
//! (`POST /v1/orgs/{org}/policy-test`, ADR-0075 §2 and §9) what the
//! `run.create` Policies would decide for a Run of this Pipeline in
//! `--project`, for the given trigger (by default a push to the current
//! branch). Nothing is enforced or recorded. A Run that Run creation would
//! refuse before its Policies (a yanked library version, a forge credential,
//! the build sandbox) is a deny with that reason. A rule that reads the trigger,
//! the Principal or the time is labelled with the trigger it was decided
//! for. Each plugin gate's chosen connection is printed as the server
//! resolved it; a name the slot does not hold is a deny that lists the
//! names it has.
//!
//! Offline, each plugin gate's chosen connection in each slot is printed as
//! the Pipeline names it: a name, `default` for a slot it names none for,
//! or an input Run creation decides (ADR 0097).
//!
//! `--server` has no default and no environment variable: a `SCARAB_SERVER`
//! in the environment never turns an offline check into a network call.
//!
//! For a Pipeline that names an Environment, it also says which `manual`
//! gates would be Environment approval gates and where the Environment
//! would add one (ADR-0078). Both depend on the Environment having
//! approvers, a server setting it does not read, and the output says so.
//!
//! Exit codes: 0 compiles (and, with `--server`, the Policies allow); 1 a
//! compile error offline, a deny, or a failed request; 2 a usage error, a
//! file that cannot be read, or (with `--server`) a compile error.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use clap::Args;
use serde_json::{json, Value};

/// The trigger kinds `--event` takes.
const EVENTS: [&str; 5] = ["push", "pull_request", "tag", "manual", "api"];

#[derive(Debug, Args)]
pub struct ValidateArgs {
    /// Path to the pipeline YAML (e.g. `.scarab/ci.yaml`). Libraries it
    /// invokes are read from the repository it is in.
    pub file: String,
    /// Also evaluate the org's and Project's `run.create` Policies on this
    /// server, without enforcing or recording (a dry run). Needs `--org`
    /// and `--project`. Not read from `SCARAB_SERVER`.
    #[arg(long)]
    pub server: Option<String>,
    /// An API token (`scarab_pat_…`) or a session id, sent as `Bearer`.
    #[arg(long, env = "SCARAB_TOKEN", hide_env_values = true)]
    pub token: Option<String>,
    /// The Org whose Policies are evaluated (with `--server`).
    #[arg(long, requires = "server")]
    pub org: Option<String>,
    /// The Project the Run would be created in (with `--server`).
    #[arg(long, requires = "server")]
    pub project: Option<String>,
    /// The trigger to evaluate for (with `--server`).
    #[arg(long, default_value = "push", value_parser = EVENTS)]
    pub event: String,
    /// The trigger's symbolic ref as admission sees it (with `--server`).
    /// Default: the current branch, as `refs/heads/<branch>`, for `push`,
    /// `manual` and `api`. `tag` needs it (`refs/tags/<tag>`);
    /// `pull_request` needs it (`refs/pull/<n>/head`) or `--pr`.
    #[arg(long, requires = "server", conflicts_with = "pr")]
    pub r#ref: Option<String>,
    /// The pull request number, for `--event pull_request`: the ref is
    /// `refs/pull/<n>/head`.
    #[arg(long, requires = "server")]
    pub pr: Option<u64>,
    /// The trigger's commit (with `--server`). Default: `git rev-parse HEAD`.
    #[arg(long, requires = "server")]
    pub sha: Option<String>,
    /// The forge account that caused the event (with `--server`). Default:
    /// you, for `manual` and `api`; none for the others.
    #[arg(long, requires = "server")]
    pub actor: Option<String>,
    /// A pull request from a fork (with `--event pull_request`).
    #[arg(long, requires = "server")]
    pub fork: bool,
    /// The dispatch reason (with `--event manual` or `api`).
    #[arg(long, requires = "server")]
    pub reason: Option<String>,
}

/// A Pipeline file read from disk with the libraries it invokes.
pub struct Sources {
    pub yaml: String,
    /// Repository path → source, every library invoked, transitively.
    pub libs: BTreeMap<String, String>,
    /// The repository the file is in (git toplevel, else the current
    /// directory).
    pub root: PathBuf,
}

/// `git -C dir <args>`, trimmed; `None` when git fails or prints nothing.
fn git(dir: &Path, args: &[&str]) -> Option<String> {
    let out = std::process::Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .stderr(std::process::Stdio::null())
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let s = String::from_utf8(out.stdout).ok()?.trim().to_string();
    (!s.is_empty()).then_some(s)
}

/// The directory the Pipeline file is in (`.` for a bare file name).
fn file_dir(file: &str) -> PathBuf {
    match Path::new(file).parent() {
        Some(p) if !p.as_os_str().is_empty() => p.to_path_buf(),
        _ => PathBuf::from("."),
    }
}

/// The repository root: the git toplevel of the file's directory, else the
/// current directory.
fn repo_root(file: &str) -> PathBuf {
    git(&file_dir(file), &["rev-parse", "--show-toplevel"])
        .map(PathBuf::from)
        .or_else(|| std::env::current_dir().ok())
        .unwrap_or_else(|| PathBuf::from("."))
}

/// Read `file` and every library it invokes, transitively, from the
/// repository root (the keys the compiler looks libraries up by are
/// repository paths). A library that is not on disk is an error naming it;
/// so is one that is not UTF-8. Exit code 2 on any failure, printed.
pub fn read_sources(file: &str) -> Result<Sources, i32> {
    let yaml = std::fs::read_to_string(file).map_err(|e| {
        eprintln!("error: cannot read {file}: {e}");
        2
    })?;
    let root = repo_root(file);
    let mut libs = BTreeMap::new();
    let mut seen = BTreeSet::new();
    // (library, the file that invokes it)
    let mut work: Vec<(String, String)> = scarab_pipeline::invoke_refs(&yaml)
        .into_iter()
        .map(|l| (l, file.to_string()))
        .collect();
    while let Some((lib, by)) = work.pop() {
        if !seen.insert(lib.clone()) {
            continue;
        }
        let on_disk = root.join(&lib);
        let src = std::fs::read_to_string(&on_disk).map_err(|e| {
            eprintln!(
                "error: {by} invokes `{lib}`, which cannot be read at {}: {e}",
                on_disk.display()
            );
            2
        })?;
        work.extend(
            scarab_pipeline::invoke_refs(&src)
                .into_iter()
                .map(|l| (l, lib.clone())),
        );
        libs.insert(lib, src);
    }
    Ok(Sources { yaml, libs, root })
}

/// Compile `sources`. Errors print one diagnostic per line.
///
/// A `lib:` target is a library installed in an org on the server, which an
/// offline check cannot see (ADR-0076 §4). Each one is reported as
/// unresolved and stood in for, so the rest of the Pipeline is still
/// checked; with `--server`, the server compiles it against the org's
/// installed libraries.
pub fn compile(sources: &Sources) -> Result<scarab_pipeline::PipelineIr, ()> {
    compile_reporting(sources, true)
}

/// [`compile`], printing the unresolved `lib:` and `plugin:` targets only
/// when `offline`: with `--server`, the server compiles them and the output
/// says what it found ([`print_compiled`]).
fn compile_reporting(sources: &Sources, offline: bool) -> Result<scarab_pipeline::PipelineIr, ()> {
    let (installed, plugin_gates) = stubs(sources);
    if offline {
        print_unresolved(&installed, &plugin_gates);
    }
    let libraries = scarab_pipeline::Libraries {
        files: sources.libs.clone(),
        installed,
        plugin_gates,
        unusable_plugins: Default::default(),
    };
    match scarab_pipeline::compile_with_libraries(&sources.yaml, &libraries) {
        Ok(ir) => Ok(ir),
        Err(scarab_pipeline::PipelineError::Validation(diags)) => {
            for d in diags {
                eprintln!("error: {d}");
            }
            Err(())
        }
        Err(e) => {
            eprintln!("error: {e}");
            Err(())
        }
    }
}

/// The stand-ins for the `lib:` targets and `plugin:` gates the sources
/// name, which only the server can resolve.
fn stubs(
    sources: &Sources,
) -> (
    BTreeMap<String, scarab_pipeline::InstalledLibrary>,
    BTreeMap<String, scarab_pipeline::PluginGateDef>,
) {
    let all =
        || std::iter::once(sources.yaml.as_str()).chain(sources.libs.values().map(String::as_str));
    (
        scarab_pipeline::unresolved_library_stubs(all(), &BTreeMap::new()),
        scarab_pipeline::unresolved_plugin_gate_stubs(all()),
    )
}

/// Say which `lib:` targets and `plugin:` gates an offline check stood in
/// for.
fn print_unresolved<L, G>(libraries: &BTreeMap<String, L>, plugin_gates: &BTreeMap<String, G>) {
    for name in libraries.keys() {
        println!(
            "unresolved: `lib:{name}` is installed on the server, not on disk; its Steps were \
             not checked (use --server to check them)"
        );
    }
    for name in plugin_gates.keys() {
        println!(
            "unresolved: `plugin:{name}` is a gate of a plugin installed on the server; its \
             inputs and output types were not checked (use --server to check them)"
        );
    }
}

/// With `--server`: the step count of the Run the server compiled, with
/// every `lib:` target resolved against `org`'s installed libraries. A
/// server that does not say what it compiled gets the offline answer.
fn print_compiled(answer: &Value, ir: &scarab_pipeline::PipelineIr, sources: &Sources, org: &str) {
    let s = crate::security::sanitize;
    let compiled = &answer["pipeline"];
    let Some(steps) = compiled["steps"].as_u64() else {
        let (installed, plugin_gates) = stubs(sources);
        print_unresolved(&installed, &plugin_gates);
        println!("ok: {} step(s), ir v{}", ir.steps.len(), ir.ir_version);
        return;
    };
    let version = compiled["ir_version"]
        .as_u64()
        .unwrap_or(u64::from(ir.ir_version));
    let libraries: Vec<String> = compiled["libraries"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(|l| format!("`lib:{}`", s(l)))
        .collect();
    if libraries.is_empty() {
        println!("ok: {steps} step(s), ir v{version}, compiled by the server");
    } else {
        println!(
            "ok: {steps} step(s), ir v{version}, compiled by the server with {} as installed \
             in org `{}`",
            libraries.join(", "),
            s(org)
        );
    }
}

/// The file's path relative to the repository root, `/`-separated (what
/// the server names the Pipeline by when it declares no name). A file
/// outside the root is sent as given.
fn repo_path(file: &str, root: &Path) -> String {
    let rel = std::fs::canonicalize(file).ok().and_then(|f| {
        let root = std::fs::canonicalize(root).ok()?;
        f.strip_prefix(&root).ok().map(Path::to_path_buf)
    });
    match rel {
        Some(r) => r
            .components()
            .map(|c| c.as_os_str().to_string_lossy().into_owned())
            .collect::<Vec<_>>()
            .join("/"),
        None => file.strip_prefix("./").unwrap_or(file).to_string(),
    }
}

/// Warnings that do not fail the check: a Step command that reads a secret
/// as `$NAME` when the secret is a file only (ADR-0014).
fn print_warnings(ir: &scarab_pipeline::PipelineIr) {
    for w in scarab_pipeline::secret_env_warnings(ir) {
        println!("warning: {w}");
    }
}

pub async fn run(args: ValidateArgs) -> i32 {
    let Some(server) = args.server.clone() else {
        // Offline: compile only.
        let sources = match read_sources(&args.file) {
            Ok(s) => s,
            Err(code) => return code,
        };
        return match compile(&sources) {
            Ok(ir) => {
                println!("ok: {} step(s), ir v{}", ir.steps.len(), ir.ir_version);
                let refused = print_approval_gates(&ir, false);
                print_skip_conditions(&ir);
                print_gate_connections(&ir);
                print_warnings(&ir);
                i32::from(refused)
            }
            Err(()) => 1,
        };
    };
    let (Some(org), Some(project)) = (args.org.clone(), args.project.clone()) else {
        eprintln!(
            "error: --server needs --org and --project: the Org whose Policies are evaluated \
             and the Project the Run would be created in"
        );
        return 2;
    };
    let sources = match read_sources(&args.file) {
        Ok(s) => s,
        Err(code) => return code,
    };
    // Compiled here too, so a file that does not compile fails before the
    // request; the server compiles the `lib:` targets this cannot see.
    let ir = match compile_reporting(&sources, false) {
        Ok(ir) => ir,
        Err(()) => return 2,
    };

    let dir = file_dir(&args.file);
    if args.pr.is_some() && args.event != "pull_request" {
        eprintln!("error: --pr is for --event pull_request");
        return 2;
    }
    if args.fork && args.event != "pull_request" {
        eprintln!("error: --fork is for --event pull_request");
        return 2;
    }
    if args.reason.is_some() && !matches!(args.event.as_str(), "manual" | "api") {
        eprintln!("error: --reason is for --event manual or api");
        return 2;
    }
    let git_ref = match args.r#ref.clone() {
        Some(r) => r,
        None if args.event == "tag" => {
            eprintln!("error: --event tag needs --ref (e.g. refs/tags/v1.0.0)");
            return 2;
        }
        // A pull request's Run is admitted on refs/pull/<n>/head, never on
        // its branch: deciding for refs/heads/<branch> would answer for a
        // ref no pull request Run has.
        None if args.event == "pull_request" => match args.pr {
            Some(n) => format!("refs/pull/{n}/head"),
            None => {
                eprintln!(
                    "error: --event pull_request needs --pr <number> (or --ref \
                     refs/pull/<n>/head)"
                );
                return 2;
            }
        },
        None => match git(&dir, &["symbolic-ref", "-q", "HEAD"]) {
            Some(r) => r,
            None => {
                eprintln!("error: --ref is required: the current directory is not on a git branch");
                return 2;
            }
        },
    };
    let sha = args
        .sha
        .clone()
        .or_else(|| git(&dir, &["rev-parse", "HEAD"]));

    let mut trigger = json!({ "kind": args.event, "ref": git_ref });
    if let Some(sha) = sha {
        trigger["sha"] = json!(sha);
    }
    if let Some(actor) = &args.actor {
        trigger["actor"] = json!(actor);
    }
    if args.fork {
        trigger["fork"] = json!(true);
    }
    if let Some(reason) = &args.reason {
        trigger["reason"] = json!(reason);
    }
    let body = json!({
        "pipeline": {
            "yaml": sources.yaml,
            "path": repo_path(&args.file, &sources.root),
            "libs": sources.libs,
            "project": project,
            "trigger": trigger,
        }
    });
    // The gates and warnings come from the local compile, so they print
    // before the request: an unreachable server or a refused token still
    // leaves the author with them.
    let refused = print_approval_gates(&ir, true);
    print_skip_conditions(&ir);
    print_warnings(&ir);
    let api = crate::security::Api::new(&server, &args.token);
    let path = format!("/v1/orgs/{org}/policy-test");
    let answer = match api.post_json(&path, &body).await {
        Ok(v) => v,
        Err(code) => return code,
    };
    print_compiled(&answer, &ir, &sources, &org);
    print_resolved_connections(&answer, &ir);
    let code = print_answer(&answer, &args.event, &git_ref);
    if refused {
        code.max(1)
    } else {
        code
    }
}

/// Say, for a Pipeline that names an Environment, which `manual` gates would
/// be Environment approval gates and where the Environment would add one
/// (ADR-0078 §1-2). Both depend on the Environment having approvers, which
/// is server state this check does not read. An Environment approval gate
/// with a `gate.approve_when` refuses every Run whatever the rules say
/// (ADR-0091 §2): that prints as an error, and the result is `true`.
///
/// Whether a cloud identity is usable before approval (ADR 0107) is server
/// state too. Where it could change an answer, both are printed. A refusal
/// that holds unless an identity is usable before approval is an error too,
/// but not when the server is asked next (`asks_server`): it knows.
fn print_approval_gates(ir: &scarab_pipeline::PipelineIr, asks_server: bool) -> bool {
    const IF_USABLE: &str =
        "if the cloud identities these steps ask for are usable before approval";
    let s = crate::security::sanitize;
    let Some(raw_env) = &ir.environment else {
        return false;
    };
    let env = s(raw_env);
    let gated = ApprovalGates::of(ir, raw_env);
    let mut listed = ir.clone();
    for step in &mut listed.steps {
        step.identities_before_approval = step.identity_names();
    }
    let before_approval = ApprovalGates::of(&listed, raw_env);
    let mut refused = false;
    for (gate, why) in &gated.refusals {
        let either_way = before_approval.refusals.iter().find(|(g, _)| g == gate);
        if let Some((_, why)) = either_way {
            println!("error: every Run is refused: {}", s(why));
            refused = true;
        } else if asks_server {
            println!(
                "note: every Run is refused, unless the cloud identities behind this gate are \
                 usable before approval, which the server decides: {}",
                s(why)
            );
        } else {
            println!(
                "error: every Run is refused, unless the cloud identities behind this gate are \
                 usable before approval (`--server` gives the exact answer): {}",
                s(why)
            );
            refused = true;
        }
    }
    gated.lines.iter().for_each(|line| println!("{line}"));
    if before_approval.lines != gated.lines {
        println!("{IF_USABLE}, instead:");
        for line in &before_approval.lines {
            if !gated.lines.contains(line) {
                println!("  {line}");
            }
        }
        if gated.adds_a_gate && !before_approval.adds_a_gate {
            println!("  the Environment adds no gate");
        }
    }
    println!(
        "note: whether `{env}` has approvers, and its missing-gate mode, are server settings \
         this check does not read"
    );
    refused
}

/// What offline validate says of a Pipeline's approval gates
/// ([`print_approval_gates`]), whatever its Environment's rules.
struct ApprovalGates {
    /// Why every Run is refused, by the gate that does it.
    refusals: Vec<(String, String)>,
    /// A line for each `manual` gate not refused, and one for the gate the
    /// Environment would add.
    lines: Vec<String>,
    /// One of `lines` is for a gate the Environment would add.
    adds_a_gate: bool,
}

impl ApprovalGates {
    fn of(ir: &scarab_pipeline::PipelineIr, raw_env: &str) -> Self {
        use scarab_policy::approval_gate as ag;
        let s = crate::security::sanitize;
        let env = s(raw_env);
        let approval: Vec<String> = ag::environment_approval_gates(ir);
        let mut lines = Vec::new();
        for gate in ir.steps.iter().filter(|g| g.gate_kind() == Some("manual")) {
            let conditioned = gate.gate.as_ref().is_some_and(|g| g.approve_when.is_some());
            if conditioned && approval.contains(&gate.id) {
                continue; // one of the refusals
            }
            lines.push(if approval.contains(&gate.id) {
                format!(
                    "gate `{}`: an Environment approval gate (a Step after it uses `{env}`'s \
                     authority); if `{env}` has approvers, they release it",
                    s(&gate.id)
                )
            } else {
                format!(
                    "gate `{}`: a plain gate (no Step after it uses `{env}`'s authority); anyone \
                     with write releases it",
                    s(&gate.id)
                )
            });
        }
        let mut with_gate = ir.clone();
        let added = ag::add_environment_approval_gate(
            &mut with_gate,
            &env,
            None,
            &scarab_pipeline::GuardedOff::none(),
        );
        let adds_a_gate = added.is_some();
        if let Some(added) = added {
            let needs = with_gate
                .steps
                .iter()
                .find(|g| g.id == added.id)
                .map(|g| {
                    g.needs
                        .0
                        .iter()
                        .map(|n| s(n))
                        .collect::<Vec<_>>()
                        .join(", ")
                })
                .unwrap_or_default();
            let fronts: Vec<String> = added.fronts.iter().map(|f| format!("`{}`", s(f))).collect();
            lines.push(format!(
                "if `{env}` has approvers, it adds gate `{}` (needs: [{needs}]) in front of {}, \
                 which use its authority with no `gate: manual` upstream; in missing-gate mode \
                 `refuse` it refuses the Run instead",
                s(&added.id),
                fronts.join(", ")
            ));
        }
        Self {
            adds_a_gate,
            refusals: scarab_policy::environment_rules::conditioned_approval_gate_refusals(
                ir, raw_env,
            ),
            lines,
        }
    }
}

/// Say which Steps have a `skip_when` (ADR 0094) and its condition: each is
/// Skipped by condition when it is reached and the condition is true, and
/// the Steps after it are Skipped. A matrix's copies of one Step print once.
fn print_skip_conditions(ir: &scarab_pipeline::PipelineIr) {
    let s = crate::security::sanitize;
    let mut seen = std::collections::BTreeSet::new();
    for step in &ir.steps {
        let Some(expr) = &step.skip_when else {
            continue;
        };
        let id = step.id.split('[').next().unwrap_or(&step.id);
        if !seen.insert(id) {
            continue;
        }
        let what = if step.is_gate() { "gate" } else { "step" };
        println!(
            "{what} `{}`: skipped when it is reached if `{}` is true; the Steps after it are \
             then skipped",
            s(id),
            s(expr)
        );
    }
}

/// The id a matrix's copies of one Step share: `live[1]` is `live`.
fn matrix_base(id: &str) -> &str {
    id.split('[').next().unwrap_or(id)
}

/// Offline: which connection each plugin gate chooses in each slot (ADR
/// 0097 §2, §9), as the Pipeline names it. The installation's slots are
/// unknown here, so the slots a gate names none for read "every slot" or
/// "any other slot". A matrix's copies of one gate print once. A gate of a
/// `lib:` library is not compiled offline and prints nothing.
fn print_gate_connections(ir: &scarab_pipeline::PipelineIr) {
    let mut seen = BTreeSet::new();
    for step in &ir.steps {
        let Some(g) = &step.plugin_gate else {
            continue;
        };
        let id = matrix_base(&step.id);
        if seen.insert(id) {
            println!("{}", offline_connection_line(id, g));
        }
    }
}

/// [`print_gate_connections`]'s line for gate `id`.
fn offline_connection_line(id: &str, g: &scarab_pipeline::PluginGateSpec) -> String {
    let s = crate::security::sanitize;
    let head = format!(
        "gate `{}`: `plugin:{}/{}` chooses",
        s(id),
        s(&g.installation),
        s(&g.gate)
    );
    if g.connections.is_empty() {
        return format!("{head} connection `default` in every slot");
    }
    let named: Vec<String> = g
        .connections
        .iter()
        .map(|(slot, choice)| match choice.input_name() {
            Some(input) => format!(
                "the connection in slot `{}` from input `{}`, decided when the Run is created",
                s(slot),
                s(&input)
            ),
            None => format!("connection `{}` in slot `{}`", s(choice.as_str()), s(slot)),
        })
        .collect();
    format!("{head} {}; `default` in any other slot", named.join(", "))
}

/// With `--server`: each plugin gate's chosen connections as the server
/// resolved them, read from the `run.create` input the answer carries
/// (`decision.input.gates[].connections`, a list of `{slot, connection}`).
/// The input names the installation only, so the gate's name comes from the
/// local compile; a gate only the server inlined (from a `lib:` library)
/// prints without it. A gate the input does not resolve (an older server,
/// an input over a cap) gets its offline line, when the local compile has
/// the gate. A Run that Run creation would refuse prints none.
fn print_resolved_connections(answer: &Value, ir: &scarab_pipeline::PipelineIr) {
    // Run creation would refuse the Run: nothing was decided, and the deny
    // that follows says why.
    if answer.get("refusal").is_some_and(|r| !r.is_null()) {
        return;
    }
    let s = crate::security::sanitize;
    let local = |id: &str| {
        ir.steps
            .iter()
            .find(|st| st.id == id)
            .and_then(|st| st.plugin_gate.as_ref())
    };
    let mut seen = BTreeSet::new();
    for gate in answer["decision"]["input"]["gates"]
        .as_array()
        .into_iter()
        .flatten()
    {
        let Some(id) = gate["id"].as_str() else {
            continue;
        };
        let Some(installation) = gate["origin"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|o| o["kind"] == "plugin")
            .and_then(|o| o["name"].as_str())
        else {
            continue;
        };
        let base = matrix_base(id);
        let line = match gate["connections"].as_array() {
            Some(list) if list.is_empty() => continue,
            Some(list) => {
                let target = match local(id) {
                    Some(g) => format!("plugin:{}/{}", s(installation), s(&g.gate)),
                    None => format!("plugin:{}", s(installation)),
                };
                let chosen: Vec<String> = list
                    .iter()
                    .map(|c| {
                        format!(
                            "connection `{}` in slot `{}`",
                            s(c["connection"].as_str().unwrap_or("?")),
                            s(c["slot"].as_str().unwrap_or("?"))
                        )
                    })
                    .collect();
                format!(
                    "gate `{}`: `{target}` chooses {}",
                    s(base),
                    chosen.join(", ")
                )
            }
            None => match local(id) {
                Some(g) => offline_connection_line(base, g),
                None => continue,
            },
        };
        if seen.insert((base.to_string(), line.clone())) {
            println!("{line}");
        }
    }
}

/// Whether a rule reading input field `f` gets an answer that depends on
/// more than the Pipeline file: the trigger, the Principal creating the Run
/// (absent for a webhook), or the time.
fn is_situational(f: &str) -> bool {
    ["trigger", "principal", "time"]
        .iter()
        .any(|v| f == *v || f.strip_prefix(v).is_some_and(|rest| rest.starts_with('.')))
}

/// Print each Policy's result, label the rules whose answer depends on the
/// trigger, the Principal or the time, and the overall outcome. 0 on allow,
/// 1 on deny.
fn print_answer(answer: &Value, event: &str, git_ref: &str) -> i32 {
    let s = crate::security::sanitize;
    let decision = &answer["decision"];
    let results = decision["results"].as_array().cloned().unwrap_or_default();
    let policies = answer["policies"].as_array().cloned().unwrap_or_default();
    if results.is_empty() {
        println!("no run.create Policy applies");
    }
    for r in &results {
        let str_of = |v: &Value| s(v.as_str().unwrap_or("?"));
        let outcome = &r["outcome"];
        println!(
            "policy {} ({}, {}): {}",
            str_of(&r["name"]),
            str_of(&r["level"]),
            str_of(&r["mode"]),
            str_of(&outcome["kind"]),
        );
        for m in outcome["messages"].as_array().into_iter().flatten() {
            println!("  - {}", str_of(m));
        }
        if let Some(m) = outcome["message"].as_str() {
            println!("  - {}", s(m));
        }
        let reads = policies
            .iter()
            .find(|p| p["policy_id"] == r["policy_id"] && p["version"] == r["version"]);
        for rule in reads
            .and_then(|p| p["rules"].as_array())
            .into_iter()
            .flatten()
        {
            let fields: Vec<&str> = rule["reads"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .filter(|f| is_situational(f))
                .collect();
            // The most specific fields: `trigger` is dropped when
            // `trigger.ref` is there too.
            let trigger_reads: Vec<String> = fields
                .iter()
                .filter(|f| {
                    !fields.iter().any(|g| {
                        g.len() > f.len() && g.starts_with(**f) && g[f.len()..].starts_with('.')
                    })
                })
                .map(|f| s(f))
                .collect();
            if !trigger_reads.is_empty() {
                let at = if trigger_reads.iter().any(|f| f == "time") {
                    ", at the server's current time"
                } else {
                    ""
                };
                println!(
                    "  rule {} reads {}: decided for {} on {}{at}",
                    rule["index"].as_u64().unwrap_or(0),
                    trigger_reads.join(", "),
                    s(event),
                    s(git_ref),
                );
            }
        }
    }
    match decision["outcome"]["kind"].as_str() {
        Some("allow") => {
            println!("outcome: allow");
            0
        }
        Some("deny") => {
            println!("outcome: deny");
            for m in decision["outcome"]["messages"]
                .as_array()
                .into_iter()
                .flatten()
            {
                println!("  - {}", s(m.as_str().unwrap_or("?")));
            }
            1
        }
        other => {
            eprintln!(
                "error: the server answered no outcome ({})",
                s(other.unwrap_or("none"))
            );
            1
        }
    }
}

#[cfg(test)]
mod tests {
    use super::is_situational;

    /// A rule over the Principal or the time is labelled like one over the
    /// trigger: its answer depends on more than the Pipeline file.
    #[test]
    fn rules_over_the_trigger_the_principal_or_the_time_are_labelled() {
        for f in ["trigger", "trigger.ref", "principal", "time"] {
            assert!(is_situational(f), "{f}");
        }
        for f in [
            "steps",
            "pipeline.deploy",
            "project.name",
            "timeline",
            "principals",
        ] {
            assert!(!is_situational(f), "{f}");
        }
    }
}
