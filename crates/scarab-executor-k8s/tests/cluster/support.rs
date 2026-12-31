//! The harness every case shares: entering the tier, the kube client, the
//! workspace fixture, and polling a step to its end.

use scarab_engine::ports::{ExecHandle, ExecState};
use scarab_engine::{
    Attempt, AttemptId, AttemptOutcome, Executor, RunId, StepId, StepRun, StepSpec, StepStatus,
    Timestamp,
};
use scarab_executor_k8s::K8sExecutor;

/// Fully drain a [`scarab_engine::LogChunks`] into one `Vec<u8>`.
#[cfg(test)]
pub(crate) async fn drain_to_end(mut chunks: Box<dyn scarab_engine::LogChunks>) -> Vec<u8> {
    let mut out = Vec::new();
    while let Some(c) = chunks.next_chunk().await.expect("chunk") {
        out.extend(c);
    }
    out
}

/// How many *consecutive* failed polls this harness will ride out before it
/// calls the error permanent. One blip is a retryable fault; a wall of them is
/// a broken executor and must still fail the test.
pub(crate) const MAX_TRANSIENT_POLL_ERRS: u32 = 10;

/// Poll `h` to a terminal state, tolerating transient poll errors **the way the
/// scheduler does**.
///
/// `K8sExecutor::poll` legitimately returns `Err` mid-flight: it drives the
/// workspace legs (ADR-0029/0045) as a side effect, and those can hit a
/// retryable apiserver/exec-stream fault — `workspace: broken pipe` was
/// observed 1-in-9 on the CI kind tier. The engine classifies that as
/// `DriveErr::Transient`, yields no verdict, and re-polls next tick; a test
/// that `.expect()`s the poll instead converts a retryable blip into a red
/// build. That mismatch was this tier's only observed flake, and the reason it
/// could not be promoted off advisory probation (git-bug a0b42ad).
///
/// Returns `None` if `ticks` seconds elapse with no terminal state.
pub(crate) async fn poll_to_terminal(
    exec: &K8sExecutor,
    h: &ExecHandle,
    ticks: u32,
) -> Option<ExecState> {
    let mut consecutive = 0;
    for _ in 0..ticks {
        match exec.poll(h).await {
            Ok(s @ (ExecState::Succeeded | ExecState::Failed { .. } | ExecState::Lost)) => {
                return Some(s)
            }
            Ok(_) => consecutive = 0,
            Err(e) => {
                consecutive += 1;
                assert!(
                    consecutive <= MAX_TRANSIENT_POLL_ERRS,
                    "poll failed {consecutive}x consecutively — not a transient fault: {e}"
                );
                eprintln!("poll: riding out transient error #{consecutive}: {e}");
            }
        }
        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
    }
    None
}

/// The last 50 lines of the step container's log in the Pod `h` names, to
/// put in a failure message, so a live failure names its cause (a library
/// script's `refused:` line, say). Reading it is best effort: when the Pod
/// or its log is gone, it says why instead.
async fn step_log_tail(ns: &str, h: &ExecHandle) -> String {
    use k8s_openapi::api::core::v1::Pod;
    let pods: kube::Api<Pod> = kube::Api::namespaced(kube_client().await, ns);
    let params = kube::api::LogParams {
        container: Some("step".into()),
        tail_lines: Some(50),
        ..Default::default()
    };
    match pods.logs(&h.0, &params).await {
        Ok(log) => format!("step log of {}:\n{log}", h.0),
        Err(e) => format!("(the step log of {} could not be read: {e})", h.0),
    }
}

/// [`poll_to_terminal`], then the state and, unless it is `Succeeded`, the
/// tail of the step's log ([`step_log_tail`]) for the assertion message.
pub(crate) async fn terminal_with_log(
    exec: &K8sExecutor,
    ns: &str,
    h: &ExecHandle,
    ticks: u32,
) -> (Option<ExecState>, String) {
    let state = poll_to_terminal(exec, h, ticks).await;
    let log = if state == Some(ExecState::Succeeded) {
        String::new()
    } else {
        step_log_tail(ns, h).await
    };
    (state, log)
}

/// Wait for `h` to reach `Running` with the same transient tolerance as
/// [`poll_to_terminal`], and return the last state observed — so the caller
/// asserts on one reading instead of re-polling (which could catch a *later*
/// state and fail for the wrong reason).
pub(crate) async fn poll_until_running(
    exec: &K8sExecutor,
    h: &ExecHandle,
    ticks: u32,
) -> ExecState {
    let mut consecutive = 0;
    let mut last = ExecState::Pending;
    for _ in 0..ticks {
        match exec.poll(h).await {
            Ok(ExecState::Running) => return ExecState::Running,
            Ok(s) => {
                consecutive = 0;
                last = s;
            }
            Err(e) => {
                consecutive += 1;
                assert!(
                    consecutive <= MAX_TRANSIENT_POLL_ERRS,
                    "poll failed {consecutive}x consecutively — not a transient fault: {e}"
                );
                eprintln!("poll: riding out transient error #{consecutive}: {e}");
            }
        }
        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
    }
    last
}

/// The gate every case passes first. The case is `#[ignore]`d, so reaching
/// this means someone asked for the ignored set: that is the opt-in. Without
/// `SCARAB_TEST_KUBE` as well, the case panics. It used to return, and a
/// `--run-ignored` sweep reported all 23 cases PASS in 50 ms having run
/// nothing (git-bug dcc4ca9).
///
/// `SCARAB_TEST_KUBE` stays required on top of `--ignored` so that an
/// accidental ignored sweep is a loud refusal, never a run against whatever
/// cluster the ambient kubeconfig names.
pub(crate) fn enter_tier() -> String {
    if std::env::var("SCARAB_TEST_KUBE").is_err() {
        panic!(
            "this live case was asked to run (`--ignored` is the opt-in) but \
             SCARAB_TEST_KUBE is not set, and it will not pass by doing nothing. Run \
             `just test e2e` (local) or the e2e workflow (CI), which set it and \
             everything else the tier needs."
        );
    }
    // Every case passes this gate FIRST — before `workspace_fixture` builds
    // its Depot and cold-store clients and before `kube_client` dials the API
    // server — so this one call is where the process-level CryptoProvider
    // goes in (git-bug 2852828).
    install_crypto_provider();
    std::env::var("SCARAB_TEST_KUBE_NS").unwrap_or_else(|_| "default".to_string())
}

/// Install `aws-lc-rs` as the process-level rustls CryptoProvider (git-bug
/// 2852828, a5f2d1b). If a graph links more than one provider, rustls 0.23
/// refuses to auto-select and panics ("Could not automatically determine the
/// process-level CryptoProvider") at the first TLS handshake — the kube
/// client dialing the API server. Same call as
/// `scarab-server`'s `main.rs` and `scarab-plugin-k8s`'s cluster tier; the
/// `Err` (a provider is already installed, by an earlier case in this
/// process) is ignored.
fn install_crypto_provider() {
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
}

/// The kube client every case uses: the ambient-config client. Only ever
/// called after [`enter_tier`], which installed the CryptoProvider.
pub(crate) async fn kube_client() -> kube::Client {
    kube::Client::try_default().await.expect("kube client")
}

/// Read a `SCARAB_TEST_*` var the tier's runner is expected to provide.
///
/// **Only ever called after [`enter_tier`]**, so reaching it means the tier is
/// running — and an absent var is therefore a wiring bug, not a reason to skip.
/// It panics.
///
/// That is not pedantry. Every one of these used to be an `else { return }`, and
/// with the ADR-0061 workspace vars nothing set them anywhere: seven cases
/// reported PASS while executing nothing, and `kind/cluster-tests` (since replaced by `e2e/e2e`) was
/// `required-if-run` in `.github/required-checks.txt`, so `just pr` read that
/// silence as a green tier. A live case that cannot run must be RED.
///
/// Wiring lives in exactly two places, both of which set the full set:
/// `.github/workflows/e2e.yml` and the `just test e2e` recipe.
pub(crate) fn tier_var(name: &str) -> String {
    match std::env::var(name) {
        Ok(v) if !v.is_empty() => v,
        _ => panic!(
            "{name} is not set, but SCARAB_TEST_KUBE is — this live case would have \
             silently no-op'd while reporting PASS. Wire it in \
             .github/workflows/e2e.yml (CI) or run `just test e2e` (local, which \
             stands up everything this tier needs)."
        ),
    }
}

/// The ADR-0061 workspace service this tier drives, wired with the SAME
/// topology `main.rs` gives the control plane — because since ADR-0064 the
/// drain's read and write halves are DIFFERENT handles, and a fixture that
/// wires only one of them proves the wrong thing.
///
/// # Why a fixture, and why it mirrors `main.rs`
///
/// Since s3-feed there is no control-plane feed: a Step with `needs:` is
/// provisioned by an init container that dials the workspace service. So a live
/// test of the workspace flow needs the two halves to agree about *where the
/// content is*, and the cheap way to guarantee that is to make them literally the
/// same endpoint. Concretely, mirroring `main.rs`:
///
/// - [`cas`](WorkspaceFixture::cas) is the tiered READ handle — warm = the
///   Depot over HTTP ([`WorkspaceClient`] behind `Cas`), cold = the object
///   store, `WarmReadErrors::FallThrough` — what `main.rs` hands to
///   `with_workspace_cas`;
/// - [`depot`](WorkspaceFixture::depot) is the SAME client held concretely —
///   what `main.rs` hands to `with_workspace_depot`. Since ADR-0061 s3-drain
///   the drain's WRITE half runs in-Pod (`scarab-wsfetch drain` in the egress
///   helper); this handle is the control plane's side of the rendezvous: the
///   drain-record GET and the awaited archival `flush`. Dropping it no longer
///   silently lands drains warm-only (the bug this fixture once shipped
///   with) — `drive_workspace` now refuses to drain at all without a Depot,
///   failing the Attempt as Config;
/// - [`cold`](WorkspaceFixture::cold) is a COLD-ONLY handle on the store the
///   Depot archives into — durability assertions read through THIS, because a
///   readback through `cas` (or the client) is satisfied by the warm cache and
///   proves presence, not durability;
/// - the Pod's fetcher dials the same service.
///
/// These tests used to hand the executor an `S3Storage::local` on a **tempdir of
/// the test host**, which the fetcher could never see. Keeping that would have
/// left a test that passes only because the feed never happened.
///
/// # Two URLs, deliberately
///
/// `SCARAB_TEST_WORKSPACE_URL` is host-facing (the test process is the control
/// plane); `SCARAB_TEST_WORKSPACE_POD_URL` is what a Pod dials, and they
/// differ wherever the test process is outside the cluster: `just test e2e` (local
/// and CI) reaches the release's Depot through a port-forward while Pods use
/// its Service. It defaults to the host URL.
///
/// # Missing configuration is FATAL, not a skip
///
/// This fixture shipped as a triple `else { return }`, and the effect was that
/// seven cases — five of which ran green the week before — reported PASS while
/// executing nothing, because no CI job, recipe or script set the three vars it
/// asks for. `kind/cluster-tests` (since replaced by `e2e/e2e`) was `required-if-run`, so the merge gate saw
/// green for a tier that had gone silent.
///
/// So: once the tier is opted in ([`enter_tier`]), absent workspace configuration
/// **panics**. Mirrors `SCARAB_TEST_REQUIRE_PG` in
/// `crates/scarab-server/tests/server/common/mod.rs` — with one deliberate difference:
/// there is no second opt-out var, because a second var is how this failed the
/// first time.
pub(crate) struct WorkspaceFixture {
    /// The tiered READ handle (warm = the service, cold = the object store,
    /// fall-through) — `with_workspace_cas`, and the test's ordinary readback.
    pub(crate) cas: std::sync::Arc<dyn scarab_storage::Cas>,
    /// The Depot client, concrete — `with_workspace_depot`: the drain-record
    /// GET (the in-Pod helper posts it) and the awaited archival `flush`.
    pub(crate) depot: std::sync::Arc<scarab_workspace_client::WorkspaceClient>,
    /// COLD ONLY — no warm tier, no fall-through — held CONCRETELY, because
    /// since ADR-0067 durable content lives in PACKS, which only the
    /// adapter's pack primitives (`list_objects` / `pack_index` /
    /// `get_range`) can read: the `Cas` port's `tree_entries`/`get_blob` see
    /// loose objects only, and a drain writes none.
    pub(crate) cold: std::sync::Arc<scarab_storage_s3::S3Storage>,
    /// What the Step Pod's fetcher is told.
    pub(crate) fetch: scarab_executor_k8s::WorkspaceFetch,
}

/// A direct handle on the COLD store the tier's Depot archives into, resolved
/// exactly as the Depot resolves its own (`base/config/stores.rs`): `SCARAB_S3_BUCKET` set
/// → S3/MinIO, else the local object dir. Both runners line up by
/// construction, and both are MinIO now (ADR-0067): `just test e2e`, locally and
/// in the CI e2e workflow, exports the e2e mode's bucket (through a
/// port-forward). The LocalDir arm survives for
/// ad-hoc runs against a dir-backed service — its `./.scarab/objects` is
/// relative to the REPO ROOT (the service's cwd there), resolved here from
/// `CARGO_MANIFEST_DIR` because the test binary's own cwd is this crate's
/// directory, not the root.
///
/// Only ever called once the tier is opted in, so a partial S3 config is a
/// wiring bug and panics ([`tier_var`]) — never a silent skip.
fn depot_cold_store() -> std::sync::Arc<scarab_storage_s3::S3Storage> {
    match std::env::var("SCARAB_S3_BUCKET")
        .ok()
        .filter(|v| !v.is_empty())
    {
        Some(bucket) => {
            let endpoint = std::env::var("SCARAB_S3_ENDPOINT").unwrap_or_default();
            let region =
                std::env::var("SCARAB_S3_REGION").unwrap_or_else(|_| "us-east-1".to_string());
            let access_key = tier_var("SCARAB_S3_ACCESS_KEY");
            let secret_key = tier_var("SCARAB_S3_SECRET_KEY");
            std::sync::Arc::new(
                scarab_storage_s3::S3Storage::s3(
                    bucket,
                    &endpoint,
                    &region,
                    Some((&access_key, &secret_key)),
                )
                .expect("cold store handle (S3)"),
            )
        }
        None => {
            let dir = std::env::var("SCARAB_OBJECT_DIR")
                .ok()
                .filter(|v| !v.is_empty())
                .unwrap_or_else(|| format!("{}/../../.scarab/objects", env!("CARGO_MANIFEST_DIR")));
            std::sync::Arc::new(
                scarab_storage_s3::S3Storage::local(&dir).expect("cold store handle (local dir)"),
            )
        }
    }
}

/// Only ever called after [`enter_tier`], so absent configuration panics.
pub(crate) fn workspace_fixture() -> WorkspaceFixture {
    let vars = [
        "SCARAB_TEST_WORKSPACE_URL",
        "SCARAB_TEST_WORKSPACE_SECRET",
        "SCARAB_TEST_WSFETCH_IMAGE",
    ];
    let missing: Vec<&str> = vars
        .iter()
        .copied()
        .filter(|v| std::env::var(v).map(|s| s.is_empty()).unwrap_or(true))
        .collect();
    if !missing.is_empty() {
        // The tier is opted in (`enter_tier` ran first), and nothing may opt a
        // case out of it.
        panic!(
            "live workspace case cannot run, but SCARAB_TEST_KUBE is set — missing: {}.\n\
             Since ADR-0061 s3-feed a Step with `needs:` is provisioned by an init \
             container that dials the workspace service, so a green run without these \
             proves nothing. Wire them up:\n\
             \x20 CI:    .github/workflows/e2e.yml (workspace service + kind-loaded fetcher)\n\
             \x20 local: `just test e2e` sets them against the kind release",
            missing.join(", ")
        );
    }
    let url = std::env::var("SCARAB_TEST_WORKSPACE_URL").expect("checked above");
    let secret = std::env::var("SCARAB_TEST_WORKSPACE_SECRET").expect("checked above");
    let image = std::env::var("SCARAB_TEST_WSFETCH_IMAGE").expect("checked above");
    let pod_url = std::env::var("SCARAB_TEST_WORKSPACE_POD_URL")
        .ok()
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| url.clone());

    // The test process stands in for the control plane, so it mints itself a
    // BROWSE token — not root-limited, because it reads and writes arbitrary
    // snapshots. A Pod never gets one of these; the executor mints each Pod a
    // `read` token scoped to exactly that Step's inputs.
    use scarab_executor_k8s::workspace_token;
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64;
    let token = workspace_token::mint(
        secret.as_bytes(),
        &workspace_token::browse_claims(now + 3_600),
    );
    // ONE client, two jobs — exactly `main.rs`: as `Arc<dyn Cas>` it is the
    // warm tier of the tiered read handle; held concretely it is the drain
    // handle, because the drain needs `flush`.
    let depot = std::sync::Arc::new(scarab_workspace_client::WorkspaceClient::new(&url, token));
    let cold = depot_cold_store();
    let cas: std::sync::Arc<dyn scarab_storage::Cas> =
        std::sync::Arc::new(scarab_storage::tiered::TieredCas::new(
            depot.clone(),
            cold.clone() as _,
            scarab_storage::tiered::WarmReadErrors::FallThrough,
        ));
    WorkspaceFixture {
        cas,
        depot,
        cold,
        fetch: scarab_executor_k8s::WorkspaceFetch {
            url: pod_url,
            token_secret: secret.into_bytes(),
            fetcher_image: image,
            helper_resources: scarab_pipeline::Resources::default(),
            cache_home: None,
        },
    }
}

/// A per-invocation unique run id: live tests re-launch by fence, so a fixed
/// id would re-attach to a leftover Pod from a previous invocation whose CAS
/// (a tempdir) is gone.
pub(crate) fn unique_run(prefix: &str) -> String {
    let t = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis();
    format!("{prefix}-{t}")
}

/// The optional checkout credential for the LIVE clone tests: the repo they
/// clone (this one) may be private, in which case an anonymous clone is
/// SourceUnavailable by design. Set SCARAB_TEST_CLONE_TOKEN (CI: the ambient
/// GITHUB_TOKEN; locally: `gh auth token`) to authenticate; delivery still
/// goes through the tmpfs + GIT_ASKPASS path (ADR-0076 §9), never the URL.
fn clone_credential() -> Option<scarab_engine::ForgeCredential> {
    std::env::var("SCARAB_TEST_CLONE_TOKEN")
        .ok()
        .map(|token| scarab_engine::ForgeCredential {
            username: "x-access-token".into(),
            token,
            minted: false,
        })
}

/// What `lib:scarab-ci::source::clone` renders for its `git` Step (ADR-0076 §9):
/// the clone image, the clone's env, and a forge credential.
pub(crate) fn clone_env(sha: &str, depth: &str) -> Vec<(String, String)> {
    [
        (
            "SCARAB_CLONE_URL",
            "https://github.com/thulasi-ram/scarab-ci.git",
        ),
        ("SCARAB_CLONE_SHA", sha),
        ("SCARAB_CLONE_DEPTH", depth),
        ("SCARAB_CLONE_SUBMODULES", "false"),
        ("SCARAB_CLONE_LFS", "false"),
        ("SCARAB_CLONE_TOKEN_FILE", "/scarab/secrets/forge-token"),
    ]
    .into_iter()
    .map(|(k, v)| (k.to_string(), v.to_string()))
    .collect()
}

pub(crate) fn clone_forge_token() -> Option<scarab_engine::ForgeTokenConfig> {
    Some(scarab_engine::ForgeTokenConfig {
        access: scarab_pipeline::ForgeToken::Read,
        owner: "thulasi-ram".into(),
        name: "scarab-ci".into(),
        read_only: false,
        trusted_library: None,
        credential: clone_credential(),
    })
}

/// A one-step StepRun under a UNIQUE run id (see [`unique_run`]): the fence
/// (run/step/attempt) names the Pod, so a fixed id would re-attach to a
/// leftover Pod from a previous invocation — or collide with a concurrently
/// running sibling test sharing the fixture.
pub(crate) fn step(run_prefix: &str) -> StepRun {
    StepRun {
        check_lane: None,
        key: None,
        run: RunId(unique_run(run_prefix)),
        step: StepId("echo".into()),
        status: StepStatus::Running,
        attempts: vec![Attempt {
            id: AttemptId("a1".into()),
            started_at: Timestamp(0),
            failure: None,
            failure_detail: None,
            outcome: AttemptOutcome::Running,
            exit_code: None,
            allowed_failure: false,
        }],
        needs: vec![],
        gate_kind: None,
    }
}

/// A StepRun fixture for one step of `run` with a single Running attempt `a1`
/// — the shape every live test hand-builds; shared by the Phase-2 cases below.
pub(crate) fn step_run_of(run: &str, step: &str) -> StepRun {
    StepRun {
        check_lane: None,
        key: None,
        run: RunId(run.into()),
        step: StepId(step.into()),
        status: StepStatus::Running,
        attempts: vec![Attempt {
            id: AttemptId("a1".into()),
            started_at: Timestamp(0),
            failure: None,
            failure_detail: None,
            outcome: AttemptOutcome::Running,
            exit_code: None,
            allowed_failure: false,
        }],
        needs: vec![],
        gate_kind: None,
    }
}

/// A busybox StepSpec fixture: `sh -c <cmd>` with the given root grant.
pub(crate) fn busybox_spec(cmd: &str, run_as_root: bool) -> StepSpec {
    StepSpec {
        image: "busybox:latest".into(),
        command: vec!["sh".into(), "-c".into(), cmd.into()],
        env: vec![],
        secrets: vec![],
        secret_inputs: vec![],
        run_as_root,
        run_as_user: None,
        add_capabilities: vec![],
        privileged: false,
        timeout_seconds: Some(600),
        workspace_inputs: vec![],
        workspace_outputs: vec![],
        cache: None,
        forge_token: None,
        sandbox: None,
        registry_auth: None,
        build: None,
        artifacts: vec![],
        placement_profiles: vec![],
        resources: Default::default(),
        k8s_overlay: None,
        service_take: None,
        registry_auth_decided_off: false,
        run_file_roots: Vec::new(),
        org: None,
        project: None,
        identities: Vec::new(),
        identity_targets: Default::default(),
        admitted_identities: Vec::new(),
        library: Default::default(),
        credential_server_token: None,
        resolved_secrets: Default::default(),
        services: Vec::new(),
        uses: Vec::new(),
        matrix_values: Default::default(),
        scope: None,
        check_lane: None,
        allow_failure: None,
    }
}
