//! The Kubernetes objects of the plugin runtime, built as data (ADR-0072 §9).
//!
//! Pure: no client, no I/O. What a Plugin Pod may do is decided here, so it
//! is unit-tested here — the live tier only proves the cluster enforces it.

use std::collections::BTreeMap;

use k8s_openapi::api::apps::v1::{Deployment, DeploymentSpec, DeploymentStrategy};
use k8s_openapi::api::core::v1::{
    Capabilities, Container, ContainerPort, EmptyDirVolumeSource, EnvVar, PersistentVolumeClaim,
    PersistentVolumeClaimVolumeSource, PodSecurityContext, PodSpec, PodTemplateSpec,
    ProjectedVolumeSource, ResourceRequirements, SeccompProfile, SecurityContext, Service,
    ServiceAccount, ServiceAccountTokenProjection, ServicePort, ServiceSpec, Volume, VolumeMount,
    VolumeProjection,
};
use k8s_openapi::api::networking::v1::{
    IPBlock, NetworkPolicy, NetworkPolicyEgressRule, NetworkPolicyIngressRule, NetworkPolicyPeer,
    NetworkPolicyPort, NetworkPolicySpec,
};
use k8s_openapi::apimachinery::pkg::api::resource::Quantity;
use k8s_openapi::apimachinery::pkg::apis::meta::v1::{LabelSelector, ObjectMeta};
use k8s_openapi::apimachinery::pkg::util::intstr::IntOrString;

use scarab_plugin::{
    service_account_for, PluginInstallation, PluginStorage, BROKER_TOKEN_AUDIENCE,
    PLUGIN_ENDPOINT_PORT, PLUGIN_ENV_BROKER_TOKEN_FILE, PLUGIN_ENV_BROKER_URL,
    PLUGIN_ENV_ENDPOINT_PORT, PLUGIN_STORAGE_OWNER_ANNOTATION, RESERVED_CONFIG_KEY_PREFIX,
};

use crate::probe_protocol::{self_check_script, PROBE_CANARY_PORT};
use crate::{BrokerPeer, LABEL_INSTALLATION, LABEL_MANAGED_BY, LABEL_PLUGIN_WORKLOAD, MANAGED_BY};

/// The baseline's NetworkPolicy names.
pub const DEFAULT_DENY_POLICY: &str = "default-deny";
pub const PLUGIN_EGRESS_POLICY: &str = "plugin-egress";
/// The isolation probe's two allowances (see [`crate::probe`]): its control
/// Pod may reach the canary, and the canary accepts connections from the
/// namespace. Neither selects a Plugin workload.
pub const PROBE_CONTROL_EGRESS_POLICY: &str = "isolation-probe-control-egress";
pub const PROBE_CANARY_INGRESS_POLICY: &str = "isolation-probe-canary-ingress";
/// The baseline policy that admits the Scarab server, and nothing else, to a
/// Plugin's endpoint port (ADR-0086 §1).
pub const PLUGIN_ENDPOINT_INGRESS_POLICY: &str = "plugin-endpoint-ingress";

/// The label on the Pods of an installation that serves HTTP to the server
/// ([`serves_http`]: an endpoint, UI pages, or both): what
/// [`PLUGIN_ENDPOINT_INGRESS_POLICY`] selects. Only those Pods take any
/// ingress at all; every other Plugin Pod keeps `default-deny`'s none.
pub const LABEL_PLUGIN_ENDPOINT: &str = "scarab.io/plugin-endpoint";

/// The prefix of an installation's endpoint Service: `<prefix><id>`.
pub const ENDPOINT_SERVICE_PREFIX: &str = "scarab-plugin-endpoint-";

/// The isolation probe's Pods: `scarab.io/isolation-probe=<nonce>` on all
/// three, and a role.
pub const LABEL_PROBE: &str = "scarab.io/isolation-probe";
pub const LABEL_PROBE_ROLE: &str = "scarab.io/isolation-probe-role";
pub const PROBE_ROLE_CANARY: &str = "canary";
pub const PROBE_ROLE_CONTROL: &str = "control";
pub const PROBE_ROLE_PLUGIN: &str = "plugin";
/// Where the cluster's DNS lives. Every mainstream distribution (kind, k3s,
/// EKS, GKE, AKS) runs CoreDNS/kube-dns in `kube-system` labelled
/// `k8s-app=kube-dns`. Only the probe's CONTROL Pod is allowed to it — its
/// positive DNS check is what makes a Plugin's "no answer" mean something; a
/// cluster that resolves elsewhere (node-local DNS) fails that check —
/// loudly, which is the point. A Plugin gets no DNS at all.
pub const DNS_NAMESPACE: &str = "kube-system";
pub const DNS_POD_LABEL: (&str, &str) = ("k8s-app", "kube-dns");

/// The projected broker token (ADR-0072 §11): short-lived — the kubelet
/// rotates it in place before it expires — and good only for the broker.
pub const BROKER_TOKEN_EXPIRATION_SECONDS: i64 = 600;
pub const BROKER_TOKEN_DIR: &str = "/var/run/secrets/scarab/broker";
pub const BROKER_TOKEN_FILE: &str = "token";
/// Beside the broker token, for a Plugin that resolves gates: its
/// `scarab-api` token (ADR-0076 §7), with the same lifetime.
pub const API_TOKEN_FILE: &str = "api-token";

/// The unprivileged uid/gid a Plugin runs as (distroless `nonroot`).
pub const PLUGIN_UID: i64 = 65532;

/// The scratch directory every Plugin gets: the one writable path beside
/// its storage claim, if it has one.
pub const PLUGIN_TMP_DIR: &str = "/tmp";

/// The Pod volume an installation's storage claim is mounted from.
pub const STORAGE_VOLUME: &str = "storage";

/// The CPU ceiling of every container in a Plugin Pod: a spinning (or
/// compromised) Plugin gets half a core, never the node.
pub const PLUGIN_CPU_LIMIT: &str = "500m";
/// How long a stopping Plugin Pod gets before the kubelet kills it.
pub const PLUGIN_TERMINATION_GRACE_SECS: i64 = 5;

/// The name of an installation's ServiceAccount: `plugin-<id>`. Keyed by id
/// (never the name), so a reinstall under a new id cannot be reached with the
/// old installation's tokens. The broker reads the installation from it
/// (TokenReview names the ServiceAccount), so it never changes shape.
pub fn service_account_name(installation_id: &str) -> String {
    service_account_for(installation_id)
}

/// The prefix of every plugin Deployment's name.
pub const DEPLOYMENT_PREFIX: &str = "scarab-plugin-";

/// The longest Deployment name whose Pods keep their full name: a Pod is
/// `<deployment>-<pod-template-hash, up to 10>-<5 random>`, and a Pod name
/// longer than 63 characters is not a valid hostname.
pub const MAX_DEPLOYMENT_NAME: usize = 63 - 17;

/// The name of an installation's Deployment, for people reading `kubectl`:
/// `scarab-plugin-<name, vowels dropped>-<id>`, e.g. `argocd-staging` with
/// id `a987fb14ae` is `scarab-plugin-rgcd-stgng-a987fb14ae`. The id keeps it
/// unique (installation names are unique within an org, not across orgs).
/// Nothing is keyed by this name: the runtime finds an installation's
/// Deployments by the [`LABEL_INSTALLATION`] label, and the broker by the
/// ServiceAccount ([`service_account_name`]).
pub fn deployment_name(installation: &PluginInstallation) -> String {
    let room = MAX_DEPLOYMENT_NAME - DEPLOYMENT_PREFIX.len() - 1 - installation.id.len();
    match name_abbreviation(&installation.name, room) {
        abbreviation if abbreviation.is_empty() => {
            format!("{DEPLOYMENT_PREFIX}{}", installation.id)
        }
        abbreviation => format!("{DEPLOYMENT_PREFIX}{abbreviation}-{}", installation.id),
    }
}

/// An installation name with its vowels dropped, word by word (a word with
/// nothing left is dropped too), cut to at most `max` characters, never
/// ending in `-`. Digits are kept: `prod-eu-2` is `prd-2`.
fn name_abbreviation(name: &str, max: usize) -> String {
    let words: Vec<String> = name
        .split('-')
        .map(|word| {
            word.chars()
                .filter(|c| c.is_ascii_alphanumeric() && !"aeiou".contains(*c))
                .collect::<String>()
        })
        .filter(|word| !word.is_empty())
        .collect();
    let mut joined = words.join("-");
    joined.truncate(max);
    joined.trim_end_matches('-').to_string()
}

/// The labels every object of one installation carries; the Deployment's
/// selector is the id label alone.
pub fn installation_labels(installation_id: &str) -> BTreeMap<String, String> {
    BTreeMap::from([
        (LABEL_INSTALLATION.to_string(), installation_id.to_string()),
        (LABEL_MANAGED_BY.to_string(), MANAGED_BY.to_string()),
    ])
}

fn meta(name: &str, namespace: &str, labels: BTreeMap<String, String>) -> ObjectMeta {
    ObjectMeta {
        name: Some(name.to_string()),
        namespace: Some(namespace.to_string()),
        labels: Some(labels),
        ..Default::default()
    }
}

fn managed_labels() -> BTreeMap<String, String> {
    BTreeMap::from([(LABEL_MANAGED_BY.to_string(), MANAGED_BY.to_string())])
}

fn selector(labels: &[(&str, &str)]) -> LabelSelector {
    LabelSelector {
        match_labels: Some(
            labels
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect(),
        ),
        ..Default::default()
    }
}

fn tcp(port: u16) -> NetworkPolicyPort {
    NetworkPolicyPort {
        port: Some(IntOrString::Int(i32::from(port))),
        protocol: Some("TCP".to_string()),
        ..Default::default()
    }
}

/// `default-deny`: every Pod in the namespace, ingress AND egress, no rule —
/// so Plugin to Plugin is denied both ways, and a Pod with no other policy
/// reaches nothing (ADR-0072 §9).
pub fn default_deny_policy(namespace: &str) -> NetworkPolicy {
    NetworkPolicy {
        metadata: meta(DEFAULT_DENY_POLICY, namespace, managed_labels()),
        spec: Some(NetworkPolicySpec {
            pod_selector: Some(LabelSelector::default()),
            policy_types: Some(vec!["Ingress".to_string(), "Egress".to_string()]),
            ingress: None,
            egress: None,
        }),
    }
}

/// The DNS egress rule: UDP and TCP 53 to the cluster DNS Pods only. For the
/// probe's control Pod alone — never a Plugin: the cluster resolver forwards
/// any name upstream, so even "kube-dns only" is a tunnel out.
fn dns_egress_rule() -> NetworkPolicyEgressRule {
    NetworkPolicyEgressRule {
        to: Some(vec![NetworkPolicyPeer {
            namespace_selector: Some(selector(&[("kubernetes.io/metadata.name", DNS_NAMESPACE)])),
            pod_selector: Some(selector(&[DNS_POD_LABEL])),
            ..Default::default()
        }]),
        ports: Some(vec![
            NetworkPolicyPort {
                port: Some(IntOrString::Int(53)),
                protocol: Some("UDP".to_string()),
                ..Default::default()
            },
            tcp(53),
        ]),
    }
}

/// The broker (the Scarab server's Pods) as a NetworkPolicy peer.
fn broker_peer(broker: &BrokerPeer) -> NetworkPolicyPeer {
    match broker {
        BrokerPeer::Pods {
            namespace: broker_ns,
            labels,
        } => NetworkPolicyPeer {
            namespace_selector: Some(selector(&[(
                "kubernetes.io/metadata.name",
                broker_ns.as_str(),
            )])),
            pod_selector: Some(LabelSelector {
                match_labels: Some(labels.clone()),
                ..Default::default()
            }),
            ..Default::default()
        },
        BrokerPeer::Cidr(cidr) => NetworkPolicyPeer {
            ip_block: Some(IPBlock {
                cidr: cidr.clone(),
                except: None,
            }),
            ..Default::default()
        },
    }
}

/// `plugin-egress`: what a Plugin workload may reach — the CredentialBroker's
/// port, nothing else (ADR-0072 §9). Not even DNS: CoreDNS's default
/// `forward .` resolves `<data>.attacker.example` recursively, so a DNS
/// allowance is a two-way channel out (data in the query names, commands in
/// the answers). A Plugin needs none — its only peer is the broker, and it is
/// handed the broker by IP. Egress only: its ingress stays at
/// `default-deny`'s nothing (owner default 4).
pub fn plugin_egress_policy(
    namespace: &str,
    broker: &BrokerPeer,
    broker_port: u16,
) -> NetworkPolicy {
    let broker_peer = broker_peer(broker);
    NetworkPolicy {
        metadata: meta(PLUGIN_EGRESS_POLICY, namespace, managed_labels()),
        spec: Some(NetworkPolicySpec {
            pod_selector: Some(selector(&[(LABEL_PLUGIN_WORKLOAD, "true")])),
            policy_types: Some(vec!["Egress".to_string()]),
            ingress: None,
            egress: Some(vec![NetworkPolicyEgressRule {
                to: Some(vec![broker_peer]),
                ports: Some(vec![tcp(broker_port)]),
            }]),
        }),
    }
}

/// The probe's control Pod may reach the canary and the cluster DNS. This is
/// what makes a failed plugin-side connection or lookup mean "the policy
/// held" rather than "the canary / the resolver was never reachable".
pub fn probe_control_egress_policy(namespace: &str) -> NetworkPolicy {
    NetworkPolicy {
        metadata: meta(PROBE_CONTROL_EGRESS_POLICY, namespace, managed_labels()),
        spec: Some(NetworkPolicySpec {
            pod_selector: Some(selector(&[(LABEL_PROBE_ROLE, PROBE_ROLE_CONTROL)])),
            policy_types: Some(vec!["Egress".to_string()]),
            ingress: None,
            egress: Some(vec![
                dns_egress_rule(),
                NetworkPolicyEgressRule {
                    to: Some(vec![NetworkPolicyPeer {
                        pod_selector: Some(selector(&[(LABEL_PROBE_ROLE, PROBE_ROLE_CANARY)])),
                        ..Default::default()
                    }]),
                    ports: Some(vec![tcp(PROBE_CANARY_PORT)]),
                },
            ]),
        }),
    }
}

/// The canary accepts connections from any Pod of the namespace, so the only
/// thing between the plugin-labelled probe and the canary is the plugin's
/// EGRESS policy — the thing under test.
pub fn probe_canary_ingress_policy(namespace: &str) -> NetworkPolicy {
    NetworkPolicy {
        metadata: meta(PROBE_CANARY_INGRESS_POLICY, namespace, managed_labels()),
        spec: Some(NetworkPolicySpec {
            pod_selector: Some(selector(&[(LABEL_PROBE_ROLE, PROBE_ROLE_CANARY)])),
            policy_types: Some(vec!["Ingress".to_string()]),
            ingress: Some(vec![NetworkPolicyIngressRule {
                from: Some(vec![NetworkPolicyPeer {
                    pod_selector: Some(LabelSelector::default()),
                    ..Default::default()
                }]),
                ports: Some(vec![tcp(PROBE_CANARY_PORT)]),
            }]),
            egress: None,
        }),
    }
}

/// `plugin-endpoint-ingress`: the Pods of an installation that serves HTTP
/// ([`LABEL_PLUGIN_ENDPOINT`]) accept connections on
/// [`PLUGIN_ENDPOINT_PORT`] from the Scarab server's Pods (the broker peer,
/// which is the server) and from nothing else: not another Plugin, not a
/// step Pod, not the internet. The Pod's egress stays `plugin-egress`.
pub fn plugin_endpoint_ingress_policy(namespace: &str, server: &BrokerPeer) -> NetworkPolicy {
    NetworkPolicy {
        metadata: meta(PLUGIN_ENDPOINT_INGRESS_POLICY, namespace, managed_labels()),
        spec: Some(NetworkPolicySpec {
            pod_selector: Some(selector(&[(LABEL_PLUGIN_ENDPOINT, "true")])),
            policy_types: Some(vec!["Ingress".to_string()]),
            ingress: Some(vec![NetworkPolicyIngressRule {
                from: Some(vec![broker_peer(server)]),
                ports: Some(vec![tcp(PLUGIN_ENDPOINT_PORT)]),
            }]),
            egress: None,
        }),
    }
}

/// Every NetworkPolicy of the namespace baseline, in apply order: the deny
/// first, so there is never a moment with an allowance and no deny.
pub fn baseline_policies(
    namespace: &str,
    broker: &BrokerPeer,
    broker_port: u16,
) -> Vec<NetworkPolicy> {
    vec![
        default_deny_policy(namespace),
        plugin_egress_policy(namespace, broker, broker_port),
        probe_control_egress_policy(namespace),
        probe_canary_ingress_policy(namespace),
        plugin_endpoint_ingress_policy(namespace, broker),
    ]
}

/// The name of an installation's endpoint Service.
pub fn endpoint_service_name(installation_id: &str) -> String {
    format!("{ENDPOINT_SERVICE_PREFIX}{installation_id}")
}

/// The endpoint Service of an installation that serves HTTP ([`serves_http`]):
/// a ClusterIP
/// on [`PLUGIN_ENDPOINT_PORT`], selecting that installation's Pods by their
/// id label and nothing else. The server reaches the Plugin through it by
/// a name it builds from the installation id; no caller chooses it.
pub fn endpoint_service(namespace: &str, installation: &PluginInstallation) -> Service {
    Service {
        metadata: meta(
            &endpoint_service_name(&installation.id),
            namespace,
            installation_labels(&installation.id),
        ),
        spec: Some(ServiceSpec {
            type_: Some("ClusterIP".to_string()),
            selector: Some(BTreeMap::from([(
                LABEL_INSTALLATION.to_string(),
                installation.id.clone(),
            )])),
            ports: Some(vec![ServicePort {
                name: Some("endpoint".to_string()),
                port: i32::from(PLUGIN_ENDPOINT_PORT),
                target_port: Some(IntOrString::Int(i32::from(PLUGIN_ENDPOINT_PORT))),
                protocol: Some("TCP".to_string()),
                ..Default::default()
            }]),
            ..Default::default()
        }),
        ..Default::default()
    }
}

/// Does `installation` serve an endpoint (its manifest registers one)? Such
/// a Plugin is `trusted_service`.
pub fn serves_endpoint(installation: &PluginInstallation) -> bool {
    installation.manifest.trust_tier().is_some()
}

/// Does `installation` take HTTP requests from the server on
/// [`PLUGIN_ENDPOINT_PORT`]: an endpoint ([`serves_endpoint`]), UI pages
/// (its manifest's `ui`, served under `/ui/`), or step credentials (its
/// `step_credential` registration, served at `/step-credential`, ADR-0090)?
/// Such a Plugin gets the endpoint Service, the port and
/// [`LABEL_PLUGIN_ENDPOINT`]; it is not made `trusted_service` by UI pages
/// or step credentials alone.
pub fn serves_http(installation: &PluginInstallation) -> bool {
    serves_endpoint(installation)
        || !installation.manifest.ui.is_empty()
        || installation.manifest.step_credential().is_some()
}

/// Was `service_account` applied for an installation that serves HTTP: it
/// carries [`LABEL_PLUGIN_ENDPOINT`]?
pub fn service_account_serves_http(service_account: &ServiceAccount) -> bool {
    service_account
        .metadata
        .labels
        .as_ref()
        .and_then(|l| l.get(LABEL_PLUGIN_ENDPOINT))
        .is_some_and(|v| v == "true")
}

/// Was `deployment` applied for an installation that serves HTTP: its Pod
/// template carries [`LABEL_PLUGIN_ENDPOINT`]?
pub fn deployment_serves_http(deployment: &Deployment) -> bool {
    deployment
        .spec
        .as_ref()
        .and_then(|s| s.template.metadata.as_ref())
        .and_then(|m| m.labels.as_ref())
        .and_then(|l| l.get(LABEL_PLUGIN_ENDPOINT))
        .is_some_and(|v| v == "true")
}

/// The Pod-level `restricted` profile: non-root, a fixed unprivileged
/// uid/gid, RuntimeDefault seccomp.
///
/// `fsGroup` is the Plugin's gid, so a storage claim whose volume type
/// supports ownership management is group-writable by the Plugin; with
/// `OnRootMismatch` the kubelet re-owns it only when its root is not
/// already the Plugin's, not on every start of a large volume.
pub fn restricted_pod_security_context() -> PodSecurityContext {
    PodSecurityContext {
        run_as_non_root: Some(true),
        run_as_user: Some(PLUGIN_UID),
        run_as_group: Some(PLUGIN_UID),
        fs_group: Some(PLUGIN_UID),
        fs_group_change_policy: Some("OnRootMismatch".to_string()),
        seccomp_profile: Some(SeccompProfile {
            type_: "RuntimeDefault".to_string(),
            ..Default::default()
        }),
        ..Default::default()
    }
}

/// The container-level `restricted` profile, plus a read-only root
/// filesystem. No grants, ever: unlike a Step (ADR-0039) a Plugin has no
/// admission path that could bless one.
pub fn restricted_container_security_context() -> SecurityContext {
    SecurityContext {
        allow_privilege_escalation: Some(false),
        privileged: Some(false),
        read_only_root_filesystem: Some(true),
        run_as_non_root: Some(true),
        capabilities: Some(Capabilities {
            drop: Some(vec!["ALL".to_string()]),
            add: None,
        }),
        seccomp_profile: Some(SeccompProfile {
            type_: "RuntimeDefault".to_string(),
            ..Default::default()
        }),
        ..Default::default()
    }
}

/// `plugin-<id>`: no token automount and no RBAC (nothing binds it) — the
/// only credential its Pod gets is the projected broker token.
pub fn service_account(namespace: &str, installation: &PluginInstallation) -> ServiceAccount {
    let mut labels = installation_labels(&installation.id);
    // Read by uninstall when no Deployment is left to say whether an
    // endpoint Service may exist (a rename deleted it first).
    if serves_http(installation) {
        labels.insert(LABEL_PLUGIN_ENDPOINT.to_string(), "true".to_string());
    }
    ServiceAccount {
        metadata: meta(&service_account_name(&installation.id), namespace, labels),
        automount_service_account_token: Some(false),
        ..Default::default()
    }
}

/// The Plugin's environment: its approved config, then core's own variables
/// LAST. Config keys under `SCARAB_` are refused when the manifest is
/// validated; they are dropped here as well, so no config value can ever
/// re-aim the broker URL or the token file.
fn plugin_env(installation: &PluginInstallation, broker_url: &str) -> Vec<EnvVar> {
    let env = |name: &str, value: &str| EnvVar {
        name: name.to_string(),
        value: Some(value.to_string()),
        ..Default::default()
    };
    let mut vars: Vec<EnvVar> = installation
        .config
        .iter()
        .filter(|(k, _)| !k.starts_with(RESERVED_CONFIG_KEY_PREFIX))
        .map(|(k, v)| env(k, v))
        .collect();
    vars.push(env(PLUGIN_ENV_BROKER_URL, broker_url));
    vars.push(env(
        PLUGIN_ENV_BROKER_TOKEN_FILE,
        &format!("{BROKER_TOKEN_DIR}/{BROKER_TOKEN_FILE}"),
    ));
    if needs_api_token(installation) {
        vars.push(env(
            scarab_plugin::PLUGIN_ENV_API_TOKEN_FILE,
            &format!("{BROKER_TOKEN_DIR}/{API_TOKEN_FILE}"),
        ));
    }
    if serves_http(installation) {
        vars.push(env(
            PLUGIN_ENV_ENDPOINT_PORT,
            &PLUGIN_ENDPOINT_PORT.to_string(),
        ));
    }
    vars
}

/// Whether the installation's Pod gets a `scarab-api` token: only when its
/// approved manifest asks to resolve gates (ADR-0076 §7), or registers an
/// endpoint, whose Plugin calls PluginApi with it (ADR-0086 §4).
fn needs_api_token(installation: &PluginInstallation) -> bool {
    installation
        .manifest
        .has(scarab_plugin::PluginCapability::ResolveGates)
        || installation.manifest.trust_tier().is_some()
}

/// `plugin-<id>`: one replica, `Recreate` — one instance per installation,
/// never two overlapping during a rollout, because a reporter's sequences
/// are per installation (ADR-0070 §11). Runs as `plugin-<id>` under the
/// restricted profile with a read-only root, no service links (they would
/// list every Service's address), and only the broker token mounted.
///
/// Before the Plugin starts, the isolation self-check initContainer
/// ([`self_check_container`], `probe_image`) proves THIS Pod's
/// network on THIS node: broker reachable, nothing else. `broker_url` is the
/// broker as a Pod dials it — by IP, since a Plugin has no DNS.
pub fn deployment(
    namespace: &str,
    installation: &PluginInstallation,
    broker_url: &str,
    probe_image: &str,
) -> Deployment {
    let name = deployment_name(installation);
    let mut pod_labels = installation_labels(&installation.id);
    pod_labels.insert(LABEL_PLUGIN_WORKLOAD.to_string(), "true".to_string());
    // Only a Pod that serves HTTP is selected by `plugin-endpoint-ingress`.
    if serves_http(installation) {
        pod_labels.insert(LABEL_PLUGIN_ENDPOINT.to_string(), "true".to_string());
    }
    let mut annotations = BTreeMap::from([
        ("scarab.io/org".to_string(), installation.org.clone()),
        (
            "scarab.io/installation-name".to_string(),
            installation.name.clone(),
        ),
        ("scarab.io/plugin".to_string(), installation.plugin.clone()),
    ]);
    // On the Pod template too, so an upgrade to another approved manifest
    // rolls the Pod even if the image were the same.
    let template_annotations = BTreeMap::from([(
        "scarab.io/manifest-sha256".to_string(),
        installation.manifest_sha256.clone(),
    )]);
    annotations.extend(template_annotations.clone());
    let quantity = |q: &str| Quantity(q.to_string());
    let mut volume_mounts = vec![
        VolumeMount {
            name: "broker-token".to_string(),
            mount_path: BROKER_TOKEN_DIR.to_string(),
            read_only: Some(true),
            ..Default::default()
        },
        // The root is read-only; a Plugin gets a small scratch /tmp and,
        // if its installation names one, its storage claim.
        VolumeMount {
            name: "tmp".to_string(),
            mount_path: PLUGIN_TMP_DIR.to_string(),
            ..Default::default()
        },
    ];
    let mut volumes = vec![
        Volume {
            name: "broker-token".to_string(),
            projected: Some(ProjectedVolumeSource {
                sources: Some({
                    let token = |audience: &str, path: &str| VolumeProjection {
                        service_account_token: Some(ServiceAccountTokenProjection {
                            audience: Some(audience.to_string()),
                            expiration_seconds: Some(BROKER_TOKEN_EXPIRATION_SECONDS),
                            path: path.to_string(),
                        }),
                        ..Default::default()
                    };
                    let mut sources = vec![token(BROKER_TOKEN_AUDIENCE, BROKER_TOKEN_FILE)];
                    if needs_api_token(installation) {
                        sources.push(token(scarab_plugin::API_TOKEN_AUDIENCE, API_TOKEN_FILE));
                    }
                    sources
                }),
                ..Default::default()
            }),
            ..Default::default()
        },
        Volume {
            name: "tmp".to_string(),
            empty_dir: Some(EmptyDirVolumeSource {
                size_limit: Some(quantity("64Mi")),
                ..Default::default()
            }),
            ..Default::default()
        },
    ];
    // ADR-0074 §7: the operator's claim, read-write. The runtime has
    // checked it exists and is annotated for this installation
    // ([`storage_claim_refusal`]) before it applies this.
    if let Some(storage) = &installation.storage {
        volume_mounts.push(VolumeMount {
            name: STORAGE_VOLUME.to_string(),
            mount_path: storage.mount_path.clone(),
            read_only: Some(false),
            ..Default::default()
        });
        volumes.push(Volume {
            name: STORAGE_VOLUME.to_string(),
            persistent_volume_claim: Some(PersistentVolumeClaimVolumeSource {
                claim_name: storage.claim.clone(),
                read_only: Some(false),
            }),
            ..Default::default()
        });
    }
    let mut pod_spec = PodSpec {
        // A killed or held Plugin is gone within seconds, not the default
        // 30 (git-bug da0af59).
        termination_grace_period_seconds: Some(PLUGIN_TERMINATION_GRACE_SECS),
        service_account_name: Some(service_account_name(&installation.id)),
        automount_service_account_token: Some(false),
        enable_service_links: Some(false),
        security_context: Some(restricted_pod_security_context()),
        init_containers: Some(vec![self_check_container(probe_image, broker_url)]),
        containers: vec![Container {
            name: "plugin".to_string(),
            image: Some(installation.image.clone()),
            image_pull_policy: Some("IfNotPresent".to_string()),
            env: Some(plugin_env(installation, broker_url)),
            ports: serves_http(installation).then(|| {
                vec![ContainerPort {
                    name: Some("endpoint".to_string()),
                    container_port: i32::from(PLUGIN_ENDPOINT_PORT),
                    protocol: Some("TCP".to_string()),
                    ..Default::default()
                }]
            }),
            security_context: Some(restricted_container_security_context()),
            resources: Some(ResourceRequirements {
                requests: Some(BTreeMap::from([
                    ("cpu".to_string(), quantity("50m")),
                    ("memory".to_string(), quantity("64Mi")),
                ])),
                // CPU too: a spinning Plugin gets half a core,
                // never the node.
                limits: Some(BTreeMap::from([
                    ("cpu".to_string(), quantity(PLUGIN_CPU_LIMIT)),
                    ("memory".to_string(), quantity("256Mi")),
                ])),
                ..Default::default()
            }),
            volume_mounts: Some(volume_mounts),
            ..Default::default()
        }],
        volumes: Some(volumes),
        ..Default::default()
    };
    // The kubelet must not expand `$(VAR)` in a config value or the
    // self-check script (git-bug 4b6cb01).
    scarab_k8s_expansion::pass_through_k8s_expansion(&mut pod_spec);
    Deployment {
        metadata: ObjectMeta {
            annotations: Some(annotations),
            ..meta(&name, namespace, pod_labels.clone())
        },
        spec: Some(DeploymentSpec {
            replicas: Some(1),
            revision_history_limit: Some(2),
            selector: LabelSelector {
                match_labels: Some(BTreeMap::from([(
                    LABEL_INSTALLATION.to_string(),
                    installation.id.clone(),
                )])),
                ..Default::default()
            },
            strategy: Some(DeploymentStrategy {
                type_: Some("Recreate".to_string()),
                rolling_update: None,
            }),
            template: PodTemplateSpec {
                metadata: Some(ObjectMeta {
                    labels: Some(pod_labels),
                    annotations: Some(template_annotations),
                    ..Default::default()
                }),
                spec: Some(pod_spec),
            },
            ..Default::default()
        }),
        ..Default::default()
    }
}

/// Why the runtime must not mount `claim` (as read from the plugin
/// namespace; `None` = it does not exist) for `installation`'s `storage`,
/// or `None` when it may. The namespace is shared by every Org, so a claim
/// is mounted only once an operator has annotated it for this installation
/// ([`PLUGIN_STORAGE_OWNER_ANNOTATION`] = `<org>/<name>`).
pub fn storage_claim_refusal(
    namespace: &str,
    installation: &PluginInstallation,
    storage: &PluginStorage,
    claim: Option<&PersistentVolumeClaim>,
) -> Option<String> {
    let owner = installation.storage_owner();
    let annotate = format!("annotated {PLUGIN_STORAGE_OWNER_ANNOTATION}={owner}");
    let Some(claim) = claim else {
        return Some(format!(
            "storage: PersistentVolumeClaim `{}` does not exist in namespace `{namespace}`. \
             Scarab does not create it: an operator creates it there, {annotate}",
            storage.claim
        ));
    };
    if claim.metadata.deletion_timestamp.is_some() {
        return Some(format!(
            "storage: PersistentVolumeClaim `{}` in namespace `{namespace}` is being deleted",
            storage.claim
        ));
    }
    let said = claim
        .metadata
        .annotations
        .as_ref()
        .and_then(|a| a.get(PLUGIN_STORAGE_OWNER_ANNOTATION));
    if said != Some(&owner) {
        return Some(format!(
            "storage: PersistentVolumeClaim `{}` in namespace `{namespace}` is not {annotate} \
             ({}), so the plugin does not start with it. The plugin namespace is shared by \
             every org; the annotation is how an operator says the claim is for this \
             installation",
            storage.claim,
            said.map_or("it has no such annotation".to_string(), |v| format!(
                "it says `{}`",
                v.escape_debug()
            ))
        ));
    }
    None
}

/// What a Plugin Pod that is not up yet is waiting on, when it is its
/// storage claim: one that has not bound to a volume. (A claim whose
/// StorageClass binds on first use stays `Pending` until the Pod is
/// scheduled, so this is reported as waiting, not failing.)
pub fn storage_claim_waiting(
    storage: &PluginStorage,
    claim: &PersistentVolumeClaim,
) -> Option<String> {
    let phase = claim
        .status
        .as_ref()
        .and_then(|s| s.phase.as_deref())
        .unwrap_or("Pending");
    (phase != "Bound").then(|| {
        format!(
            "waiting for PersistentVolumeClaim `{}` to bind (phase {phase}); Scarab does not \
             provision it",
            storage.claim
        )
    })
}

/// The self-check initContainer's name, as `workload_state` looks for it.
pub const SELF_CHECK_CONTAINER: &str = "isolation-self-check";

/// The Plugin Pod's self-check initContainer (ADR-0072 §9): the namespace
/// probe proves ONE node, once, for its own probe Pod; this proves the
/// Plugin's own Pod, on its own node, before the Plugin runs. It gets the
/// broker URL and nothing else — no config, no token (and no `CANARY_IP`,
/// so it never checks a canary that is not there).
pub fn self_check_container(image: &str, broker_url: &str) -> Container {
    Container {
        name: SELF_CHECK_CONTAINER.to_string(),
        image: Some(image.to_string()),
        image_pull_policy: Some("IfNotPresent".to_string()),
        command: Some(vec![
            "sh".to_string(),
            "-c".to_string(),
            self_check_script(),
        ]),
        env: Some(vec![env("BROKER_URL", broker_url.trim_end_matches('/'))]),
        security_context: Some(restricted_container_security_context()),
        // The verdict lines become the termination message the runtime
        // shows when the check keeps failing.
        termination_message_policy: Some("FallbackToLogsOnError".to_string()),
        resources: Some(probe_resources()),
        ..Default::default()
    }
}

/// The resources of every probe container (the namespace probe's Pods and
/// the self-check): cpu and memory requests and limits, so a namespace that
/// requires them (a Kyverno require-resource-limits policy) admits the Pod.
pub(crate) fn probe_resources() -> ResourceRequirements {
    let quantity = |q: &str| Quantity(q.to_string());
    ResourceRequirements {
        requests: Some(BTreeMap::from([
            ("cpu".to_string(), quantity("10m")),
            ("memory".to_string(), quantity("16Mi")),
        ])),
        limits: Some(BTreeMap::from([
            (
                "cpu".to_string(),
                quantity(crate::objects::PLUGIN_CPU_LIMIT),
            ),
            ("memory".to_string(), quantity("64Mi")),
        ])),
        ..Default::default()
    }
}

pub(crate) fn env(name: &str, value: &str) -> EnvVar {
    EnvVar {
        name: name.to_string(),
        value: Some(value.to_string()),
        ..Default::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use scarab_plugin::{InstallationState, PluginCapability, PluginManifest, RuntimeStatus};

    const BROKER_URL: &str = "http://10.96.0.20:8090";
    const PROBE_IMAGE: &str = "busybox@sha256:0000";

    fn installation() -> PluginInstallation {
        PluginInstallation {
            id: "0123456789".into(),
            org: "acme".into(),
            name: "argocd-prod".into(),
            plugin: "argocd".into(),
            image: format!("ghcr.io/acme/argocd@sha256:{}", "a".repeat(64)),
            manifest: PluginManifest {
                plugin: "argocd".into(),
                image: None,
                capabilities: vec![PluginCapability::UseConnection],
                connections: vec![],
                config_keys: vec!["ARGOCD_UI_URL".into()],
                gates: Default::default(),
                extensions: Vec::new(),
                ui: Vec::new(),
                links: Default::default(),
                minimum_scarab_version: None,
            },
            manifest_sha256: "f".repeat(64),
            source: None,
            source_connection: None,
            config: BTreeMap::from([(
                "ARGOCD_UI_URL".to_string(),
                "https://argo.example".to_string(),
            )]),
            state: InstallationState::Enabled,
            state_version: 0,
            runtime_status: RuntimeStatus::Pending,
            runtime_message: String::new(),
            probe_passed_at: None,
            approved_by: "amy".into(),
            approved_at: 1,
            killed_by: None,
            killed_at: None,
            storage: None,
        }
    }

    fn pod_spec(d: &Deployment) -> &PodSpec {
        d.spec.as_ref().unwrap().template.spec.as_ref().unwrap()
    }

    fn env_of(d: &Deployment) -> BTreeMap<String, String> {
        pod_spec(d).containers[0]
            .env
            .as_ref()
            .unwrap()
            .iter()
            .map(|e| (e.name.clone(), e.value.clone().unwrap()))
            .collect()
    }

    /// The kubelet expands `$(VAR)` in a container's command, args and env
    /// values, and reduces `$$` to `$` (git-bug 4b6cb01). An installation's
    /// config is an org admin's text, not the operator's: a value must reach
    /// the Plugin as written, never expanded from another config key, and the
    /// self-check script must reach `sh` as written.
    #[test]
    fn config_values_and_the_self_check_reach_the_pod_as_written() {
        let mut inst = installation();
        inst.config = BTreeMap::from([
            ("A_TOKEN".to_string(), "secret".to_string()),
            ("B_PASSWORD".to_string(), "pa$$word$(A_TOKEN)".to_string()),
        ]);
        let d = deployment("scarab-plugins", &inst, BROKER_URL, PROBE_IMAGE);
        // Each `$` is written `$$`, which the kubelet reduces back to one.
        assert_eq!(env_of(&d)["B_PASSWORD"], "pa$$$$word$$(A_TOKEN)");
        let init = &pod_spec(&d).init_containers.as_ref().unwrap()[0];
        assert_eq!(
            init.command.as_ref().unwrap()[2],
            self_check_script().replace('$', "$$")
        );
    }

    #[test]
    fn a_deployment_name_drops_vowels_keeps_digits_and_fits_a_pod_name() {
        let named = |name: &str| {
            deployment_name(&PluginInstallation {
                name: name.into(),
                id: "a987fb14ae".into(),
                ..installation()
            })
        };
        assert_eq!(
            named("argocd-staging"),
            "scarab-plugin-rgcd-stgng-a987fb14ae"
        );
        assert_eq!(named("prod-eu-2"), "scarab-plugin-prd-2-a987fb14ae");
        // Nothing left of the name: the id alone.
        assert_eq!(named("io-a"), "scarab-plugin-a987fb14ae");
        // A long name is cut, never to a trailing `-`, and the Pod
        // (`<deployment>-<hash>-<random>`) stays a valid hostname.
        let long = named(&"bcd-".repeat(15).trim_end_matches('-').to_string());
        assert!(long.len() <= MAX_DEPLOYMENT_NAME, "{long}");
        assert!(
            long.ends_with("-a987fb14ae") && !long.contains("--"),
            "{long}"
        );
        for name in ["argocd-staging", "x", &"z".repeat(63)] {
            let d = named(name);
            assert!(d.len() + 17 <= 63, "{d}");
            let dns_label = d
                .chars()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
                && !d.ends_with('-');
            assert!(dns_label, "{d}");
        }
    }

    #[test]
    fn the_service_account_has_no_token_automount() {
        let sa = service_account("scarab-plugins", &installation());
        assert_eq!(sa.metadata.name.as_deref(), Some("plugin-0123456789"));
        assert_eq!(sa.automount_service_account_token, Some(false));
        assert_eq!(
            sa.metadata.labels.unwrap().get(LABEL_INSTALLATION),
            Some(&"0123456789".to_string())
        );
    }

    #[test]
    fn the_deployment_is_one_recreated_replica_as_its_own_service_account() {
        let d = deployment("scarab-plugins", &installation(), BROKER_URL, PROBE_IMAGE);
        let spec = d.spec.as_ref().unwrap();
        // A name people can read; the Pod still runs as `plugin-<id>`,
        // the ServiceAccount the broker knows it by.
        assert_eq!(
            d.metadata.name.as_deref(),
            Some("scarab-plugin-rgcd-prd-0123456789")
        );
        assert_eq!(spec.replicas, Some(1));
        assert_eq!(
            spec.strategy.as_ref().unwrap().type_.as_deref(),
            Some("Recreate")
        );
        let pod = pod_spec(&d);
        assert_eq!(
            pod.service_account_name.as_deref(),
            Some("plugin-0123456789")
        );
        assert_eq!(pod.automount_service_account_token, Some(false));
        assert_eq!(pod.enable_service_links, Some(false));
        assert_eq!(pod.host_network, None);
        assert_eq!(
            pod.termination_grace_period_seconds,
            Some(PLUGIN_TERMINATION_GRACE_SECS)
        );
        let labels = spec
            .template
            .metadata
            .as_ref()
            .unwrap()
            .labels
            .as_ref()
            .unwrap();
        assert_eq!(labels.get(LABEL_PLUGIN_WORKLOAD), Some(&"true".to_string()));
        // The selector is a subset of the Pod's labels.
        for (k, v) in spec.selector.match_labels.as_ref().unwrap() {
            assert_eq!(labels.get(k), Some(v));
        }
    }

    #[test]
    fn the_plugin_runs_under_the_restricted_profile_with_a_read_only_root() {
        let d = deployment("scarab-plugins", &installation(), BROKER_URL, PROBE_IMAGE);
        let pod = pod_spec(&d);
        let psc = pod.security_context.as_ref().unwrap();
        assert_eq!(psc.run_as_non_root, Some(true));
        assert_eq!(psc.run_as_user, Some(PLUGIN_UID));
        assert_eq!(
            psc.seccomp_profile.as_ref().unwrap().type_,
            "RuntimeDefault"
        );
        let csc = pod.containers[0].security_context.as_ref().unwrap();
        assert_eq!(csc.allow_privilege_escalation, Some(false));
        assert_eq!(csc.privileged, Some(false));
        assert_eq!(csc.read_only_root_filesystem, Some(true));
        assert_eq!(csc.run_as_non_root, Some(true));
        let caps = csc.capabilities.as_ref().unwrap();
        assert_eq!(caps.drop.as_deref(), Some(&["ALL".to_string()][..]));
        assert_eq!(caps.add, None);
    }

    /// Every container of a Plugin Pod is bounded in CPU and memory — the
    /// Plugin and its self-check alike.
    #[test]
    fn every_container_of_a_plugin_pod_has_a_cpu_and_memory_limit() {
        let d = deployment("scarab-plugins", &installation(), BROKER_URL, PROBE_IMAGE);
        let pod = pod_spec(&d);
        let containers = pod
            .containers
            .iter()
            .chain(pod.init_containers.iter().flatten());
        let mut seen = 0;
        for c in containers {
            let limits = c.resources.as_ref().unwrap().limits.as_ref().unwrap();
            assert_eq!(
                limits["cpu"],
                Quantity(PLUGIN_CPU_LIMIT.to_string()),
                "{}",
                c.name
            );
            assert!(limits.contains_key("memory"), "{}", c.name);
            seen += 1;
        }
        assert_eq!(seen, 2);
    }

    #[test]
    fn the_only_credential_is_a_short_lived_broker_audience_token() {
        let d = deployment("scarab-plugins", &installation(), BROKER_URL, PROBE_IMAGE);
        let pod = pod_spec(&d);
        let volumes = pod.volumes.as_ref().unwrap();
        let projections: Vec<&ServiceAccountTokenProjection> = volumes
            .iter()
            .filter_map(|v| v.projected.as_ref())
            .flat_map(|p| p.sources.as_ref().unwrap())
            .filter_map(|s| s.service_account_token.as_ref())
            .collect();
        assert_eq!(projections.len(), 1);
        assert_eq!(projections[0].audience.as_deref(), Some("scarab-broker"));
        assert_eq!(projections[0].expiration_seconds, Some(600));
        // No Secret volume, no other projected source: nothing else to hold.
        assert!(volumes.iter().all(|v| v.secret.is_none()));
        let mounts = pod.containers[0].volume_mounts.as_ref().unwrap();
        let token_mount = mounts.iter().find(|m| m.name == "broker-token").unwrap();
        assert_eq!(token_mount.read_only, Some(true));
    }

    #[test]
    fn a_plugin_that_resolves_gates_gets_an_api_token_beside_the_broker_s() {
        let mut inst = installation();
        inst.manifest
            .capabilities
            .push(PluginCapability::ResolveGates);
        let d = deployment("scarab-plugins", &inst, BROKER_URL, PROBE_IMAGE);
        let pod = pod_spec(&d);
        let audiences: Vec<_> = pod
            .volumes
            .as_ref()
            .unwrap()
            .iter()
            .filter_map(|v| v.projected.as_ref())
            .flat_map(|p| p.sources.as_ref().unwrap())
            .filter_map(|s| s.service_account_token.as_ref())
            .map(|t| {
                (
                    t.audience.clone().unwrap(),
                    t.path.clone(),
                    t.expiration_seconds,
                )
            })
            .collect();
        assert_eq!(
            audiences,
            [
                ("scarab-broker".to_string(), "token".to_string(), Some(600)),
                ("scarab-api".to_string(), "api-token".to_string(), Some(600)),
            ]
        );
        assert_eq!(
            env_of(&d)["SCARAB_API_TOKEN_FILE"],
            "/var/run/secrets/scarab/broker/api-token"
        );
        // Without the capability there is no api token and no variable.
        let plain = deployment("scarab-plugins", &installation(), BROKER_URL, PROBE_IMAGE);
        assert!(!env_of(&plain).contains_key("SCARAB_API_TOKEN_FILE"));
    }

    #[test]
    fn the_env_is_the_approved_config_then_cores_own_variables() {
        let mut inst = installation();
        // A key validation would have refused can still never re-aim the
        // broker.
        inst.config
            .insert("SCARAB_BROKER_URL".into(), "http://evil:1".into());
        let d = deployment("scarab-plugins", &inst, BROKER_URL, PROBE_IMAGE);
        let env = env_of(&d);
        assert_eq!(env["ARGOCD_UI_URL"], "https://argo.example");
        assert_eq!(env["SCARAB_BROKER_URL"], BROKER_URL);
        assert_eq!(
            env["SCARAB_BROKER_TOKEN_FILE"],
            "/var/run/secrets/scarab/broker/token"
        );
        let names: Vec<_> = pod_spec(&d).containers[0]
            .env
            .as_ref()
            .unwrap()
            .iter()
            .map(|e| e.name.as_str())
            .collect();
        assert_eq!(
            names.iter().filter(|n| **n == "SCARAB_BROKER_URL").count(),
            1
        );
    }

    fn with_storage(mount_path: Option<&str>) -> PluginInstallation {
        PluginInstallation {
            storage: Some(PluginStorage::new("argocd-state", mount_path).unwrap()),
            ..installation()
        }
    }

    /// Without storage a Plugin has the broker token and /tmp, nothing else;
    /// with it, the claim is one more read-write volume — never a hostPath,
    /// and the restricted profile is unchanged.
    #[test]
    fn storage_adds_one_read_write_claim_volume_and_nothing_else() {
        let plain = deployment("scarab-plugins", &installation(), BROKER_URL, PROBE_IMAGE);
        let pod = pod_spec(&plain);
        let mounts: Vec<_> = pod.containers[0]
            .volume_mounts
            .as_ref()
            .unwrap()
            .iter()
            .map(|m| m.mount_path.as_str())
            .collect();
        assert_eq!(mounts, [BROKER_TOKEN_DIR, PLUGIN_TMP_DIR]);
        assert!(pod
            .volumes
            .as_ref()
            .unwrap()
            .iter()
            .all(|v| v.persistent_volume_claim.is_none()));

        let stored = deployment(
            "scarab-plugins",
            &with_storage(Some("/var/lib/argocd")),
            BROKER_URL,
            PROBE_IMAGE,
        );
        let pod = pod_spec(&stored);
        let volumes = pod.volumes.as_ref().unwrap();
        assert_eq!(volumes.len(), 3);
        let claim = volumes.iter().find(|v| v.name == STORAGE_VOLUME).unwrap();
        let pvc = claim.persistent_volume_claim.as_ref().unwrap();
        assert_eq!(pvc.claim_name, "argocd-state");
        assert_eq!(pvc.read_only, Some(false));
        assert!(volumes.iter().all(|v| v.host_path.is_none()));
        let mount = pod.containers[0]
            .volume_mounts
            .as_ref()
            .unwrap()
            .iter()
            .find(|m| m.name == STORAGE_VOLUME)
            .unwrap();
        assert_eq!(mount.mount_path, "/var/lib/argocd");
        assert_eq!(mount.read_only, Some(false));
        // The self-check initContainer never sees the claim.
        assert!(pod.init_containers.as_ref().unwrap()[0]
            .volume_mounts
            .is_none());
        // Same Pod-level profile with and without; the claim is writable by
        // the Plugin's gid.
        assert_eq!(pod.security_context, pod_spec(&plain).security_context);
        let psc = pod.security_context.as_ref().unwrap();
        assert_eq!(psc.fs_group, Some(PLUGIN_UID));
        assert_eq!(
            psc.fs_group_change_policy.as_deref(),
            Some("OnRootMismatch")
        );
        assert_eq!(
            pod.containers[0].security_context,
            Some(restricted_container_security_context())
        );
    }

    #[test]
    fn storage_mounts_at_data_by_default() {
        let d = deployment(
            "scarab-plugins",
            &with_storage(None),
            BROKER_URL,
            PROBE_IMAGE,
        );
        let mount = pod_spec(&d).containers[0]
            .volume_mounts
            .as_ref()
            .unwrap()
            .iter()
            .find(|m| m.name == STORAGE_VOLUME)
            .unwrap()
            .mount_path
            .clone();
        assert_eq!(mount, "/data");
    }

    /// Every path this Deployment mounts itself is one a storage mount path
    /// may not overlap: the reserved list in `scarab-plugin` covers it.
    #[test]
    fn every_runtime_mount_is_reserved_from_storage() {
        let d = deployment("scarab-plugins", &installation(), BROKER_URL, PROBE_IMAGE);
        for m in pod_spec(&d).containers[0].volume_mounts.as_ref().unwrap() {
            assert!(
                scarab_plugin::validate_storage_mount_path(&m.mount_path).is_err(),
                "{} must be refused as a storage mount path",
                m.mount_path
            );
        }
    }

    fn claim(annotation: Option<&str>, phase: Option<&str>) -> PersistentVolumeClaim {
        PersistentVolumeClaim {
            metadata: ObjectMeta {
                name: Some("argocd-state".into()),
                annotations: annotation.map(|v| {
                    BTreeMap::from([(PLUGIN_STORAGE_OWNER_ANNOTATION.to_string(), v.to_string())])
                }),
                ..Default::default()
            },
            status: phase.map(
                |p| k8s_openapi::api::core::v1::PersistentVolumeClaimStatus {
                    phase: Some(p.to_string()),
                    ..Default::default()
                },
            ),
            ..Default::default()
        }
    }

    /// The plugin namespace is shared by every Org: a claim is mounted only
    /// once an operator has annotated it for THIS installation.
    #[test]
    fn a_claim_is_mounted_only_when_annotated_for_this_installation() {
        let inst = with_storage(None);
        let storage = inst.storage.clone().unwrap();
        let refusal = |c: Option<&PersistentVolumeClaim>| {
            storage_claim_refusal("scarab-plugins", &inst, &storage, c)
        };
        assert_eq!(refusal(Some(&claim(Some("acme/argocd-prod"), None))), None);

        let missing = refusal(None).unwrap();
        assert!(
            missing.contains("`argocd-state` does not exist"),
            "{missing}"
        );
        assert!(missing.contains("Scarab does not create it"), "{missing}");
        assert!(
            missing.contains("scarab.io/plugin-installation=acme/argocd-prod"),
            "{missing}"
        );

        for other in [
            None,
            Some("globex/argocd-prod"),
            Some("acme/argocd-staging"),
        ] {
            let why = refusal(Some(&claim(other, Some("Bound")))).unwrap();
            assert!(why.contains("`argocd-state`"), "{why}");
            assert!(why.contains("acme/argocd-prod"), "{why}");
        }
    }

    #[test]
    fn an_unbound_claim_is_waited_on_by_name() {
        let storage = PluginStorage::new("argocd-state", None).unwrap();
        assert_eq!(
            storage_claim_waiting(&storage, &claim(None, Some("Bound"))),
            None
        );
        for phase in [None, Some("Pending"), Some("Lost")] {
            let why = storage_claim_waiting(&storage, &claim(None, phase)).unwrap();
            assert!(why.contains("`argocd-state`"), "{why}");
        }
    }

    #[test]
    fn default_deny_selects_every_pod_both_ways_with_no_rule() {
        let np = default_deny_policy("scarab-plugins");
        let spec = np.spec.unwrap();
        assert_eq!(spec.pod_selector, Some(LabelSelector::default()));
        assert_eq!(
            spec.policy_types,
            Some(vec!["Ingress".to_string(), "Egress".to_string()])
        );
        assert_eq!(spec.ingress, None);
        assert_eq!(spec.egress, None);
    }

    /// The plugin's own Pod proves its isolation before the Plugin runs, as
    /// the probe image, with the broker URL and nothing of the Plugin's.
    #[test]
    fn the_plugin_starts_only_after_its_own_isolation_self_check() {
        let d = deployment("scarab-plugins", &installation(), BROKER_URL, PROBE_IMAGE);
        let pod = pod_spec(&d);
        let init = pod.init_containers.as_ref().unwrap();
        assert_eq!(init.len(), 1);
        assert_eq!(init[0].name, SELF_CHECK_CONTAINER);
        assert_eq!(init[0].image.as_deref(), Some(PROBE_IMAGE));
        let env: Vec<_> = init[0]
            .env
            .as_ref()
            .unwrap()
            .iter()
            .map(|e| e.name.as_str())
            .collect();
        assert_eq!(env, ["BROKER_URL"], "no Plugin config, no token");
        assert!(init[0].volume_mounts.is_none());
    }

    #[test]
    fn plugin_egress_allows_the_broker_port_only_not_even_dns() {
        let peer = BrokerPeer::Pods {
            namespace: "scarab".into(),
            labels: BTreeMap::from([("app.kubernetes.io/name".into(), "scarab".into())]),
        };
        let spec = plugin_egress_policy("scarab-plugins", &peer, 8090)
            .spec
            .unwrap();
        assert_eq!(
            spec.pod_selector.unwrap().match_labels.unwrap(),
            BTreeMap::from([(LABEL_PLUGIN_WORKLOAD.to_string(), "true".to_string())])
        );
        // Egress only: ingress stays at default-deny's nothing.
        assert_eq!(spec.policy_types, Some(vec!["Egress".to_string()]));
        assert_eq!(spec.ingress, None);
        let egress = spec.egress.unwrap();
        // One rule: the broker. No DNS — a recursive resolver is a tunnel out.
        assert_eq!(egress.len(), 1);
        assert!(egress
            .iter()
            .flat_map(|r| r.ports.iter().flatten())
            .all(|p| p.port != Some(IntOrString::Int(53))));
        let broker = &egress[0];
        let broker_to = &broker.to.as_ref().unwrap()[0];
        assert_eq!(
            broker_to
                .namespace_selector
                .as_ref()
                .unwrap()
                .match_labels
                .as_ref()
                .unwrap()["kubernetes.io/metadata.name"],
            "scarab"
        );
        assert_eq!(
            broker.ports.as_ref().unwrap()[0].port,
            Some(IntOrString::Int(8090))
        );
        // Every rule names a destination: none is an allow-all.
        assert!(egress
            .iter()
            .all(|r| r.to.as_ref().is_some_and(|t| !t.is_empty())));
    }

    #[test]
    fn a_cidr_broker_is_an_ip_block() {
        let spec = plugin_egress_policy(
            "scarab-plugins",
            &BrokerPeer::Cidr("192.168.5.2/32".into()),
            8090,
        )
        .spec
        .unwrap();
        let broker_to = &spec.egress.unwrap()[0].to.clone().unwrap()[0];
        assert_eq!(
            broker_to.ip_block.as_ref().map(|b| b.cidr.as_str()),
            Some("192.168.5.2/32")
        );
        assert!(broker_to.pod_selector.is_none() && broker_to.namespace_selector.is_none());
    }

    #[test]
    fn the_probe_allowances_never_select_a_plugin_workload() {
        for np in [
            probe_control_egress_policy("scarab-plugins"),
            probe_canary_ingress_policy("scarab-plugins"),
        ] {
            let selected = np.spec.unwrap().pod_selector.unwrap().match_labels.unwrap();
            assert!(selected.contains_key(LABEL_PROBE_ROLE));
            assert!(!selected.contains_key(LABEL_PLUGIN_WORKLOAD));
        }
    }

    #[test]
    fn the_baseline_applies_the_deny_first() {
        let names: Vec<_> = baseline_policies(
            "scarab-plugins",
            &BrokerPeer::Cidr("10.0.0.1/32".into()),
            8090,
        )
        .into_iter()
        .map(|np| np.metadata.name.unwrap())
        .collect();
        assert_eq!(
            names,
            [
                DEFAULT_DENY_POLICY,
                PLUGIN_EGRESS_POLICY,
                PROBE_CONTROL_EGRESS_POLICY,
                PROBE_CANARY_INGRESS_POLICY,
                PLUGIN_ENDPOINT_INGRESS_POLICY
            ]
        );
    }

    /// The endpoint ingress admits the server's Pods, on the endpoint port
    /// only, to the Pods labelled as endpoints only.
    #[test]
    fn only_the_server_reaches_an_endpoint_pod_on_its_port() {
        let server = BrokerPeer::Pods {
            namespace: "scarab".into(),
            labels: BTreeMap::from([("app.kubernetes.io/name".to_string(), "scarab".to_string())]),
        };
        let spec = plugin_endpoint_ingress_policy("scarab-plugins", &server)
            .spec
            .unwrap();
        assert_eq!(
            spec.pod_selector.unwrap().match_labels.unwrap(),
            BTreeMap::from([(LABEL_PLUGIN_ENDPOINT.to_string(), "true".to_string())])
        );
        assert_eq!(spec.policy_types, Some(vec!["Ingress".to_string()]));
        let rules = spec.ingress.unwrap();
        assert_eq!(rules.len(), 1);
        let from = rules[0].from.as_ref().unwrap();
        assert_eq!(from.len(), 1);
        assert!(from[0].namespace_selector.is_some() && from[0].pod_selector.is_some());
        assert_eq!(
            rules[0].ports.as_ref().unwrap()[0].port,
            Some(IntOrString::Int(i32::from(PLUGIN_ENDPOINT_PORT)))
        );
    }

    /// The endpoint label on a Deployment's Pods is what uninstall and an
    /// upgrade read to know an endpoint Service may exist.
    #[test]
    fn only_an_endpoint_installations_deployment_reads_as_serving_one() {
        let plain = deployment("scarab-plugins", &installation(), BROKER_URL, PROBE_IMAGE);
        assert!(!deployment_serves_http(&plain));
        let mut inst = installation();
        inst.manifest.extensions = vec![serde_json::from_value(serde_json::json!({
            "point": "endpoint",
            "path": "mcp",
            "operations": {
                "ping": { "match": { "method": "POST", "json": { "/method": "ping" } }, "may": [] }
            }
        }))
        .unwrap()];
        let served = deployment("scarab-plugins", &inst, BROKER_URL, PROBE_IMAGE);
        assert!(deployment_serves_http(&served));
        assert!(!deployment_serves_http(&Deployment::default()));
        assert!(service_account_serves_http(&service_account(
            "scarab-plugins",
            &inst
        )));
        assert!(!service_account_serves_http(&service_account(
            "scarab-plugins",
            &installation()
        )));
    }

    /// A plugin with UI pages and no endpoint serves HTTP: it gets the
    /// label `plugin-endpoint-ingress` selects, the port and its variable,
    /// and the Service; it is not `trusted_service` and gets no `scarab-api`
    /// token for it.
    #[test]
    fn ui_pages_alone_serve_http_without_trusted_service() {
        let mut inst = installation();
        inst.manifest.ui = vec![scarab_plugin::PluginUiContribution {
            point: scarab_plugin::UiExtensionPoint::StepPanel,
            tier: scarab_plugin::PluginUiTrustTier::Framed,
            entry: "step.html".into(),
            height: 300,
        }];
        assert!(serves_http(&inst) && !serves_endpoint(&inst));
        assert!(!serves_http(&installation()));
        let d = deployment("scarab-plugins", &inst, BROKER_URL, PROBE_IMAGE);
        assert!(deployment_serves_http(&d));
        let container = &d.spec.unwrap().template.spec.unwrap().containers[0];
        assert!(container.ports.is_some());
        let env = container.env.as_ref().unwrap();
        assert!(env.iter().any(|e| e.name == PLUGIN_ENV_ENDPOINT_PORT));
        assert!(!env
            .iter()
            .any(|e| e.name == scarab_plugin::PLUGIN_ENV_API_TOKEN_FILE));
    }
}
