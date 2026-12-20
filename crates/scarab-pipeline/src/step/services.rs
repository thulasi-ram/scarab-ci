//! A Step's sidecar services and a Pipeline's shared services.

use super::is_false;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// A **sidecar service** (ADR-0058): a throwaway backing container co-located
/// inside the declaring Step's Pod, reachable at `localhost:<port>`, alive only
/// for that one Step's execution. It reuses ADR-0042's native-sidecar machinery
/// and is **fenced by inheritance** — it shares the Step's Attempt identity and
/// teardown, dies with the Pod, and is re-created fresh on every Attempt. A
/// service is **not** a `needs`-able DAG node: it is infrastructure *for* a Step,
/// not a Step (no id, no exit code, no Attempt of its own). Its image is
/// author-supplied and no more trusted than a step image — it runs under the
/// ADR-0039 restricted baseline; the `run-as-root` self-service grant applies.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ServiceSpec {
    /// The OCI image (e.g. `postgres:16`). Serde-defaulted so an absent image
    /// surfaces as a validation diagnostic, not a parse error.
    #[serde(default)]
    pub image: String,
    /// Optional command (entrypoint) override — the image default when empty.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub command: Vec<String>,
    /// Optional args appended after the command/entrypoint.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub args: Vec<String>,
    /// Environment for the service container, authored as a map
    /// (`env: { POSTGRES_PASSWORD: test }`).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub env: BTreeMap<String, String>,
    /// Container ports the service listens on (all reachable at `localhost:<p>`).
    /// The **first** port is the default target of a `tcp` readiness probe.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ports: Vec<u16>,
    /// Optional readiness probe: gates the Step's **main** container start until
    /// the service is ready (ADR-0058). Absent = a TCP-connect on the first
    /// declared [`port`](ServiceSpec::ports); if no port is declared either, the
    /// main container starts immediately (no gate).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ready: Option<ReadyProbe>,
    /// Pin the service image's built-in **non-root** uid (e.g. `999` for the
    /// official `postgres` image) so the service starts under the restricted
    /// baseline without any grant. Applied as the container
    /// `runAsUser`/`runAsGroup` AND the Pod-level `fsGroup`, so the service's
    /// `emptyDir` data volume is group-writable — the standard k8s non-root
    /// pattern (ADR-0058 governance). Ignored when [`run_as_root`](Self::run_as_root).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_as_user: Option<u32>,
    /// Self-service escape hatch (mirrors [`StepSecurity::run_as_root`](super::StepSecurity::run_as_root)): run the
    /// service as uid 0. Sandbox-bound — caps-dropped, unprivileged,
    /// seccomp-confined — so root here does not escape. Default `false`: the
    /// restricted non-root baseline. Deliberately *not* the default path.
    #[serde(default, skip_serializing_if = "is_false")]
    pub run_as_root: bool,
}

impl ServiceSpec {
    /// Whether the service runs as uid 0, by `run_as_root: true` or by
    /// `run_as_user: 0`: one self-service request, which the executor applies
    /// without `runAsNonRoot` (as [`StepSecurity::runs_as_root`](super::StepSecurity::runs_as_root) for a Step).
    pub fn runs_as_root(&self) -> bool {
        self.run_as_root || self.run_as_user == Some(0)
    }
}

/// A service's `run_as_root: true` beside a non-zero `run_as_user`: a
/// diagnostic, as for a Step's `security` block. `run_as_user: 0` is the
/// `run_as_root` request, so `run_as_root: true` with `run_as_user: 0` agree
/// and compile, as the pair did before this check.
pub(crate) fn validate_service_uid(svc: &ServiceSpec, what: &str, diagnostics: &mut Vec<String>) {
    if svc.run_as_root && svc.run_as_user.is_some_and(|uid| uid != 0) {
        diagnostics.push(format!(
            "{what}: a service's non-zero `run_as_user` contradicts its `run_as_root: true` \
             (`run_as_user: 0` is the same request as `run_as_root: true`)"
        ));
    }
}

/// A sidecar service's readiness probe (ADR-0058), authored as a one-key map:
/// `tcp` is the default form (`ready: { tcp: 5432 }`); `exec`
/// (`ready: { exec: [pg_isready] }`) and `http` (`ready: { http: { port, path } }`)
/// are also allowed. Exactly one form must be set (enforced by [`validate`]).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReadyProbe {
    /// Ready when a TCP connection to this port succeeds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tcp: Option<u16>,
    /// Ready when this command, run inside the service container, exits 0.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub exec: Vec<String>,
    /// Ready on a 2xx/3xx from an HTTP GET.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub http: Option<HttpReady>,
}

impl ReadyProbe {
    /// How many probe forms this authored probe sets (must be exactly 1).
    pub(crate) fn forms_set(&self) -> usize {
        self.tcp.is_some() as usize
            + (!self.exec.is_empty()) as usize
            + self.http.is_some() as usize
    }
}

/// The `http` form of a [`ReadyProbe`] (ADR-0058).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HttpReady {
    /// Port to GET.
    pub port: u16,
    /// Request path (default `/`).
    #[serde(default = "default_http_path")]
    pub path: String,
}

fn default_http_path() -> String {
    "/".to_string()
}

/// A **shared service** (ADR-0058): a pipeline-level, Run-scoped standalone
/// service instance that Steps opt into via [`StepSpec::uses`](super::StepSpec::uses). It reuses the
/// slice-1 [`ServiceSpec`] shape (image/command/args/env/ports/`ready:`) and adds
/// the `name` that becomes both the opt-in key and the hostname a consuming
/// Step resolves through its Pod's hosts file (`<name>:<port>`). Distinct from a per-Step sidecar: a shared service is a
/// standalone Pod + k8s Service reachable across Pods (scoped by NetworkPolicy to
/// the opt-in Pods only), born eagerly at Run start and torn down at Run/Take
/// terminal — a fresh instance per Take, never shared across Takes. It is **not**
/// a `needs`-able DAG node and is explicitly *unfenced* external state.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct SharedServiceSpec {
    /// The service name — the opt-in key a Step names in `uses:` and the cluster
    /// DNS hostname (`<name>:<port>`). Must be non-empty, unique across the
    /// pipeline's services, and DNS-label-safe (enforced by [`validate`]).
    #[serde(default)]
    pub name: String,
    /// The reused slice-1 service shape (image/command/args/env/ports/`ready:`).
    #[serde(flatten)]
    pub spec: ServiceSpec,
}

/// Hand-written because `flatten` and `deny_unknown_fields` are mutually
/// exclusive in serde, in a way that fails **open**: serde's flatten machinery
/// forwards only the keys the flattened struct declares, so a stray key on a
/// shared service never reaches [`ServiceSpec`]'s `deny_unknown_fields` and is
/// silently dropped. That is the exact silent facade the attribute exists to
/// stop, and this is the one level of the schema where the derive could not
/// deliver it.
///
/// So `name` is lifted off first and the remainder handed to [`ServiceSpec`]
/// itself, which keeps ONE authority for what a service may declare: a field
/// added there is accepted here the same day, with no second list to drift
/// (`a_shared_service_accepts_every_field_a_sidecar_service_declares` holds
/// that).
impl<'de> Deserialize<'de> for SharedServiceSpec {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        use serde::de::Error as _;
        let mut value = serde_json::Value::deserialize(deserializer)?;
        let name = {
            let map = value
                .as_object_mut()
                .ok_or_else(|| D::Error::custom("a shared service must be a map"))?;
            match map.remove("name") {
                // Absent stays a validation diagnostic ("service has no name"),
                // not a parse error — the same choice `ServiceSpec` makes for a
                // missing `image`.
                None | Some(serde_json::Value::Null) => String::new(),
                Some(serde_json::Value::String(s)) => s,
                Some(other) => {
                    return Err(D::Error::custom(format!(
                        "shared service `name` must be a string, found `{other}`"
                    )))
                }
            }
        };
        let spec = ServiceSpec::deserialize(value).map_err(D::Error::custom)?;
        Ok(SharedServiceSpec { name, spec })
    }
}
