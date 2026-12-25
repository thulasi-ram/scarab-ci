//! What a Pod fragment gives the Pod it is merged into: a ServiceAccount, a
//! privileged grant, a way beyond the Pod. It reads the fragment alone; which
//! Step may have such a fragment is decided by the modules beside it.

use serde_json::Value;

/// The Pod spec fields that name the ServiceAccount, the one Kubernetes
/// reads first.
pub(super) const NAME_FIELDS: [&str; 2] = ["serviceAccountName", "serviceAccount"];

/// The ServiceAccount a Pod that names none runs as. A layer that names it
/// gives the Pod what it has anyway.
pub(crate) const DEFAULT_ACCOUNT: &str = "default";

/// The capabilities Docker gives a container that asks for none (moby `daemon/pkg/oci/caps/defaults.go`). Any other one, and any
/// other spelling, is a privileged grant.
const CONTAINER_DEFAULT_CAPABILITIES: [&str; 14] = [
    "AUDIT_WRITE",
    "CHOWN",
    "DAC_OVERRIDE",
    "FOWNER",
    "FSETID",
    "KILL",
    "MKNOD",
    "NET_BIND_SERVICE",
    "NET_RAW",
    "SETFCAP",
    "SETGID",
    "SETPCAP",
    "SETUID",
    "SYS_CHROOT",
];

/// The ServiceAccount Pod fragment `layer` gives a Pod, if it names one other
/// than `default`.
pub(super) fn named_by(layer: &Value) -> Option<&str> {
    let spec = layer.get("spec")?;
    NAME_FIELDS
        .into_iter()
        .filter_map(|field| spec.get(field)?.as_str())
        .find(|name| !name.is_empty() && *name != DEFAULT_ACCOUNT)
}

/// The privileged grants among a container's: `privileged`, then each
/// capability not in [`CONTAINER_DEFAULT_CAPABILITIES`], as the Pipeline
/// spells it. Empty: the Step needs no privileged-only profile.
pub(super) fn privileged_grants(privileged: bool, add_capabilities: &[String]) -> Vec<String> {
    // ASCII only: `to_uppercase` maps `ſ` to `S`, and `ſETUID` is no name in
    // the list.
    let is_default = |capability: &String| {
        let name = capability.to_ascii_uppercase();
        let name = name.strip_prefix("CAP_").unwrap_or(&name);
        CONTAINER_DEFAULT_CAPABILITIES.contains(&name)
    };
    privileged
        .then(|| "privileged".to_string())
        .into_iter()
        .chain(add_capabilities.iter().filter(|c| !is_default(c)).cloned())
        .collect()
}

/// The privileged grants that Pod fragment `k8s` itself gives a container.
pub(super) fn container_grants(k8s: &Value) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for container in ["/spec/containers", "/spec/initContainers"]
        .into_iter()
        .filter_map(|list| k8s.pointer(list)?.as_array())
        .flatten()
    {
        let privileged = container.pointer("/securityContext/privileged") == Some(&true.into());
        let added: Vec<String> = container
            .pointer("/securityContext/capabilities/add")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|c| c.as_str().map(str::to_string))
            .collect();
        for grant in privileged_grants(privileged, &added) {
            if !out.contains(&grant) {
                out.push(grant);
            }
        }
    }
    out
}

/// Whether Pod fragment `k8s` gives a Pod a credential or a way to its node:
/// a ServiceAccount or its token, a Secret a container can read, a privileged
/// grant, a namespace of the node, or a `hostPath` volume. Wider than what
/// the server warns about for every author (`opens_the_node`): a cache in a
/// `hostPath` is no way to other Pods' Secrets, but a fork can put files in it
/// that a later Step runs.
///
/// Not seen here, because the fragment does not show it: what a
/// PersistentVolumeClaim holds and what the nodes themselves can reach.
pub(super) fn reaches_beyond_the_pod(k8s: &Value) -> bool {
    let Some(spec) = k8s.get("spec") else {
        return false;
    };
    let items = |of: &Value, field: &str| -> Vec<Value> {
        of.get(field)
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default()
    };
    let set = |of: &Value, pointer: &str| of.pointer(pointer).is_some_and(|v| !v.is_null());

    let account = named_by(k8s).is_some()
        || [
            "automountServiceAccountToken",
            "hostPID",
            "hostIPC",
            "hostNetwork",
        ]
        .iter()
        .any(|field| spec.get(*field) == Some(&Value::Bool(true)));
    let volume = items(spec, "volumes").iter().any(|v| {
        ["/hostPath", "/secret", "/csi"].iter().any(|p| set(v, *p))
            || v.get("projected").is_some_and(|projected| {
                items(projected, "sources")
                    .iter()
                    .any(|s| set(s, "/secret") || set(s, "/serviceAccountToken"))
            })
    });
    let secret_env = ["containers", "initContainers"]
        .iter()
        .flat_map(|list| items(spec, *list))
        .any(|c| {
            items(&c, "env")
                .iter()
                .any(|e| set(e, "/valueFrom/secretKeyRef"))
                || items(&c, "envFrom").iter().any(|e| set(e, "/secretRef"))
        });
    account || volume || secret_env || !container_grants(k8s).is_empty()
}
