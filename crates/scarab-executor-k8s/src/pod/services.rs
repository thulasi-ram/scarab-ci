//! Service containers (ADR-0058): a sidecar service in the step Pod, and the
//! Pod, Service and NetworkPolicy of a shared service.

use super::{env_var, pass_through_k8s_expansion};
use crate::names::{
    sanitize_dns, sanitize_label, truncate, SERVICE_CONTAINER_PREFIX, SERVICE_POD_CONTAINER,
    VALUE_LEDGER_LABEL,
};
use k8s_openapi::api::core::v1::{
    Capabilities, Container, ContainerPort, ExecAction, HTTPGetAction, HostAlias, Pod, PodSpec,
    Probe, SeccompProfile, SecurityContext, Service, ServicePort, ServiceSpec, TCPSocketAction,
};
use k8s_openapi::api::networking::v1::{
    NetworkPolicy, NetworkPolicyIngressRule, NetworkPolicyPeer, NetworkPolicyPort,
    NetworkPolicySpec,
};
use k8s_openapi::apimachinery::pkg::apis::meta::v1::{LabelSelector, ObjectMeta};
use k8s_openapi::apimachinery::pkg::util::intstr::IntOrString;

/// Build the native-sidecar [`Container`] for a declared service (ADR-0058): an
/// `initContainer` with `restartPolicy: Always` co-located in the step's Pod
/// (localhost-reachable), its readiness probe wired as the **startupProbe** so
/// the main step container is held until the service is ready.
pub(crate) fn service_sidecar(index: usize, svc: &scarab_pipeline::ServiceSpec) -> Container {
    Container {
        name: format!("{SERVICE_CONTAINER_PREFIX}{index}"),
        image: Some(svc.image.clone()),
        command: (!svc.command.is_empty()).then(|| svc.command.clone()),
        args: (!svc.args.is_empty()).then(|| svc.args.clone()),
        env: (!svc.env.is_empty()).then(|| svc.env.iter().map(|(k, v)| env_var(k, v)).collect()),
        ports: (!svc.ports.is_empty()).then(|| {
            svc.ports
                .iter()
                .map(|p| ContainerPort {
                    container_port: *p as i32,
                    ..Default::default()
                })
                .collect()
        }),
        // Native sidecar: starts alongside the step and is terminated by the
        // kubelet after the main container exits — its lifecycle is the Step's
        // (fenced by inheritance, ADR-0058), dying with the Pod on every Attempt.
        restart_policy: Some("Always".to_string()),
        startup_probe: service_startup_probe(svc),
        security_context: Some(service_security_context(svc)),
        ..Default::default()
    }
}

/// The `startupProbe` for a service sidecar (ADR-0058), derived from its `ready:`
/// probe: `tcp` (the default — a TCP-connect on the first declared port when
/// `ready:` is omitted), `exec`, or `http`. Returns `None` when there is nothing
/// to gate on (no probe and no declared port), so the main container starts
/// immediately alongside the sidecar.
fn service_startup_probe(svc: &scarab_pipeline::ServiceSpec) -> Option<Probe> {
    let (tcp, exec, http) = match &svc.ready {
        Some(ready) if !ready.exec.is_empty() => (None, Some(ready.exec.clone()), None),
        Some(ready) if ready.http.is_some() => {
            let h = ready.http.as_ref().unwrap();
            (None, None, Some((h.port, h.path.clone())))
        }
        Some(ready) if ready.tcp.is_some() => (ready.tcp, None, None),
        // No `ready:` (or an empty one): default to a TCP-connect on the first
        // declared port.
        _ => (svc.ports.first().copied(), None, None),
    };
    if tcp.is_none() && exec.is_none() && http.is_none() {
        return None;
    }
    Some(Probe {
        tcp_socket: tcp.map(|p| TCPSocketAction {
            port: IntOrString::Int(p as i32),
            host: None,
        }),
        exec: exec.map(|command| ExecAction {
            command: Some(command),
        }),
        http_get: http.map(|(p, path)| HTTPGetAction {
            port: IntOrString::Int(p as i32),
            path: Some(path),
            ..Default::default()
        }),
        // Poll briskly but allow a generous startup window (the durable
        // "wait until healthy", not a fixed sleep): ~2 minutes before failing.
        period_seconds: Some(2),
        failure_threshold: Some(60),
        timeout_seconds: Some(2),
        ..Default::default()
    })
}

/// The `SecurityContext` for a sidecar/standalone service container (ADR-0058):
/// the same hardened ADR-0039 "restricted" baseline as a step container —
/// `runAsNonRoot`, drop **ALL** capabilities, `RuntimeDefault` seccomp, no
/// privilege escalation. Non-root **by default**: when `run_as_user` pins the
/// image's built-in service uid, it becomes the container `runAsUser`/`runAsGroup`
/// (the builders deliver the pinned gid at Pod level per topology — see
/// [`service_pinned_gid`]). Only the service's own **self-service** `run-as-root` grant opts
/// out (root inside the caps-dropped, unprivileged, seccomp-confined sandbox does
/// not escape it); governed `add-capabilities`/`privileged`, which are keyed on
/// the *service* image digest, are not applied here (fail-closed — a later slice).
///
/// `run_as_user: 0` is the same root request as `run_as_root`
/// ([`ServiceSpec::runs_as_root`](scarab_pipeline::ServiceSpec::runs_as_root)),
/// so a uid 0 never reaches the kubelet under `runAsNonRoot`.
fn service_security_context(svc: &scarab_pipeline::ServiceSpec) -> SecurityContext {
    let (run_as_user, run_as_root) = (svc.run_as_user, svc.runs_as_root());
    SecurityContext {
        run_as_non_root: Some(!run_as_root),
        // Root escape hatch pins uid 0; otherwise pin the author-supplied non-root
        // service uid/gid when given (else the image's own built-in user must be
        // non-root to satisfy `runAsNonRoot`).
        run_as_user: if run_as_root {
            Some(0)
        } else {
            run_as_user.map(|u| u as i64)
        },
        run_as_group: (!run_as_root)
            .then_some(run_as_user)
            .flatten()
            .map(|u| u as i64),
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
    }
}

/// The gid a non-root service pins (ADR-0058) — `Some` only when the service
/// pins a non-root uid and is not the root escape hatch. How it is delivered is
/// the builder's call, per topology: a **standalone** shared-service Pod (no
/// workspace, no other tenants) keeps it as the Pod `fsGroup`, so any future
/// fsGroup-supporting volume would land group-writable — today that Pod mounts
/// none, so the setting is inert; a **step Pod** puts it in
/// `supplementalGroups` only, because there the `fsGroup` is the workspace's
/// contract (`WORKSPACE_GID`) and a sidecar mounts no volumes of its own
/// (git-bug 908f534).
pub(crate) fn service_pinned_gid(svc: &scarab_pipeline::ServiceSpec) -> Option<i64> {
    (!svc.runs_as_root())
        .then_some(svc.run_as_user)
        .flatten()
        .map(|u| u as i64)
}

/// The k8s object name for a shared service's Pod / NetworkPolicy in a run's
/// namespace: `scarab-svc-<name>-<hash>-t<take>`, the hash the first 64 bits
/// of SHA-256 over `{run, name, take}` — the ADR-0058 instance key. This
/// executor pins ONE fixed namespace for every Take (not a namespace-per-Take
/// substrate), so a human Rerun advances the Take while the prior Take's Pod
/// is still terminating in the SAME namespace. A Take-agnostic name would
/// collide: `pods.create` for the fresh Take would 409 onto the terminating
/// prior Pod, no fresh Pod would be born, and readiness would never resolve.
/// Folding the Take in makes each generation's resources distinct.
///
/// SHA-256 over all three, not a 32-bit FNV of `{run, take}`: the step
/// namespace holds every Run's objects, so two Runs whose short hashes met
/// shared one Pod, and the second Run's teardown deleted the first's
/// (git-bug ac663bd). A launch that finds an object at the name adopts it
/// only when its labels say it is the same unit ([`service_unit_adoptable`]).
///
/// The hash ends at character 58 at most; the `-t<take>` suffix after it is
/// for people and for [`take_of_resource_name`], and the 63-char cut of the
/// DNS-1123 label limit reaches only that suffix, for a Take of four or more
/// digits. DNS-1123-safe, ≤63 chars.
fn service_resource_name(run: &str, name: &str, take: i64) -> String {
    let hash = scarab_storage::sha256_hex(format!("{run}\u{0}{name}\u{0}{take}").as_bytes());
    let slug = truncate(&sanitize_dns(name), 30);
    truncate(&format!("scarab-svc-{slug}-{}-t{take}", &hash[..16]), 63)
}

/// The name of a shared service's k8s Service: `scarab-svc-<name>-<hash>`,
/// the hash the first 64 bits of SHA-256 over `{run, name}`. The step
/// namespace holds every Run's objects, so a Service named for the declared service alone (`db`, as an
/// older binary named it) was one Service for every Run that declared `db`,
/// and a Step of one Run reached another Run's service (git-bug 4f065ab).
///
/// No Take in it: every Take of the Run shares the one Service (its selector
/// matches every Take's Pod), and a later Take takes it over
/// ([`service_taken_over`]). Steps do not resolve this name: their Pod maps
/// the declared name to the Service's address ([`service_host_alias`]).
///
/// SHA-256, not FNV: a follow-up Run's id can be predicted before it exists,
/// and an FNV preimage for a chosen hash is cheap to find with a long service
/// name, so a pipeline author could name a service to land on another Run's
/// Service name. A clash fails the launch ([`ServiceClaim::OtherRun`]).
/// Starts with a letter, as a Service name must; ≤58 chars.
pub(crate) fn service_object_name(run: &str, name: &str) -> String {
    let hash = scarab_storage::sha256_hex(format!("{run}\u{0}{name}").as_bytes());
    let slug = truncate(&sanitize_dns(name), 30);
    format!("scarab-svc-{slug}-{}", &hash[..16])
}

/// The Services a Step of `run` may reach shared service `name` through, in
/// the order it tries them: the Run-scoped one ([`service_object_name`]),
/// then the one an older binary named for the declared service, which a Run
/// that binary started still has. Either counts only when it is the Run's
/// own ([`service_host_alias`]).
pub(crate) fn service_object_names(run: &str, name: &str) -> [String; 2] {
    [service_object_name(run, name), sanitize_dns(name)]
}

/// The `/etc/hosts` entry a Step of `run` reaches shared service `name` by,
/// given `found`, the Services at [`service_object_names`] in that order
/// (`None` where there is none): the first that is labelled with `run` and
/// has a ClusterIP. `None` when neither is, and the Step must not start: its
/// `name` would resolve through cluster DNS, to a Service an older binary
/// named `name` for another Run, or to nothing.
///
/// The entry names the forms a Step resolved while the Service carried the
/// declared name: `<name>` and `<name>.<namespace>[.svc[.cluster.local]]`.
/// The resolver reads `/etc/hosts` before DNS. Tools that query DNS directly
/// (`nslookup`, `dig`) do not read it.
///
/// While the Run is live the address holds: every Take of the Run shares
/// the Service and a Take's Steps start after its service is ready, so the
/// Service is deleted and made again (a new address) only between Takes.
/// After the Run ends, teardown keeps the Service while a Step Pod of the
/// Run that uses it may still run ([`may_reach_service`]), so the cluster
/// does not give its address to another Service while such a Pod holds the
/// entry (git-bug 4f40f09).
pub(crate) fn service_host_alias(
    run: &str,
    namespace: &str,
    name: &str,
    found: [Option<&Service>; 2],
) -> Option<HostAlias> {
    let run = sanitize_label(run);
    let ip = found.into_iter().flatten().find_map(|svc| {
        if labelled_run(svc.metadata.labels.as_ref()) != Some(run.as_str()) {
            return None;
        }
        svc.spec
            .as_ref()?
            .cluster_ip
            .clone()
            .filter(|ip| !ip.is_empty() && ip != "None")
    })?;
    Some(HostAlias {
        ip,
        hostnames: Some(vec![
            name.to_string(),
            format!("{name}.{namespace}"),
            format!("{name}.{namespace}.svc"),
            format!("{name}.{namespace}.svc.cluster.local"),
        ]),
    })
}

/// Why a step Pod that `uses:` shared services may not start: its spec,
/// with every placement layer applied, sets `hostNetwork: true`. The
/// kubelet ignores `hostAliases` on such a Pod, so the Step would resolve
/// each service's name through the node's DNS, where no Service has it, or
/// where an older binary's Service of that name may belong to another Run
/// (git-bug 4f065ab). A Step author's `k8s_overlay` cannot set the field;
/// an operator's placement baseline or profile can. `None` when the Step
/// uses no service or the Pod keeps the Pod network.
pub(crate) fn host_network_refusal(pod: &Pod, uses: &[String]) -> Option<String> {
    let host_network = pod.spec.as_ref().and_then(|s| s.host_network) == Some(true);
    (host_network && !uses.is_empty()).then(|| {
        format!(
            "the Step uses the shared services {} and its placement sets `hostNetwork: true`; \
             on the host network the kubelet ignores the hosts entries that map those names \
             to this Run's services, so remove `hostNetwork` from the placement baseline or \
             profile, or the `uses:` from the Step",
            uses.iter()
                .map(|u| format!("`{u}`"))
                .collect::<Vec<_>>()
                .join(", ")
        )
    })
}

/// The host of `url` (`scheme://[user@]host[:port][/path]`), lowercased and
/// without a trailing dot.
fn url_host(url: &str) -> String {
    let rest = url.split_once("://").map_or(url, |(_, rest)| rest);
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    let host = authority
        .rsplit_once('@')
        .map_or(authority, |(_, host)| host);
    let host = host.split(':').next().unwrap_or_default();
    host.trim_end_matches('.').to_ascii_lowercase()
}

/// The first hostname in `alias` that is the host of one of `urls`, the
/// addresses Scarab's own containers in a step Pod reach (the results
/// sidecar's server, the workspace fetcher's Depot). A hosts entry applies
/// to every container in the Pod, so a shared service named for one of
/// them (`scarab` beside a server at `http://scarab.<ns>.svc`, with steps
/// in the release namespace) would send those containers, and the tokens
/// they hold, to the author's service Pod. Such a Step is refused.
pub(crate) fn alias_shadowing<'a>(alias: &'a HostAlias, urls: &[String]) -> Option<&'a str> {
    let hosts: Vec<String> = urls.iter().map(|u| url_host(u)).collect();
    alias
        .hostnames
        .iter()
        .flatten()
        .find(|name| hosts.contains(&name.to_ascii_lowercase()))
        .map(String::as_str)
}

/// The label selector of the k8s Services of the shared service whose Pod
/// carries `pod_labels`: its `{run, service}` labels, which the Service
/// carries whatever its name (Run-scoped, or the declared name an older
/// binary gave it). `None` for a Pod without them.
pub(crate) fn services_of_pod_selector(
    pod_labels: Option<&std::collections::BTreeMap<String, String>>,
) -> Option<String> {
    let labels = pod_labels?;
    let run = labels.get("scarab.io/run")?;
    let service = labels.get("scarab.io/service")?;
    Some(format!("scarab.io/run={run},scarab.io/service={service}"))
}

/// The label selector of the step Pods of the Run that `uses:` the shared
/// service whose Pod or NetworkPolicy carries `labels`: its `scarab.io/run`
/// label and the service's opt-in label ([`service_uses_label`]). `None`
/// for an object without them.
pub(crate) fn consumers_of_service_selector(
    labels: Option<&std::collections::BTreeMap<String, String>>,
) -> Option<String> {
    let labels = labels?;
    let run = labels.get("scarab.io/run")?;
    let service = labels.get("scarab.io/service")?;
    Some(format!(
        "scarab.io/run={run},{}=true",
        service_uses_label(service)
    ))
}

/// Whether `pod`, a step Pod that `uses:` a shared service, may still run a
/// process that connects to the service's address in its hosts entry: in
/// any phase but `Succeeded` or `Failed`. A Pod in its termination grace
/// (still `Running`) counts, and so does a `Pending` one, which may yet
/// start. Its teardown keeps the k8s Service while one does (git-bug
/// 4f40f09).
pub(crate) fn may_reach_service(pod: &Pod) -> bool {
    !matches!(
        pod.status.as_ref().and_then(|s| s.phase.as_deref()),
        Some("Succeeded" | "Failed")
    )
}

/// The opt-in label key a Step's Pod carries for shared service `name` (ADR-0058)
/// — the selector a service's NetworkPolicy ingress rule matches. `scarab.io/`
/// prefixed and name-scoped so distinct services get distinct holes.
pub(crate) fn service_uses_label(name: &str) -> String {
    format!("scarab.io/uses.{}", sanitize_label(name))
}

/// The label naming the Take of a shared service's Pod, and the Take that
/// owns its k8s Service. Only on the objects' metadata, never in a selector:
/// the Service selects every Take's Pod of its `{run, name}`.
const SERVICE_TAKE_LABEL: &str = "scarab.io/take";

/// The Run a shared service's object was made for (`scarab.io/run`).
fn labelled_run(labels: Option<&std::collections::BTreeMap<String, String>>) -> Option<&str> {
    labels?.get("scarab.io/run").map(String::as_str)
}

/// The Take `labels` name ([`SERVICE_TAKE_LABEL`]); `None` for an object an
/// older binary created without it.
fn labelled_take(labels: Option<&std::collections::BTreeMap<String, String>>) -> Option<i64> {
    labels?.get(SERVICE_TAKE_LABEL)?.parse().ok()
}

/// The Take a shared service's Pod name ([`service_resource_name`]) ends
/// in, for a Pod an older binary created without [`SERVICE_TAKE_LABEL`].
/// Its names (a 32-bit FNV hash, then `-t<take>`) end the same way as this
/// binary's, whose objects all carry the label.
fn take_of_resource_name(name: &str) -> Option<i64> {
    name.rsplit_once("-t")?.1.parse().ok()
}

/// What the launch of a Take does with the k8s Service already at its name
/// ([`service_taken_over`]).
#[derive(Debug)]
pub(crate) enum ServiceClaim {
    /// Write this: the Service stamped with the launching Take.
    TakeOver(Box<Service>),
    /// Leave it: a newer Take of the Run owns it.
    Newer,
    /// Another Run made it. The name is Run-scoped ([`service_object_name`]),
    /// so only a hash collision gets here, and the launch fails rather than
    /// share the Service: its selector sends Steps to the other Run's Pod.
    OtherRun,
}

/// What the launch of Take `take` of `run` does with `existing`, the k8s
/// Service already at its name: every Take of a `{run, name}` shares that
/// one Service, so the launch takes it over from an older Take or an
/// unlabelled one (the Service stamped with `take`, to be written at the
/// `resourceVersion` read), and leaves it to a newer one. A Service another
/// Run made is never taken over (git-bug 4f065ab).
pub(crate) fn service_taken_over(existing: &Service, run: &str, take: i64) -> ServiceClaim {
    if labelled_run(existing.metadata.labels.as_ref())
        .is_some_and(|owner| owner != sanitize_label(run))
    {
        return ServiceClaim::OtherRun;
    }
    if labelled_take(existing.metadata.labels.as_ref()).is_some_and(|owner| owner >= take) {
        return ServiceClaim::Newer;
    }
    let mut svc = existing.clone();
    svc.metadata
        .labels
        .get_or_insert_with(Default::default)
        .insert(SERVICE_TAKE_LABEL.to_string(), take.to_string());
    ServiceClaim::TakeOver(Box::new(svc))
}

/// Whether `existing`, the labels of the object a shared service's launch
/// found at the name of the Pod or NetworkPolicy it tried to create (whose
/// labels are `created`), is that launch's own unit: the same Run, service
/// and Take. The name hashes `{run, name, take}`, so only a launch of the
/// same unit (a relaunch after a lost handle, or a second leader) finds its
/// own object there. Anything else, a hash collision or an object someone
/// else made, is never adopted: adopting it would send this Run's Steps to
/// another Run's service, and this Run's teardown would delete it (git-bug
/// ac663bd).
pub(crate) fn service_unit_adoptable(
    existing: Option<&std::collections::BTreeMap<String, String>>,
    created: Option<&std::collections::BTreeMap<String, String>>,
) -> bool {
    let (Some(existing), Some(created)) = (existing, created) else {
        return false;
    };
    ["scarab.io/run", "scarab.io/service", SERVICE_TAKE_LABEL]
        .into_iter()
        .all(|key| created.get(key).is_some() && existing.get(key) == created.get(key))
}

/// Whether the teardown of the service Pod `pod_name` (its labels
/// `pod_labels`, `None` once it is gone) deletes `existing`, the k8s
/// Service: only when no newer Take owns it. A teardown runs late (an
/// intent retried until the unit is gone), after a Rerun's next Take has
/// taken the Service over, and the next Take's Steps resolve it. The Take
/// torn down is the Pod's label, or the end of its name for a Pod an older
/// binary made. An unlabelled Service, made by an older binary, goes as it
/// always did; a labelled one is kept when the Take torn down is unknown.
/// A Service another Run made is never deleted by this Run's teardown.
pub(crate) fn service_deleted_by_teardown(
    existing: &Service,
    pod_labels: Option<&std::collections::BTreeMap<String, String>>,
    pod_name: &str,
) -> bool {
    if let (Some(owner), Some(pod_run)) = (
        labelled_run(existing.metadata.labels.as_ref()),
        labelled_run(pod_labels),
    ) {
        if owner != pod_run {
            return false;
        }
    }
    let take = labelled_take(pod_labels).or_else(|| take_of_resource_name(pod_name));
    match (labelled_take(existing.metadata.labels.as_ref()), take) {
        (None, _) => true,
        (Some(owner), Some(t)) => owner <= t,
        (Some(_), None) => false,
    }
}

/// The labels a shared service's teardown reads its Run, service and Take
/// off: its Pod's or, once the Pod is gone (evicted, its node lost, deleted
/// by hand), its NetworkPolicy's, which has the Pod's name and the same
/// labels. Without them the teardown could not find the Run's Service and
/// left it (git-bug 4f40f09). `None` when both are gone; the step Pod
/// sweep then removes the Service once the Run is past its grace.
pub(crate) fn teardown_labels(
    pod: Option<&Pod>,
    policy: Option<&NetworkPolicy>,
) -> Option<std::collections::BTreeMap<String, String>> {
    pod.and_then(|p| p.metadata.labels.clone())
        .or_else(|| policy.and_then(|n| n.metadata.labels.clone()))
}

/// Labels stamped on a shared service's Pod/Service/NetworkPolicy — the anchor
/// the Service selector, the NetworkPolicy podSelector, and teardown-by-label all
/// key on. `scarab.io/service` names the instance within the run.
fn service_labels(run: &str, name: &str) -> std::collections::BTreeMap<String, String> {
    std::collections::BTreeMap::from([
        (
            "app.kubernetes.io/managed-by".to_string(),
            "scarab".to_string(),
        ),
        ("scarab.io/run".to_string(), sanitize_label(run)),
        ("scarab.io/service".to_string(), sanitize_label(name)),
    ])
}

/// Build the standalone **service Pod** for a shared service (ADR-0058): the
/// service image runs as the Pod's single main container (not a sidecar), under
/// the ADR-0039 restricted baseline (reusing the slice-1 security context). Its
/// `ready:` probe becomes the container's **readinessProbe** so the k8s Service
/// only routes once it is ready — the same builder slice-1 uses for a sidecar's
/// startupProbe. `restartPolicy: Always` keeps a flaky service alive; the run's
/// teardown removes it.
pub fn build_service_pod(
    run: &str,
    name: &str,
    take: i64,
    namespace: &str,
    svc: &scarab_pipeline::ServiceSpec,
) -> Pod {
    let container = Container {
        name: SERVICE_POD_CONTAINER.to_string(),
        image: Some(svc.image.clone()),
        command: (!svc.command.is_empty()).then(|| svc.command.clone()),
        args: (!svc.args.is_empty()).then(|| svc.args.clone()),
        env: (!svc.env.is_empty()).then(|| svc.env.iter().map(|(k, v)| env_var(k, v)).collect()),
        ports: (!svc.ports.is_empty()).then(|| {
            svc.ports
                .iter()
                .map(|p| ContainerPort {
                    container_port: *p as i32,
                    ..Default::default()
                })
                .collect()
        }),
        readiness_probe: service_startup_probe(svc),
        security_context: Some(service_security_context(svc)),
        ..Default::default()
    };
    let mut pod = Pod {
        metadata: ObjectMeta {
            name: Some(service_resource_name(run, name, take)),
            namespace: Some(namespace.to_string()),
            labels: Some({
                let mut labels = service_labels(run, name);
                labels.insert(VALUE_LEDGER_LABEL.to_string(), "1".to_string());
                labels.insert(SERVICE_TAKE_LABEL.to_string(), take.to_string());
                labels
            }),
            ..Default::default()
        },
        spec: Some(PodSpec {
            containers: vec![container],
            // A standalone backing service is long-lived within the run; keep it
            // up on crash (teardown, not exit, ends it).
            restart_policy: Some("Always".to_string()),
            // Runs an author's image; it gets no API token (git-bug b29cb9b).
            automount_service_account_token: Some(false),
            // Non-root default (ADR-0058): a pinned uid keeps a matching
            // Pod-level fsGroup so any future fsGroup-supporting volume would
            // land group-writable. Today this Pod mounts no volumes at all —
            // the service's scratch (e.g. postgres PGDATA) is its image's own
            // writable layer, which fsGroup never touches — so the setting is
            // inert (git-bug 908f534). None when root or no uid pinned.
            security_context: service_pinned_gid(svc).map(|g| {
                k8s_openapi::api::core::v1::PodSecurityContext {
                    fs_group: Some(g),
                    ..Default::default()
                }
            }),
            ..Default::default()
        }),
        ..Default::default()
    };
    pass_through_k8s_expansion(&mut pod);
    pod
}

/// Build the **k8s Service** for a shared service (ADR-0058), named for its
/// `{run, name}` ([`service_object_name`]); opt-in Pods reach it at
/// `<name>:<port>` through the `/etc/hosts` entry their launch writes
/// ([`service_host_alias`]). Its selector targets the service Pod's labels.
///
/// Deliberately NOT Take-scoped (unlike the Pod / NetworkPolicy): its
/// `{run, name}` selector matches every Take's service Pod, so as a stale
/// Take's Pod drains the Service converges on the live Take's Pod. It
/// carries the Take that owns it ([`SERVICE_TAKE_LABEL`]), `take` here: a
/// later Take's launch takes it over ([`service_taken_over`]) and an earlier
/// Take's teardown leaves it alone ([`service_deleted_by_teardown`]).
pub fn build_service(run: &str, name: &str, take: i64, namespace: &str, ports: &[u16]) -> Service {
    Service {
        metadata: ObjectMeta {
            name: Some(service_object_name(run, name)),
            namespace: Some(namespace.to_string()),
            labels: Some({
                let mut labels = service_labels(run, name);
                labels.insert(SERVICE_TAKE_LABEL.to_string(), take.to_string());
                labels
            }),
            ..Default::default()
        },
        spec: Some(ServiceSpec {
            selector: Some(service_labels(run, name)),
            ports: Some(
                ports
                    .iter()
                    .map(|p| ServicePort {
                        port: *p as i32,
                        target_port: Some(IntOrString::Int(*p as i32)),
                        protocol: Some("TCP".to_string()),
                        ..Default::default()
                    })
                    .collect(),
            ),
            ..Default::default()
        }),
        ..Default::default()
    }
}

/// Build the **NetworkPolicy** for a shared service (ADR-0058): default-deny
/// ingress to the service Pod, with a single rule admitting only Pods **in the
/// same run** that carry the service's opt-in label ([`service_uses_label`]).
/// Non-opt-in Pods (and Pods of other runs) cannot reach it — the least-privilege
/// hole `uses:` scopes.
pub fn build_network_policy(
    run: &str,
    name: &str,
    take: i64,
    namespace: &str,
    ports: &[u16],
) -> NetworkPolicy {
    let peer = NetworkPolicyPeer {
        pod_selector: Some(LabelSelector {
            match_labels: Some(std::collections::BTreeMap::from([
                ("scarab.io/run".to_string(), sanitize_label(run)),
                (service_uses_label(name), "true".to_string()),
            ])),
            ..Default::default()
        }),
        ..Default::default()
    };
    NetworkPolicy {
        metadata: ObjectMeta {
            name: Some(service_resource_name(run, name, take)),
            namespace: Some(namespace.to_string()),
            // The Take only in the metadata, never in the selector: a launch
            // adopts the object at this name only when it is its own
            // ([`service_unit_adoptable`]).
            labels: Some({
                let mut labels = service_labels(run, name);
                labels.insert(SERVICE_TAKE_LABEL.to_string(), take.to_string());
                labels
            }),
            ..Default::default()
        },
        spec: Some(NetworkPolicySpec {
            // Selects the service Pod (the policy target).
            pod_selector: Some(LabelSelector {
                match_labels: Some(service_labels(run, name)),
                ..Default::default()
            }),
            policy_types: Some(vec!["Ingress".to_string()]),
            ingress: Some(vec![NetworkPolicyIngressRule {
                from: Some(vec![peer]),
                ports: Some(
                    ports
                        .iter()
                        .map(|p| NetworkPolicyPort {
                            port: Some(IntOrString::Int(*p as i32)),
                            protocol: Some("TCP".to_string()),
                            ..Default::default()
                        })
                        .collect(),
                ),
            }]),
            ..Default::default()
        }),
        ..Default::default()
    }
}

#[cfg(test)]
mod tests {
    use super::{
        alias_shadowing, build_network_policy, build_service, build_service_pod,
        consumers_of_service_selector, host_network_refusal, labelled_take, may_reach_service,
        service_deleted_by_teardown, service_host_alias, service_object_name, service_object_names,
        service_resource_name, service_taken_over, service_unit_adoptable,
        services_of_pod_selector, take_of_resource_name, teardown_labels, ServiceClaim,
        SERVICE_TAKE_LABEL,
    };
    use crate::names::{SERVICE_CONTAINER_PREFIX, STEP_CONTAINER};
    use crate::test_support::{busybox, pod_for};
    use k8s_openapi::apimachinery::pkg::util::intstr::IntOrString;

    // ADR-0058: a declared sidecar service is injected as a native sidecar
    // (initContainer, restartPolicy Always) co-located in the step's Pod, with
    // its readiness probe wired as the container's startupProbe so the kubelet
    // holds the MAIN step container until the service is ready.
    #[test]
    fn sidecar_service_is_colocated_with_wired_startup_probe() {
        use scarab_pipeline::{ReadyProbe, ServiceSpec};
        let mut spec = busybox();
        spec.services = vec![ServiceSpec {
            image: "postgres:16".into(),
            env: std::collections::BTreeMap::from([(
                "POSTGRES_PASSWORD".to_string(),
                "test".to_string(),
            )]),
            ports: vec![5432],
            ready: Some(ReadyProbe {
                tcp: Some(5432),
                ..Default::default()
            }),
            ..Default::default()
        }];
        let pod = pod_for(&spec);
        let ps = pod.spec.unwrap();

        // The MAIN step container is untouched and stays a single app container.
        assert_eq!(ps.containers.len(), 1);
        assert_eq!(ps.containers[0].name, STEP_CONTAINER);

        // The service rides as a native sidecar: an initContainer with
        // restartPolicy Always (co-located, localhost-reachable).
        let inits = ps.init_containers.expect("service sidecar injected");
        let svc = inits
            .iter()
            .find(|c| c.name == "service-0")
            .expect("service-0 sidecar present");
        assert_eq!(svc.image.as_deref(), Some("postgres:16"));
        assert_eq!(svc.restart_policy.as_deref(), Some("Always"));
        assert_eq!(svc.ports.as_ref().unwrap()[0].container_port, 5432);
        assert_eq!(
            svc.env.as_ref().unwrap()[0].name.as_str(),
            "POSTGRES_PASSWORD"
        );

        // Readiness → the sidecar's startupProbe (a TCP-connect on 5432): this is
        // what gates the main container start until the service is ready.
        let probe = svc.startup_probe.as_ref().expect("startup probe wired");
        let tcp = probe.tcp_socket.as_ref().expect("tcp probe");
        assert_eq!(tcp.port, IntOrString::Int(5432));

        // Governance (ADR-0039): the sidecar inherits the restricted baseline.
        let sc = svc.security_context.as_ref().unwrap();
        assert_eq!(sc.run_as_non_root, Some(true));
        assert_eq!(sc.privileged, Some(false));
        assert_eq!(
            sc.capabilities.as_ref().unwrap().drop,
            Some(vec!["ALL".to_string()])
        );
    }

    // ADR-0058: a sidecar's `run-as-root` is the service's OWN self-service grant
    // (independent of the step's) — stock DB images that genuinely need root opt in
    // on the service, not the step. The default probe is a TCP-connect on the first
    // declared port when `ready:` is omitted.
    #[test]
    fn sidecar_run_as_root_is_the_services_own_grant_and_defaults_probe_to_first_port() {
        use scarab_pipeline::ServiceSpec;
        let mut spec = busybox();
        // Step stays baseline non-root; the SERVICE opts into root on its own.
        spec.services = vec![ServiceSpec {
            image: "redis:7".into(),
            ports: vec![6379],
            ready: None, // default → TCP on the first declared port
            run_as_root: true,
            ..Default::default()
        }];
        let inits = pod_for(&spec).spec.unwrap().init_containers.unwrap();
        let svc = inits.iter().find(|c| c.name == "service-0").unwrap();
        let sc = svc.security_context.as_ref().unwrap();
        assert_eq!(sc.run_as_non_root, Some(false));
        assert_eq!(sc.run_as_user, Some(0));
        let tcp = svc
            .startup_probe
            .as_ref()
            .unwrap()
            .tcp_socket
            .as_ref()
            .unwrap();
        assert_eq!(tcp.port, IntOrString::Int(6379));
    }

    // ADR-0058 (git-bug d2301fb, amended by 908f534): a service is **non-root by
    // default**. Pinning the image's built-in non-root uid via `run_as_user` sets
    // the container runAsUser/runAsGroup and puts the gid in the Pod's
    // supplementalGroups. It must NOT become the Pod fsGroup: in a step Pod a
    // sidecar mounts no volumes of its own (its scratch is its image's writable
    // layer, which fsGroup never touches), and fsGroup is the workspace's
    // contract on workspace Pods.
    #[test]
    fn sidecar_run_as_user_pins_uid_and_joins_supplemental_groups() {
        use scarab_pipeline::ServiceSpec;
        let mut spec = busybox();
        spec.services = vec![ServiceSpec {
            image: "postgres:16".into(),
            ports: vec![5432],
            run_as_user: Some(999),
            ..Default::default()
        }];
        let ps = pod_for(&spec).spec.unwrap();
        let inits = ps.init_containers.as_ref().unwrap();
        let svc = inits.iter().find(|c| c.name == "service-0").unwrap();
        let sc = svc.security_context.as_ref().unwrap();
        assert_eq!(sc.run_as_non_root, Some(true));
        assert_eq!(sc.run_as_user, Some(999));
        assert_eq!(sc.run_as_group, Some(999));
        // Membership, not ownership: the gid rides supplementalGroups; no
        // workspace on this Pod, so there is no fsGroup at all.
        let psc = ps.security_context.as_ref().unwrap();
        assert_eq!(
            psc.fs_group, None,
            "a service's gid must never become the Pod fsGroup (git-bug 908f534)"
        );
        assert_eq!(psc.supplemental_groups, Some(vec![999]));
    }

    // ADR-0058 (git-bug d2301fb): the `run_as_root` escape hatch runs a shared
    // service Pod as uid 0 (no fsGroup needed — root writes anything), while the
    // non-root default with a pinned uid gets a matching Pod fsGroup.
    #[test]
    fn shared_service_pod_honors_run_as_user_and_run_as_root() {
        use scarab_pipeline::ServiceSpec;
        // Non-root default with a pinned uid → runAsUser/Group + Pod fsGroup.
        let non_root = ServiceSpec {
            image: "postgres:16".into(),
            ports: vec![5432],
            run_as_user: Some(999),
            ..Default::default()
        };
        let pod = build_service_pod("run-1", "db", 1, "ns", &non_root);
        let ps = pod.spec.unwrap();
        let sc = ps.containers[0].security_context.as_ref().unwrap();
        assert_eq!(sc.run_as_non_root, Some(true));
        assert_eq!(sc.run_as_user, Some(999));
        assert_eq!(sc.run_as_group, Some(999));
        assert_eq!(ps.security_context.as_ref().unwrap().fs_group, Some(999));

        // Escape hatch: run as root, no Pod fsGroup.
        let root = ServiceSpec {
            image: "legacy:1".into(),
            ports: vec![5432],
            run_as_root: true,
            ..Default::default()
        };
        let pod = build_service_pod("run-1", "db", 1, "ns", &root);
        let ps = pod.spec.unwrap();
        let sc = ps.containers[0].security_context.as_ref().unwrap();
        assert_eq!(sc.run_as_non_root, Some(false));
        assert_eq!(sc.run_as_user, Some(0));
        assert!(ps.security_context.is_none(), "root needs no fsGroup");
    }

    /// git-bug 1a20384: a service's `run_as_user: 0` is its root request, for
    /// a shared service Pod and for a sidecar: no `runAsNonRoot`, uid 0, and
    /// no gid 0 pinned, so it never reaches the kubelet as a non-root uid 0.
    #[test]
    fn a_service_run_as_user_zero_runs_as_root_not_under_run_as_non_root() {
        use scarab_pipeline::ServiceSpec;
        let zero = ServiceSpec {
            image: "legacy:1".into(),
            ports: vec![5432],
            run_as_user: Some(0),
            ..Default::default()
        };
        let pod = build_service_pod("run-1", "db", 1, "ns", &zero);
        let ps = pod.spec.unwrap();
        let sc = ps.containers[0].security_context.as_ref().unwrap();
        assert_eq!(sc.run_as_non_root, Some(false));
        assert_eq!(sc.run_as_user, Some(0));
        assert_eq!(sc.run_as_group, None);
        assert!(ps.security_context.is_none(), "root needs no fsGroup");

        let mut spec = busybox();
        spec.services = vec![zero];
        let ps = pod_for(&spec).spec.unwrap();
        let sidecar = ps
            .init_containers
            .as_ref()
            .unwrap()
            .iter()
            .find(|c| c.name.starts_with(SERVICE_CONTAINER_PREFIX))
            .unwrap();
        let sc = sidecar.security_context.as_ref().unwrap();
        assert_eq!(sc.run_as_non_root, Some(false));
        assert_eq!(sc.run_as_user, Some(0));
        let groups = ps
            .security_context
            .as_ref()
            .and_then(|p| p.supplemental_groups.clone())
            .unwrap_or_default();
        assert!(!groups.contains(&0), "{groups:?}");
    }

    // ADR-0058 (shared service): the standalone service Pod runs the service
    // image as its single main container under the restricted baseline, with the
    // `ready:` probe wired as the container's readinessProbe (so the k8s Service
    // only routes once ready), and carries the run + service labels.
    #[test]
    fn shared_service_pod_is_standalone_hardened_with_readiness_probe() {
        use scarab_pipeline::{ReadyProbe, ServiceSpec};
        let svc = ServiceSpec {
            image: "postgres:16".into(),
            env: std::collections::BTreeMap::from([(
                "POSTGRES_PASSWORD".to_string(),
                "test".to_string(),
            )]),
            ports: vec![5432],
            ready: Some(ReadyProbe {
                tcp: Some(5432),
                ..Default::default()
            }),
            ..Default::default()
        };
        let pod = build_service_pod("run-1", "db", 1, "ns", &svc);
        let meta = &pod.metadata;
        assert_eq!(meta.namespace.as_deref(), Some("ns"));
        let labels = meta.labels.as_ref().unwrap();
        assert_eq!(
            labels.get("scarab.io/run").map(String::as_str),
            Some("run-1")
        );
        assert_eq!(
            labels.get("scarab.io/service").map(String::as_str),
            Some("db")
        );

        let ps = pod.spec.unwrap();
        // Single standalone container (NOT an init/sidecar).
        assert_eq!(ps.containers.len(), 1);
        assert!(ps.init_containers.is_none());
        let c = &ps.containers[0];
        assert_eq!(c.image.as_deref(), Some("postgres:16"));
        // readinessProbe (not startupProbe) gates the Service endpoint.
        let tcp = c
            .readiness_probe
            .as_ref()
            .expect("readiness probe")
            .tcp_socket
            .as_ref()
            .unwrap();
        assert_eq!(tcp.port, IntOrString::Int(5432));
        // Restricted baseline (ADR-0039).
        let sc = c.security_context.as_ref().unwrap();
        assert_eq!(sc.run_as_non_root, Some(true));
        assert_eq!(sc.privileged, Some(false));
        assert_eq!(
            sc.capabilities.as_ref().unwrap().drop,
            Some(vec!["ALL".to_string()])
        );
    }

    /// Two Runs in one step namespace that both declare `db` share the
    /// Service name. A Run never takes over, or tears down, the Service
    /// another Run made.
    /// Kills: Run B's launch rewriting Run A's `db` Service (by a higher
    /// Take number) so Run A's Steps reached Run B's database, or Run B's
    /// teardown deleting it.
    #[test]
    fn a_run_never_takes_or_deletes_another_runs_service() {
        let theirs = build_service("run-a", "db", 1, "ns", &[5432]);
        assert!(matches!(
            service_taken_over(&theirs, "run-b", 5),
            ServiceClaim::OtherRun
        ));
        let mine = build_service_pod("run-b", "db", 5, "ns", &Default::default());
        let name = mine.metadata.name.clone().unwrap();
        assert!(!service_deleted_by_teardown(
            &theirs,
            mine.metadata.labels.as_ref(),
            &name
        ));
        // The same Run still takes over and tears down as before.
        assert!(matches!(
            service_taken_over(&theirs, "run-a", 2),
            ServiceClaim::TakeOver(_)
        ));
        let own = build_service_pod("run-a", "db", 1, "ns", &Default::default());
        let own_name = own.metadata.name.clone().unwrap();
        assert!(service_deleted_by_teardown(
            &theirs,
            own.metadata.labels.as_ref(),
            &own_name
        ));
    }

    // ADR-0058: the k8s Service is named for its `{run, name}` and selects the
    // service Pod by its labels.
    #[test]
    fn shared_service_object_is_run_scoped_and_selects_the_pod() {
        let svc = build_service("run-1", "db", 3, "ns", &[5432]);
        assert_eq!(
            svc.metadata.name.as_deref(),
            Some(service_object_name("run-1", "db").as_str()),
        );
        assert_eq!(labelled_take(svc.metadata.labels.as_ref()), Some(3));
        let sp = svc.spec.unwrap();
        let sel = sp.selector.unwrap();
        assert_eq!(sel.get("scarab.io/service").map(String::as_str), Some("db"));
        assert_eq!(sel.get("scarab.io/run").map(String::as_str), Some("run-1"));
        assert!(
            !sel.contains_key(SERVICE_TAKE_LABEL),
            "the Service selects every Take's Pod: {sel:?}"
        );
        let port = &sp.ports.unwrap()[0];
        assert_eq!(port.port, 5432);
        assert_eq!(port.target_port, Some(IntOrString::Int(5432)));
    }

    /// Every Take of a `{run, name}` shares one k8s Service. A Take's
    /// teardown, which may run after a Rerun's next Take took the Service
    /// over, never deletes it from under that Take; a launch takes it over
    /// from an older Take and never from a newer one. The Take of the Pod
    /// being torn down comes from its label, or from its name when an older
    /// binary made it.
    /// Kills: a late teardown of Take 1 that deleted the Service Take 2's
    /// Steps resolve, which no launch recreated.
    #[test]
    fn a_take_never_deletes_or_takes_the_service_a_newer_take_owns() {
        let owned_by = |take: Option<i64>| {
            let mut svc = build_service("run-1", "db", 1, "ns", &[5432]);
            let labels = svc.metadata.labels.as_mut().unwrap();
            match take {
                Some(t) => labels.insert(SERVICE_TAKE_LABEL.to_string(), t.to_string()),
                None => labels.remove(SERVICE_TAKE_LABEL),
            };
            svc
        };
        let pod_of = |take: i64| build_service_pod("run-1", "db", take, "ns", &Default::default());
        // (owner, take of the Pod torn down, deleted)
        for (owner, take, deleted) in [
            (Some(2), 1, false),
            (Some(1), 1, true),
            (Some(1), 2, true),
            (None, 1, true),
        ] {
            let pod = pod_of(take);
            let name = pod.metadata.name.clone().unwrap();
            assert_eq!(
                service_deleted_by_teardown(&owned_by(owner), pod.metadata.labels.as_ref(), &name),
                deleted,
                "owner {owner:?}, take {take}"
            );
            // A Pod an older binary made, without the label: its name says.
            assert_eq!(
                service_deleted_by_teardown(&owned_by(owner), None, &name),
                deleted,
                "unlabelled Pod of take {take}, owner {owner:?}"
            );
        }
        assert!(service_deleted_by_teardown(&owned_by(None), None, "x"));
        assert!(!service_deleted_by_teardown(&owned_by(Some(1)), None, "x"));
        // (owner, take launched, taken over)
        for (owner, take, claimed) in [
            (Some(1), 2, true),
            (Some(2), 2, false),
            (Some(3), 2, false),
            (None, 1, true),
        ] {
            match service_taken_over(&owned_by(owner), "run-1", take) {
                ServiceClaim::TakeOver(svc) => {
                    assert!(claimed, "owner {owner:?}, take {take}");
                    assert_eq!(labelled_take(svc.metadata.labels.as_ref()), Some(take));
                }
                ServiceClaim::Newer => assert!(!claimed, "owner {owner:?}, take {take}"),
                ServiceClaim::OtherRun => panic!("the Run's own Service"),
            }
        }
        let pod = pod_of(4);
        assert_eq!(labelled_take(pod.metadata.labels.as_ref()), Some(4));
        let name = pod.metadata.name.unwrap();
        assert_eq!(take_of_resource_name(&name), Some(4), "{name}");
        assert_eq!(take_of_resource_name("db"), None);
    }

    // ADR-0058: the NetworkPolicy targets the service Pod and admits ingress ONLY
    // from same-run Pods carrying the service's opt-in label — the least-privilege
    // hole `uses:` scopes. A Pod that opts into nothing is denied.
    #[test]
    fn shared_service_network_policy_admits_only_opt_in_pods() {
        let np = build_network_policy("run-1", "db", 1, "ns", &[5432]);
        let spec = np.spec.unwrap();
        // Target = the service Pod.
        let target = spec.pod_selector.unwrap().match_labels.unwrap();
        assert_eq!(
            target.get("scarab.io/service").map(String::as_str),
            Some("db")
        );
        assert_eq!(
            spec.policy_types.as_deref(),
            Some(&["Ingress".to_string()][..])
        );
        // Ingress source peer = same-run Pods with the db opt-in label.
        let rule = &spec.ingress.unwrap()[0];
        let peer_sel = rule.from.as_ref().unwrap()[0]
            .pod_selector
            .as_ref()
            .unwrap()
            .match_labels
            .as_ref()
            .unwrap();
        assert_eq!(
            peer_sel.get("scarab.io/run").map(String::as_str),
            Some("run-1")
        );
        assert_eq!(
            peer_sel.get("scarab.io/uses.db").map(String::as_str),
            Some("true"),
            "only Pods opted into `db` are admitted"
        );
        assert_eq!(
            rule.ports.as_ref().unwrap()[0].port,
            Some(IntOrString::Int(5432))
        );
    }

    // ADR-0058 (Rerun collision fix): a shared service's Pod / NetworkPolicy name
    // is Take-scoped (`{run, name, take}`), so a Rerun's fresh Take never reuses
    // the prior (still-terminating) Take's name in this single-namespace executor.
    // Distinct Takes -> distinct names; same Take -> stable name (launch re-attach);
    // the name stays DNS-1123-safe and ≤63 chars even for a long service name and
    // a large Take.
    #[test]
    fn service_resource_name_is_take_scoped_and_dns_safe() {
        // Same {run, name} but different Take must NOT collide.
        let t1 = service_resource_name("run-1", "postgres", 1);
        let t2 = service_resource_name("run-1", "postgres", 2);
        assert_ne!(t1, t2, "a Rerun's Take must get a distinct resource name");

        // Same {run, name, take} is stable (idempotent launch re-attaches).
        assert_eq!(t1, service_resource_name("run-1", "postgres", 1));

        // The Pod and NetworkPolicy builders agree on the Take-scoped name so
        // teardown-by-handle targets the right instance.
        let pod = build_service_pod("run-1", "postgres", 2, "ns", &Default::default());
        let np = build_network_policy("run-1", "postgres", 2, "ns", &[5432]);
        assert_eq!(pod.metadata.name.as_deref(), Some(t2.as_str()));
        assert_eq!(np.metadata.name.as_deref(), Some(t2.as_str()));

        // DNS-1123 label safety + ≤63 for a pathological name and a huge Take.
        let long = "a-really-long-service-name-that-exceeds-the-slug-budget-considerably";
        let n = service_resource_name("some-run-id", long, i64::MAX);
        assert!(
            n.len() <= 63,
            "name {n:?} exceeds the 63-char DNS label limit"
        );
        assert!(
            n.chars()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-'),
            "name {n:?} is not DNS-1123-label-safe"
        );
        assert!(
            !n.starts_with('-') && !n.ends_with('-'),
            "name {n:?} has a dangling dash"
        );
        // Even when the readable suffix is clipped, folding the Take into the hash
        // keeps different Takes distinct.
        assert_ne!(n, service_resource_name("some-run-id", long, i64::MAX - 1));
    }

    /// A shared service's Pod / NetworkPolicy name carries the first 64 bits
    /// of SHA-256 over `{run, name, take}`: a different Run, service or Take
    /// gets a different name, two long service names that share their first
    /// 30 characters included, and the name is a DNS label of at most 63
    /// characters.
    /// Kills: the 32-bit FNV of `{run, take}` (git-bug ac663bd), which left
    /// the service name out of the hash, so two such long names of one Run
    /// shared a Pod, and whose short hash two Runs could share.
    #[test]
    fn the_unit_name_hashes_run_name_and_take_with_sha256() {
        let long = "a-really-long-service-name-that-exceeds-the-slug-budget-considerably";
        let base = service_resource_name("run-a", "db", 1);
        let sha = scarab_storage::sha256_hex("run-a\u{0}db\u{0}1".as_bytes());
        assert!(base.contains(&format!("-{}-", &sha[..16])), "{base}");
        assert!(base.ends_with("-t1"), "{base}");
        for other in [
            service_resource_name("run-b", "db", 1),
            service_resource_name("run-a", "cache", 1),
            service_resource_name("run-a", "db", 2),
        ] {
            assert_ne!(base, other);
        }
        assert_ne!(
            service_resource_name("run-a", &format!("{long}-one"), 1),
            service_resource_name("run-a", &format!("{long}-two"), 1),
        );
        for take in [1, 999, i64::MAX, i64::MIN] {
            let n = service_resource_name("0192f3a4-5b6c-7d8e-9f01-23456789abcd", long, take);
            assert!(n.len() <= 63, "{n:?}");
            assert!(
                n.chars()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-'),
                "{n:?}"
            );
            assert!(!n.starts_with('-') && !n.ends_with('-'), "{n:?}");
            let sha = scarab_storage::sha256_hex(
                format!("0192f3a4-5b6c-7d8e-9f01-23456789abcd\u{0}{long}\u{0}{take}").as_bytes(),
            );
            assert!(
                n.contains(&sha[..16]),
                "the 63-char cut never reaches the hash: {n:?}"
            );
        }
    }

    /// A launch that finds an object at its Pod's or NetworkPolicy's name
    /// adopts it only when the object's Run, service and Take labels are
    /// those of the object it tried to create.
    /// Kills: the adopt-every-409 launch (git-bug ac663bd), under which a
    /// Run whose name met another Run's used that Run's service Pod, and
    /// its teardown later deleted it.
    #[test]
    fn a_launch_adopts_only_its_own_unit() {
        type Labels = Option<std::collections::BTreeMap<String, String>>;
        fn pod(run: &str, name: &str, take: i64) -> Labels {
            build_service_pod(run, name, take, "ns", &Default::default())
                .metadata
                .labels
        }
        fn policy(run: &str, name: &str, take: i64) -> Labels {
            build_network_policy(run, name, take, "ns", &[5432])
                .metadata
                .labels
        }
        let makers: [fn(&str, &str, i64) -> Labels; 2] = [pod, policy];
        for labels in makers {
            let mine = labels("run-a", "db", 1);
            assert!(service_unit_adoptable(mine.as_ref(), mine.as_ref()));
            for theirs in [
                labels("run-b", "db", 1),
                labels("run-a", "cache", 1),
                labels("run-a", "db", 2),
            ] {
                assert!(
                    !service_unit_adoptable(theirs.as_ref(), mine.as_ref()),
                    "{theirs:?}"
                );
            }
            // An object with no labels, or without the Take (made by
            // someone else, or by an older binary), is not adopted.
            assert!(!service_unit_adoptable(None, mine.as_ref()));
            let mut no_take = mine.clone().unwrap();
            no_take.remove(SERVICE_TAKE_LABEL);
            assert!(!service_unit_adoptable(Some(&no_take), mine.as_ref()));
        }
    }

    /// The k8s Service of a shared service is named for its `{run, name}`:
    /// two Runs that declare `db` in one step namespace get two Services,
    /// and every Take of one Run gets the same one (a later Take takes it
    /// over). The name is a valid Service name for any declared name, and
    /// its hash is SHA-256 (64 bits of it), not one cheap to aim at.
    /// Kills: the Service named `db` for every Run (git-bug 4f065ab), a
    /// Take in the name, which would break the takeover across Takes, and
    /// an FNV hash a long chosen name could land on another Run's.
    #[test]
    fn the_service_name_is_run_scoped_and_take_stable() {
        let a = build_service("run-a", "db", 1, "ns", &[5432]);
        let b = build_service("run-b", "db", 1, "ns", &[5432]);
        assert_ne!(a.metadata.name, b.metadata.name);
        assert_eq!(
            a.metadata.name,
            build_service("run-a", "db", 7, "ns", &[5432]).metadata.name,
            "every Take of a Run shares the Service"
        );
        assert_ne!(
            service_object_name("run-a", "db"),
            service_object_name("run-a", "cache")
        );
        let long = "a-really-long-service-name-that-exceeds-the-slug-budget-considerably";
        for (run, name) in [
            ("0192f3a4-5b6c-7d8e-9f01-23456789abcd", long),
            ("run-1", "db"),
            ("run-1", "9lives"),
        ] {
            let n = service_object_name(run, name);
            assert!(n.len() <= 58, "{n:?} is longer than 58 characters");
            let sha = scarab_storage::sha256_hex(format!("{run}\u{0}{name}").as_bytes());
            assert!(n.ends_with(&format!("-{}", &sha[..16])), "{n:?}");
            assert!(n.starts_with(|c: char| c.is_ascii_lowercase()), "{n:?}");
            assert!(
                n.chars()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-'),
                "{n:?} is not a DNS label"
            );
            assert!(!n.ends_with('-'), "{n:?}");
        }
        // Two long names that share the first 30 characters stay apart.
        assert_ne!(
            service_object_name("run-1", &format!("{long}-one")),
            service_object_name("run-1", &format!("{long}-two"))
        );
    }

    /// A Step resolves the declared service name to its own Run's Service:
    /// the Run-scoped one, else the one an older binary named for the
    /// declared service for this Run, and never a Service another Run made.
    /// Kills: a Step of Run B that reached Run A's `db` (git-bug 4f065ab),
    /// and an upgrade fallback that took the bare `db` Service whoever made it.
    #[test]
    fn a_step_reaches_only_its_own_runs_service() {
        let with_ip = |mut svc: k8s_openapi::api::core::v1::Service, ip: &str| {
            svc.spec.as_mut().unwrap().cluster_ip = Some(ip.to_string());
            svc
        };
        let scoped = |run: &str, ip: &str| with_ip(build_service(run, "db", 1, "ns", &[5432]), ip);
        // What an older binary made: the same labels, named `db`.
        let legacy = |run: &str, ip: &str| {
            let mut svc = scoped(run, ip);
            svc.metadata.name = Some("db".to_string());
            svc
        };
        let names = service_object_names("run-b", "db");
        assert_eq!(names[0], service_object_name("run-b", "db"));
        assert_eq!(names[1], "db");

        let ip = |found: [Option<&k8s_openapi::api::core::v1::Service>; 2]| {
            service_host_alias("run-b", "ns", "db", found).map(|a| a.ip)
        };
        let (own, other) = (scoped("run-b", "10.0.0.2"), scoped("run-a", "10.0.0.1"));
        let (own_old, other_old) = (legacy("run-b", "10.0.0.4"), legacy("run-a", "10.0.0.3"));
        // Run B's Service, with Run A's old `db` beside it.
        assert_eq!(
            ip([Some(&own), Some(&other_old)]).as_deref(),
            Some("10.0.0.2")
        );
        // Run B started by an older binary: its own `db`.
        assert_eq!(ip([None, Some(&own_old)]).as_deref(), Some("10.0.0.4"));
        // Only another Run's Service, at either name: the Step does not start.
        assert_eq!(ip([None, Some(&other_old)]), None);
        assert_eq!(ip([Some(&other), None]), None);
        assert_eq!(ip([None, None]), None);
        // A Service with no address yet (or headless) is not reachable.
        assert_eq!(ip([Some(&with_ip(own.clone(), "")), None]), None);
        assert_eq!(ip([Some(&with_ip(own.clone(), "None")), None]), None);

        let alias = service_host_alias("run-b", "steps", "db", [Some(&own), None]).unwrap();
        assert_eq!(
            alias.hostnames.unwrap(),
            [
                "db",
                "db.steps",
                "db.steps.svc",
                "db.steps.svc.cluster.local"
            ]
        );
    }

    /// A shared service's teardown lists its Services by the `{run, service}`
    /// labels of its Pod, which every Service of it carries, whatever its
    /// name (Run-scoped, or the declared name an older binary gave it).
    /// Kills: a teardown that looked the Service up by the declared name,
    /// which no longer exists for a Run this binary starts.
    #[test]
    fn teardown_finds_the_services_by_the_pods_labels() {
        let pod = build_service_pod("run-1", "db", 2, "ns", &Default::default());
        let selector = services_of_pod_selector(pod.metadata.labels.as_ref()).unwrap();
        assert_eq!(selector, "scarab.io/run=run-1,scarab.io/service=db");
        let svc = build_service("run-1", "db", 2, "ns", &[5432]);
        let labels = svc.metadata.labels.unwrap();
        for term in selector.split(',') {
            let (k, v) = term.split_once('=').unwrap();
            assert_eq!(labels.get(k).map(String::as_str), Some(v), "{k}");
        }
        assert_eq!(services_of_pod_selector(None), None);
    }

    /// A teardown whose service Pod is already gone (evicted, its node
    /// lost, deleted by hand) reads the Run, service and Take off the
    /// NetworkPolicy instead, and decides about the Service as it would
    /// from the Pod: its own Take's Service goes, a newer Take's and another
    /// Run's stay. The Pod's name says nothing here (`x`): the Take comes
    /// from the NetworkPolicy's label.
    /// Kills: a teardown that found no labels once the Pod was gone and
    /// left the Run's Service behind (git-bug 4f40f09), and a NetworkPolicy
    /// without the Take label, whose teardown kept a Service it owned.
    #[test]
    fn a_teardown_finds_the_service_after_the_pod_is_gone() {
        let pod = build_service_pod("run-1", "db", 2, "ns", &Default::default());
        let policy = build_network_policy("run-1", "db", 2, "ns", &[5432]);
        let from_pod = teardown_labels(Some(&pod), Some(&policy));
        let from_policy = teardown_labels(None, Some(&policy));
        assert_eq!(from_pod, pod.metadata.labels);
        assert_eq!(teardown_labels(None, None), None);
        assert_eq!(
            services_of_pod_selector(from_policy.as_ref()),
            services_of_pod_selector(from_pod.as_ref()),
        );
        assert!(services_of_pod_selector(from_policy.as_ref()).is_some());
        let owned_by = |run: &str, take: i64| build_service(run, "db", take, "ns", &[5432]);
        // (the Service's Run, its owner Take, deleted)
        for (run, owner, deleted) in [
            ("run-1", 1, true),
            ("run-1", 2, true),
            ("run-1", 3, false),
            ("run-2", 1, false),
        ] {
            assert_eq!(
                service_deleted_by_teardown(&owned_by(run, owner), from_policy.as_ref(), "x"),
                deleted,
                "{run} take {owner}"
            );
        }
    }

    /// The teardown of a shared service asks for the step Pods of its Run
    /// that `uses:` it, by the labels of the service's Pod or NetworkPolicy:
    /// the selector matches such a step Pod and not one of another Run or
    /// one that opts into nothing. Of those, a Pod still running, in its
    /// termination grace or Pending holds the Service; a finished one
    /// (`Succeeded`, `Failed`) does not.
    /// Kills: a teardown that deleted the Service while a cancelled Step
    /// that uses it was still in its grace with the Service's ClusterIP in
    /// its hosts file (git-bug 4f40f09); and one that waited on finished
    /// step Pods, which the executor keeps until the sweep, so the Service
    /// stayed for an hour after every Run.
    #[test]
    fn a_service_is_kept_only_while_a_step_that_uses_it_may_run() {
        use k8s_openapi::api::core::v1::PodStatus;
        let pod = build_service_pod("run-1", "db", 1, "ns", &Default::default());
        let policy = build_network_policy("run-1", "db", 1, "ns", &[5432]);
        let selector = consumers_of_service_selector(pod.metadata.labels.as_ref()).unwrap();
        assert_eq!(selector, "scarab.io/run=run-1,scarab.io/uses.db=true");
        assert_eq!(
            consumers_of_service_selector(policy.metadata.labels.as_ref()).as_deref(),
            Some(selector.as_str())
        );
        assert_eq!(consumers_of_service_selector(None), None);
        let matches = |p: &k8s_openapi::api::core::v1::Pod| {
            let labels = p.metadata.labels.clone().unwrap_or_default();
            selector.split(',').all(|term| {
                let (k, v) = term.split_once('=').unwrap();
                labels.get(k).map(String::as_str) == Some(v)
            })
        };
        let mut uses_db = busybox();
        uses_db.uses = vec!["db".into()];
        let step = pod_for(&uses_db);
        assert!(matches(&step), "a step Pod of run-1 that uses db");
        assert!(
            !matches(&pod_for(&busybox())),
            "a step Pod that uses nothing"
        );
        assert!(!matches(&pod), "the service Pod itself");

        let in_phase = |phase: Option<&str>| {
            let mut p = step.clone();
            p.status = Some(PodStatus {
                phase: phase.map(str::to_string),
                ..Default::default()
            });
            p
        };
        for (phase, holds) in [
            (None, true),
            (Some("Pending"), true),
            (Some("Running"), true),
            (Some("Unknown"), true),
            (Some("Succeeded"), false),
            (Some("Failed"), false),
        ] {
            assert_eq!(may_reach_service(&in_phase(phase)), holds, "{phase:?}");
        }
    }

    /// A Step that `uses:` a shared service is refused when an operator's
    /// placement puts its Pod on the host network, where the kubelet
    /// ignores the hosts entries; a Step that uses no service, or keeps the
    /// Pod network, is not.
    /// Kills: a Step on the host network that resolved `db` through the
    /// node's DNS, to no Service or to another Run's (git-bug 4f065ab).
    #[test]
    fn a_step_that_uses_a_service_is_refused_on_the_host_network() {
        use crate::overlay::apply_placement;
        use crate::placement::PlacementConfig;
        let host_network = PlacementConfig {
            baseline: Some(serde_json::json!({"spec": {"hostNetwork": true}})),
            ..Default::default()
        };
        let placed = |uses: &[&str], placement: &PlacementConfig| {
            let mut spec = busybox();
            spec.uses = uses.iter().map(|u| u.to_string()).collect();
            let pod = apply_placement(pod_for(&spec), "s", &spec, placement).unwrap();
            host_network_refusal(&pod, &spec.uses)
        };
        let why = placed(&["db", "cache"], &host_network).expect("refused");
        assert!(
            why.contains("`db`, `cache`") && why.contains("hostNetwork"),
            "{why}"
        );
        assert_eq!(placed(&[], &host_network), None);
        assert_eq!(placed(&["db"], &PlacementConfig::default()), None);
    }

    /// A shared service whose hosts entry would name the host Scarab's own
    /// containers reach is found, in every form the entry has, and a host
    /// that only starts with the name is not.
    /// Kills: a service named `scarab` in the release namespace that sent
    /// the results sidecar's token to the author's service Pod.
    #[test]
    fn an_alias_never_takes_the_name_of_scarabs_own_hosts() {
        let svc = |name: &str| {
            let mut s = build_service("run-1", name, 1, "scarab", &[80]);
            s.spec.as_mut().unwrap().cluster_ip = Some("10.0.0.9".into());
            s
        };
        let alias = |name: &str| {
            service_host_alias("run-1", "scarab", name, [Some(&svc(name)), None]).unwrap()
        };
        let urls = vec![
            "http://scarab.scarab.svc".to_string(),
            "http://user@Scarab-Workspace.scarab.svc.cluster.local.:9000/x".to_string(),
            "scarab-workspace-0".to_string(),
        ];
        assert_eq!(
            alias_shadowing(&alias("scarab"), &urls),
            Some("scarab.scarab.svc")
        );
        assert_eq!(
            alias_shadowing(&alias("scarab-workspace"), &urls),
            Some("scarab-workspace.scarab.svc.cluster.local")
        );
        assert_eq!(
            alias_shadowing(&alias("scarab-workspace-0"), &urls),
            Some("scarab-workspace-0")
        );
        assert_eq!(alias_shadowing(&alias("db"), &urls), None);
        assert_eq!(alias_shadowing(&alias("scarab-svc"), &urls), None);
    }
}
