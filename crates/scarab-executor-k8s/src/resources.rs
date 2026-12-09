//! CPU and memory requests and limits for the step container and for the
//! containers Scarab adds to a Pod.

use k8s_openapi::api::core::v1::ResourceRequirements;
use k8s_openapi::apimachinery::pkg::api::resource::Quantity;

fn quantities(
    cpu: Option<u32>,
    memory: Option<u32>,
) -> std::collections::BTreeMap<String, Quantity> {
    let mut map = std::collections::BTreeMap::new();
    if let Some(c) = cpu {
        map.insert("cpu".to_string(), Quantity(format!("{c}m")));
    }
    if let Some(m) = memory {
        map.insert("memory".to_string(), Quantity(format!("{m}Mi")));
    }
    map
}

/// The requests `res` declares, with no limits.
fn requests_of(res: &scarab_pipeline::Resources) -> std::collections::BTreeMap<String, Quantity> {
    quantities(res.cpu_millis, res.memory_mib)
}

/// k8s `ResourceRequirements` from resolved step resources: the requests
/// as set, and each axis's limit, which is the request when the step sets no
/// limit ([`Resources::cpu_limit_or_request`]). An axis with neither is not
/// set. With `omit_cpu_limit` the container gets no CPU limit at all.
///
/// [`Resources::cpu_limit_or_request`]: scarab_pipeline::Resources::cpu_limit_or_request
fn resource_requirements(
    res: &scarab_pipeline::Resources,
    omit_cpu_limit: bool,
) -> ResourceRequirements {
    let cpu_limit = if omit_cpu_limit {
        None
    } else {
        res.cpu_limit_or_request()
    };
    let limits = quantities(cpu_limit, res.memory_limit_or_request());
    ResourceRequirements {
        requests: Some(requests_of(res)),
        limits: (!limits.is_empty()).then_some(limits),
        ..Default::default()
    }
}

/// The step container's resources: the step's own `resources`, each axis it
/// does not mention taken from the operator's `default_resources`, request
/// and limit together (ADR-0055, GH 286). Without the operator's
/// `omit_step_cpu_limit` each axis's limit is its limit or its request; with
/// it, the CPU request stays and no CPU limit is set. `None` when neither the
/// step nor the defaults set an axis, and the container then carries no
/// resources. Used for the step container of a step Pod and the shell of a
/// debug Pod.
///
/// A request below its limit makes the Pod Burstable, not Guaranteed; a step
/// Pod with Scarab's helper containers is Burstable in any case, because
/// they set no CPU limit (see [`helper_resource_requirements`]).
pub(crate) fn step_container_resources(
    step: &scarab_pipeline::Resources,
    placement: &crate::PlacementConfig,
) -> Option<ResourceRequirements> {
    let res = step.or_defaults(&placement.default_resources);
    (res.cpu_millis.is_some() || res.memory_mib.is_some())
        .then(|| resource_requirements(&res, placement.omit_step_cpu_limit))
}

/// A shared service's `service` container resources (git-bug a61acc9): the
/// operator's `default_resources` as requests only, with no limits, so the
/// scheduler counts the service and places it, and a database that needs
/// more memory than a step's default is not OOM-killed. A service sets no
/// `resources` of its own. `None` when the operator sets no axis.
pub(crate) fn service_container_resources(
    defaults: &scarab_pipeline::Resources,
) -> Option<ResourceRequirements> {
    (defaults.cpu_millis.is_some() || defaults.memory_mib.is_some()).then(|| ResourceRequirements {
        requests: Some(requests_of(defaults)),
        ..Default::default()
    })
}

/// `ResourceRequirements` with a CPU request, an optional CPU limit, and a
/// memory request and limit: the three fields a require-resource-limits
/// admission policy checks (`requests.cpu`, `requests.memory`,
/// `limits.memory`) are always set. Used for every container Scarab adds to
/// a Pod (git-bug e8b5967).
fn helper_requirements(
    cpu_request_millis: u32,
    cpu_limit_millis: Option<u32>,
    memory_request_mib: u32,
    memory_limit_mib: u32,
) -> ResourceRequirements {
    let mut requests = std::collections::BTreeMap::new();
    requests.insert(
        "cpu".to_string(),
        Quantity(format!("{cpu_request_millis}m")),
    );
    requests.insert(
        "memory".to_string(),
        Quantity(format!("{memory_request_mib}Mi")),
    );
    let mut limits = std::collections::BTreeMap::new();
    if let Some(c) = cpu_limit_millis {
        limits.insert("cpu".to_string(), Quantity(format!("{c}m")));
    }
    limits.insert(
        "memory".to_string(),
        Quantity(format!("{memory_limit_mib}Mi")),
    );
    ResourceRequirements {
        requests: Some(requests),
        limits: Some(limits),
        ..Default::default()
    }
}

/// CPU request of a wsfetch helper container when the operator sets no CPU
/// (`workspace.helperCpuMillis` empty). The egress helper idles through the
/// step and works only after it; the fetcher runs before it. 50m lets the
/// scheduler count them without reserving a core per Pod. No CPU limit by
/// default: it throttles the drain's hashing, and the drain clock is already
/// the liveness bound.
const HELPER_DEFAULT_CPU_REQUEST_MILLIS: u32 = 50;

/// Memory request of a wsfetch helper container when the operator sets no
/// memory (`workspace.helperMemoryMib` empty). The holding egress helper uses
/// a few MiB; its drain peak comes after the step container has exited and
/// released its own memory, so the request stays small and the limit below
/// carries the peak.
const HELPER_DEFAULT_MEMORY_REQUEST_MIB: u32 = 64;

/// Memory limit of a wsfetch helper container when the operator sets no
/// memory. The helper holds up to the wsfetch default transfer budget
/// ([`scarab_workspace_client::DEFAULT_TRANSFER_BYTE_BUDGET`], 256 MiB) in
/// flight and reads each file whole, so its peak is about the larger of the
/// budget and the largest single workspace file. Before git-bug e8b5967 there
/// was no limit at all, and a 512 MiB default was rejected (e140121 review)
/// because it would OOM-kill a workspace holding one large file. 4 GiB keeps that
/// case working for files up to about 3.5 GiB and is not counted by the
/// scheduler; an operator who wants a tighter bound sets
/// `workspace.helperMemoryMib`. It does not derive the transfer budget: only
/// a configured value does.
const HELPER_DEFAULT_MEMORY_LIMIT_MIB: u32 = 4096;

/// Resources for the wsfetch helper containers (the fetch init container and
/// the egress hold/drain sidecar), from the operator's
/// [`WorkspaceFetch::helper_resources`]. A configured axis is applied
/// requests==limits (ticket 16a7768), and the limit fields a step may set are
/// not read; an empty axis gets the defaults above,
/// so the container always has a CPU request, a memory request and a memory
/// limit (git-bug e8b5967).
pub(crate) fn helper_resource_requirements(
    res: &scarab_pipeline::Resources,
) -> ResourceRequirements {
    let (cpu_request, cpu_limit) = match res.cpu_millis {
        Some(c) => (c, Some(c)),
        None => (HELPER_DEFAULT_CPU_REQUEST_MILLIS, None),
    };
    let (memory_request, memory_limit) = match res.memory_mib {
        Some(m) => (m, m),
        None => (
            HELPER_DEFAULT_MEMORY_REQUEST_MIB,
            HELPER_DEFAULT_MEMORY_LIMIT_MIB,
        ),
    };
    helper_requirements(cpu_request, cpu_limit, memory_request, memory_limit)
}

/// Resources for the results-egress sidecar (ADR-0042, git-bug e8b5967). It
/// runs `sh` in a one-second sleep loop through the step, then `jq` over
/// `/scarab/results/*.json` and one `curl` POST. The server refuses results
/// over 64 KiB, so 64 MiB leaves room for `jq` and `curl` with TLS, and the
/// requests are what the idle loop uses. No CPU limit, as for the wsfetch
/// helpers. Not configurable: nothing the step does changes this
/// container's needs beyond what the server accepts.
pub(crate) fn results_egress_resources() -> ResourceRequirements {
    const CPU_REQUEST_MILLIS: u32 = 10;
    const MEMORY_REQUEST_MIB: u32 = 16;
    const MEMORY_LIMIT_MIB: u32 = 64;
    helper_requirements(
        CPU_REQUEST_MILLIS,
        None,
        MEMORY_REQUEST_MIB,
        MEMORY_LIMIT_MIB,
    )
}

/// Resources for the credential server (ADR-0090): one small process that
/// answers a few requests a minute from the Step's SDK with a file of a few
/// KiB. Not configurable, as for the results sidecar.
pub(crate) fn credential_server_resources() -> ResourceRequirements {
    const CPU_REQUEST_MILLIS: u32 = 5;
    const MEMORY_REQUEST_MIB: u32 = 8;
    const MEMORY_LIMIT_MIB: u32 = 32;
    helper_requirements(
        CPU_REQUEST_MILLIS,
        None,
        MEMORY_REQUEST_MIB,
        MEMORY_LIMIT_MIB,
    )
}

/// The drain/fetch transfer byte budget derived from the helper's memory
/// limit: HALF the limit, leaving the other half for the scan's structures,
/// TLS buffers, and the runtime. One knob (`workspace.helperMemoryMib`) moves
/// the k8s limit and the client's cap together — see
/// [`scarab_workspace_client::TRANSFER_BYTE_BUDGET_ENV`].
pub(crate) fn helper_transfer_budget_bytes(res: &scarab_pipeline::Resources) -> Option<u64> {
    res.memory_mib
        .map(|mib| u64::from(mib) * 1024 * 1024 / 2)
        .map(|bytes| bytes.max(1))
}
