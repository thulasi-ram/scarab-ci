//! Service containers (ADR-0058): a sidecar service in the step Pod, and the
//! Pod, Service and NetworkPolicy of a shared service.

use super::{env_var, pass_through_k8s_expansion};
use crate::names::{
    fnv1a, sanitize_dns, sanitize_label, truncate, SERVICE_CONTAINER_PREFIX, SERVICE_POD_CONTAINER,
    VALUE_LEDGER_LABEL,
};
use k8s_openapi::api::core::v1::{
    Capabilities, Container, ContainerPort, ExecAction, HTTPGetAction, Pod, PodSpec, Probe,
    SeccompProfile, SecurityContext, Service, ServicePort, ServiceSpec, TCPSocketAction,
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
/// namespace: `scarab-svc-<name>-<runhash>-t<take>`. Keyed on `{run, name, take}`
/// — the ADR-0058 instance key. This executor pins ONE fixed namespace for every
/// Take (not a namespace-per-Take substrate), so a human Rerun advances the Take
/// while the prior Take's Pod is still terminating in the SAME namespace. A
/// Take-agnostic name would collide: `pods.create` for the fresh Take would 409
/// onto the terminating prior Pod, `adopt_conflict` would swallow it, no fresh
/// Pod would be born, and readiness would never resolve → the service fails-closed
/// on a Rerun even though it ran fine earlier. Folding the Take in makes each
/// generation's resources distinct so the races never touch.
///
/// The `take` is folded into the hash (so distinctness holds for ANY i64) AND a
/// human-readable `-t<take>` suffix is appended; the whole thing is truncated to
/// the 63-char DNS-1123 label limit (the hash guarantees uniqueness even if the
/// suffix is clipped for an absurdly large take). DNS-1123-safe, ≤63 chars.
fn service_resource_name(run: &str, name: &str, take: i64) -> String {
    let hash = fnv1a(&format!("{run}\u{0}{take}"));
    let slug = truncate(&sanitize_dns(name), 30);
    truncate(&format!("scarab-svc-{slug}-{hash:08x}-t{take}"), 63)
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

/// The Take `labels` name ([`SERVICE_TAKE_LABEL`]); `None` for an object an
/// older binary created without it.
/// The Run a shared service's object was made for (`scarab.io/run`).
fn labelled_run(labels: Option<&std::collections::BTreeMap<String, String>>) -> Option<&str> {
    labels?.get("scarab.io/run").map(String::as_str)
}

fn labelled_take(labels: Option<&std::collections::BTreeMap<String, String>>) -> Option<i64> {
    labels?.get(SERVICE_TAKE_LABEL)?.parse().ok()
}

/// The Take a shared service's Pod name ([`service_resource_name`]) ends
/// in, for a Pod an older binary created without [`SERVICE_TAKE_LABEL`].
fn take_of_resource_name(name: &str) -> Option<i64> {
    name.rsplit_once("-t")?.1.parse().ok()
}

/// What the launch of Take `take` writes over `existing`, the k8s Service
/// already there: every Take of a `{run, name}` shares that one Service
/// (the stable DNS name), so the launch takes it over from an older Take or
/// an unlabelled one (the Service stamped with `take`, to be written at the
/// `resourceVersion` read), and leaves it to a newer one (`None`).
///
/// A Service another Run made (its `scarab.io/run` label names a different
/// Run: one step namespace, two Runs declaring the same service name) is
/// never taken over: its selector would then send that Run's Steps to this
/// Run's Pod. It is left as it is, which is what launch did before Takes
/// owned the Service (the cross-Run name clash is git-bug 4f065ab).
pub(crate) fn service_taken_over(existing: &Service, run: &str, take: i64) -> Option<Service> {
    if labelled_run(existing.metadata.labels.as_ref())
        .is_some_and(|owner| owner != sanitize_label(run))
    {
        return None;
    }
    if labelled_take(existing.metadata.labels.as_ref()).is_some_and(|owner| owner >= take) {
        return None;
    }
    let mut svc = existing.clone();
    svc.metadata
        .labels
        .get_or_insert_with(Default::default)
        .insert(SERVICE_TAKE_LABEL.to_string(), take.to_string());
    Some(svc)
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

/// Build the **k8s Service** for a shared service (ADR-0058): a stable cluster
/// DNS name equal to the declared service `name`, so opt-in Pods reach it at
/// `<name>:<port>`. Its selector targets the service Pod's labels.
///
/// Deliberately NOT Take-scoped (unlike the Pod / NetworkPolicy): the object name
/// is the declared DNS name and MUST stay stable across Reruns or `<name>:<port>`
/// would stop resolving for consuming steps. Its `{run, name}` selector matches
/// every Take's service Pod, so as a stale Take's Pod drains the Service simply
/// converges on the live Take's Pod. It carries the Take that owns it
/// ([`SERVICE_TAKE_LABEL`]), `take` here: a later Take's launch takes it over
/// ([`service_taken_over`]) and an earlier Take's teardown leaves it alone
/// ([`service_deleted_by_teardown`]).
pub fn build_service(run: &str, name: &str, take: i64, namespace: &str, ports: &[u16]) -> Service {
    Service {
        metadata: ObjectMeta {
            // The Service object name IS the declared name → DNS `<name>:<port>`.
            name: Some(sanitize_dns(name)),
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
            labels: Some(service_labels(run, name)),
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
        build_network_policy, build_service, build_service_pod, labelled_take,
        service_deleted_by_teardown, service_resource_name, service_taken_over,
        take_of_resource_name, SERVICE_TAKE_LABEL,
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
        assert!(service_taken_over(&theirs, "run-b", 5).is_none());
        let mine = build_service_pod("run-b", "db", 5, "ns", &Default::default());
        let name = mine.metadata.name.clone().unwrap();
        assert!(!service_deleted_by_teardown(
            &theirs,
            mine.metadata.labels.as_ref(),
            &name
        ));
        // The same Run still takes over and tears down as before.
        assert!(service_taken_over(&theirs, "run-a", 2).is_some());
        let own = build_service_pod("run-a", "db", 1, "ns", &Default::default());
        let own_name = own.metadata.name.clone().unwrap();
        assert!(service_deleted_by_teardown(
            &theirs,
            own.metadata.labels.as_ref(),
            &own_name
        ));
    }

    // ADR-0058: the k8s Service is named for the declared service (cluster DNS
    // `<name>:<port>`) and selects the service Pod by its labels.
    #[test]
    fn shared_service_object_gives_dns_name_and_selects_the_pod() {
        let svc = build_service("run-1", "db", 3, "ns", &[5432]);
        assert_eq!(
            svc.metadata.name.as_deref(),
            Some("db"),
            "DNS name = service name"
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
            let over = service_taken_over(&owned_by(owner), "run-1", take);
            assert_eq!(over.is_some(), claimed, "owner {owner:?}, take {take}");
            if let Some(svc) = over {
                assert_eq!(labelled_take(svc.metadata.labels.as_ref()), Some(take));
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
}
