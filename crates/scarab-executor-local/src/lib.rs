//! Local-process adapter for the [`scarab_engine::Executor`] port.
//!
//! A **non-production** developer/CLI/test backend (ADR-0036): each step runs as
//! an OS child process via `tokio`'s process support — no Docker, no Kubernetes.
//! Its purpose is a fast laptop inner loop (`scarab run`) and driving the real
//! engine end-to-end in tests without a cluster. Production execution is
//! Kubernetes-only (ADR-0005); this adapter is never a deployment backend.
//!
//! Semantics (deliberately narrower than the k8s adapter, per ADR-0036):
//! - **Idempotent on the fence *within a process*.** Relaunching the same
//!   `{run, step, attempt}` re-attaches to the tracked child rather than spawning
//!   a second one. Surviving a control-plane *restart* is the k8s adapter's job:
//!   after a local restart the child is untracked, so `poll` reports `Lost` and
//!   the orchestrator relaunches (ADR-0020).
//! - **No content-addressed workspace.** `output` returns `None`; workspace CAS
//!   is the k8s post-step path. Each step runs in its own temp working dir.

use std::collections::HashMap;
use std::sync::Mutex;

use async_trait::async_trait;
use tokio::process::{Child, Command};

use scarab_engine::ports::{ExecHandle, ExecState, FailureClass};
use scarab_engine::{ExecError, Executor, StepRun, StepSpec};

/// A tracked child: still running (with its ADR-0047 kill-timer deadline), or
/// finished with an observed state.
enum Proc {
    Running {
        child: Child,
        /// The kill-timer deadline (ADR-0047): once passed, `poll` kills the
        /// child and reports a `Timeout` failure — the local mirror of the
        /// kubelet's `activeDeadlineSeconds`.
        deadline: std::time::Instant,
    },
    Done(ExecState),
}

/// The global default step deadline in seconds (ADR-0047).
pub const DEFAULT_STEP_TIMEOUT_SECS: u32 = 3_600;

/// A local-process executor. Steps run as OS child processes; launched children
/// are tracked by their fence handle so a relaunch re-attaches (idempotency).
pub struct LocalExecutor {
    procs: Mutex<HashMap<String, Proc>>,
    /// Global default step deadline (ADR-0047), when a step declares none.
    default_step_timeout_secs: u32,
}

impl LocalExecutor {
    pub fn new() -> Self {
        Self {
            procs: Mutex::new(HashMap::new()),
            default_step_timeout_secs: DEFAULT_STEP_TIMEOUT_SECS,
        }
    }

    /// Override the global default step deadline (ADR-0047).
    pub fn with_default_step_timeout_secs(mut self, secs: u32) -> Self {
        self.default_step_timeout_secs = secs;
        self
    }

    /// The deterministic handle a step's fence `{run, step, attempt}` maps to — a
    /// pure function of the fence, so the same step always maps to the same handle
    /// (what makes `launch` re-attach rather than relaunch).
    pub fn handle_for(step: &StepRun) -> ExecHandle {
        let attempt = step
            .current_attempt()
            .map(|a| a.id.0.as_str())
            .unwrap_or("0");
        ExecHandle(format!(
            "local://{}/{}/{}",
            step.run.0, step.step.0, attempt
        ))
    }

    /// The per-step working directory for a handle — a pure function of the fence
    /// (the run is the first segment of `local://<run>/<step>/<attempt>`), so
    /// `results` can find where `launch` ran the step.
    fn workdir_for(handle: &ExecHandle) -> Option<std::path::PathBuf> {
        let run = handle.0.strip_prefix("local://")?.split('/').next()?;
        Some(
            std::env::temp_dir()
                .join("scarab-local")
                .join(sanitize(run))
                .join(sanitize(&handle.0)),
        )
    }

    /// The results directory inside a step's workdir (ADR-0008/0041): the step
    /// writes `<name>.json` files here and the orchestrator reads them back.
    fn results_dir(workdir: &std::path::Path) -> std::path::PathBuf {
        workdir.join("scarab").join("results")
    }

    /// The secrets directory inside a step's workdir (ADR-0014): one file
    /// per secret, removed when the step's process is seen to end.
    fn secrets_dir(workdir: &std::path::Path) -> std::path::PathBuf {
        workdir.join("scarab").join("secrets")
    }

    /// Remove a finished step's secret files. Best-effort: a dir that was
    /// never written is fine.
    fn remove_secrets(handle: &ExecHandle) {
        if let Some(workdir) = Self::workdir_for(handle) {
            let _ = std::fs::remove_dir_all(Self::secrets_dir(&workdir));
        }
    }
}

/// Write each resolved secret of `spec` as `<dir>/<name>`: the directory
/// `0700` and each file `0600`, so only the step's own user reads them.
fn write_secret_files(dir: &std::path::Path, spec: &StepSpec) -> std::io::Result<()> {
    use std::io::Write;
    std::fs::create_dir_all(dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
    }
    for (name, value) in spec.resolved_secrets.iter() {
        // The Pipeline check allows only plain file names; refuse anything
        // else here too rather than write outside the directory.
        if name.is_empty() || name.starts_with('.') || name.contains(['/', '\\']) {
            return Err(std::io::Error::other(format!(
                "secret `{name}` is not a plain file name"
            )));
        }
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create(true).truncate(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        options.open(dir.join(name))?.write_all(value)?;
    }
    Ok(())
}

impl Default for LocalExecutor {
    fn default() -> Self {
        Self::new()
    }
}

/// Map a finished process's exit status to an [`ExecState`], classifying the
/// failure (ADR-0047): a non-zero exit code is the step's own verdict (`Step`);
/// a signal kill (`code() == None` on unix) means the platform — not the step's
/// logic — ended a *started* process, so it is post-start `Infra`.
fn state_of(status: std::process::ExitStatus) -> ExecState {
    if status.success() {
        ExecState::Succeeded
    } else {
        let exit_code = status.code();
        let class = match exit_code {
            Some(_) => FailureClass::Step,
            None => FailureClass::Infra {
                never_started: false,
            },
        };
        ExecState::Failed {
            exit_code,
            class,
            cause: None,
        }
    }
}

#[async_trait]
impl Executor for LocalExecutor {
    async fn results_delivery_failure(
        &self,
        _handle: &ExecHandle,
    ) -> Result<Option<String>, ExecError> {
        // The local backend hands results over in-process (`results`): there
        // is no delivery leg that could fail apart from the step. REQUIRED
        // method, so this None is a decision the compiler saw.
        Ok(None)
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

    /// The Policies an approval by condition passes are the server's, which
    /// wraps this backend; the backend itself refuses none.
    async fn check_condition(
        &self,
        _gate: &scarab_engine::StepRun,
        _condition: &scarab_engine::GateCondition,
    ) -> Result<scarab_engine::ConditionCheck, scarab_engine::ExecError> {
        Ok(Default::default())
    }

    async fn infra_condition(
        &self,
        _handle: &ExecHandle,
    ) -> Result<Option<scarab_engine::InfraCondition>, ExecError> {
        // The local backend runs the step as a child process: there is no
        // scheduler to reject it, no image to pull, and no node to be too small
        // — so it has no infra plane to narrate. REQUIRED method, so this None
        // is a decision the compiler saw.
        Ok(None)
    }

    async fn delete_unit_secrets(&self, _handle: &ExecHandle) -> Result<(), ExecError> {
        // The local executor stores no per-unit Secret: secrets are files
        // under a temporary directory removed with the step process.
        Ok(())
    }

    async fn refresh_identity_tokens(
        &self,
        _step: &scarab_engine::StepRun,
        _spec: &scarab_engine::StepSpec,
    ) -> Result<scarab_engine::IdentityRefresh, ExecError> {
        // The local executor writes no cloud identity token: there is no
        // file to replace.
        Ok(scarab_engine::IdentityRefresh::Gone)
    }

    async fn log_source_state(
        &self,
        _src: &scarab_engine::LogSourceRef,
    ) -> Result<scarab_engine::LogSourceState, ExecError> {
        // No log source: the child inherits the server's stdio.
        Ok(scarab_engine::LogSourceState::Gone)
    }

    async fn workspace_provisioning(
        &self,
        _handle: &ExecHandle,
    ) -> Result<Option<scarab_engine::ProvisioningReport>, ExecError> {
        // The local backend has no fan-in sensor: it has no workspace CAS leg
        // at all (parity explicitly deferred), so there is nothing to report.
        // REQUIRED method, so this None is a decision the compiler saw.
        Ok(None)
    }

    async fn launch(&self, step: &StepRun, spec: &StepSpec) -> Result<ExecHandle, ExecError> {
        let handle = Self::handle_for(step);

        // Re-attach: if this fence already has a tracked child (a prior launch we
        // may not have observed completing), adopt it instead of spawning again.
        {
            let procs = self.procs.lock().unwrap();
            if procs.contains_key(&handle.0) {
                return Ok(handle);
            }
        }

        // A forge credential is delivered as files on a tmpfs Secret volume
        // mounted into one container (ADR-0076 §9). A host process has no
        // such boundary: refuse with direction, never run without it or with
        // the token where other processes can read it.
        if spec.forge_token.is_some() {
            return Err(ExecError::Launch(
                "a step with `forge_token` requires the k8s executor (the token is mounted as \
                 files into the step's own container, ADR-0076 §9); the local backend cannot \
                 deliver it"
                    .into(),
            ));
        }
        // A Run's file input reaches a Step only through the k8s executor's
        // Workspace fetch (ADR 0096 §4). A host process has no Workspace:
        // refuse rather than run the Step without its file.
        if !spec.run_file_roots.is_empty() {
            return Err(ExecError::Launch(
                "this step receives a file input of its Run, and file inputs need the k8s \
                 executor's Workspace; the local backend has none"
                    .into(),
            ));
        }
        // A sandbox is a Pod shape (ADR-0018, amendment of 2026-11-12), and a
        // registry credential is a file mounted into one container: a host
        // process has neither boundary.
        if let Some(sandbox) = &spec.sandbox {
            return Err(ExecError::Launch(format!(
                "a step with `security.sandbox: {}` requires the k8s executor; the local \
                 backend runs host processes and has no sandbox",
                sandbox.sandbox.as_str()
            )));
        }
        if spec.registry_auth.is_some() {
            return Err(ExecError::Launch(
                "a step with `registry_auth` requires the k8s executor (the credential is \
                 mounted as a file into the step's own container); the local backend cannot \
                 deliver it"
                    .into(),
            ));
        }
        // Sidecar services (ADR-0058) co-locate an author-supplied container image
        // in the step's Pod (localhost-reachable, restricted baseline). The
        // host-process backend runs a bare command, not a container image, so it
        // cannot honor a sidecar — fail with direction, never a silent no-service
        // run. Same Pod-shaped contract as forge_token/build above.
        if !spec.services.is_empty() {
            return Err(ExecError::Launch(
                "sidecar services require the k8s executor (a co-located container in \
                 the step's Pod, ADR-0058); the local backend runs bare host processes \
                 and has no sidecar support"
                    .into(),
            ));
        }
        // The step contract is an OCI image + command; locally there is no image,
        // so a command is required (ADR-0036).
        let (program, args) = spec
            .command
            .split_first()
            .ok_or_else(|| ExecError::Launch("local executor requires a command".into()))?;

        // Each step gets its own temp working dir (no shared workspace in v1).
        let workdir = std::env::temp_dir()
            .join("scarab-local")
            .join(sanitize(&step.run.0))
            .join(sanitize(&handle.0));
        std::fs::create_dir_all(&workdir)
            .map_err(|e| ExecError::Launch(format!("workdir: {e}")))?;
        // Results channel (ADR-0008/0041): the step writes `<name>.json` files
        // under `$SCARAB_RESULTS`, read back on success as named results.
        let results_dir = Self::results_dir(&workdir);
        std::fs::create_dir_all(&results_dir)
            .map_err(|e| ExecError::Launch(format!("results dir: {e}")))?;

        // Secrets (ADR-0014): one file per secret in a per-attempt directory,
        // the host-process stand-in for the k8s `/scarab/secrets` tmpfs
        // mount, named by `$SCARAB_SECRETS`. An `env: true` secret is also
        // an env var. A host process cannot mount at `/scarab/secrets`.
        let secrets_dir = Self::secrets_dir(&workdir);
        if !spec.resolved_secrets.is_empty() {
            if let Err(e) = write_secret_files(&secrets_dir, spec) {
                let _ = std::fs::remove_dir_all(&secrets_dir);
                return Err(ExecError::Launch(format!("secrets dir: {e}")));
            }
        }

        let mut cmd = Command::new(program);
        cmd.args(args)
            .current_dir(&workdir)
            .kill_on_drop(true)
            .env_clear()
            .envs(std::env::vars()) // inherit PATH etc. for a usable dev shell
            .envs(spec.env.iter().map(|(k, v)| (k.clone(), v.clone())));
        if !spec.resolved_secrets.is_empty() {
            // The same rule the launch decorator applies: an `env: true`
            // secret must be text.
            if let Some(name) = spec.resolved_secrets.first_non_text_env(&spec.secrets) {
                let _ = std::fs::remove_dir_all(&secrets_dir);
                return Err(ExecError::Refused(format!(
                    "secret `{name}` is not UTF-8 text, so it cannot be an environment variable"
                )));
            }
            cmd.env("SCARAB_SECRETS", &secrets_dir);
            for (key, value) in spec.resolved_secrets.iter() {
                if spec.secrets.iter().any(|s| s.env && &s.name == key) {
                    cmd.env(key, String::from_utf8_lossy(value).as_ref());
                }
            }
        }
        // Fence env vars (cooperating idempotency, ADR-0021), mirroring k8s.
        cmd.env("SCARAB_RUN", &step.run.0)
            .env("SCARAB_STEP", &step.step.0)
            .env(
                "SCARAB_ATTEMPT",
                step.current_attempt()
                    .map(|a| a.id.0.as_str())
                    .unwrap_or("0"),
            )
            .env("SCARAB_RESULTS", &results_dir);

        let child = match cmd.spawn() {
            Ok(child) => child,
            Err(e) => {
                // No process will end to trigger the cleanup: remove the
                // secret files now.
                let _ = std::fs::remove_dir_all(&secrets_dir);
                return Err(ExecError::Launch(format!("spawn `{program}`: {e}")));
            }
        };

        // Kill-timer deadline (ADR-0047): the step's authored timeout or the
        // configured global default.
        let deadline = std::time::Instant::now()
            + std::time::Duration::from_secs(
                spec.timeout_seconds
                    .unwrap_or(self.default_step_timeout_secs) as u64,
            );
        self.procs
            .lock()
            .unwrap()
            .insert(handle.0.clone(), Proc::Running { child, deadline });
        Ok(handle)
    }

    async fn poll(&self, handle: &ExecHandle) -> Result<ExecState, ExecError> {
        let mut procs = self.procs.lock().unwrap();
        match procs.get_mut(&handle.0) {
            // Never launched here / lost across a restart — the orchestrator relaunches.
            None => Ok(ExecState::Lost),
            Some(Proc::Done(state)) => Ok(state.clone()),
            Some(slot @ Proc::Running { .. }) => {
                let Proc::Running { child, deadline } = slot else {
                    unreachable!()
                };
                match child.try_wait() {
                    Ok(Some(status)) => {
                        let state = state_of(status);
                        *slot = Proc::Done(state.clone());
                        Self::remove_secrets(handle);
                        Ok(state)
                    }
                    // Kill-timer (ADR-0047): past the deadline, kill the child
                    // and report a classified Timeout — the local mirror of
                    // the kubelet's activeDeadlineSeconds.
                    Ok(None) if std::time::Instant::now() >= *deadline => {
                        let _ = child.start_kill();
                        let state = ExecState::Failed {
                            exit_code: None,
                            class: FailureClass::Timeout,
                            cause: None,
                        };
                        *slot = Proc::Done(state.clone());
                        Self::remove_secrets(handle);
                        Ok(state)
                    }
                    Ok(None) => Ok(ExecState::Running),
                    Err(e) => Err(ExecError::Other(format!("try_wait: {e}"))),
                }
            }
        }
    }

    async fn cancel(&self, handle: &ExecHandle) -> Result<(), ExecError> {
        let mut procs = self.procs.lock().unwrap();
        if let Some(Proc::Running { child, .. }) = procs.get_mut(&handle.0) {
            // Best-effort kill; `kill_on_drop` also reaps if the slot is dropped.
            // A cancel is the platform ending a started process (ADR-0047).
            let _ = child.start_kill();
            Self::remove_secrets(handle);
            procs.insert(
                handle.0.clone(),
                Proc::Done(ExecState::Failed {
                    exit_code: None,
                    class: FailureClass::Infra {
                        never_started: false,
                    },
                    cause: None,
                }),
            );
        }
        Ok(())
    }

    fn unit_handle(&self, step: &StepRun) -> Option<ExecHandle> {
        Some(Self::handle_for(step))
    }

    /// `cancel` SIGKILLs the process (`start_kill`) — there is no termination
    /// grace in which it could go on acting — and drops its slot, whose
    /// `kill_on_drop` reaps it. So once `cancel` returned, nothing of the
    /// unit runs on; an unknown handle has nothing running either.
    async fn torn_down(&self, _handle: &ExecHandle) -> Result<bool, ExecError> {
        Ok(true)
    }

    // `output` uses the port default (`None`): no workspace CAS locally (ADR-0036).

    /// Read the step's named results (ADR-0041) from its results dir: every
    /// `<name>.json` file becomes result `<name>` with the file's parsed JSON
    /// value. An absent dir (the step emitted nothing) yields an empty map.
    /// A file not read (see [`Self::scan_results`]) is logged naming the Run,
    /// the Step and the file, and listed by
    /// [`results_skipped`](Executor::results_skipped), which the scheduler
    /// says on the Step (git-bug 869e9e3, RS1), as the k8s sidecar's list is;
    /// a result the step declares and did not deliver fails the step at
    /// settle.
    async fn results(
        &self,
        handle: &ExecHandle,
    ) -> Result<std::collections::BTreeMap<String, serde_json::Value>, ExecError> {
        let (out, skipped) = Self::scan_results(handle);
        let mut fence = handle.0.trim_start_matches("local://").splitn(3, '/');
        let (run, step) = (
            fence.next().unwrap_or_default(),
            fence.next().unwrap_or_default(),
        );
        for (file, why) in skipped
            .misnamed
            .iter()
            .map(|f| (f, "a result is read only from a file named `<name>.json`"))
            .chain(
                skipped
                    .invalid
                    .iter()
                    .map(|f| (f, "it does not hold valid JSON")),
            )
        {
            tracing::warn!(
                run,
                step,
                file = %file,
                "a file in the step's results directory is not read: {why}"
            );
        }
        Ok(out)
    }

    async fn results_skipped(
        &self,
        handle: &ExecHandle,
    ) -> Result<scarab_engine::SkippedResults, ExecError> {
        Ok(Self::scan_results(handle).1)
    }

    /// No artifacts are collected locally; the start-up warning says so.
    fn collects_artifacts(&self) -> bool {
        false
    }
}

impl LocalExecutor {
    /// The results in `handle`'s results dir, and the entries not read as
    /// one: a sub-directory (listed as `<dir>/`), a dotfile, a name not
    /// `<name>.json` (misnamed), or a `<name>.json` that cannot be read or
    /// does not hold valid JSON (invalid), as the k8s sidecar lists them.
    fn scan_results(
        handle: &ExecHandle,
    ) -> (
        std::collections::BTreeMap<String, serde_json::Value>,
        scarab_engine::SkippedResults,
    ) {
        let mut out = std::collections::BTreeMap::new();
        let mut skipped = scarab_engine::SkippedResults::default();
        let Some(workdir) = Self::workdir_for(handle) else {
            return (out, skipped);
        };
        let Ok(entries) = std::fs::read_dir(Self::results_dir(&workdir)) else {
            return (out, skipped); // no results emitted
        };
        let mut entries: Vec<_> = entries.flatten().collect();
        entries.sort_by_key(|e| e.file_name());
        for entry in entries {
            let path = entry.path();
            let file = entry.file_name().to_string_lossy().into_owned();
            if path.is_dir() {
                skipped.misnamed.push(format!("{file}/"));
                continue;
            }
            let name = file
                .strip_suffix(".json")
                .filter(|n| !n.is_empty() && !file.starts_with('.') && path.is_file());
            let Some(name) = name else {
                skipped.misnamed.push(file);
                continue;
            };
            let value = std::fs::read(&path)
                .ok()
                .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok());
            match value {
                Some(value) => {
                    out.insert(name.to_string(), value);
                }
                None => skipped.invalid.push(file),
            }
        }
        (out, skipped)
    }
}

/// Sanitize a fence component into a filesystem-safe path segment.
fn sanitize(s: &str) -> String {
    s.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect()
}
