//! A Step's compute resources and the ceiling on its timeout.

use serde::{Deserialize, Serialize};

/// The ceiling on a step's `timeout:`, in seconds — 23 hours (ticket 16a7768
/// item 3).
///
/// Not arbitrary: the workspace token a step Pod's drain authenticates with
/// expires at `min(timeout + grace, 24h)`
/// (`scarab_executor_k8s::workspace_token::expiry_for`; a compile-time assert
/// there ties the numbers). A timeout past the ceiling would let a step
/// **outlive its own drain credential**: the drain 401s, exits transient, and
/// the attempt loops without ever publishing — 24 hours into the run.
/// Validation refuses it here, where the author is still looking. The hour of
/// slack above 23h keeps the token's full post-timeout grace un-truncated.
pub const MAX_STEP_TIMEOUT_SECS: u32 = 23 * 60 * 60;

/// Compute resources for a step (ADR-0055). Exact `cpu`/`memory`, not named
/// `size` tiers.
///
/// Each axis (CPU, memory) is a request and an optional limit (GH 286). The
/// request is what the scheduler reserves; the limit is the most the
/// container may use, and is the request when it is not set. A limit needs
/// its request and may not be below it or zero ([`Resources::problems`]).
///
/// An axis belongs to whoever mentions it: a step that sets either field of
/// an axis keeps that axis whole, and an axis it leaves alone is taken whole
/// from the fallback ([`Resources::or_defaults`]). Mixing one source's
/// request with another's limit could give a limit below the request, which
/// Kubernetes refuses.
///
/// The limit fields are left out of the serialized form when unset, so a
/// spec without limits stores the same bytes as before they existed.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Resources {
    /// CPU request, in millicpu.
    pub cpu_millis: Option<u32>,
    /// Memory request, in MiB.
    pub memory_mib: Option<u32>,
    /// CPU limit, in millicpu. Unset: the request.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cpu_limit_millis: Option<u32>,
    /// Memory limit, in MiB. Unset: the request.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory_limit_mib: Option<u32>,
}

impl Resources {
    /// Whether any field is set.
    pub fn is_declared(&self) -> bool {
        self.mentions_cpu() || self.mentions_memory()
    }

    fn mentions_cpu(&self) -> bool {
        self.cpu_millis.is_some() || self.cpu_limit_millis.is_some()
    }

    fn mentions_memory(&self) -> bool {
        self.memory_mib.is_some() || self.memory_limit_mib.is_some()
    }

    /// Why these resources cannot be applied, one sentence per problem;
    /// empty when they can.
    pub fn problems(&self) -> Vec<String> {
        let mut out = Vec::new();
        for (limit_field, limit, request_field, request) in [
            (
                "cpu_limit_millis",
                self.cpu_limit_millis,
                "cpu_millis",
                self.cpu_millis,
            ),
            (
                "memory_limit_mib",
                self.memory_limit_mib,
                "memory_mib",
                self.memory_mib,
            ),
        ] {
            let Some(limit) = limit else { continue };
            match request {
                _ if limit == 0 => out.push(format!("`{limit_field}` must be greater than zero")),
                None => out.push(format!(
                    "`{limit_field}` is set without `{request_field}`; set the request too"
                )),
                Some(request) if limit < request => out.push(format!(
                    "`{limit_field}` ({limit}) is below `{request_field}` ({request})"
                )),
                Some(_) => {}
            }
        }
        out
    }

    /// These resources with each axis they do not mention taken from
    /// `defaults`, request and limit together.
    pub fn or_defaults(&self, defaults: &Resources) -> Resources {
        let (cpu_millis, cpu_limit_millis) = if self.mentions_cpu() {
            (self.cpu_millis, self.cpu_limit_millis)
        } else {
            (defaults.cpu_millis, defaults.cpu_limit_millis)
        };
        let (memory_mib, memory_limit_mib) = if self.mentions_memory() {
            (self.memory_mib, self.memory_limit_mib)
        } else {
            (defaults.memory_mib, defaults.memory_limit_mib)
        };
        Resources {
            cpu_millis,
            memory_mib,
            cpu_limit_millis,
            memory_limit_mib,
        }
    }

    /// The CPU limit to apply: the limit, or the request when no limit is set.
    pub fn cpu_limit_or_request(&self) -> Option<u32> {
        self.cpu_limit_millis.or(self.cpu_millis)
    }

    /// The memory limit to apply: the limit, or the request when no limit is set.
    pub fn memory_limit_or_request(&self) -> Option<u32> {
        self.memory_limit_mib.or(self.memory_mib)
    }
}
