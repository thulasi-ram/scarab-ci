//! FakeExecutor: a scriptable execution backend.

use std::collections::HashMap;
use std::sync::Mutex;

use async_trait::async_trait;
use scarab_engine::ports::{ExecHandle, ExecState};
use scarab_engine::{ExecError, Executor, RunId, StepRun, StepSpec};

#[derive(Default)]
struct FakeExecState {
    /// Scripted outcomes a test wants `poll` to return, in order.
    scripted: Vec<ExecState>,
    /// What every poll of a handle reports ([`FakeExecutor::settle`]).
    settled: HashMap<String, ExecState>,
    /// The forge credential each launched unit holds (ADR-0076 §9), as the
    /// k8s per-Pod token Secret holds it, until `delete_unit_secrets`.
    forge_credentials: HashMap<String, scarab_engine::MountedForgeCredential>,
    /// Handles the test has declared "dead" (backend lost them).
    dead: Vec<ExecHandle>,
    /// How many times each handle has been launched — proves idempotent
    /// re-attach (a second launch of the same fence does not relaunch).
    launches: HashMap<String, u32>,
    /// Output snapshot each *step* produces, keyed by step id. A stable value
    /// across a step's re-runs models an unchanged output (restart skips its
    /// dependents); changing it models a changed output (dependents cascade).
    outputs: HashMap<String, String>,
    /// The **content identity** each step's output has (ADR-0061 s8), keyed by
    /// step id. Absent means "the backend computed none", which is a real case
    /// (a pre-s8 row) and makes the engine fall back to the root.
    identities: HashMap<String, String>,
    /// Steps whose snapshot ROOT differs per attempt while their CONTENT does
    /// not — the git-bug `945b1f4` shape, see
    /// [`FakeExecutor::set_output_identical_content`].
    churning_roots: std::collections::HashSet<String>,
    /// Named results (ADR-0041) each *step* emits on success, keyed by step id.
    results: HashMap<String, std::collections::BTreeMap<String, serde_json::Value>>,
    /// How each *step*'s results delivery failed, keyed by step id — what
    /// `Executor::results_delivery_failure` answers (git-bug 0cb5895):
    /// `Ok(how)` = it failed, `Err(why)` = it could not be checked. Absent =
    /// delivered (the in-process default).
    delivery_failures: HashMap<String, Result<String, String>>,
    /// Artifacts of record (ADR-0052) each *step* published, keyed by step id —
    /// the harvest the backend reports back once the blobs are in the object
    /// store, which the orchestrator must durably index.
    artifacts: HashMap<String, Vec<scarab_engine::ArtifactMeta>>,
    /// Cache saves (ADR-0065 s1) each *step* reports on success, keyed by
    /// step id — what `Executor::cache_saves` answers.
    cache_saves: HashMap<String, scarab_engine::CacheSaves>,
    /// Why an approval by condition of each gate (by step id) is refused,
    /// as a `gate.resolve` Policy's deny — what
    /// `Executor::check_condition` answers. Absent = allowed. Each call
    /// is recorded in `condition_asks`.
    condition_refusals: HashMap<String, String>,
    /// Each condition `Executor::check_condition` was asked about, with
    /// its gate's step id, in order.
    condition_asks: Vec<(String, scarab_engine::GateCondition)>,
    /// Cache dir → saved root each *step* reports on success, saved under
    /// the key its launch carried (as the k8s backend reads the key back off
    /// the Pod it launched). [`FakeExecutor::set_cache_saves`] wins over it.
    cache_save_roots: HashMap<String, std::collections::BTreeMap<String, String>>,
    /// step id — what `Executor::workspace_provisioning` answers (ticket
    /// 2e1a458): the scripted fan-in collision report a backend would read
    /// back from its fetcher at settle.
    provisioning: HashMap<String, scarab_engine::ProvisioningReport>,
    /// The infra condition each *step* (by id) reports while in flight —
    /// what `Executor::infra_condition` answers (ADR-0068). Absent = the step
    /// is running normally and the backend has nothing to narrate.
    infra_conditions: HashMap<String, scarab_engine::InfraCondition>,
    /// The most recent spec each handle was launched with — lets a test assert
    /// launch-time interpolation (ADR-0041) rewrote `${{ … }}` before launch.
    launched_specs: HashMap<String, StepSpec>,
    /// The upstream steps each handle was last launched with
    /// (`StepRun::needs`), which the k8s backend places the unit by.
    launched_needs: HashMap<String, Vec<scarab_engine::StepId>>,
    /// The cloud identities each handle's refreshes wrote, in call order
    /// (`Executor::refresh_identity_tokens`). A handle whose credentials
    /// `delete_unit_secrets` deleted, or that was never launched, is gone.
    identity_refreshes: HashMap<String, Vec<Vec<scarab_engine::AdmittedCloudIdentity>>>,
    /// Handles whose unit Secrets `delete_unit_secrets` deleted.
    secrets_deleted: std::collections::HashSet<String>,
    /// Shared services launched via `launch_service` (ADR-0058), by handle.
    services_launched: Vec<String>,
    /// Service handles a test has declared ready (their readiness probe passed).
    ready_services: std::collections::HashSet<String>,
    /// Service handles torn down via `teardown_service`, in call order.
    services_torn_down: Vec<String>,
    /// The address each Take's Steps resolve a shared service's name to
    /// (`<name>:<port>`), keyed `{run, name, take}`: one per Take, as the k8s
    /// Service is, never shared between Takes or Runs. A launch creates it and
    /// a teardown removes its own Take's ([`Executor::teardown_service`]).
    service_dns: std::collections::HashSet<(String, String, i64)>,
    /// `{run, name}` of each shared service a Step unit of the Run that
    /// uses it is still running against (a cancelled step Pod in its
    /// termination grace): its teardown keeps the address until the test
    /// releases it (git-bug 4f40f09). Empty unless a test holds one.
    service_consumers: std::collections::HashSet<(String, String)>,
    /// What the next `launch` calls return instead of a handle, in order.
    launch_errors: std::collections::VecDeque<ExecError>,
    /// Remaining number of `launch_service` calls to fail before succeeding
    /// (ADR-0058 launch-error bound, git-bug 6825830). `u32::MAX` models a
    /// poison launch that never recovers; a small N models a transient blip.
    service_launch_failures: u32,
    /// The reason every `launch_service` call is refused with
    /// (`ExecError::Refused`), when set: a policy that denies the service's
    /// unit, which no retry changes.
    service_launch_refusal: Option<String>,
    /// Service handles whose readiness probe should return `Err` — drives a
    /// `reconcile_services` error that is NOT a launch error, for the per-run
    /// tick-isolation test (git-bug 6825830).
    service_ready_failures: std::collections::HashSet<String>,
    /// Remaining number of `cancel` calls to fail before succeeding — drives the
    /// supersede/cancel teardown retry path (git-bug fd6e6d4). `u32::MAX` models
    /// a Pod the backend can never reach (persistent failure → dead-letter); a
    /// small N models a transient API blip that clears on a later reconcile.
    cancel_failures: u32,
    /// Remaining number of `torn_down` checks that answer `false` — a
    /// cancelled unit still in its termination grace (git-bug f22056d).
    lingering_checks: u32,
    /// The same budget for `teardown_service` — the shared-service half of the
    /// cancel teardown, which must retry rather than mark the row torn down over
    /// a Pod that is still up.
    service_teardown_failures: u32,
}

/// An [`Executor`] whose behaviour a test scripts: it can be told that a given
/// handle fails or dies, driving the engine's retry / recovery paths. `launch`
/// is idempotent on the step's fence, mirroring the real executor's re-attach.
pub struct FakeExecutor {
    inner: Mutex<FakeExecState>,
    /// Handles `cancel` was called with (teardown assertions).
    cancelled: Mutex<Vec<String>>,
    /// A one-shot hook the next `launch` awaits before it returns — see
    /// [`during_next_launch`](Self::during_next_launch).
    launch_hook: Mutex<Option<LaunchHook>>,
    /// A one-shot hook the next `poll` awaits — see
    /// [`during_next_poll`](Self::during_next_poll).
    poll_hook: Mutex<Option<LaunchHook>>,
    /// Polls in flight right now, and the most ever in flight at once, for
    /// one handle (git-bug 068cc0b: two replicas driving one unit).
    polls: Mutex<PollCount>,
    /// While true, every poll waits ([`hold_polls`](Self::hold_polls)).
    polls_held: tokio::sync::watch::Sender<bool>,
    /// What `log_source_state` answers ([`Self::set_log_source_state`]).
    log_source_state: Mutex<scarab_engine::LogSourceState>,
    /// What `buildkit_process_sandbox` answers
    /// ([`Self::set_buildkit_process_sandbox`]).
    buildkit_process_sandbox: std::sync::atomic::AtomicBool,
}

#[derive(Default)]
struct PollCount {
    in_flight: HashMap<String, u32>,
    max_in_flight: u32,
    total: u32,
}

/// Work a test runs while a [`FakeExecutor::launch`] is in flight.
pub type LaunchHook =
    Box<dyn FnOnce() -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>> + Send>;

impl FakeExecutor {
    pub fn new() -> Self {
        Self {
            inner: Mutex::new(FakeExecState::default()),
            cancelled: Mutex::new(Vec::new()),
            launch_hook: Mutex::new(None),
            poll_hook: Mutex::new(None),
            polls: Mutex::new(PollCount::default()),
            polls_held: tokio::sync::watch::Sender::new(false),
            log_source_state: Mutex::new(scarab_engine::LogSourceState::Gone),
            buildkit_process_sandbox: std::sync::atomic::AtomicBool::new(false),
        }
    }

    /// Whether this backend's units are made for BuildKit's process
    /// sandbox, as the k8s executor's build Pods are with
    /// `scarab.build.processSandbox` on (default `false`).
    pub fn set_buildkit_process_sandbox(&self, on: bool) {
        self.buildkit_process_sandbox
            .store(on, std::sync::atomic::Ordering::SeqCst);
    }

    /// What `log_source_state` answers from now on (default `Gone`: this
    /// backend has no log source).
    pub fn set_log_source_state(&self, state: scarab_engine::LogSourceState) {
        *self.log_source_state.lock().unwrap() = state;
    }

    /// Run `hook` to completion INSIDE the next `poll`, before it reports
    /// (test seam, like [`during_next_launch`](Self::during_next_launch)):
    /// models a poll that takes long — a workspace drain runs inside the k8s
    /// executor's poll — so a test can act while it is in flight.
    pub fn during_next_poll(&self, hook: LaunchHook) {
        *self.poll_hook.lock().unwrap() = Some(hook);
    }

    /// Make every poll wait, from now until [`release_polls`](Self::release_polls):
    /// steps whose workspaces all take long to save.
    pub fn hold_polls(&self) {
        self.polls_held.send_replace(true);
    }

    /// Let the polls [`hold_polls`](Self::hold_polls) made wait go on.
    pub fn release_polls(&self) {
        self.polls_held.send_replace(false);
    }

    /// How many polls are in flight now, over every handle.
    pub fn polls_in_flight(&self) -> u32 {
        self.polls.lock().unwrap().in_flight.values().sum()
    }

    /// The most polls of ONE handle that were ever in flight at the same
    /// time. More than 1 means two drivers supervised the same unit at once.
    pub fn max_concurrent_polls(&self) -> u32 {
        self.polls.lock().unwrap().max_in_flight
    }

    /// How many polls have started, over every handle.
    pub fn polls_started(&self) -> u32 {
        self.polls.lock().unwrap().total
    }

    /// Run `hook` to completion INSIDE the next `launch`, before it returns
    /// its handle (test seam): models a write another task commits while a
    /// launch is in flight — e.g. a cancel landing, and another replica
    /// draining its teardown, between the launch's last check and the
    /// handle it records (red team A2). Constructs the interleaving instead
    /// of scheduling it.
    pub fn during_next_launch(&self, hook: LaunchHook) {
        *self.launch_hook.lock().unwrap() = Some(hook);
    }

    /// The handles torn down via `cancel`, in call order.
    pub fn cancelled_handles(&self) -> Vec<String> {
        self.cancelled.lock().unwrap().clone()
    }

    /// Push the next outcome `poll` should report.
    pub fn script_outcome(&self, state: ExecState) {
        self.inner.lock().unwrap().scripted.push(state);
    }

    /// Drop the outcomes scripted and not yet polled, so the next one a
    /// test scripts is the next one `poll` reports.
    pub fn clear_scripted_outcomes(&self) {
        self.inner.lock().unwrap().scripted.clear();
    }

    /// What every poll of `handle` reports from now on. Unlike
    /// [`script_outcome`](Self::script_outcome), a poll does not use it up:
    /// a unit that ended keeps its exit code, also for a caller that asks
    /// again.
    pub fn settle(&self, handle: &str, state: ExecState) {
        self.inner
            .lock()
            .unwrap()
            .settled
            .insert(handle.to_string(), state);
    }

    /// Declare that `handle` has died (the backend lost it).
    pub fn kill(&self, handle: ExecHandle) {
        self.inner.lock().unwrap().dead.push(handle);
    }

    /// Set the output snapshot that `step` (by id) produces on success — the hash
    /// `output` reports for any of that step's attempts until reset. Stable across
    /// re-runs = unchanged output; change it to model a changed output.
    pub fn set_output(&self, step: &str, snapshot: &str) {
        self.inner
            .lock()
            .unwrap()
            .outputs
            .insert(step.to_string(), snapshot.to_string());
    }

    /// Model the real k8s backend's shape (ADR-0061 s8, git-bug `945b1f4`): a
    /// step whose **content never changes** but whose **snapshot root does, on
    /// every attempt**.
    ///
    /// That is not a contrivance, it is what a real CAS does. A tree hash covers
    /// each file's mtime, so a producer re-running writes byte-identical content
    /// at a new wall clock and gets a new root every time. Any test that models a
    /// re-run with a *fixed* output string (`set_output`) is deterministic by
    /// construction and can never see the failure that shape caused: the input
    /// signature always changed, so no descendant was ever skipped.
    ///
    /// `identity` is what `Executor::output_identity` reports and what the engine
    /// must compare; the root reported by `output` is derived from the attempt id.
    pub fn set_output_identical_content(&self, step: &str, identity: &str) {
        let mut st = self.inner.lock().unwrap();
        st.outputs.insert(step.to_string(), identity.to_string());
        st.identities.insert(step.to_string(), identity.to_string());
        st.churning_roots.insert(step.to_string());
    }

    /// The cache saves `step` (by id) reports on success (ADR-0065 s1) — what
    /// `Executor::cache_saves` answers for any of that step's attempts.
    pub fn set_cache_saves(&self, step: &str, saves: scarab_engine::CacheSaves) {
        self.inner
            .lock()
            .unwrap()
            .cache_saves
            .insert(step.to_string(), saves);
    }

    /// Refuse every approval by condition of gate `step` (by id) with
    /// `reason`, as a `gate.resolve` Policy's deny would (ADR-0091 §2).
    pub fn refuse_condition(&self, step: &str, reason: &str) {
        self.inner
            .lock()
            .unwrap()
            .condition_refusals
            .insert(step.to_string(), reason.to_string());
    }

    /// The conditions `Executor::check_condition` was asked about, with
    /// their gate's step id, in order.
    pub fn condition_asks(&self) -> Vec<(String, scarab_engine::GateCondition)> {
        self.inner.lock().unwrap().condition_asks.clone()
    }

    /// The cache dirs `step` (by id) saves on success, as `dir → root`:
    /// `Executor::cache_saves` answers them under the key the attempt was
    /// launched with, and answers nothing for an attempt launched with its
    /// cache off.
    pub fn set_cache_save_roots(&self, step: &str, roots: &[(&str, &str)]) {
        self.inner.lock().unwrap().cache_save_roots.insert(
            step.to_string(),
            roots
                .iter()
                .map(|(d, r)| (d.to_string(), r.to_string()))
                .collect(),
        );
    }

    /// Script the [`scarab_engine::ProvisioningReport`] that `step` (by id)
    /// reports at settle (ticket 2e1a458) — what a k8s backend would parse
    /// from the fetch init container's termination summary.
    pub fn set_provisioning(&self, step: &str, report: scarab_engine::ProvisioningReport) {
        self.inner
            .lock()
            .unwrap()
            .provisioning
            .insert(step.to_string(), report);
    }

    /// Script the [`scarab_engine::InfraCondition`] that `step` (by id) reports
    /// while in flight (ADR-0068) — what a k8s backend would read off a Pod that
    /// cannot schedule or cannot pull. Setting it again replaces it; that is how
    /// a test drives a *change* of condition past the observer.
    pub fn set_infra_condition(&self, step: &str, condition: scarab_engine::InfraCondition) {
        self.inner
            .lock()
            .unwrap()
            .infra_conditions
            .insert(step.to_string(), condition);
    }

    /// Clear `step`'s scripted infra condition — the backend now has nothing to
    /// narrate, which is how a wedged step becomes a healthy one.
    pub fn clear_infra_condition(&self, step: &str) {
        self.inner.lock().unwrap().infra_conditions.remove(step);
    }

    /// The content identity `step` reports, independently of its root. Use this
    /// to model "the content changed" while `set_output_identical_content` models
    /// "it did not".
    pub fn set_output_identity(&self, step: &str, identity: &str) {
        self.inner
            .lock()
            .unwrap()
            .identities
            .insert(step.to_string(), identity.to_string());
    }

    /// `(step id, attempt id)` out of a `fake://{run}/{step}/{attempt}` handle.
    fn step_and_attempt(handle: &ExecHandle) -> Option<(String, String)> {
        // `fake://<run>/<step>/<attempt>`: a Step inlined from a library has
        // `/` in its id (`deploy/build`), so the attempt is the last part.
        let rest = handle.0.strip_prefix("fake://")?;
        let (run_and_step, attempt) = rest.rsplit_once('/')?;
        let (_, step) = run_and_step.split_once('/')?;
        Some((step.to_string(), attempt.to_string()))
    }

    /// Set the named results `step` (by id) emits on success (ADR-0041).
    pub fn set_results(
        &self,
        step: &str,
        results: std::collections::BTreeMap<String, serde_json::Value>,
    ) {
        self.inner
            .lock()
            .unwrap()
            .results
            .insert(step.to_string(), results);
    }

    /// Script that `step`'s results delivery failed, `how` being the clause
    /// a backend reports (on k8s: "the results sidecar … exited 1 (Error)").
    pub fn set_results_delivery_failure(&self, step: &str, how: &str) {
        self.inner
            .lock()
            .unwrap()
            .delivery_failures
            .insert(step.to_string(), Ok(how.to_string()));
    }

    /// Script that whether `step`'s results were delivered **could not be
    /// checked** — the backend errors with `why` (on k8s: the Pod is gone).
    pub fn set_results_delivery_unchecked(&self, step: &str, why: &str) {
        self.inner
            .lock()
            .unwrap()
            .delivery_failures
            .insert(step.to_string(), Err(why.to_string()));
    }

    /// Set the artifacts of record `step` (by id) published (ADR-0052) — what a
    /// backend reports from its post-step harvest, blobs already uploaded.
    pub fn set_artifacts(&self, step: &str, artifacts: Vec<scarab_engine::ArtifactMeta>) {
        self.inner
            .lock()
            .unwrap()
            .artifacts
            .insert(step.to_string(), artifacts);
    }

    /// The deterministic handle a step's fence maps to.
    pub fn handle_for(step: &StepRun) -> ExecHandle {
        let attempt = step
            .current_attempt()
            .map(|a| a.id.0.as_str())
            .unwrap_or("0");
        ExecHandle(format!("fake://{}/{}/{}", step.run.0, step.step.0, attempt))
    }

    /// The spec `handle` was most recently launched with (after launch-time
    /// interpolation, ADR-0041), or `None` if it was never launched.
    /// Whether `handle`'s unit still holds a forge credential: launched with
    /// one, and not yet deleted by `delete_unit_secrets`.
    pub fn holds_forge_credential(&self, handle: &ExecHandle) -> bool {
        self.inner
            .lock()
            .unwrap()
            .forge_credentials
            .contains_key(&handle.0)
    }

    /// The cloud identities each refresh of `handle` wrote, in call order.
    pub fn identity_refreshes(
        &self,
        handle: &ExecHandle,
    ) -> Vec<Vec<scarab_engine::AdmittedCloudIdentity>> {
        self.inner
            .lock()
            .unwrap()
            .identity_refreshes
            .get(&handle.0)
            .cloned()
            .unwrap_or_default()
    }

    pub fn launched_spec(&self, handle: &ExecHandle) -> Option<StepSpec> {
        self.inner
            .lock()
            .unwrap()
            .launched_specs
            .get(&handle.0)
            .cloned()
    }

    /// The upstream steps `handle` was last launched with; `None` if it was
    /// never launched.
    pub fn launched_needs(&self, handle: &ExecHandle) -> Option<Vec<scarab_engine::StepId>> {
        self.inner
            .lock()
            .unwrap()
            .launched_needs
            .get(&handle.0)
            .cloned()
    }

    /// How many times the given handle was launched (0 if never).
    pub fn launch_count(&self, handle: &ExecHandle) -> u32 {
        self.inner
            .lock()
            .unwrap()
            .launches
            .get(&handle.0)
            .copied()
            .unwrap_or(0)
    }

    /// The deterministic handle a shared service `{run, take, name}` maps to
    /// (ADR-0058), mirroring the k8s executor's per-run/take/name identity.
    pub fn service_handle(run: &str, take: i64, name: &str) -> ExecHandle {
        ExecHandle(format!("svc://{run}/{take}/{name}"))
    }

    /// Declare that a shared service (by its handle) has passed readiness — the
    /// scheduler's gate-release signal in tests.
    pub fn mark_service_ready(&self, handle: &ExecHandle) {
        self.inner
            .lock()
            .unwrap()
            .ready_services
            .insert(handle.0.clone());
    }

    /// Declare that a previously-ready shared service (by its handle) has DIED —
    /// its readiness probe now fails (ADR-0058 mid-run death). Drives the
    /// scheduler's fail-closed recovery path in tests.
    pub fn mark_service_unready(&self, handle: &ExecHandle) {
        self.inner.lock().unwrap().ready_services.remove(&handle.0);
    }

    /// Make the next `launch` calls return `errors`, in order, and create
    /// nothing.
    pub fn fail_launches(&self, errors: impl IntoIterator<Item = ExecError>) {
        self.inner.lock().unwrap().launch_errors.extend(errors);
    }

    /// Make the next `n` `launch_service` calls return `Err` before any
    /// succeeds (ADR-0058 launch-error bound, git-bug 6825830). `n = u32::MAX`
    /// models a poison launch that never recovers; a small `n` models a
    /// transient/since-fixed error that recovers on a later tick.
    pub fn fail_service_launches(&self, n: u32) {
        self.inner.lock().unwrap().service_launch_failures = n;
    }

    /// Refuse every `launch_service` call with `why`
    /// (`ExecError::Refused`), as a policy that denies the service's unit
    /// does.
    pub fn refuse_service_launches(&self, why: &str) {
        self.inner.lock().unwrap().service_launch_refusal = Some(why.to_string());
    }

    /// Make `service_ready` for `handle` return `Err` — a non-launch
    /// `reconcile_services` error, for the per-run tick-isolation test
    /// (git-bug 6825830).
    pub fn fail_service_ready(&self, handle: &ExecHandle) {
        self.inner
            .lock()
            .unwrap()
            .service_ready_failures
            .insert(handle.0.clone());
    }

    /// Make the next `n` `cancel` calls return `Err` before any succeeds
    /// (git-bug fd6e6d4 teardown-retry). `n = u32::MAX` models a Pod the backend
    /// can never tear down (drives the dead-letter bound); a small `n` models a
    /// transient error that clears on a later reconcile.
    pub fn fail_cancels(&self, n: u32) {
        self.inner.lock().unwrap().cancel_failures = n;
    }

    /// Make the next `n` `torn_down` checks answer `false` — the cancelled
    /// unit is still terminating (a k8s Pod in its grace period; git-bug
    /// f22056d) — before any answers `true`.
    pub fn linger_after_cancel(&self, n: u32) {
        self.inner.lock().unwrap().lingering_checks = n;
    }

    /// Make the next `n` `teardown_service` calls return `Err` before any
    /// succeeds — the shared-service counterpart of [`fail_cancels`](Self::fail_cancels).
    pub fn fail_service_teardowns(&self, n: u32) {
        self.inner.lock().unwrap().service_teardown_failures = n;
    }

    /// Model a Step unit of `run` that uses shared service `name` and is
    /// still running (a cancelled step Pod in its termination grace): until
    /// [`release_service_consumer`](Self::release_service_consumer), a
    /// teardown of that service keeps its address and answers `Ok(false)`.
    pub fn hold_service_consumer(&self, run: &str, name: &str) {
        self.inner
            .lock()
            .unwrap()
            .service_consumers
            .insert((run.to_string(), name.to_string()));
    }

    /// The Step unit [`hold_service_consumer`](Self::hold_service_consumer)
    /// modelled is gone.
    pub fn release_service_consumer(&self, run: &str, name: &str) {
        self.inner
            .lock()
            .unwrap()
            .service_consumers
            .remove(&(run.to_string(), name.to_string()));
    }

    /// Handles of shared services launched via `launch_service`, in call order.
    pub fn launched_services(&self) -> Vec<String> {
        self.inner.lock().unwrap().services_launched.clone()
    }

    /// Handles of shared services torn down via `teardown_service`, in call order.
    pub fn torn_down_services(&self) -> Vec<String> {
        self.inner.lock().unwrap().services_torn_down.clone()
    }

    /// The newest Take of `run` whose address for service `name` is there,
    /// or `None` when no Step could resolve it.
    pub fn service_dns_owner(&self, run: &str, name: &str) -> Option<i64> {
        self.service_addresses(run, name).into_iter().max()
    }

    /// Every Take of `run` whose address for service `name` is there.
    pub fn service_addresses(&self, run: &str, name: &str) -> Vec<i64> {
        let mut takes: Vec<i64> = self
            .inner
            .lock()
            .unwrap()
            .service_dns
            .iter()
            .filter(|(r, n, _)| r == run && n == name)
            .map(|(_, _, take)| *take)
            .collect();
        takes.sort();
        takes
    }

    /// `{run, take, name}` of a [`service_handle`](Self::service_handle).
    fn service_key(handle: &ExecHandle) -> Option<(String, i64, String)> {
        let rest = handle.0.strip_prefix("svc://")?;
        let mut parts = rest.rsplitn(3, '/');
        let name = parts.next()?.to_string();
        let take = parts.next()?.parse().ok()?;
        let run = parts.next()?.to_string();
        Some((run, take, name))
    }
}

impl Default for FakeExecutor {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl Executor for FakeExecutor {
    async fn made_for_process_sandbox(&self, _handle: &ExecHandle) -> Result<bool, ExecError> {
        Ok(self
            .buildkit_process_sandbox
            .load(std::sync::atomic::Ordering::SeqCst))
    }

    async fn launch(&self, step: &StepRun, spec: &StepSpec) -> Result<ExecHandle, ExecError> {
        let hook = self.launch_hook.lock().unwrap().take();
        if let Some(hook) = hook {
            hook().await;
        }
        let handle = Self::handle_for(step);
        let mut st = self.inner.lock().unwrap();
        if let Some(e) = st.launch_errors.pop_front() {
            return Err(e);
        }
        *st.launches.entry(handle.0.clone()).or_insert(0) += 1;
        st.launched_specs.insert(handle.0.clone(), spec.clone());
        st.launched_needs
            .insert(handle.0.clone(), step.needs.clone());
        // A re-drive writes its credential over the unit's, as the k8s
        // executor replaces the Secret.
        if let Some(f) = &spec.forge_token {
            if let Some(c) = &f.credential {
                st.forge_credentials.insert(
                    handle.0.clone(),
                    scarab_engine::MountedForgeCredential {
                        owner: f.owner.clone(),
                        name: f.name.clone(),
                        credential: c.clone(),
                    },
                );
            }
        }
        Ok(handle)
    }

    async fn poll(&self, handle: &ExecHandle) -> Result<ExecState, ExecError> {
        {
            let mut p = self.polls.lock().unwrap();
            p.total += 1;
            let n = p.in_flight.entry(handle.0.clone()).or_default();
            *n += 1;
            let n = *n;
            p.max_in_flight = p.max_in_flight.max(n);
        }
        // Decrements on every exit, including a dropped (cancelled) poll.
        struct Done<'a>(&'a Mutex<PollCount>, String);
        impl Drop for Done<'_> {
            fn drop(&mut self) {
                if let Ok(mut p) = self.0.lock() {
                    if let Some(n) = p.in_flight.get_mut(&self.1) {
                        *n = n.saturating_sub(1);
                    }
                }
            }
        }
        let _done = Done(&self.polls, handle.0.clone());
        let hook = self.poll_hook.lock().unwrap().take();
        if let Some(hook) = hook {
            hook().await;
        }
        let _ = self.polls_held.subscribe().wait_for(|held| !held).await;
        let mut st = self.inner.lock().unwrap();
        if st.dead.contains(handle) {
            return Ok(ExecState::Lost);
        }
        if let Some(state) = st.settled.get(&handle.0) {
            return Ok(state.clone());
        }
        // Consume the next scripted outcome; default to Running while unscripted.
        if st.scripted.is_empty() {
            Ok(ExecState::Running)
        } else {
            Ok(st.scripted.remove(0))
        }
    }

    async fn cancel(&self, handle: &ExecHandle) -> Result<(), ExecError> {
        // Record the attempt first (so `cancelled_handles` counts retries too),
        // then consume one scripted failure if any are budgeted. Mirrors the
        // real adapters: a genuine `Err` (transient API blip) is retryable,
        // whereas an already-gone Pod is folded into `Ok` — never modelled here
        // as an error, since the FakeExecutor has no backend to lose.
        self.cancelled.lock().unwrap().push(handle.0.clone());
        let mut st = self.inner.lock().unwrap();
        if st.cancel_failures > 0 {
            st.cancel_failures = st.cancel_failures.saturating_sub(1);
            return Err(ExecError::Other(format!(
                "scripted cancel failure for {}",
                handle.0
            )));
        }
        Ok(())
    }

    fn unit_handle(&self, step: &StepRun) -> Option<ExecHandle> {
        Some(Self::handle_for(step))
    }

    async fn torn_down(&self, _handle: &ExecHandle) -> Result<bool, ExecError> {
        let mut st = self.inner.lock().unwrap();
        if st.lingering_checks > 0 {
            st.lingering_checks -= 1;
            return Ok(false);
        }
        Ok(true)
    }

    async fn output(&self, handle: &ExecHandle) -> Result<Option<String>, ExecError> {
        let Some((step, attempt)) = Self::step_and_attempt(handle) else {
            return Ok(None);
        };
        let st = self.inner.lock().unwrap();
        let Some(base) = st.outputs.get(&step).cloned() else {
            return Ok(None);
        };
        // A churning step's root is a function of the ATTEMPT, not of its
        // content — deterministic per attempt (so a re-poll of one attempt is
        // stable, as a Pod annotation is) and different across attempts.
        if st.churning_roots.contains(&step) {
            return Ok(Some(format!("{base}@{attempt}")));
        }
        Ok(Some(base))
    }

    async fn output_identity(&self, handle: &ExecHandle) -> Result<Option<String>, ExecError> {
        let Some((step, _)) = Self::step_and_attempt(handle) else {
            return Ok(None);
        };
        Ok(self.inner.lock().unwrap().identities.get(&step).cloned())
    }

    async fn cache_saves(
        &self,
        handle: &ExecHandle,
    ) -> Result<Option<scarab_engine::CacheSaves>, ExecError> {
        let Some((step, _)) = Self::step_and_attempt(handle) else {
            return Ok(None);
        };
        let st = self.inner.lock().unwrap();
        if let Some(saves) = st.cache_saves.get(&step) {
            return Ok(Some(saves.clone()));
        }
        let Some(roots) = st.cache_save_roots.get(&step) else {
            return Ok(None);
        };
        let key = st
            .launched_specs
            .get(&handle.0)
            .and_then(|spec| spec.cache.as_ref())
            .and_then(|cache| cache.key.clone());
        Ok(key.map(|key| scarab_engine::CacheSaves {
            key,
            roots: roots.clone(),
        }))
    }

    async fn gate_refusal(
        &self,
        _gate: &scarab_engine::StepRun,
    ) -> Result<Option<String>, scarab_engine::ExecError> {
        Ok(None)
    }

    async fn plugin_wait_refusal(
        &self,
        _gate: &scarab_engine::StepRun,
    ) -> Result<Option<String>, scarab_engine::ExecError> {
        Ok(None)
    }

    async fn check_condition(
        &self,
        gate: &scarab_engine::StepRun,
        condition: &scarab_engine::GateCondition,
    ) -> Result<scarab_engine::ConditionCheck, scarab_engine::ExecError> {
        let mut st = self.inner.lock().unwrap();
        st.condition_asks
            .push((gate.step.0.clone(), condition.clone()));
        Ok(scarab_engine::ConditionCheck {
            refusal: st.condition_refusals.get(&gate.step.0).cloned(),
            decision: None,
        })
    }

    async fn delete_unit_secrets(&self, handle: &ExecHandle) -> Result<(), ExecError> {
        let mut st = self.inner.lock().unwrap();
        st.forge_credentials.remove(&handle.0);
        st.secrets_deleted.insert(handle.0.clone());
        Ok(())
    }

    async fn refresh_identity_tokens(
        &self,
        step: &scarab_engine::StepRun,
        spec: &scarab_engine::StepSpec,
    ) -> Result<scarab_engine::IdentityRefresh, scarab_engine::ExecError> {
        // Replace, never create: a unit never launched, or whose Secrets
        // were deleted, is gone.
        let handle = Self::handle_for(step);
        let mut st = self.inner.lock().unwrap();
        if !st.launched_specs.contains_key(&handle.0) || st.secrets_deleted.contains(&handle.0) {
            return Ok(scarab_engine::IdentityRefresh::Gone);
        }
        let Some(expires_at) = spec.admitted_identities.iter().map(|a| a.expires_at).min() else {
            return Ok(scarab_engine::IdentityRefresh::Stopped);
        };
        st.identity_refreshes
            .entry(handle.0)
            .or_default()
            .push(spec.admitted_identities.clone());
        Ok(scarab_engine::IdentityRefresh::Replaced { expires_at })
    }

    async fn log_source_state(
        &self,
        _src: &scarab_engine::LogSourceRef,
    ) -> Result<scarab_engine::LogSourceState, ExecError> {
        Ok(self.log_source_state.lock().unwrap().clone())
    }

    async fn infra_condition(
        &self,
        handle: &ExecHandle,
    ) -> Result<Option<scarab_engine::InfraCondition>, ExecError> {
        let Some((step, _)) = Self::step_and_attempt(handle) else {
            return Ok(None);
        };
        Ok(self
            .inner
            .lock()
            .unwrap()
            .infra_conditions
            .get(&step)
            .cloned())
    }

    async fn workspace_provisioning(
        &self,
        handle: &ExecHandle,
    ) -> Result<Option<scarab_engine::ProvisioningReport>, ExecError> {
        let Some((step, _)) = Self::step_and_attempt(handle) else {
            return Ok(None);
        };
        Ok(self.inner.lock().unwrap().provisioning.get(&step).cloned())
    }

    async fn results(
        &self,
        handle: &ExecHandle,
    ) -> Result<std::collections::BTreeMap<String, serde_json::Value>, ExecError> {
        let step = Self::step_and_attempt(handle).map(|(step, _)| step);
        Ok(step
            .and_then(|s| self.inner.lock().unwrap().results.get(&s).cloned())
            .unwrap_or_default())
    }

    async fn results_delivery_failure(
        &self,
        handle: &ExecHandle,
    ) -> Result<Option<String>, ExecError> {
        let Some((step, _)) = Self::step_and_attempt(handle) else {
            return Ok(None);
        };
        match self.inner.lock().unwrap().delivery_failures.get(&step) {
            None => Ok(None),
            Some(Ok(how)) => Ok(Some(how.clone())),
            Some(Err(why)) => Err(ExecError::Other(why.clone())),
        }
    }

    async fn artifacts(
        &self,
        handle: &ExecHandle,
    ) -> Result<Vec<scarab_engine::ArtifactMeta>, ExecError> {
        let step = Self::step_and_attempt(handle).map(|(step, _)| step);
        Ok(step
            .and_then(|s| self.inner.lock().unwrap().artifacts.get(&s).cloned())
            .unwrap_or_default())
    }

    async fn launch_service(
        &self,
        run: &RunId,
        take: i64,
        name: &str,
        _spec: &scarab_pipeline::ServiceSpec,
        _org: Option<&str>,
    ) -> Result<ExecHandle, ExecError> {
        let handle = Self::service_handle(&run.0, take, name);
        let mut st = self.inner.lock().unwrap();
        // Scripted launch failure (git-bug 6825830): consume one budgeted failure
        // and reject *before* recording the launch, so a failed launch never
        // counts as one and the launch-error bound path is exercised.
        if let Some(why) = &st.service_launch_refusal {
            return Err(ExecError::Refused(why.clone()));
        }
        if st.service_launch_failures > 0 {
            st.service_launch_failures = st.service_launch_failures.saturating_sub(1);
            return Err(ExecError::Launch(format!(
                "scripted launch_service failure for {}",
                handle.0
            )));
        }
        // Idempotent on the {run, take, name} fence: record the launch once.
        if !st.services_launched.contains(&handle.0) {
            st.services_launched.push(handle.0.clone());
        }
        // The Take's own address.
        st.service_dns
            .insert((run.0.clone(), name.to_string(), take));
        Ok(handle)
    }

    fn service_unit_handle(&self, run: &RunId, take: i64, name: &str) -> Option<ExecHandle> {
        Some(Self::service_handle(&run.0, take, name))
    }

    async fn service_ready(&self, handle: &ExecHandle) -> Result<bool, ExecError> {
        let st = self.inner.lock().unwrap();
        if st.service_ready_failures.contains(&handle.0) {
            return Err(ExecError::Other(format!(
                "scripted service_ready failure for {}",
                handle.0
            )));
        }
        Ok(st.ready_services.contains(&handle.0))
    }

    async fn teardown_service(&self, handle: &ExecHandle) -> Result<bool, ExecError> {
        // Record the attempt first (so `torn_down_services` counts retries too),
        // then consume one scripted failure if any are budgeted — the same shape
        // as `cancel`: a genuine `Err` is retryable, an already-gone unit is `Ok`.
        let mut st = self.inner.lock().unwrap();
        st.services_torn_down.push(handle.0.clone());
        if st.service_teardown_failures > 0 {
            st.service_teardown_failures = st.service_teardown_failures.saturating_sub(1);
            return Err(ExecError::Other(format!(
                "scripted teardown_service failure for {}",
                handle.0
            )));
        }
        // The Take's own address goes once no Step that uses the service
        // may still run; while one may, the service is stopped and its
        // address kept, as the k8s executor keeps the Service.
        if let Some((run, take, name)) = Self::service_key(handle) {
            let key = (run, name, take);
            if st.service_dns.contains(&key) {
                if st
                    .service_consumers
                    .contains(&(key.0.clone(), key.1.clone()))
                {
                    return Ok(false);
                }
                st.service_dns.remove(&key);
            }
        }
        Ok(true)
    }
}
