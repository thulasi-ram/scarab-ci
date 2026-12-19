//! What the executor and the `scarab-wsfetch` binary share: the env vars the
//! executor sets on the helper containers and the fetch exit codes it maps.

/// Env override for [`DEFAULT_TRANSFER_BYTE_BUDGET`], read by `scarab-wsfetch`
/// (never by this library — ambient env reads in a lib can neither fail a
/// boot nor be reported; the control plane sets its own via
/// [`WorkspaceClient::with_transfer_byte_budget`]). The executor stamps it onto
/// the egress container, derived from the helper's memory limit, so ONE knob
/// (`workspace.helperMemoryMib`) moves both.
pub const TRANSFER_BYTE_BUDGET_ENV: &str = "SCARAB_WORKSPACE_TRANSFER_BUDGET_BYTES";

/// The step's RESOLVED timeout in seconds, stamped by the executor onto both
/// wsfetch helper containers (fetch init + egress) and read by `scarab-wsfetch`
/// to size its Depot-outage retry window (ticket e140121):
/// `clamp(timeout/10, 5s, 60s)` — proportional cost, per ADR-0066's "a Depot
/// outage delays boundary operations, never fails them".
///
/// Deliberately NOT named `SCARAB_STEP_TIMEOUT_SECS`: that name is already a
/// **server boot knob** (the operator's global DEFAULT step deadline,
/// `scarab-server` config) with a different meaning — this one is the
/// per-step resolved number (`spec.timeout` or that default), the same value
/// the executor writes into `activeDeadlineSeconds`. One meaning per env var.
///
/// Absent (image/CP skew: an old executor driving a new image) the binary
/// assumes 300s → a 30s window — patient enough to ride out a Depot rollout,
/// small next to any real deadline.
pub const STEP_TIMEOUT_ENV: &str = "SCARAB_WORKSPACE_STEP_TIMEOUT_SECS";

/// The step timeout `scarab-wsfetch` assumes when [`STEP_TIMEOUT_ENV`] is
/// absent or garbled: a 30s window.
const UNSTAMPED_STEP_TIMEOUT_SECS: u64 = 300;

/// Parse the executor-stamped step timeout ([`STEP_TIMEOUT_ENV`]). Absent or
/// garbage (image/CP skew: an OLD executor stamps nothing) → 300s, i.e. a
/// 30s window. Never an error: the timeout only sizes the window.
pub fn parse_step_timeout_secs(raw: Option<String>) -> u64 {
    raw.and_then(|v| v.trim().parse::<u64>().ok())
        .filter(|s| *s > 0)
        .unwrap_or(UNSTAMPED_STEP_TIMEOUT_SECS)
}

/// The transient-retry window for one whole leg (fetch OR drain):
/// `clamp(step_timeout / 10, 5s, 60s)`, proportional cost (ADR-0066: a Depot
/// outage delays a boundary; the delay must stay a fraction of the budget it
/// bills). One function, read by the binary that waits and by the executor
/// that reports how long it waited ([`EXIT_FETCH_DEPOT_UNAVAILABLE`]'s cause).
pub fn retry_window(step_timeout_secs: u64) -> std::time::Duration {
    std::time::Duration::from_secs((step_timeout_secs / 10).clamp(5, 60))
}

/// `scarab-wsfetch fetch` exit codes — the wire contract the executor's
/// classification maps from (ticket e140121). Defined here (not in the
/// binary) so the executor and the binary read the SAME constants: the
/// executor already links this crate, while the binary must not link the
/// executor.
///
/// | exit | meaning | executor class |
/// |---|---|---|
/// | 0 | workspace provisioned | — |
/// | 1 | transient, retry window exhausted on anything but the Depot itself
///       (local I/O such as a full or read-only disk, a torn read that stayed
///       torn, the async runtime failing to start) | `Infra { never_started:
///       true }`: uses an attempt |
/// | 2 | an input snapshot is GONE — a live Depot answered 404, meaning warm,
///       the pack index and the cold archive all miss it (`NotFound` ONLY;
///       a cold-tier outage is a 5xx → exit 1) | `MissingInputs` |
/// | 3 | the Depot refused the workspace token (401/403) — retrying with the
///       same token cannot heal; a fresh attempt mints a fresh one | `Infra
///       { never_started: true }` + auth cause |
/// | 4 | this invocation can never work: required env absent, an address
///       shape the binary cannot parse, an unknown subcommand, a permanent
///       4xx the service will answer identically forever — env/image skew,
///       operator-fixable | `Config` |
/// | 5 | fan-in **type conflict** (ticket 2e1a458): two input snapshots carry
///       the same path as incompatible kinds (a directory in one, a file or
///       symlink in the other). Refused BEFORE any write — permanent and
///       author-fixable | `Config` + the termination-log cause naming the
///       path and both roots |
/// | 6 | the Data Depot was unavailable for the whole retry window: its last
///       request got no HTTP answer (connect refused, DNS, a reset, a
///       timeout) or a 5xx/429/408 ([`crate::depot_unavailable`]) |
///       `DepotUnavailable`: launched again after a growing delay without
///       using an attempt, for a bounded time (GH 298) |
///
/// Anything ELSE (137, signals) is not this table's verdict and stays
/// `Infra { never_started: true }` in the executor's pinned default arm.
pub const EXIT_FETCH_TRANSIENT: i32 = 1;
/// See [`EXIT_FETCH_TRANSIENT`]. NotFound-only — the permanent-content exit.
pub const EXIT_FETCH_MISSING_INPUTS: i32 = 2;
/// See [`EXIT_FETCH_TRANSIENT`]. 401/403 from the Depot.
pub const EXIT_FETCH_DENIED: i32 = 3;
/// See [`EXIT_FETCH_TRANSIENT`]. Env/skew permanents (previously exit 2).
pub const EXIT_FETCH_CONFIG: i32 = 4;
/// See [`EXIT_FETCH_TRANSIENT`]. A fan-in type conflict (dir vs file/symlink
/// at one path across two input snapshots, ticket 2e1a458) — refused before a
/// byte is written. This closes a real traversal: before the refusal, root A's
/// symlink `dist → X` + root B's directory `dist` silently wrote B's files
/// THROUGH the symlink (outside the workspace when X is absolute), because
/// `create_dir_all` follows links and `safe_join` is lexical.
pub const EXIT_FETCH_INPUT_CONFLICT: i32 = 5;
/// See [`EXIT_FETCH_TRANSIENT`]. The retry window ran out on errors talking
/// to the Depot (GH 298). A code of its own, not exit 1, so that only an
/// unavailable Depot waits without using attempts: a local fault keeps exit
/// 1. A server from before this code reads 6 in its default arm, as
/// never-started infra, and a fetcher from before it never exits 6.
pub const EXIT_FETCH_DEPOT_UNAVAILABLE: i32 = 6;

/// `scarab-wsfetch drain` exit code: the Data Depot refused a write because
/// its warm tier is out of space ([`DEPOT_WARM_FULL_STATUS`], git-bug
/// 6daae1d). The other drain codes (10 transient, 11 output contract, 12
/// record POST failed) are hints the executor reads only when the Depot holds
/// no record; this one too. A distinct code, so the Attempt's failure can
/// name the full Depot instead of a lost sidecar. An executor from before it
/// reads 13 as any other transient exit.
pub const EXIT_DRAIN_DEPOT_WARM_FULL: i32 = 13;

/// The status the Data Depot answers a write with when its warm tier is out
/// of space (`ENOSPC` or `EDQUOT` on the warm volume): 507 Insufficient
/// Storage. Still a 5xx, so a client waits it out like other server weather:
/// the warm sweep may free space within a minute.
pub const DEPOT_WARM_FULL_STATUS: u16 = 507;

/// The env var marking which `SCARAB_SNAPSHOT_ROOTS` entries are **Run-level
/// roots** (ADR 0096): roots holding a Run's file inputs, not a Step's
/// output. A JSON array, `[{"index": 2, "path": "notes/release.md"}]`:
/// `index` points into `SCARAB_SNAPSHOT_ROOTS` order, `path` is the file
/// input's workspace path. JSON, so a path needs no separator ban.
///
/// The fetch reads it to drop the expected collision of a Run-level root
/// with a tracked file at exactly `(index, path)`
/// ([`crate::FanInReport::without_expected`]); the drain reads it, when
/// given [`INHERITED_PATH_FLAG`], to leave Run-level roots out of what a
/// Step inherited ([`inherited_upstream`]). For the fetch, unset or blank
/// means none. An `index` past the end of the root list is refused on both
/// sides.
pub const RUN_LEVEL_ROOTS_ENV: &str = "SCARAB_RUN_LEVEL_ROOTS";

/// The comma-separated input roots the executor stamps on the fetch init
/// container, in merge order. The drain reads it only when given
/// [`INHERITED_PATH_FLAG`].
pub const SNAPSHOT_ROOTS_ENV: &str = "SCARAB_SNAPSHOT_ROOTS";

/// `scarab-wsfetch drain` flag, repeatable: publish at this workspace path
/// what the Step inherited from its upstream snapshots (the last root with
/// the path wins), or nothing when it inherited nothing (ADR 0096 §4). With
/// it, the drain requires [`SNAPSHOT_ROOTS_ENV`] and [`RUN_LEVEL_ROOTS_ENV`]
/// to be set, and every flagged path to be the path of some mark: the flag
/// exists for a file input, and a file input arrives in a Run-level root.
/// An image from
/// before this flag exits 10 on it, so a skewed Pod fails instead of
/// publishing a file input into a Step snapshot.
pub const INHERITED_PATH_FLAG: &str = "--inherited-path";

/// One entry of [`RUN_LEVEL_ROOTS_ENV`].
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RunLevelRoot {
    /// Index into [`SNAPSHOT_ROOTS_ENV`] order.
    pub index: usize,
    /// The file input's workspace path, as [`normalise_input_path`] spells it.
    pub path: String,
}

/// Parse [`RUN_LEVEL_ROOTS_ENV`] against a root list of `root_count`
/// entries. Blank is none. Anything else must be the JSON array with every
/// path safe ([`normalise_input_path`]) and every `index` below
/// `root_count`; a malformed value is an error, never "none", so a skewed
/// producer fails closed.
pub fn parse_run_level_roots(raw: &str, root_count: usize) -> Result<Vec<RunLevelRoot>, String> {
    if raw.trim().is_empty() {
        return Ok(Vec::new());
    }
    let marks: Vec<RunLevelRoot> = serde_json::from_str(raw)
        .map_err(|e| format!("{RUN_LEVEL_ROOTS_ENV} is not a JSON list of {{index, path}}: {e}"))?;
    marks
        .into_iter()
        .map(|m| {
            if m.index >= root_count {
                return Err(format!(
                    "{RUN_LEVEL_ROOTS_ENV}: index {} is past the {root_count} input root(s)",
                    m.index
                ));
            }
            Ok(RunLevelRoot {
                path: normalise_input_path(&m.path)
                    .map_err(|e| format!("{RUN_LEVEL_ROOTS_ENV}: {e}"))?,
                index: m.index,
            })
        })
        .collect()
}

/// A file input's workspace path in the one spelling manifests use:
/// `/`-separated, no leading slash, no empty or `.` segment. A path with no
/// segment, a leading `/` or a `..` segment is refused.
pub fn normalise_input_path(raw: &str) -> Result<String, String> {
    let segments: Vec<&str> = raw
        .split('/')
        .filter(|s| !s.is_empty() && *s != ".")
        .collect();
    if raw.starts_with('/') || segments.is_empty() || segments.contains(&"..") {
        return Err(format!(
            "file input path {raw:?} must be workspace-relative with no `..` segment"
        ));
    }
    Ok(segments.join("/"))
}

/// The roots a drain given [`INHERITED_PATH_FLAG`] reads inherited content
/// from: [`SNAPSHOT_ROOTS_ENV`] in order, minus every index
/// [`RUN_LEVEL_ROOTS_ENV`] marks, since a Run-level root is the file input
/// itself, not what the Step inherited. Takes the raw env values (`None` =
/// unset).
///
/// Fails closed: `SCARAB_SNAPSHOT_ROOTS` unset is executor/image skew, and
/// treating it as "inherited nothing" would remove a tracked file from the
/// published root. An unset or malformed `SCARAB_RUN_LEVEL_ROOTS` is an error
/// too: guessing would let the file input count as inherited and publish it
/// into the Step's snapshot. So is a flagged path (`paths`, already
/// normalised) that no mark names: the executor flags a path because a
/// Run-level root holds a file input there, so a path without its mark is
/// skew, and its root would count as inherited.
pub fn inherited_upstream(
    snapshot_roots: Option<&str>,
    run_level_roots: Option<&str>,
    paths: &[String],
) -> Result<Vec<scarab_storage::TreeHash>, String> {
    let roots = snapshot_roots.ok_or_else(|| {
        format!(
            "{INHERITED_PATH_FLAG} needs {SNAPSHOT_ROOTS_ENV} on this container and it is \
             not set — probable image/CP skew; publishing nothing at the path could remove \
             a tracked file"
        )
    })?;
    let roots: Vec<&str> = roots
        .split(',')
        .map(str::trim)
        .filter(|r| !r.is_empty())
        .collect();
    let raw_marks = run_level_roots.ok_or_else(|| {
        format!(
            "{INHERITED_PATH_FLAG} needs {RUN_LEVEL_ROOTS_ENV} on this container and it is \
             not set — probable image/CP skew; without it a file input root would count as \
             inherited"
        )
    })?;
    let marks = parse_run_level_roots(raw_marks, roots.len())?;
    if let Some(path) = paths.iter().find(|p| !marks.iter().any(|m| &m.path == *p)) {
        return Err(format!(
            "{INHERITED_PATH_FLAG} {path} has no mark in {RUN_LEVEL_ROOTS_ENV} — probable \
             image/CP skew; the file input's root would count as inherited"
        ));
    }
    Ok(roots
        .into_iter()
        .enumerate()
        .filter(|(i, _)| !marks.iter().any(|m| m.index == *i))
        .map(|(_, r)| scarab_storage::TreeHash(r.to_string()))
        .collect())
}

/// Where `scarab-wsfetch` builds the Workspace (fetch) or scans it (drain).
/// Overridable only so the binary is testable.
pub const WORKSPACE_TARGET_ENV: &str = "SCARAB_WORKSPACE_TARGET";
/// The Workspace path when [`WORKSPACE_TARGET_ENV`] is unset or blank.
pub const DEFAULT_WORKSPACE_TARGET: &str = "/workspace";

/// A `scarab-wsfetch drain` invocation, parsed: its flags, and with
/// [`INHERITED_PATH_FLAG`] the roots it reads inherited content from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DrainArgs {
    /// `--workspace`, else [`WORKSPACE_TARGET_ENV`], else
    /// [`DEFAULT_WORKSPACE_TARGET`].
    pub workspace: String,
    /// `--outputs`, repeatable.
    pub outputs: Vec<String>,
    /// `--cache-dirs`, repeatable.
    pub cache_dirs: Vec<String>,
    /// [`INHERITED_PATH_FLAG`], repeatable, normalised.
    pub inherited_paths: Vec<String>,
    /// [`inherited_upstream`] over the root envs; empty without the flag.
    pub upstream: Vec<scarab_storage::TreeHash>,
}

impl DrainArgs {
    /// Parse `args` (after `drain`), reading env through `env` (`None` =
    /// unset). Every error is a skew or a broken invocation, which the binary
    /// exits 10 on: a flag without a value, an unsafe file input path, an
    /// unknown argument (this image is older than the executor driving it),
    /// and, with [`INHERITED_PATH_FLAG`], everything [`inherited_upstream`]
    /// refuses.
    pub fn parse(args: &[String], env: impl Fn(&str) -> Option<String>) -> Result<Self, String> {
        let mut parsed = DrainArgs {
            workspace: env(WORKSPACE_TARGET_ENV)
                .filter(|v| !v.is_empty())
                .unwrap_or_else(|| DEFAULT_WORKSPACE_TARGET.to_string()),
            outputs: Vec::new(),
            cache_dirs: Vec::new(),
            inherited_paths: Vec::new(),
            upstream: Vec::new(),
        };
        let mut it = args.iter();
        while let Some(arg) = it.next() {
            let flag = arg.as_str();
            if !matches!(
                flag,
                "--workspace" | "--outputs" | "--cache-dirs" | INHERITED_PATH_FLAG
            ) {
                // A flag this binary does not know means the control plane is
                // newer than this image. Transient (the CP's 5-min clock
                // bounds it), and the message names the real cause.
                return Err(format!(
                    "unrecognised argument {flag:?} — probable image/CP skew (this image is \
                     older than the executor driving it)"
                ));
            }
            let value = it
                .next()
                .ok_or_else(|| format!("{flag} needs a value"))?
                .clone();
            match flag {
                "--workspace" => parsed.workspace = value,
                "--outputs" => parsed.outputs.push(value),
                "--cache-dirs" => parsed.cache_dirs.push(value),
                _ => parsed
                    .inherited_paths
                    .push(normalise_input_path(&value).map_err(|e| format!("{flag}: {e}"))?),
            }
        }
        // Fail closed (ADR 0096 §4): with the flag, both root envs must be
        // set and every flagged path must have its Run-level mark.
        if !parsed.inherited_paths.is_empty() {
            parsed.upstream = inherited_upstream(
                env(SNAPSHOT_ROOTS_ENV).as_deref(),
                env(RUN_LEVEL_ROOTS_ENV).as_deref(),
                &parsed.inherited_paths,
            )?;
        }
        Ok(parsed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    /// An env holding exactly `pairs`.
    fn env(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
        let pairs: Vec<(String, String)> = pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        move |key| pairs.iter().find(|(k, _)| k == key).map(|(_, v)| v.clone())
    }

    /// An argument this image does not know is refused with the skew cause,
    /// whatever follows it, and so is a flag with no value.
    ///
    /// Mutation killed: the unknown-flag arm skipping or accepting a flag.
    #[test]
    fn an_unknown_flag_is_refused_as_skew() {
        let e = DrainArgs::parse(&args(&["--bogus", "x"]), env(&[])).unwrap_err();
        assert!(e.contains("probable image/CP skew"), "{e}");
        let e = DrainArgs::parse(&args(&["--outputs"]), env(&[])).unwrap_err();
        assert!(e.contains("--outputs needs a value"), "{e}");
    }

    /// `--inherited-path` without `SCARAB_SNAPSHOT_ROOTS` is refused: read as
    /// "inherited nothing", it would remove a tracked file from the publish.
    ///
    /// Mutation killed: an unset roots env read as an empty list.
    #[test]
    fn the_inherited_path_flag_without_the_roots_env_is_refused() {
        let flagged = args(&["--inherited-path", "notes/release.md"]);
        let marks = r#"[{"index": 0, "path": "notes/release.md"}]"#;
        let e = DrainArgs::parse(&flagged, env(&[(RUN_LEVEL_ROOTS_ENV, marks)])).unwrap_err();
        assert!(e.contains(SNAPSHOT_ROOTS_ENV), "{e}");
    }

    /// A valid invocation: flags in any order and repeated, the path
    /// normalised, the workspace from env when `--workspace` is absent, and
    /// the marked Run-level root left out of `upstream`.
    #[test]
    fn a_valid_drain_invocation_parses() {
        let parsed = DrainArgs::parse(
            &args(&[
                "--outputs",
                "dist",
                "--inherited-path",
                "./notes//release.md",
                "--cache-dirs",
                "node_modules",
                "--outputs",
                "bin",
            ]),
            env(&[
                (WORKSPACE_TARGET_ENV, "/w"),
                (SNAPSHOT_ROOTS_ENV, "aaaa, rrrr ,bbbb"),
                (
                    RUN_LEVEL_ROOTS_ENV,
                    r#"[{"index": 1, "path": "notes/release.md"}]"#,
                ),
            ]),
        )
        .expect("a valid invocation");
        assert_eq!(
            parsed,
            DrainArgs {
                workspace: "/w".into(),
                outputs: args(&["dist", "bin"]),
                cache_dirs: args(&["node_modules"]),
                inherited_paths: args(&["notes/release.md"]),
                upstream: vec![
                    scarab_storage::TreeHash("aaaa".into()),
                    scarab_storage::TreeHash("bbbb".into()),
                ],
            }
        );
        // Without the flag the root envs are not read at all.
        let plain = DrainArgs::parse(&args(&["--workspace", "/x"]), env(&[])).unwrap();
        assert_eq!(plain.workspace, "/x");
        assert!(plain.upstream.is_empty());
    }

    /// The executor passes `--inherited-path` and its path as one pair, so
    /// a path that starts with `-` is the flag's value, never read as a flag
    /// of its own: `-x` parses as the path, and `--outputs` after the flag is
    /// its value, not an `--outputs` flag. A bad value fails on the path
    /// rule alone, never as an unrecognised argument.
    ///
    /// Mutation killed: the parser treating a dash-led value as the next flag.
    #[test]
    fn the_value_after_inherited_path_is_its_path_even_with_a_leading_dash() {
        let parsed = DrainArgs::parse(
            &args(&["--inherited-path", "-x"]),
            env(&[
                (SNAPSHOT_ROOTS_ENV, "aaaa,rrrr"),
                (RUN_LEVEL_ROOTS_ENV, r#"[{"index": 1, "path": "-x"}]"#),
            ]),
        )
        .expect("`-x` is the flag's value");
        assert_eq!(parsed.inherited_paths, args(&["-x"]));
        assert!(parsed.outputs.is_empty());
        assert_eq!(
            parsed.upstream,
            vec![scarab_storage::TreeHash("aaaa".into())]
        );

        let parsed = DrainArgs::parse(
            &args(&["--inherited-path", "--outputs"]),
            env(&[
                (SNAPSHOT_ROOTS_ENV, "aaaa,rrrr"),
                (
                    RUN_LEVEL_ROOTS_ENV,
                    r#"[{"index": 1, "path": "--outputs"}]"#,
                ),
            ]),
        )
        .expect("`--outputs` after the flag is its value");
        assert_eq!(parsed.inherited_paths, args(&["--outputs"]));
        assert!(parsed.outputs.is_empty());

        let e = DrainArgs::parse(&args(&["--inherited-path", "-x/../y"]), env(&[])).unwrap_err();
        assert!(e.contains("no `..` segment"), "{e}");
        assert!(!e.contains("unrecognised argument"), "{e}");
    }
}
