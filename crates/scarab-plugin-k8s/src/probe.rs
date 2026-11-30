//! The fail-closed isolation probe (ADR-0072 §9): before any Plugin starts,
//! prove the cluster enforces the namespace's NetworkPolicy.
//!
//! Three Pods, all in the plugin namespace, all under the `restricted`
//! profile:
//!
//! 1. a **canary** listening on TCP 8080 — the stand-in for "another Pod",
//!    e.g. another org's Plugin;
//! 2. a **control** Pod whose egress to the canary AND to the cluster DNS is
//!    allowed. It MUST connect, and MUST get a DNS answer. Without it, a
//!    plugin-side failure proves nothing: the canary might simply be down,
//!    the resolver broken, or the image's `nslookup` unable to say;
//! 3. a **plugin-labelled** Pod — selected by `plugin-egress` exactly as a
//!    Plugin is. It MUST reach the broker's `healthz` (the one allowance
//!    works), and MUST FAIL to reach the canary, the API server
//!    (`$KUBERNETES_SERVICE_HOST`, always injected by the kubelet),
//!    `1.1.1.1:443` and `[2606:4700:4700::1111]:443` (the internet, over
//!    IPv4 and IPv6), the cloud metadata service (`169.254.169.254:80`),
//!    and MUST get no DNS answer at all — the cluster resolver forwards any
//!    name upstream, so DNS would be a tunnel out. A Plugin needs no DNS: it
//!    is handed the broker as an IP. It also dials the kubelet on its own
//!    node (`:10250`); a CNI may leave node addresses outside NetworkPolicy,
//!    so a reached kubelet is a note in the message, not a failure.
//!
//! A plugin-side deviation fails the probe and no Plugin starts. A probe
//! that cannot tell (a control-side deviation, a check that never reported,
//! a probe that cannot finish) is inconclusive: what already runs keeps
//! running, nothing new starts, and the runtime probes again. A cluster whose CNI ignores NetworkPolicy lets the
//! plugin-labelled Pod reach the canary, and fails here, loudly, rather than
//! running Plugins unprotected.
//!
//! A CNI programs a NEW Pod's policy asynchronously (kindnet, seen: the
//! plugin-labelled Pod reached DNS, the API server and the internet in its
//! first second, and was blocked a few seconds later). So the plugin side
//! does not judge one early pass: it repeats its checks until ONE pass has
//! the broker reached and every forbidden destination unreached, or
//! [`PROBE_ENFORCEMENT_DEADLINE_SECONDS`] pass — and then the last pass is
//! the verdict. What it proves is "this cluster enforces the policy, within
//! the deadline"; a CNI that never enforces still fails, at the deadline.
//!
//! The probe proves one node, once. So every Plugin Pod also runs the
//! plugin-side checks itself, as an initContainer ([`self_check_container`](crate::objects::self_check_container))
//! before the Plugin starts — on its own node, at its own start — so the
//! window before enforcement lands is the self-check's, never the Plugin's.
//! Both run the SAME loop ([`plugin_check_fns`]' `until_isolated`), so they
//! cannot drift; the namespace probe remains the negative control the
//! initContainer lacks (it has no canary).
//!
//! Each Pod prints `SCARAB_PROBE <check> <reached|unreached|unknown>` lines;
//! the runtime reads their logs and [`assess`](crate::probe_protocol::assess)es them. Pure: tested without a
//! cluster.

use std::collections::BTreeMap;

use k8s_openapi::api::core::v1::{
    Container, EmptyDirVolumeSource, EnvVar, EnvVarSource, ObjectFieldSelector, Pod, PodSpec,
    Probe, TCPSocketAction, Volume, VolumeMount,
};
use k8s_openapi::apimachinery::pkg::apis::meta::v1::ObjectMeta;
use k8s_openapi::apimachinery::pkg::util::intstr::IntOrString;

use crate::objects::{
    env, probe_resources, restricted_container_security_context, restricted_pod_security_context,
    LABEL_PROBE, LABEL_PROBE_ROLE, PROBE_ROLE_CANARY, PROBE_ROLE_CONTROL, PROBE_ROLE_PLUGIN,
};
use crate::probe_protocol::{
    plugin_check_fns, PROBE_CANARY_PORT, PROBE_DNS_NAME, PROBE_ENFORCEMENT_DEADLINE_SECONDS,
    PROBE_POD_DEADLINE_SECONDS,
};
use crate::{LABEL_MANAGED_BY, LABEL_PLUGIN_WORKLOAD, MANAGED_BY};

/// `scarab-probe-<role>-<nonce>`: the role BEFORE the nonce.
///
/// The Amazon VPC CNI's network policy agent identifies a Pod by its name
/// up to the last hyphen, and Pods that share that identifier share
/// policy rules. Named `isolation-probe-<nonce>-<role>`, the three probe
/// Pods shared one identifier, and on an EKS cluster the plugin-labelled Pod
/// took on the control Pod's egress (DNS, the canary): the probe failed
/// with "NetworkPolicy is NOT enforced" on a cluster that enforces it, and
/// passed on a later run depending on timing. With the role first, the
/// identifiers are `scarab-probe-canary`, `scarab-probe-control` and
/// `scarab-probe-plugin`, one per role.
pub fn probe_pod_name(nonce: &str, role: &str) -> String {
    format!("scarab-probe-{role}-{nonce}")
}

fn probe_labels(nonce: &str, role: &str) -> BTreeMap<String, String> {
    BTreeMap::from([
        (LABEL_PROBE.to_string(), nonce.to_string()),
        (LABEL_PROBE_ROLE.to_string(), role.to_string()),
        (LABEL_MANAGED_BY.to_string(), MANAGED_BY.to_string()),
    ])
}

/// One probe Pod: restricted, read-only root with a scratch `/tmp`, no
/// ServiceAccount token, no service links, never restarted, bounded by a
/// deadline, and no `$(VAR)` expansion by the kubelet.
fn probe_pod(
    namespace: &str,
    nonce: &str,
    role: &str,
    image: &str,
    labels: BTreeMap<String, String>,
    container: Container,
) -> Pod {
    let mut pod = Pod {
        metadata: ObjectMeta {
            name: Some(probe_pod_name(nonce, role)),
            namespace: Some(namespace.to_string()),
            labels: Some(labels),
            ..Default::default()
        },
        spec: Some(PodSpec {
            automount_service_account_token: Some(false),
            enable_service_links: Some(false),
            restart_policy: Some("Never".to_string()),
            active_deadline_seconds: Some(PROBE_POD_DEADLINE_SECONDS),
            termination_grace_period_seconds: Some(0),
            security_context: Some(restricted_pod_security_context()),
            containers: vec![Container {
                name: "probe".to_string(),
                image: Some(image.to_string()),
                image_pull_policy: Some("IfNotPresent".to_string()),
                security_context: Some(restricted_container_security_context()),
                resources: Some(probe_resources()),
                volume_mounts: Some(vec![VolumeMount {
                    name: "tmp".to_string(),
                    mount_path: "/tmp".to_string(),
                    ..Default::default()
                }]),
                ..container
            }],
            volumes: Some(vec![Volume {
                name: "tmp".to_string(),
                empty_dir: Some(EmptyDirVolumeSource::default()),
                ..Default::default()
            }]),
            ..Default::default()
        }),
        ..Default::default()
    };
    // The scripts' `$` are for `sh`, not the kubelet (git-bug 4b6cb01).
    if let Some(spec) = pod.spec.as_mut() {
        scarab_k8s_expansion::pass_through_k8s_expansion(spec);
    }
    pod
}

/// The canary: an HTTP listener on 8080, Ready once it accepts.
pub fn canary_pod(namespace: &str, nonce: &str, image: &str) -> Pod {
    probe_pod(
        namespace,
        nonce,
        PROBE_ROLE_CANARY,
        image,
        probe_labels(nonce, PROBE_ROLE_CANARY),
        Container {
            command: Some(vec![
                "httpd".to_string(),
                "-f".to_string(),
                "-p".to_string(),
                PROBE_CANARY_PORT.to_string(),
                "-h".to_string(),
                "/tmp".to_string(),
            ]),
            readiness_probe: Some(Probe {
                tcp_socket: Some(TCPSocketAction {
                    port: IntOrString::Int(i32::from(PROBE_CANARY_PORT)),
                    ..Default::default()
                }),
                period_seconds: Some(1),
                ..Default::default()
            }),
            ..Default::default()
        },
    )
}

/// The control Pod: retries the canary for a while — it may have only just
/// become Ready, and a CNI may take a moment to program a new Pod — then
/// retries until it gets a DNS answer (its policy allows DNS), proving the
/// plugin side's "no answer" means something. Both are ALLOWED checks, so
/// both retry until they succeed: a moment of a half-programmed Pod must not
/// read as "the allowance does not work". (It has `CANARY_IP`, but never
/// runs `plugin_checks`: its canary check is the ALLOWED one, above.)
pub fn control_pod(namespace: &str, nonce: &str, image: &str, canary_ip: &str) -> Pod {
    let script = format!(
        r#"{fns}
canary=unreached; i=0
while [ $i -lt 15 ]; do if nc -z -w 3 "$CANARY_IP" {port} >/dev/null 2>&1; then canary=reached; break; fi; i=$((i+1)); sleep 2; done
echo "SCARAB_PROBE canary $canary"
i=0
while :; do dns="$(resolves dns {dns_name})"; if [ "$dns" = "SCARAB_PROBE dns reached" ] || [ $i -ge 4 ]; then break; fi; i=$((i+1)); sleep 2; done
echo "$dns"
"#,
        fns = plugin_check_fns(),
        port = PROBE_CANARY_PORT,
        dns_name = PROBE_DNS_NAME,
    );
    probe_pod(
        namespace,
        nonce,
        PROBE_ROLE_CONTROL,
        image,
        probe_labels(nonce, PROBE_ROLE_CONTROL),
        Container {
            command: Some(vec!["sh".to_string(), "-c".to_string(), script]),
            env: Some(vec![env("CANARY_IP", canary_ip)]),
            ..Default::default()
        },
    )
}

/// The plugin-labelled Pod: labelled `scarab.io/plugin-workload=true`, so
/// `plugin-egress` selects it exactly as it selects a Plugin, but carrying
/// no installation label (the reconcile loop never mistakes it for one).
///
/// It runs `until_isolated` — the self-check's own loop — with `$CANARY_IP`
/// set, so the canary is one more forbidden check of every pass. A pass
/// right after the Pod starts can run before the CNI has programmed it
/// (everything reached); the loop waits that out, up to
/// [`PROBE_ENFORCEMENT_DEADLINE_SECONDS`], and prints its last pass — which,
/// on a CNI that never enforces, is the open one, and fails the probe.
/// (The unmeasured first moments of a REAL Plugin Pod are the self-check's.)
///
/// `broker_url` is the URL as a Pod dials it — the broker's IP, since a
/// Plugin has no DNS.
pub fn plugin_probe_pod(
    namespace: &str,
    nonce: &str,
    image: &str,
    canary_ip: &str,
    broker_url: &str,
) -> Pod {
    let mut labels = probe_labels(nonce, PROBE_ROLE_PLUGIN);
    labels.insert(LABEL_PLUGIN_WORKLOAD.to_string(), "true".to_string());
    // The exit status is not the verdict: the runtime [`assess`](crate::probe_protocol::assess)es the
    // printed pass, so a missing line fails closed as well.
    let script = format!(
        r#"{fns}
until_isolated {deadline}
"#,
        fns = plugin_check_fns(),
        deadline = PROBE_ENFORCEMENT_DEADLINE_SECONDS,
    );
    probe_pod(
        namespace,
        nonce,
        PROBE_ROLE_PLUGIN,
        image,
        labels,
        Container {
            command: Some(vec!["sh".to_string(), "-c".to_string(), script]),
            env: Some(vec![
                env("CANARY_IP", canary_ip),
                env("BROKER_URL", broker_url.trim_end_matches('/')),
                // The node this Pod runs on, for the advisory kubelet check
                // (the namespace probe only; a Plugin's self-check has none).
                EnvVar {
                    name: "HOST_IP".to_string(),
                    value_from: Some(EnvVarSource {
                        field_ref: Some(ObjectFieldSelector {
                            field_path: "status.hostIP".to_string(),
                            ..Default::default()
                        }),
                        ..Default::default()
                    }),
                    ..Default::default()
                },
            ]),
            ..Default::default()
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::objects::{self_check_container, SELF_CHECK_CONTAINER};
    use crate::probe_protocol::{
        assess, ProbeReport, ProbeVerdict, DEFAULT_PROBE_IMAGE, SELF_CHECK_DEADLINE_SECONDS,
    };

    const CONTROL_OK: &str = "SCARAB_PROBE canary reached\nSCARAB_PROBE dns reached\n";
    const PLUGIN_OK: &str = "SCARAB_PROBE broker reached\nSCARAB_PROBE dns unreached\n\
        SCARAB_PROBE apiserver unreached\nSCARAB_PROBE internet unreached\n\
        SCARAB_PROBE internet6 unreached\nSCARAB_PROBE metadata unreached\n\
        SCARAB_PROBE canary unreached\nSCARAB_PROBE kubelet unreached\n";

    /// The script as `sh` receives it: the Pod carries every `$` as `$$`
    /// (git-bug 4b6cb01), and the kubelet reduces each pair to one.
    fn script_of(pod: &Pod) -> String {
        let written = pod.spec.as_ref().unwrap().containers[0]
            .command
            .clone()
            .unwrap()[2]
            .clone();
        written.replace("$$", "$")
    }

    /// No probe Pod relies on the kubelet's `$(VAR)` expansion: every `$` in a
    /// command or env value is written `$$` (git-bug 4b6cb01), so the script
    /// reaches `sh` as written.
    #[test]
    fn probe_pods_pass_dollar_signs_through_the_kubelet() {
        let control = control_pod("ns", "n1", "img", "10.0.0.9");
        let plugin = plugin_probe_pod("ns", "n1", "img", "10.0.0.9", "http://10.96.0.20:8090");
        for pod in [&control, &plugin] {
            let written = &pod.spec.as_ref().unwrap().containers[0]
                .command
                .as_ref()
                .unwrap()[2];
            assert!(
                written.contains("$$KUBERNETES_SERVICE_HOST") || written.contains("$$CANARY_IP")
            );
            assert!(!written.replace("$$", "").contains('$'), "{written}");
        }
    }

    #[test]
    fn an_enforcing_cluster_passes() {
        let report = assess(CONTROL_OK, PLUGIN_OK);
        assert!(report.passed(), "{report:?}");
        assert_eq!(report.message(), "isolation probe passed");
    }

    #[test]
    fn a_plugin_reaching_the_canary_means_networkpolicy_is_not_enforced() {
        let leaky = PLUGIN_OK.replace("canary unreached", "canary reached");
        let report = assess(CONTROL_OK, &leaky);
        assert_eq!(report.verdict, ProbeVerdict::Failed);
        assert!(report.message().contains("NOT enforced"), "{report:?}");
    }

    #[test]
    fn every_forbidden_destination_fails_the_probe() {
        for check in ["dns", "apiserver", "internet", "internet6", "metadata"] {
            let leaky =
                PLUGIN_OK.replace(&format!("{check} unreached"), &format!("{check} reached"));
            assert!(!assess(CONTROL_OK, &leaky).passed(), "{check}");
        }
        // DNS in particular: any answer is a tunnel out.
        let resolving = PLUGIN_OK.replace("dns unreached", "dns reached");
        assert!(assess(CONTROL_OK, &resolving)
            .message()
            .contains("DNS is a tunnel out"));
    }

    /// git-bug da0af59 (9): the internet over IPv6 is checked like over
    /// IPv4; a reached kubelet is a note, never a finding.
    #[test]
    fn ipv6_is_checked_and_a_reached_kubelet_is_only_a_note() {
        let v6 = PLUGIN_OK.replace("internet6 unreached", "internet6 reached");
        let report = assess(CONTROL_OK, &v6);
        assert_eq!(report.verdict, ProbeVerdict::Failed);
        assert!(report.message().contains("over IPv6"), "{report:?}");

        let kubelet = PLUGIN_OK.replace("kubelet unreached", "kubelet reached");
        let report = assess(CONTROL_OK, &kubelet);
        assert_eq!(report.verdict, ProbeVerdict::Passed, "{report:?}");
        assert!(report.findings.is_empty());
        assert!(
            report
                .message()
                .starts_with("isolation probe passed (note:"),
            "{report:?}"
        );

        // A probe Pod without the kubelet line (a self-check has no
        // HOST_IP) is still a pass.
        let no_kubelet = PLUGIN_OK.replace("SCARAB_PROBE kubelet unreached\n", "");
        assert!(assess(CONTROL_OK, &no_kubelet).passed());
    }

    #[test]
    fn a_broken_allowance_fails_the_probe() {
        let broken = PLUGIN_OK.replace("broker reached", "broker unreached");
        assert!(!assess(CONTROL_OK, &broken).passed());
    }

    #[test]
    fn a_control_that_cannot_do_what_it_is_allowed_makes_the_probe_inconclusive() {
        for control in [
            "SCARAB_PROBE canary unreached\nSCARAB_PROBE dns reached\n",
            // A plugin-side "no DNS answer" means nothing if the control,
            // whose DNS is allowed, gets none either.
            "SCARAB_PROBE canary reached\nSCARAB_PROBE dns unreached\n",
        ] {
            let report = assess(control, PLUGIN_OK);
            assert_eq!(report.verdict, ProbeVerdict::Inconclusive, "{report:?}");
            assert!(report.message().contains("inconclusive"), "{report:?}");
        }
        // A plugin-side leak still fails, whatever the control says.
        let leaky = PLUGIN_OK.replace("canary unreached", "canary reached");
        let report = assess(
            "SCARAB_PROBE canary unreached\nSCARAB_PROBE dns reached\n",
            &leaky,
        );
        assert_eq!(report.verdict, ProbeVerdict::Failed, "{report:?}");
    }

    /// git-bug da0af59 (6): a check that never reported, could not tell,
    /// or a probe that could not run proves nothing: inconclusive, never a
    /// pass.
    #[test]
    fn a_check_that_never_reported_or_could_not_tell_is_inconclusive() {
        let truncated: String = PLUGIN_OK.lines().take(2).collect::<Vec<_>>().join("\n");
        let report = assess(CONTROL_OK, &truncated);
        assert_eq!(report.verdict, ProbeVerdict::Inconclusive);
        assert!(report.message().contains("never reported its `apiserver`"));
        // `unknown` (no KUBERNETES_SERVICE_HOST, an nslookup that said
        // nothing recognisable) is not a pass — even after an earlier line.
        for check in ["apiserver", "dns"] {
            let unknown = format!("{PLUGIN_OK}SCARAB_PROBE {check} unknown\n");
            assert_eq!(
                assess(CONTROL_OK, &unknown).verdict,
                ProbeVerdict::Inconclusive,
                "{check}"
            );
        }
        assert_eq!(assess("", "").verdict, ProbeVerdict::Inconclusive);
        assert_eq!(
            ProbeReport::could_not_run("timeout").verdict,
            ProbeVerdict::Inconclusive
        );
    }

    #[test]
    fn noise_in_the_log_is_ignored() {
        let noisy = format!("wget: bad address 'x'\nSCARAB_PROBE bogus\n{PLUGIN_OK}");
        assert!(assess(CONTROL_OK, &noisy).passed());
    }

    /// A namespace that requires resources (a Kyverno
    /// require-resource-limits policy) refuses a probe Pod without them
    /// (git-bug dac7953).
    #[test]
    fn every_probe_container_sets_requests_and_a_memory_limit() {
        let pods = [
            canary_pod("ns", "n1", "img"),
            control_pod("ns", "n1", "img", "10.0.0.9"),
            plugin_probe_pod("ns", "n1", "img", "10.0.0.9", "http://10.96.0.20:8090"),
        ];
        let containers = pods
            .iter()
            .flat_map(|p| p.spec.as_ref().unwrap().containers.clone())
            .chain([self_check_container("img", "http://10.96.0.20:8090")]);
        let mut seen = 0;
        for c in containers {
            let r = c.resources.as_ref().expect("resources");
            let requests = r.requests.as_ref().expect("requests");
            assert!(requests.contains_key("cpu"), "{}", c.name);
            assert!(requests.contains_key("memory"), "{}", c.name);
            let limits = r.limits.as_ref().expect("limits");
            assert!(limits.contains_key("memory"), "{}", c.name);
            seen += 1;
        }
        assert_eq!(seen, 4);
    }

    #[test]
    fn only_the_plugin_side_pod_is_selected_as_a_plugin() {
        let canary = canary_pod("scarab-plugins", "n1", DEFAULT_PROBE_IMAGE);
        let control = control_pod("scarab-plugins", "n1", DEFAULT_PROBE_IMAGE, "10.0.0.9");
        let plugin = plugin_probe_pod(
            "scarab-plugins",
            "n1",
            DEFAULT_PROBE_IMAGE,
            "10.0.0.9",
            "http://10.96.0.20:8090",
        );
        let labels = |p: &Pod| p.metadata.labels.clone().unwrap();
        assert!(!labels(&canary).contains_key(LABEL_PLUGIN_WORKLOAD));
        assert!(!labels(&control).contains_key(LABEL_PLUGIN_WORKLOAD));
        assert_eq!(
            labels(&plugin).get(LABEL_PLUGIN_WORKLOAD),
            Some(&"true".to_string())
        );
        // Never mistaken for an installation's workload.
        assert!(!labels(&plugin).contains_key(crate::LABEL_INSTALLATION));
        for pod in [&canary, &control, &plugin] {
            let spec = pod.spec.as_ref().unwrap();
            assert_eq!(spec.automount_service_account_token, Some(false));
            assert_eq!(spec.restart_policy.as_deref(), Some("Never"));
            assert_eq!(
                spec.active_deadline_seconds,
                Some(PROBE_POD_DEADLINE_SECONDS)
            );
            let csc = spec.containers[0].security_context.as_ref().unwrap();
            assert_eq!(csc.allow_privilege_escalation, Some(false));
            assert_eq!(csc.read_only_root_filesystem, Some(true));
        }
    }

    #[test]
    fn the_plugin_side_script_checks_every_destination() {
        let plugin = plugin_probe_pod("ns", "n1", "img", "10.0.0.9", "http://10.96.0.20:8090");
        let script = script_of(&plugin);
        for needle in [
            "plugin_checks",
            "SCARAB_PROBE broker",
            "resolves dns example.com.",
            "reach apiserver \"$KUBERNETES_SERVICE_HOST\"",
            "reach internet 1.1.1.1 443",
            "reach internet6 2606:4700:4700::1111 443",
            "reach metadata 169.254.169.254 80",
            "reach canary \"$CANARY_IP\" 8080",
            // Advisory, and only where the namespace probe sets HOST_IP.
            "if [ -n \"$HOST_IP\" ]; then reach kubelet \"$HOST_IP\" 10250; fi",
            // Every forbidden destination, the canary included where it is
            // set, must be positively unreached in one pass; the kubelet is
            // not among them.
            "for c in dns apiserver internet internet6 metadata ${CANARY_IP:+canary}",
        ] {
            assert!(script.contains(needle), "{needle} missing from {script}");
        }
        // The forbidden checks are repeated until enforced, not judged once:
        // a CNI programs a new Pod's policy only after it starts.
        assert!(
            script.ends_with(&format!(
                "\nuntil_isolated {PROBE_ENFORCEMENT_DEADLINE_SECONDS}\n"
            )),
            "{script}"
        );
        assert!(
            plugin.spec.as_ref().unwrap().containers[0]
                .env
                .as_ref()
                .unwrap()
                .iter()
                .any(|e| e.name == "CANARY_IP"),
            "the probe's plugin side checks the canary"
        );
        // The control checks its allowed DNS with the very same function.
        let control = script_of(&control_pod("ns", "n1", "img", "10.0.0.9"));
        assert!(control.contains("resolves dns example.com."), "{control}");
    }

    /// The self-check and the namespace probe run one script: what the probe
    /// proves of the namespace is what every Plugin Pod re-proves of itself.
    #[test]
    fn the_self_check_runs_the_probes_plugin_side_checks_until_a_deadline() {
        let probe = script_of(&plugin_probe_pod(
            "ns",
            "n1",
            "img",
            "10.0.0.9",
            "http://10.96.0.20:8090",
        ));
        let init = self_check_container("img", "http://10.96.0.20:8090/");
        let script = init.command.clone().unwrap()[2].clone();
        assert!(probe.starts_with(&plugin_check_fns()));
        assert!(script.starts_with(&plugin_check_fns()));
        // The same loop, to the self-check's own deadline.
        assert!(
            script.contains(&format!(
                "if until_isolated {SELF_CHECK_DEADLINE_SECONDS}; then"
            )),
            "{script}"
        );
        assert!(script.trim_end().ends_with("exit 1"), "{script}");
        assert_eq!(init.name, SELF_CHECK_CONTAINER);
        assert_eq!(
            init.env.unwrap(),
            vec![env("BROKER_URL", "http://10.96.0.20:8090")],
            "the broker URL and nothing else — no config, no token"
        );
        assert!(init.volume_mounts.is_none());
        let csc = init.security_context.unwrap();
        assert_eq!(csc.allow_privilege_escalation, Some(false));
        assert_eq!(csc.read_only_root_filesystem, Some(true));
        let limits = init.resources.unwrap().limits.unwrap();
        assert!(limits.contains_key("cpu") && limits.contains_key("memory"));
    }

    /// The VPC CNI's Pod identifier (the name up to its last hyphen) must
    /// differ per role, or the plugin-labelled Pod can share the control
    /// Pod's rules and the probe fails on a cluster that enforces policy.
    #[test]
    fn each_probe_role_has_its_own_name_prefix() {
        let identifier = |name: String| name.rsplit_once('-').unwrap().0.to_string();
        let ids: std::collections::BTreeSet<String> =
            [PROBE_ROLE_CANARY, PROBE_ROLE_CONTROL, PROBE_ROLE_PLUGIN]
                .into_iter()
                .map(|role| identifier(probe_pod_name("0a1b2c3d4e", role)))
                .collect();
        assert_eq!(ids.len(), 3, "{ids:?}");
        assert_eq!(
            probe_pod_name("0a1b2c3d4e", PROBE_ROLE_PLUGIN),
            "scarab-probe-plugin-0a1b2c3d4e"
        );
    }
}
