//! Attaching a terminal to a running step container.

use super::K8sExecutor;
use crate::names::{fnv1a, pod_name, sanitize_dns, truncate, STEP_CONTAINER};
use crate::status::settle::init_container_running;
use async_trait::async_trait;
use k8s_openapi::api::core::v1::Pod;
use kube::api::{Api, AttachParams};
use scarab_engine::{ExecError, StepRun};

// ---------------------------------------------------------------------------
// Pure helpers (unit-testable without a cluster)
// ---------------------------------------------------------------------------

/// Deterministic Pod name for a step's fence `{run, step, attempt}`. Because it
/// is a pure function of the fence, the same step always maps to the same Pod
/// name across process restarts — which is what makes `launch` re-attach rather
/// than relaunch. A short content hash keeps distinct fences from colliding
/// after DNS-1123 sanitisation, and the whole thing stays within 63 chars.
// ── Debug shell: interactive attach (the debug surface) ────────────────────

/// A live interactive attach to a running step's container: an interactive
/// `sh` with a TTY, for the operator to bridge to a client terminal. Only a
/// *running* step has a live Pod to attach to — step Pods are
/// `restartPolicy: Never` and gone once the step ends.
pub struct AttachIo {
    /// Combined program output (a TTY merges stdout + stderr).
    pub output: std::pin::Pin<Box<dyn tokio::io::AsyncRead + Send>>,
    /// The shell's stdin — client keystrokes go here.
    pub input: std::pin::Pin<Box<dyn tokio::io::AsyncWrite + Send>>,
    /// Keeps the underlying attached process (and its connection task) alive as
    /// long as the caller holds the IO. Opaque so callers need no `kube` types.
    pub _process: Box<dyn std::any::Any + Send>,
}

/// Opens an interactive shell into a *running* step's container — the debug
/// surface. Backends that can't exec return [`ExecError::Unavailable`].
#[async_trait]
pub trait StepAttacher: Send + Sync {
    async fn attach(&self, step: &StepRun) -> Result<AttachIo, ExecError>;
}

impl K8sExecutor {
    /// Open an interactive `sh` (TTY) in `pod`'s step container — the shared
    /// primitive behind both live-attach and debug-pod. A TTY multiplexes
    /// stderr into stdout, so stderr must be off.
    pub(crate) async fn attach_pod(&self, pod: &str) -> Result<AttachIo, ExecError> {
        let pods = self.stream_pods()?;
        let params = AttachParams::default()
            .container(STEP_CONTAINER)
            .stdin(true)
            .stdout(true)
            .stderr(false)
            .tty(true);
        let mut proc = pods
            .exec(pod, ["sh"], &params)
            .await
            .map_err(|e| ExecError::Other(format!("attach to {pod}: {e}")))?;
        let output = proc
            .stdout()
            .ok_or_else(|| ExecError::Other("attach: no stdout stream".into()))?;
        let input = proc
            .stdin()
            .ok_or_else(|| ExecError::Other("attach: no stdin stream".into()))?;
        Ok(AttachIo {
            output: Box::pin(output),
            input: Box::pin(input),
            _process: Box::new(proc),
        })
    }

    /// Poll until `container` (init or main) reaches a running state, or time out.
    pub(crate) async fn wait_container(
        &self,
        pods: &Api<Pod>,
        pod: &str,
        container: &str,
        is_init: bool,
        timeout_secs: u64,
    ) -> Result<(), ExecError> {
        let mut unread = None;
        for _ in 0..(timeout_secs * 5) {
            let read = pods.get(pod).await;
            unread = read.as_ref().err().map(ToString::to_string);
            if let Ok(p) = read {
                let running = if is_init {
                    init_container_running(&p, container)
                } else {
                    p.status
                        .as_ref()
                        .and_then(|s| s.container_statuses.as_ref())
                        .map(|cs| {
                            cs.iter().any(|c| {
                                c.name == container
                                    && c.state
                                        .as_ref()
                                        .and_then(|st| st.running.as_ref())
                                        .is_some()
                            })
                        })
                        .unwrap_or(false)
                };
                if running {
                    return Ok(());
                }
            }
            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        }
        if let Some(error) = unread {
            tracing::warn!(%pod, %error, "waiting for a container: the last read of its Pod failed");
        }
        Err(ExecError::NotStartedInTime {
            unit: format!("container {container} in {pod}"),
            secs: timeout_secs,
        })
    }

    pub(crate) fn debug_pod_name(step: &StepRun) -> String {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.subsec_nanos())
            .unwrap_or(0);
        let slug = truncate(&sanitize_dns(&step.step.0), 32);
        let hash = fnv1a(&format!("{}/{}/{nanos}", step.run.0, step.step.0));
        format!("scarab-debug-{slug}-{hash:08x}")
    }
}

#[async_trait]
impl StepAttacher for K8sExecutor {
    async fn attach(&self, step: &StepRun) -> Result<AttachIo, ExecError> {
        self.attach_pod(&pod_name(step)).await
    }
}
