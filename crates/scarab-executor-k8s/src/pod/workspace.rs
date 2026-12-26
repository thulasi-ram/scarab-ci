//! The workspace containers of a step Pod (ADR-0061): the init container that
//! fetches the input snapshots and the egress helper that drains the
//! workspace back after the step exits.

use super::{env_var, WorkspaceFetch};
use crate::names::{workspace_secret_name, WORKSPACE_INIT_CONTAINER};
use crate::resources::{helper_resource_requirements, helper_transfer_budget_bytes};
use crate::workspace_token;
use k8s_openapi::api::core::v1::{
    Capabilities, Container, SeccompProfile, SecurityContext, Volume, VolumeMount,
};
use scarab_engine::{StepRun, StepSpec};

/// The in-Pod workspace root (ADR-0007/0008): steps run here; the clone step
/// and every producer write here; the snapshot covers it (incl. `.git`).
pub const WORKSPACE_MOUNT_PATH: &str = "/workspace";

/// The gid that **owns** the workspace: the control plane materializes the CAS
/// tree as its own (65532) uid/gid, so every restored `/workspace` lands owned by
/// this group and is made group-writable at feed time (see `drive_workspace`).
///
/// Membership in this group is therefore the ONLY thing that lets a step write
/// its workspace under the ADR-0039 restricted baseline (all capabilities —
/// including `DAC_OVERRIDE` — are dropped, so even a `run_as_root` uid-0 step is
/// subject to ordinary DAC). Every workspace Pod puts it in `supplementalGroups`
/// so that guarantee is explicit rather than a side effect of `fsGroup`.
pub(crate) const WORKSPACE_GID: i64 = 65532;

/// The uid Scarab's own helper containers run as (ADR-0039: non-root, always).
/// Numerically equal to [`WORKSPACE_GID`] — `docker/wsfetch` and the clone image
/// both create user 65532 with a matching primary group — but they are different
/// concepts, so they are different constants: this one is *who the fetcher is*,
/// that one is *who owns the workspace*.
const WORKSPACE_HELPER_UID: i64 = 65532;

/// The workspace `emptyDir` volume name.
pub(crate) const WORKSPACE_VOLUME: &str = "scarab-workspace";

/// Control-plane→Pod handshake dir (markers only; NEVER part of the snapshot).
pub(crate) const CTL_MOUNT_PATH: &str = "/scarab-ctl";

pub(crate) const CTL_VOLUME: &str = "scarab-ctl";

/// The marker the egress sidecar blocks on, and the one command that sets it.
/// Since ADR-0061 s3-drain the wait side is `scarab-wsfetch hold` — the
/// marker path is compiled into the HELPER binary, not spelled in a Pod
/// command — so the agreement is now cross-crate: `hold` waits on
/// `/scarab-ctl/egress-done` and these functions must keep naming exactly
/// that file (the `egress_release_touches_the_marker_the_sidecar_waits_on`
/// test pins this side's spelling).
pub(crate) fn egress_done_marker() -> String {
    format!("{CTL_MOUNT_PATH}/egress-done")
}

/// The release script: a literal, because it runs through `sh -c` and
/// `K8sExecutor::exec_with_stdin` takes only a `&'static str`. The
/// `egress_release_touches_the_marker_the_sidecar_waits_on` test pins it to
/// [`egress_done_marker`].
pub(crate) const EGRESS_RELEASE_CMD: &str = "touch /scarab-ctl/egress-done";

/// The default wsfetch image (ADR-0061) — ONE knob, TWO containers: the
/// s3-feed fetcher init container (a Step's input snapshots) and the s3-drain
/// egress helper (`hold` + the exec'd `drain`) every workspace Pod carries.
/// Overridable via `SCARAB_WSFETCH_IMAGE`; digest-pin in production, as with
/// the other helper images. Rollout order matters: publish this image BEFORE a
/// control plane that execs `drain` (skew fails Attempts as a named Config
/// error — legible, but failing). The old node-driver deletion note is dead
/// (git-bug 0628369, closed as superseded by ADR-0062).
pub const DEFAULT_WSFETCH_IMAGE: &str = "ghcr.io/thulasi-ram/scarab-wsfetch:edge";

/// The volume name carrying the per-Pod workspace-token Secret. Distinct from
/// `FORGE_SECRETS_VOLUME` even though both land on
/// [`workspace_token::WORKSPACE_SECRETS_MOUNT_PATH`]: they are mounted into
/// *different containers* (the token into the fetcher, the forge credential
/// into the step), so neither credential's presence implies the other's.
pub(crate) const WORKSPACE_TOKEN_VOLUME: &str = "scarab-workspace-token";

/// The env var carrying the input **Workspace Snapshot** roots into the fetcher,
/// in merge order. Roots, not workspaces (CONTEXT.md §4.2): the fetcher
/// materialises the mutable Workspace *from* these immutable trees. Must agree
/// with `scarab-wsfetch`'s `ROOTS_ENV`.
const WSFETCH_ROOTS_ENV: &str = "SCARAB_SNAPSHOT_ROOTS";

/// Cache restore hints for the fetcher (ADR-0065 s1): `dir=root,dir=root`.
/// Mirrors `scarab-wsfetch`'s `CACHE_ROOTS_ENV` — a wire contract.
const WSFETCH_CACHE_ROOTS_ENV: &str = "SCARAB_CACHE_ROOTS";

/// The env var telling the fetcher where to build the Workspace.
const WSFETCH_TARGET_ENV: &str = "SCARAB_WORKSPACE_TARGET";

/// How many Step Pods this process has provisioned with the **eager** fetcher.
///
/// Guard #1 of ADR-0061 D2.3's three anti-calcification guards, control-plane
/// half. The fetcher itself prints `mode=eager (…)` into every Step Pod's log,
/// but a one-shot process cannot hold a counter, so the accumulating one lives
/// here — where a `/metrics` scrape or a test can read it and see the stepping
/// stone still being stood on.
static EAGER_FETCH_TOTAL: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Step Pods provisioned by the eager fetcher since process start (ADR-0061
/// s3-feed). This number should go to zero and stay there once the node driver
/// lands; while it climbs, the stepping stone is load-bearing.
pub fn eager_fetch_total() -> u64 {
    EAGER_FETCH_TOTAL.load(std::sync::atomic::Ordering::Relaxed)
}

// The same count, kept per thread for tests. Every test in this crate's lib
// binary shares EAGER_FETCH_TOTAL, and under libtest's threads the others bump
// it while a test reads it (git-bug 8cff1e8). `build_pod` runs on its caller's
// thread, so this tally moves only with the calling test's own Pods.
#[cfg(test)]
thread_local! {
    static EAGER_FETCH_THIS_THREAD: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
fn eager_fetch_this_thread() -> u64 {
    EAGER_FETCH_THIS_THREAD.with(std::cell::Cell::get)
}

fn count_eager_fetch() {
    EAGER_FETCH_TOTAL.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    #[cfg(test)]
    EAGER_FETCH_THIS_THREAD.with(|n| n.set(n.get() + 1));
}

/// The roots the fetcher merges for a Step, in merge order: its
/// `workspace_inputs`, then its Run-level file roots (ADR 0096 §4). Last, so
/// the file wins over an upstream snapshot at its path and the indices of
/// the inputs stay the ones settle maps collisions through.
pub(crate) fn snapshot_roots(spec: &StepSpec) -> Vec<String> {
    spec.workspace_inputs
        .iter()
        .cloned()
        .chain(spec.run_file_roots.iter().map(|f| f.root.clone()))
        .collect()
}

/// The [`RUN_LEVEL_ROOTS_ENV`](scarab_workspace_client::RUN_LEVEL_ROOTS_ENV)
/// value for a Step: the JSON marks of its Run-level roots, each indexing
/// into [`snapshot_roots`]. `None` for a Step that receives no file, whose
/// Pod stays as it was.
pub(crate) fn run_level_marks(spec: &StepSpec) -> Option<String> {
    if spec.run_file_roots.is_empty() {
        return None;
    }
    let n = spec.workspace_inputs.len();
    let marks: Vec<scarab_workspace_client::RunLevelRoot> = spec
        .run_file_roots
        .iter()
        .enumerate()
        .map(|(i, f)| scarab_workspace_client::RunLevelRoot {
            index: n + i,
            path: f.path.clone(),
        })
        .collect();
    Some(serde_json::to_string(&marks).expect("a list of index/path pairs serialises"))
}

/// A Step's workspace-token claims.
///
/// `roots` is exactly the Step's declared inputs, so the service can refuse a
/// tree read the Step was never given (`WorkspaceClaims::may_read_tree`) — a
/// compromised Step cannot enumerate other runs' snapshots by asking. The
/// launch-resolved cache restore roots (ADR-0065 s1) ride the separate
/// `cache_roots` claim (git-bug 2a79b73): readable like an input, but
/// best-effort, because a Cache is warm-only on one Depot replica and a
/// replica that cannot walk it must not fail the Step's required reads. Claims
/// only — never `workspace_inputs` itself, which feeds skip-signatures and the
/// fetcher's merge order — and keys never cross the trust boundary. A Step
/// that receives a Run's file inputs (ADR 0096 §4) also claims their roots,
/// as required as an input: [`snapshot_roots`]. Only such a Step has any, so
/// a Library Step's token never names a file root.
pub(crate) fn step_token_claims(
    step: &StepRun,
    spec: &StepSpec,
    attempt: String,
    exp: i64,
) -> workspace_token::WorkspaceClaims {
    let cache_roots: Vec<String> = spec
        .cache
        .as_ref()
        .map(|c| c.restore.iter().map(|(_, root)| root.clone()).collect())
        .unwrap_or_default();
    workspace_token::step_claims(
        workspace_token::Fence {
            run: step.run.0.clone(),
            step: step.step.0.clone(),
            attempt,
        },
        exp,
        snapshot_roots(spec),
    )
    .with_cache_roots(cache_roots)
}

/// Can this Step's workspace actually be provisioned — AND drained?
/// (ADR-0061 s3-feed + s3-drain.)
///
/// `Err` when the workspace flow is on and no workspace service is
/// configured. Until s3-drain this only gated Steps WITH input snapshots (no
/// inputs ⇒ nothing to fetch); the drain widened it to **every** workspace
/// Step, because the egress helper authenticates its in-Pod drain to the
/// Depot with the workspace token — a workspace Pod without a service has a
/// token Secret volume nothing will ever create (FailedMount forever) and a
/// drain with no rendezvous. **Fail-closed, and there is no fallback by
/// design**: the control-plane `kubectl exec` tar tunnels are deleted, not
/// kept for a rainy day (ADR-0061 D2.3 — an eager path is permitted as a
/// temporally ordered replacement, never as a runtime branch). The
/// alternative to failing is a Pod whose `/workspace` is silently empty or
/// whose snapshot silently never publishes — wrong answers, not errors.
///
/// Pure, so the rule is testable without a cluster.
pub fn workspace_feed_is_satisfiable(
    spec: &StepSpec,
    workspace: bool,
    fetch: Option<&WorkspaceFetch>,
) -> Result<(), String> {
    // A Run's file input arrives only through the fetcher (ADR 0096 §4).
    // Without the workspace flow or a fetch the Step would run without the
    // file at its path: a wrong answer, so refuse.
    if !spec.run_file_roots.is_empty() && (!workspace || fetch.is_none()) {
        return Err(format!(
            "this step receives {} file input(s) of its Run, which reach /workspace only \
             through the workspace service (ADR-0061), and {}. Refusing to launch a step \
             that would run without its file.",
            spec.run_file_roots.len(),
            if workspace {
                "no workspace service is configured: set SCARAB_WORKSPACE_TOKEN_SECRET and \
                 SCARAB_WORKSPACE_URL"
            } else {
                "this executor runs without the workspace flow"
            }
        ));
    }
    if workspace && fetch.is_none() {
        return Err(format!(
            "this step runs on the workspace flow ({} input snapshot(s)) but no \
             workspace service is configured (ADR-0061): set \
             SCARAB_WORKSPACE_TOKEN_SECRET and SCARAB_WORKSPACE_URL. Refusing to \
             launch a step whose /workspace would be silently empty or whose \
             snapshot could never drain.",
            spec.workspace_inputs.len()
        ));
    }
    Ok(())
}

/// Whether a sandboxed Step may launch (ADR-0018, amendment of 2026-11-12):
/// the sandbox is a fixed Pod shape, so a stored spec that also carries an
/// ADR-0039 grant (`run_as_root`, capabilities, `privileged`) is refused
/// rather than merged, and so is one that takes a secret as an environment
/// variable or holds secrets or cloud identities beside the registry credential. The compiler
/// refuses these; this covers a spec that reached the executor another way.
/// Not sandboxed: `Ok`.
pub fn sandbox_is_launchable(spec: &StepSpec) -> Result<(), String> {
    let Some(sandbox) = &spec.sandbox else {
        return Ok(());
    };
    if spec.run_as_root
        || spec.run_as_user.is_some()
        || spec.privileged
        || !spec.add_capabilities.is_empty()
    {
        return Err(format!(
            "step refused: `security.sandbox: {}` cannot be combined with `run_as_root`, \
             `run_as_user`, `add_capabilities` or `privileged`",
            sandbox.sandbox.as_str()
        ));
    }
    if spec.secrets.iter().any(|s| s.env) {
        return Err(format!(
            "step refused: a step with `security.sandbox: {}` reads its secrets only as files, \
             not with `env: true`",
            sandbox.sandbox.as_str()
        ));
    }
    if !(spec.secrets.is_empty() && spec.identities.is_empty()) && spec.registry_auth.is_some() {
        return Err(format!(
            "step refused: a step with `security.sandbox: {}` must not name `secrets:` or \
             `identities:` beside `registry_auth`",
            sandbox.sandbox.as_str()
        ));
    }
    Ok(())
}

/// What [`workspace_fetch_container`] copies into the workspace.
#[derive(Default)]
pub(crate) struct FetchInputs<'a> {
    /// The input snapshots' roots, in merge order.
    pub(crate) roots: &'a [String],
    /// Which of `roots` are Run-level file roots, as the fetcher reads it.
    pub(crate) run_level_marks: Option<&'a str>,
    /// The caches to restore after the roots, as `(directory, root)`.
    pub(crate) cache_restore: &'a [(String, String)],
    /// The Depot replica the caches are read from, when not the usual one.
    pub(crate) cache_home_url: Option<&'a str>,
}

/// The fetcher init container (ADR-0061 s3-feed). Its token rides the shared
/// [`workspace_token_volume`], which the caller adds to the Pod exactly once
/// — the egress helper mounts the same volume for the drain (s3-drain).
///
/// Shared by [`build_pod`] and the debug Pod, which is the point: the debug Pod
/// used to carry a **copy-pasted** feed implementation (git-bug `64897db`), so
/// the two could drift on the merge order, the ownership fix-up or the fidelity
/// rules — and only one of them had tests.
///
/// Security posture: the ADR-0039 restricted baseline, pinned to uid 65532. The
/// fetcher holds a credential the untrusted step container never sees, so it gets
/// the same treatment as any other trusted helper: non-root, all capabilities
/// dropped, no privilege escalation, `RuntimeDefault` seccomp.
pub(crate) fn workspace_fetch_container(
    pod_name: &str,
    fetch: &WorkspaceFetch,
    inputs: FetchInputs<'_>,
    ws_mount: &VolumeMount,
    step_timeout_secs: u32,
) -> Container {
    let FetchInputs {
        roots,
        run_level_marks,
        cache_restore,
        cache_home_url,
    } = inputs;
    count_eager_fetch();
    // Every Pod with inputs is fetched this way, so it is normal operation:
    // debug, not a warning on each such Pod (git-bug 0f1ebb2). The counter
    // above still counts them.
    tracing::debug!(
        pod = %pod_name,
        inputs = roots.len(),
        image = %fetch.fetcher_image,
        "workspace fetch: the fetcher copies the Step's inputs before the step starts"
    );
    let mut env = vec![
        env_var(workspace_token::WORKSPACE_URL_ENV, &fetch.url),
        env_var(
            workspace_token::WORKSPACE_TOKEN_FILE_ENV,
            &workspace_token::workspace_token_path(),
        ),
        // Merge order is the LIST order (ADR-0007): later inputs overlay
        // earlier ones, so this join must not be sorted.
        env_var(WSFETCH_ROOTS_ENV, &roots.join(",")),
        env_var(WSFETCH_TARGET_ENV, WORKSPACE_MOUNT_PATH),
        // The step's RESOLVED timeout (ticket e140121) — the SAME number this
        // Pod's `activeDeadlineSeconds` is set to — sizing the fetcher's
        // Depot-outage retry window (clamp(timeout/10, 5s, 60s)). A distinct
        // env name from the server boot knob `SCARAB_STEP_TIMEOUT_SECS`,
        // which means the global DEFAULT deadline, not this step's.
        env_var(
            scarab_workspace_client::STEP_TIMEOUT_ENV,
            &step_timeout_secs.to_string(),
        ),
    ];
    // Which of `roots` are Run-level roots (ADR 0096 §4), so the fetch does
    // not report a file input's expected collision with a tracked file.
    if let Some(marks) = run_level_marks {
        env.push(env_var(scarab_workspace_client::RUN_LEVEL_ROOTS_ENV, marks));
    }
    // Transfer byte budget from the memory limit (ticket 16a7768 item 1): the
    // fetch whole-buffers each downloaded blob just as the drain does uploads,
    // so it gets the same cap the same way.
    if let Some(budget) = helper_transfer_budget_bytes(&fetch.helper_resources) {
        env.push(env_var(
            scarab_workspace_client::TRANSFER_BYTE_BUDGET_ENV,
            &budget.to_string(),
        ));
    }
    // Cache restore hints (ADR-0065 s1): `dir=root,dir=root`. Parseable
    // because validation forbids `=`/`,` in dir names; the fetcher restores
    // each AFTER the source, tolerating every failure (a miss is slower and
    // never wrong) and skipping loudly when the source already produced the
    // dir (source wins).
    if !cache_restore.is_empty() {
        let pairs: Vec<String> = cache_restore
            .iter()
            .map(|(dir, root)| format!("{dir}={root}"))
            .collect();
        env.push(env_var(WSFETCH_CACHE_ROOTS_ENV, &pairs.join(",")));
        // The restores read from the Cache's home replica (git-bug 12e2f6b).
        if let Some(url) = cache_home_url {
            env.push(env_var(workspace_token::WORKSPACE_CACHE_URL_ENV, url));
        }
    }
    Container {
        name: WORKSPACE_INIT_CONTAINER.to_string(),
        image: Some(fetch.fetcher_image.clone()),
        // The image's entrypoint IS the fetcher; nothing to override.
        env: Some(env),
        // Operator helper resources (ticket 16a7768 item 1): same knob as the
        // egress helper — both containers wear the wsfetch image and both
        // move the whole workspace. Defaults when unset (git-bug e8b5967).
        resources: Some(helper_resource_requirements(&fetch.helper_resources)),
        volume_mounts: Some(vec![
            ws_mount.clone(),
            VolumeMount {
                name: WORKSPACE_TOKEN_VOLUME.to_string(),
                mount_path: workspace_token::WORKSPACE_SECRETS_MOUNT_PATH.to_string(),
                read_only: Some(true),
                ..Default::default()
            },
        ]),
        security_context: Some(SecurityContext {
            run_as_non_root: Some(true),
            run_as_user: Some(WORKSPACE_HELPER_UID),
            capabilities: Some(Capabilities {
                drop: Some(vec!["ALL".to_string()]),
                add: None,
            }),
            allow_privilege_escalation: Some(false),
            privileged: Some(false),
            seccomp_profile: Some(SeccompProfile {
                type_: "RuntimeDefault".to_string(),
                ..Default::default()
            }),
            ..Default::default()
        }),
        ..Default::default()
    }
}

/// The tmpfs Secret volume carrying the per-Pod workspace token. ONE
/// definition, because two containers now mount it — the fetcher (when there
/// are inputs) and the egress helper (always, for the drain) — and the debug
/// Pod reuses it too.
pub(crate) fn workspace_token_volume(pod_name: &str) -> Volume {
    Volume {
        name: WORKSPACE_TOKEN_VOLUME.to_string(),
        secret: Some(k8s_openapi::api::core::v1::SecretVolumeSource {
            secret_name: Some(workspace_secret_name(pod_name)),
            ..Default::default()
        }),
        ..Default::default()
    }
}

/// Where a step publishes artifacts of record (ADR-0008/0052 convention).
pub const ARTIFACTS_MOUNT_PATH: &str = "/scarab/artifacts";

/// The artifact harvest script: tar `/scarab/artifacts` to stdout when it
/// exists. A literal, because it runs through `sh -c`; the
/// `harvest_script_tars_the_artifacts_mount` test pins it to
/// [`ARTIFACTS_MOUNT_PATH`]. An `if` with no `else` exits 0, so an absent
/// directory is a successful, empty harvest, and a `tar` that fails is not.
pub(crate) const HARVEST_ARTIFACTS_CMD: &str =
    "if [ -d /scarab/artifacts ]; then tar -cf - -C /scarab/artifacts . 2>/dev/null; fi";

pub(crate) const ARTIFACTS_VOLUME: &str = "scarab-artifacts";

/// Grace period for workspace Pods: the egress sidecar ignores SIGTERM and
/// waits for the control plane to snapshot `/workspace`, bounded by this.
pub(crate) const WORKSPACE_TERMINATION_GRACE_SECS: i64 = 600;

/// The global default step deadline in seconds (ADR-0047): mandatory, so a
/// hung Pod can never wedge a run forever. Overridable per step (`timeout:`)
/// and globally (`SCARAB_STEP_TIMEOUT_SECS`).
pub const DEFAULT_STEP_TIMEOUT_SECS: u32 = 3_600;

/// Absolute in-Pod path of the shared results directory (ADR-0008/0042). The
/// step writes `<name>.json` files here; the egress sidecar reads them.
pub(crate) const RESULTS_MOUNT_PATH: &str = "/scarab/results";

/// Name of the shared `emptyDir` between the step and the egress sidecar.
pub(crate) const RESULTS_VOLUME: &str = "scarab-results";

#[cfg(test)]
mod tests {
    use super::{
        eager_fetch_this_thread, eager_fetch_total, egress_done_marker,
        workspace_feed_is_satisfiable, ARTIFACTS_MOUNT_PATH, CTL_MOUNT_PATH, CTL_VOLUME,
        DEFAULT_STEP_TIMEOUT_SECS, EGRESS_RELEASE_CMD, HARVEST_ARTIFACTS_CMD,
        WORKSPACE_TOKEN_VOLUME,
    };
    use crate::names::{WORKSPACE_EGRESS_CONTAINER, WORKSPACE_INIT_CONTAINER};
    use crate::pod::build_pod;
    use crate::resources::helper_resource_requirements;
    use crate::test_support::{busybox, sample_fetch, step_with_attempt};
    use crate::workspace_token;
    use k8s_openapi::api::core::v1::{Container, Pod};
    use k8s_openapi::apimachinery::pkg::api::resource::Quantity;
    use scarab_engine::StepSpec;

    #[test]
    fn build_pod_workspace_machinery_shape() {
        let step = step_with_attempt("run-1", "build", "a1");
        let mut spec = busybox();
        spec.workspace_inputs = vec!["tree-a".into(), "tree-b".into()];
        let fetch = sample_fetch();
        let pod = build_pod(
            "scarab-x",
            "ns",
            &step,
            &spec,
            None,
            DEFAULT_STEP_TIMEOUT_SECS,
            true,
            Some(&fetch),
        );

        // The input roots ride on the Pod as evidence of what it was fed.
        assert_eq!(
            pod.metadata.annotations.as_ref().unwrap()["scarab.io/workspace-inputs"],
            "tree-a,tree-b"
        );
        let ps = pod.spec.as_ref().unwrap();
        // /workspace + the control handshake dir are emptyDirs.
        let vols: Vec<_> = ps
            .volumes
            .as_ref()
            .unwrap()
            .iter()
            .map(|v| v.name.as_str())
            .collect();
        assert!(
            vols.contains(&"scarab-workspace") && vols.contains(&"scarab-ctl"),
            "{vols:?}"
        );
        // The init container FETCHES (ADR-0061 s3-feed) — no marker, no wait loop.
        // The egress sidecar (restartPolicy Always) still holds the Pod for the
        // drain — `scarab-wsfetch hold` since s3-drain, not a busybox loop.
        let inits = ps.init_containers.as_ref().unwrap();
        let init = inits
            .iter()
            .find(|c| c.name == WORKSPACE_INIT_CONTAINER)
            .unwrap();
        assert!(
            init.command.is_none(),
            "the fetcher image's entrypoint IS the fetcher; there is nothing to script"
        );
        let egress = inits
            .iter()
            .find(|c| c.name == WORKSPACE_EGRESS_CONTAINER)
            .unwrap();
        assert_eq!(egress.restart_policy.as_deref(), Some("Always"));
        assert_eq!(
            egress.command.as_deref(),
            Some(&["scarab-wsfetch".to_string(), "hold".to_string()][..]),
            "the barrier is the helper's own `hold` — a `sh` loop here is the \
             busybox doorstop reviving"
        );
        // Nothing anywhere in the Pod still waits on the deleted feed marker.
        let rendered = serde_json::to_string(&pod).unwrap();
        assert!(
            !rendered.contains("init-done"),
            "the init-done marker and its wait loop are deleted, not merely unused"
        );
        // The step runs IN the workspace, which is writable via the workspace group.
        assert_eq!(ps.containers[0].working_dir.as_deref(), Some("/workspace"));
        assert_eq!(ps.security_context.as_ref().unwrap().fs_group, Some(65532));
        assert_eq!(ps.termination_grace_period_seconds, Some(600));

        // No inputs => NO init container at all. The busybox doorstop that used to
        // run `exit 0` here existed only to be a barrier, and there is no barrier.
        let mut spec = busybox();
        spec.workspace_inputs = vec![];
        let pod = build_pod(
            "scarab-x",
            "ns",
            &step,
            &spec,
            None,
            DEFAULT_STEP_TIMEOUT_SECS,
            true,
            Some(&fetch),
        );
        let inits = pod.spec.as_ref().unwrap().init_containers.clone().unwrap();
        assert!(
            !inits.iter().any(|c| c.name == WORKSPACE_INIT_CONTAINER),
            "a step with nothing to fetch must not pay for a container"
        );

        // workspace=false => none of the machinery appears (unchanged shape).
        let pod = build_pod(
            "scarab-x",
            "ns",
            &step,
            &busybox(),
            None,
            DEFAULT_STEP_TIMEOUT_SECS,
            false,
            None,
        );
        assert!(pod.metadata.annotations.is_none());
        assert!(pod.spec.as_ref().unwrap().init_containers.is_none());
    }

    /// e10cf7e: the release command and the sidecar's wait must name the SAME
    /// marker file. The release is issued from three places through one
    /// helper (`release_egress_sidecar`): drive_workspace's settle, and
    /// poll's terminal OutputContract / EvidenceLost arms — which previously
    /// bailed without releasing and stranded the SIGTERM-proof sidecar (Pod
    /// phase-Running forever).
    ///
    /// Since ADR-0061 s3-drain the wait side is `scarab-wsfetch hold`, whose
    /// marker path (`/scarab-ctl/egress-done`) is compiled into the HELPER
    /// binary — so the agreement is cross-crate and only THIS side's spelling
    /// is assertable in-process. The literal below is therefore load-bearing:
    /// it must match the helper's `hold`, and moving either side breaks this
    /// test rather than silently stranding Pods. The live tier proves the
    /// pair end-to-end.
    /// The harvest script is a literal (it runs through `sh -c`), so this
    /// pins it to the mount the artifacts volume is on.
    #[test]
    fn harvest_script_tars_the_artifacts_mount() {
        assert_eq!(
            HARVEST_ARTIFACTS_CMD,
            format!(
                "if [ -d {ARTIFACTS_MOUNT_PATH} ]; \
                 then tar -cf - -C {ARTIFACTS_MOUNT_PATH} . 2>/dev/null; fi"
            )
        );
    }

    #[test]
    fn egress_release_touches_the_marker_the_sidecar_waits_on() {
        let marker = egress_done_marker();
        assert_eq!(
            EGRESS_RELEASE_CMD,
            format!("touch {marker}"),
            "release is a bare touch"
        );
        assert_eq!(
            marker, "/scarab-ctl/egress-done",
            "this exact path is compiled into `scarab-wsfetch hold`; renaming \
             it here without the helper strands every workspace Pod"
        );
        assert!(
            marker.starts_with(CTL_MOUNT_PATH),
            "the marker must live on the control handshake mount the exec \
             container actually has: {marker}"
        );
        // And the rendered sidecar really is the helper's hold (the command
        // that watches that compiled-in path), on the control mount.
        let step = step_with_attempt("run-1", "build", "a1");
        let fetch = sample_fetch();
        let pod = build_pod(
            "scarab-x",
            "ns",
            &step,
            &busybox(),
            None,
            DEFAULT_STEP_TIMEOUT_SECS,
            true,
            Some(&fetch),
        );
        let inits = pod.spec.as_ref().unwrap().init_containers.clone().unwrap();
        let egress = inits
            .iter()
            .find(|c| c.name == WORKSPACE_EGRESS_CONTAINER)
            .expect("workspace pods carry the egress sidecar");
        assert_eq!(
            egress.command.as_deref(),
            Some(&["scarab-wsfetch".to_string(), "hold".to_string()][..])
        );
        assert!(
            egress
                .volume_mounts
                .as_ref()
                .unwrap()
                .iter()
                .any(|m| m.name == CTL_VOLUME),
            "hold watches a path on the control mount; without the mount the \
             release can never land"
        );
    }

    // ---- ADR-0061 s3-drain: the egress helper container's shape. ----------

    /// The workspace Pod a drain-shape assertion needs: workspace flow on,
    /// NO inputs (the shape that used to skip the token machinery entirely),
    /// built against `sample_fetch`.
    fn drain_shape_pod() -> Pod {
        let step = step_with_attempt("run-1", "build", "a1");
        let fetch = sample_fetch();
        build_pod(
            "scarab-x",
            "ns",
            &step,
            &busybox(),
            None,
            DEFAULT_STEP_TIMEOUT_SECS,
            true,
            Some(&fetch),
        )
    }

    fn egress_of(pod: &Pod) -> Container {
        pod.spec
            .as_ref()
            .unwrap()
            .init_containers
            .as_ref()
            .unwrap()
            .iter()
            .find(|c| c.name == WORKSPACE_EGRESS_CONTAINER)
            .expect("workspace pods carry the egress helper")
            .clone()
    }

    /// Kills the busybox revival: the egress container must be the SAME image
    /// (and knob) as the fetcher — `workspace.fetcherImage` /
    /// `SCARAB_WSFETCH_IMAGE` — because the control plane execs
    /// `scarab-wsfetch drain` in it, and a busybox has no helper (exit 127 =
    /// fatal config, by design, but the right outcome is not building such a
    /// Pod at all).
    #[test]
    fn the_egress_container_is_the_wsfetch_image_one_knob_with_the_fetcher() {
        let egress = egress_of(&drain_shape_pod());
        assert_eq!(
            egress.image.as_deref(),
            Some("ghcr.io/acme/scarab-wsfetch:test"),
            "egress image must be the fetcher image, not a second knob and \
             never busybox"
        );
        // The drain dials the Depot with the same env pair the fetch mode
        // reads — losing either silently breaks every drain into the
        // transient loop.
        let env = egress.env.as_ref().unwrap();
        let get = |k: &str| {
            env.iter()
                .find(|e| e.name == k)
                .and_then(|e| e.value.clone())
        };
        assert_eq!(
            get("SCARAB_WORKSPACE_URL").as_deref(),
            Some("http://scarab-workspace")
        );
        assert_eq!(
            get("SCARAB_WORKSPACE_TOKEN_FILE").as_deref(),
            Some("/scarab/secrets/workspace-token")
        );
    }

    /// Kills the uid-drop regression (red-team B3): the wsfetch image defaults
    /// to uid 65532, and an egress helper running as 65532 silently LOSES any
    /// file a `run_as_root` step left 0600 — the drain has always read as root
    /// (the busybox barrier ran as root), so the pin is the privilege being
    /// kept, not added. And no capability drop: uid 0 reads other-uid files
    /// via DAC capabilities, which `drop: ALL` would remove.
    #[test]
    fn the_egress_helper_pins_root_and_keeps_dac() {
        let egress = egress_of(&drain_shape_pod());
        let sc = egress
            .security_context
            .as_ref()
            .expect("pinned, not defaulted");
        assert_eq!(
            sc.run_as_user,
            Some(0),
            "root-read is the drain's privilege"
        );
        assert_eq!(sc.run_as_non_root, Some(false));
        assert!(
            sc.capabilities.is_none(),
            "dropping capabilities here would strip DAC_OVERRIDE and make \
             0600 files vanish from snapshots"
        );
    }

    /// Ticket 16a7768 item 1: the operator's helper resources land on BOTH
    /// wsfetch containers (fetch init + egress hold/drain) as
    /// requests==limits, and the memory limit derives the transfer byte
    /// budget env (HALF the limit) on both — one knob, so the k8s bound and
    /// the client's in-flight byte cap cannot be raised apart.
    #[test]
    fn helper_resources_land_on_both_wsfetch_containers_with_a_derived_budget() {
        let step = step_with_attempt("run-1", "build", "a1");
        let mut fetch = sample_fetch();
        fetch.helper_resources = scarab_pipeline::Resources {
            cpu_millis: Some(500),
            memory_mib: Some(512),
            ..Default::default()
        };
        let mut spec = busybox();
        // An input, so the FETCH init container exists too.
        spec.workspace_inputs = vec!["root-a".into()];
        let pod = build_pod(
            "scarab-x",
            "ns",
            &step,
            &spec,
            None,
            DEFAULT_STEP_TIMEOUT_SECS,
            true,
            Some(&fetch),
        );
        let inits = pod.spec.as_ref().unwrap().init_containers.as_ref().unwrap();
        for name in [WORKSPACE_INIT_CONTAINER, WORKSPACE_EGRESS_CONTAINER] {
            let c = inits
                .iter()
                .find(|c| c.name == name)
                .unwrap_or_else(|| panic!("{name} must exist"));
            let res = c
                .resources
                .as_ref()
                .unwrap_or_else(|| panic!("{name} must carry the helper resources"));
            for map in [res.requests.as_ref().unwrap(), res.limits.as_ref().unwrap()] {
                assert_eq!(map.get("memory"), Some(&Quantity("512Mi".into())), "{name}");
                assert_eq!(map.get("cpu"), Some(&Quantity("500m".into())), "{name}");
            }
            let budget = c
                .env
                .as_ref()
                .unwrap()
                .iter()
                .find(|e| e.name == scarab_workspace_client::TRANSFER_BYTE_BUDGET_ENV)
                .unwrap_or_else(|| panic!("{name} must carry the derived byte budget"));
            assert_eq!(
                budget.value.as_deref(),
                Some("268435456"),
                "{name}: the budget is HALF the 512Mi limit, in bytes"
            );
        }
    }

    /// Ticket e140121: the step's RESOLVED timeout — the number
    /// `activeDeadlineSeconds` adds to the provisioning deadline — rides BOTH
    /// wsfetch containers as
    /// `SCARAB_WORKSPACE_STEP_TIMEOUT_SECS`, sizing their in-Pod retry
    /// windows as a fraction of the deadline they run under. Mutation
    /// killed: stamping the operator default while the spec declares its
    /// own `timeout:` (the window would stop tracking the step's budget),
    /// or stamping only one container (the drain's window would fall back
    /// to the 300s skew default silently).
    #[test]
    fn the_resolved_step_timeout_rides_both_wsfetch_containers() {
        let step = step_with_attempt("run-1", "build", "a1");
        let fetch = sample_fetch();
        let mut spec = busybox();
        spec.workspace_inputs = vec!["root-a".into()];
        spec.timeout_seconds = Some(120);
        let pod = build_pod(
            "scarab-x",
            "ns",
            &step,
            &spec,
            None,
            DEFAULT_STEP_TIMEOUT_SECS,
            true,
            Some(&fetch),
        );
        let ps = pod.spec.as_ref().unwrap();
        assert_eq!(
            ps.active_deadline_seconds,
            Some(i64::from(120 + scarab_engine::PROVISIONING_DEADLINE_SECS)),
            "the Pod deadline adds the provisioning deadline; the wsfetch windows do not"
        );
        let inits = ps.init_containers.as_ref().unwrap();
        for name in [WORKSPACE_INIT_CONTAINER, WORKSPACE_EGRESS_CONTAINER] {
            let c = inits
                .iter()
                .find(|c| c.name == name)
                .unwrap_or_else(|| panic!("{name} must exist"));
            let v = c
                .env
                .as_ref()
                .unwrap()
                .iter()
                .find(|e| e.name == scarab_workspace_client::STEP_TIMEOUT_ENV)
                .unwrap_or_else(|| panic!("{name} must carry the step timeout"));
            assert_eq!(
                v.value.as_deref(),
                Some("120"),
                "{name}: the SAME resolved number activeDeadlineSeconds gets"
            );
        }
    }

    /// With no helper resources configured, both wsfetch helpers get the
    /// defaults (git-bug e8b5967): a CPU request and no CPU limit, a memory
    /// request and a memory limit. The transfer budget env stays off — only
    /// a configured memory limit derives it, so the wsfetch binary's own
    /// default budget still applies. A partly configured knob keeps the
    /// configured axis requests==limits and defaults the other.
    #[test]
    fn unconfigured_helper_axes_get_the_defaults_and_no_budget() {
        let egress = egress_of(&drain_shape_pod());
        let res = egress.resources.as_ref().expect("defaults when unset");
        let requests = res.requests.as_ref().unwrap();
        let limits = res.limits.as_ref().unwrap();
        assert_eq!(requests.get("cpu"), Some(&Quantity("50m".into())));
        assert_eq!(requests.get("memory"), Some(&Quantity("64Mi".into())));
        assert_eq!(limits.get("memory"), Some(&Quantity("4096Mi".into())));
        assert_eq!(limits.get("cpu"), None, "a CPU limit throttles the drain");
        assert!(
            egress
                .env
                .as_ref()
                .unwrap()
                .iter()
                .all(|e| e.name != scarab_workspace_client::TRANSFER_BYTE_BUDGET_ENV),
            "a default memory limit derives no budget — the client default rules"
        );

        let partial = helper_resource_requirements(&scarab_pipeline::Resources {
            cpu_millis: None,
            memory_mib: Some(512),
            ..Default::default()
        });
        let requests = partial.requests.as_ref().unwrap();
        let limits = partial.limits.as_ref().unwrap();
        assert_eq!(requests.get("memory"), Some(&Quantity("512Mi".into())));
        assert_eq!(limits.get("memory"), Some(&Quantity("512Mi".into())));
        assert_eq!(requests.get("cpu"), Some(&Quantity("50m".into())));
        assert_eq!(limits.get("cpu"), None);
    }

    /// Kills the token-volume coupling: a step with NO inputs used to get no
    /// token Secret at all, and the drain needs one for every workspace step.
    /// The egress mount must not depend on the fetcher existing.
    #[test]
    fn the_egress_helper_mounts_the_workspace_token_decoupled_from_inputs() {
        let pod = drain_shape_pod();
        let ps = pod.spec.as_ref().unwrap();
        // No inputs ⇒ no fetcher…
        assert!(
            !ps.init_containers
                .as_ref()
                .unwrap()
                .iter()
                .any(|c| c.name == WORKSPACE_INIT_CONTAINER),
            "no inputs must still mean no fetch container"
        );
        // …and STILL a token volume + egress mount.
        let egress = egress_of(&pod);
        let mount = egress
            .volume_mounts
            .as_ref()
            .unwrap()
            .iter()
            .find(|m| m.name == WORKSPACE_TOKEN_VOLUME)
            .expect("the drain authenticates to the Depot even with no inputs");
        assert_eq!(mount.read_only, Some(true));
        let volume = ps
            .volumes
            .as_ref()
            .unwrap()
            .iter()
            .find(|v| v.name == WORKSPACE_TOKEN_VOLUME)
            .expect("token volume");
        assert_eq!(
            volume.secret.as_ref().unwrap().secret_name.as_deref(),
            Some("scarab-x-workspace")
        );
        // The untrusted step still never sees it.
        assert!(!ps.containers[0]
            .volume_mounts
            .as_ref()
            .unwrap()
            .iter()
            .any(|m| m.name == WORKSPACE_TOKEN_VOLUME));
    }

    /// ADR-0061 s3-feed acceptance, at the grain `build_pod` owns: the feed
    /// container is the Scarab-owned fetcher, it is told the service URL and the
    /// roots **in merge order**, the token reaches it on tmpfs and NOWHERE else,
    /// and it runs non-root under the ADR-0039 baseline.
    #[test]
    fn the_feed_container_is_the_scarab_fetcher_with_a_tmpfs_token() {
        let step = step_with_attempt("run-1", "build", "a1");
        let mut spec = busybox();
        // Deliberately NOT sorted: a later input overlays an earlier one
        // (ADR-0007), so the env must preserve the authored order.
        spec.workspace_inputs = vec!["tree-b".into(), "tree-a".into()];
        let fetch = sample_fetch();
        let pod = build_pod(
            "scarab-x",
            "ns",
            &step,
            &spec,
            None,
            DEFAULT_STEP_TIMEOUT_SECS,
            true,
            Some(&fetch),
        );
        let ps = pod.spec.as_ref().unwrap();
        let init = ps
            .init_containers
            .as_ref()
            .unwrap()
            .iter()
            .find(|c| c.name == WORKSPACE_INIT_CONTAINER)
            .expect("the fetcher init container");

        assert_eq!(
            init.image.as_deref(),
            Some("ghcr.io/acme/scarab-wsfetch:test"),
            "Scarab-owned image, never a busybox doorstop"
        );
        let env = init.env.as_ref().unwrap();
        let get = |k: &str| {
            env.iter()
                .find(|e| e.name == k)
                .and_then(|e| e.value.clone())
        };
        assert_eq!(
            get("SCARAB_WORKSPACE_URL").as_deref(),
            Some("http://scarab-workspace")
        );
        assert_eq!(
            get("SCARAB_SNAPSHOT_ROOTS").as_deref(),
            Some("tree-b,tree-a"),
            "merge order is the AUTHORED order — sorting here would change the result"
        );
        assert_eq!(
            get("SCARAB_WORKSPACE_TOKEN_FILE").as_deref(),
            Some("/scarab/secrets/workspace-token")
        );
        assert_eq!(
            get("SCARAB_WORKSPACE_TARGET").as_deref(),
            Some("/workspace")
        );

        // THE INVARIANT (ADR-0061 D1.4): the token itself is nowhere in the Pod
        // spec — not in the fetcher's env, not in the step's, not in an annotation.
        // Only a Secret *reference* is, and the Secret is tmpfs at mount time.
        let minted = workspace_token::mint(
            &fetch.token_secret,
            &workspace_token::step_claims(
                workspace_token::Fence {
                    run: "run-1".into(),
                    step: "build".into(),
                    attempt: "a1".into(),
                },
                0,
                spec.workspace_inputs.clone(),
            ),
        );
        let signature = minted.rsplit('.').next().unwrap().to_string();
        let rendered = serde_json::to_string(&pod).unwrap();
        assert!(
            !rendered.contains(&signature),
            "a workspace token must never appear in a PodSpec — it is readable by \
             anyone with `get pod`"
        );

        // tmpfs Secret volume, read-only, on the trusted helpers only (the
        // fetcher here; the egress helper's own mount is pinned by
        // `the_egress_helper_mounts_the_workspace_token_decoupled_from_inputs`).
        let mount = init
            .volume_mounts
            .as_ref()
            .unwrap()
            .iter()
            .find(|m| m.name == WORKSPACE_TOKEN_VOLUME)
            .expect("token mount");
        assert_eq!(mount.mount_path, "/scarab/secrets");
        assert_eq!(mount.read_only, Some(true));
        let volume = ps
            .volumes
            .as_ref()
            .unwrap()
            .iter()
            .find(|v| v.name == WORKSPACE_TOKEN_VOLUME)
            .expect("token volume");
        assert_eq!(
            volume.secret.as_ref().unwrap().secret_name.as_deref(),
            Some("scarab-x-workspace")
        );
        assert!(
            !ps.containers[0]
                .volume_mounts
                .as_ref()
                .unwrap()
                .iter()
                .any(|m| m.name == WORKSPACE_TOKEN_VOLUME),
            "the untrusted step container must not be able to read the token"
        );

        // ADR-0039: the helper is non-root at uid 65532 with every capability
        // dropped. `busybox:latest` is refused by this baseline, which is exactly
        // why the doorstop had to be pinned — a Scarab-owned image just complies.
        let sc = init.security_context.as_ref().expect("baseline");
        assert_eq!(sc.run_as_non_root, Some(true));
        assert_eq!(sc.run_as_user, Some(65532));
        assert_eq!(sc.privileged, Some(false));
        assert_eq!(sc.allow_privilege_escalation, Some(false));
        assert_eq!(
            sc.capabilities.as_ref().unwrap().drop,
            Some(vec!["ALL".to_string()])
        );
        assert_eq!(sc.seccomp_profile.as_ref().unwrap().type_, "RuntimeDefault");
    }

    /// Guard #1 of ADR-0061 D2.3, control-plane half: every eagerly-provisioned
    /// Pod bumps a counter, so "are we still standing on the stepping stone?" is
    /// an observable number rather than a code read.
    #[test]
    fn every_eager_feed_is_counted() {
        let step = step_with_attempt("run-1", "build", "a1");
        let mut spec = busybox();
        spec.workspace_inputs = vec!["tree-a".into()];
        let fetch = sample_fetch();
        let before = eager_fetch_this_thread();
        let total_before = eager_fetch_total();
        for _ in 0..2 {
            build_pod(
                "scarab-x",
                "ns",
                &step,
                &spec,
                None,
                DEFAULT_STEP_TIMEOUT_SECS,
                true,
                Some(&fetch),
            );
        }
        assert_eq!(eager_fetch_this_thread(), before + 2);
        // The process-wide counter a scrape reads moved too. Other tests bump
        // it concurrently, so only a lower bound holds for it.
        assert!(eager_fetch_total() >= total_before + 2);
        // A Pod with nothing to fetch is not an eager fetch.
        let at = eager_fetch_this_thread();
        build_pod(
            "scarab-x",
            "ns",
            &step,
            &busybox(),
            None,
            DEFAULT_STEP_TIMEOUT_SECS,
            true,
            Some(&fetch),
        );
        assert_eq!(eager_fetch_this_thread(), at);
    }

    /// Fail-closed, and the reason it must be: a Step whose `/workspace` is
    /// silently empty does not fail — it produces a WRONG ANSWER, and then claims
    /// in the durable record to have tested a tree that was never there. There is
    /// deliberately no fallback to the deleted control-plane feed (ADR-0061 D2.3).
    #[test]
    fn a_step_with_inputs_and_no_workspace_service_cannot_be_launched() {
        let mut spec = busybox();
        spec.workspace_inputs = vec!["tree-a".into()];
        let err = workspace_feed_is_satisfiable(&spec, true, None).unwrap_err();
        assert!(err.contains("no workspace service is configured"), "{err}");

        // A service configured ⇒ fine.
        let fetch = sample_fetch();
        assert!(workspace_feed_is_satisfiable(&spec, true, Some(&fetch)).is_ok());
        // No inputs used to mean "no service needed". ADR-0061 s3-drain widened
        // the gate: the egress helper drains EVERY workspace step to the Depot
        // with the workspace token, so a workspace step without a service would
        // mount a token Secret nothing ever creates and could never publish.
        assert!(
            workspace_feed_is_satisfiable(&busybox(), true, None).is_err(),
            "a workspace step with no inputs still drains; refusing at launch \
             beats a Pod wedged on FailedMount"
        );
        assert!(workspace_feed_is_satisfiable(&busybox(), true, Some(&fetch)).is_ok());
        // Workspace flow off entirely (tests / object-store-less dev) ⇒ untouched.
        assert!(workspace_feed_is_satisfiable(&spec, false, None).is_ok());
    }

    /// ADR 0096 §4: a Run's file input reaches a Step only through the
    /// fetch, so a Step that receives one is refused without the workspace
    /// flow or without a fetch, where a Step with no file still launches
    /// with the flow off. With both, it launches.
    #[test]
    fn a_step_receiving_a_file_input_needs_the_workspace_and_the_fetch() {
        let mut spec = busybox();
        spec.run_file_roots = vec![scarab_engine::FileInputRoot {
            path: "notes/release.md".into(),
            root: "tree-file".into(),
        }];
        for (workspace, why) in [(false, "the workspace flow is off"), (true, "no fetch")] {
            let err = workspace_feed_is_satisfiable(&spec, workspace, None).expect_err(why);
            assert!(err.contains("file input"), "{why}: {err}");
        }
        assert!(workspace_feed_is_satisfiable(&busybox(), false, None).is_ok());
        let fetch = sample_fetch();
        assert!(workspace_feed_is_satisfiable(&spec, true, Some(&fetch)).is_ok());
    }

    // git-bug b04697f (dogfood): "clone, then build IN the workspace" — the single
    // most common CI shape — must be able to WRITE the CAS-restored `/workspace`.
    //
    // The workspace arrives owned by uid/gid 65532 — the FETCHER's uid now
    // (ADR-0061 s3-feed), the control plane's before that — and is made
    // group-writable at feed time, while the ADR-0039 baseline drops ALL
    // capabilities — `DAC_OVERRIDE` included — so *group membership* is the whole
    // mechanism, even for an admitted `run_as_root` step at uid 0. Assert that
    // membership is granted explicitly on every workspace Pod, and that a
    // uid-pinning sidecar service (ADR-0058) never displaces the workspace
    // `fsGroup` (git-bug 908f534).
    //
    // The widening itself (`chmod -R g+rwX` + setgid dirs) moved INTO the fetcher
    // and is tested there:
    // `crates/scarab-workspace-client/src/bin/scarab-wsfetch.rs::widening_grants_the_group_exactly_what_a_step_needs`.
    #[test]
    fn workspace_steps_are_always_members_of_the_workspace_group() {
        use scarab_pipeline::ServiceSpec;
        let step = step_with_attempt("run-1", "build", "a1");
        let fetch = sample_fetch();
        let workspace_pod = |spec: &StepSpec| {
            build_pod(
                "scarab-x",
                "ns",
                &step,
                spec,
                None,
                DEFAULT_STEP_TIMEOUT_SECS,
                true,
                Some(&fetch),
            )
        };

        // A stock root image (e.g. `rust:1-bookworm`) forces `run_as_root`, and the
        // step builds into the restored workspace.
        let mut spec = busybox();
        spec.run_as_root = true;
        spec.workspace_inputs = vec!["tree-from-clone".into()];
        let ps = workspace_pod(&spec).spec.unwrap();
        let psc = ps.security_context.as_ref().expect("pod security context");
        assert_eq!(psc.fs_group, Some(65532));
        assert_eq!(
            psc.supplemental_groups,
            Some(vec![65532]),
            "a run_as_root step must be in the workspace-owning group — it has no \
             DAC_OVERRIDE to fall back on"
        );
        // ...and it is still the restricted sandbox: no capability was handed back.
        let sc = ps.containers[0].security_context.as_ref().unwrap();
        assert_eq!(
            sc.capabilities.as_ref().unwrap().drop,
            Some(vec!["ALL".to_string()])
        );
        assert!(sc.capabilities.as_ref().unwrap().add.is_none());
        assert_eq!(sc.privileged, Some(false));
        assert_eq!(sc.allow_privilege_escalation, Some(false));

        // A sidecar service that pins its own non-root uid must NOT take the
        // Pod-level fsGroup (git-bug 908f534): the kubelet would chown
        // `/workspace` to the service's gid and refuse the step its own
        // workspace. Ownership stays with the workspace group; the service's
        // gid rides supplementalGroups.
        let mut spec = busybox();
        spec.workspace_inputs = vec!["tree-from-clone".into()];
        spec.services = vec![ServiceSpec {
            image: "postgres:16".into(),
            ports: vec![5432],
            run_as_user: Some(999),
            ..Default::default()
        }];
        let psc = workspace_pod(&spec)
            .spec
            .unwrap()
            .security_context
            .expect("pod security context");
        assert_eq!(
            psc.fs_group,
            Some(65532),
            "/workspace ownership is the step's contract — a service never wins fsGroup"
        );
        assert!(
            psc.supplemental_groups
                .as_ref()
                .is_some_and(|g| g.contains(&65532) && g.contains(&999)),
            "the step keeps its workspace group AND the service keeps its gid: {:?}",
            psc.supplemental_groups
        );

        // No workspace => no workspace group (unchanged shape).
        let ps = build_pod(
            "scarab-x",
            "ns",
            &step,
            &busybox(),
            None,
            DEFAULT_STEP_TIMEOUT_SECS,
            false,
            None,
        )
        .spec
        .unwrap();
        assert!(ps.security_context.is_none());
    }

    // git-bug 908f534 — the exact broken combo: a step with `needs:` (workspace
    // inputs, so the FETCHER must materialize `/workspace`) AND a sidecar service
    // pinning a non-root uid. The old shape let the service's gid displace the
    // Pod fsGroup: the kubelet chowned the `/workspace` emptyDir to the service's
    // group and the fetcher (uid 65532) was refused the very workspace it exists
    // to provision — "reports success but structurally cannot work". Assert the
    // whole delivery chain: workspace ownership stays 65532, the service's gid is
    // membership-only, and the fetcher's effective groups include 65532.
    #[test]
    fn needs_plus_uid_pinning_service_keeps_workspace_fs_group() {
        use scarab_pipeline::ServiceSpec;
        let step = step_with_attempt("run-1", "build", "a1");
        let fetch = sample_fetch();
        let mut spec = busybox();
        spec.workspace_inputs = vec!["tree-from-upstream".into()]; // `needs:`
        spec.services = vec![ServiceSpec {
            image: "postgres:16".into(),
            ports: vec![5432],
            run_as_user: Some(999),
            ..Default::default()
        }];
        let ps = build_pod(
            "scarab-x",
            "ns",
            &step,
            &spec,
            None,
            DEFAULT_STEP_TIMEOUT_SECS,
            true,
            Some(&fetch),
        )
        .spec
        .unwrap();

        let psc = ps.security_context.as_ref().expect("pod security context");
        // Ownership: the kubelet chowns `/workspace` to the workspace group…
        assert_eq!(
            psc.fs_group,
            Some(65532),
            "fsGroup must be WORKSPACE_GID even with a uid-pinning service"
        );
        // …the service gets membership, never ownership…
        assert!(
            psc.supplemental_groups
                .as_ref()
                .is_some_and(|g| g.contains(&999)),
            "the service's pinned gid rides supplementalGroups: {:?}",
            psc.supplemental_groups
        );
        // …and the fetcher's effective groups include 65532: uid 65532 plus the
        // Pod-level supplementalGroups (fsGroup is also folded into every
        // container's supplementary groups by the kubelet). Its container context
        // must not pin a conflicting group.
        let inits = ps.init_containers.as_ref().unwrap();
        let fetcher = inits
            .iter()
            .find(|c| c.name == WORKSPACE_INIT_CONTAINER)
            .expect("the fetcher init container (needs: means inputs to restore)");
        let fsc = fetcher.security_context.as_ref().unwrap();
        assert_eq!(fsc.run_as_user, Some(65532));
        assert_eq!(
            fsc.run_as_group, None,
            "primary gid comes from the image (65532)"
        );
        assert!(
            psc.supplemental_groups
                .as_ref()
                .is_some_and(|g| g.contains(&65532)),
            "supplementalGroups must carry the workspace gid for every container"
        );
    }
}
