//! What a Pod fragment gives the Pod it is merged into: a ServiceAccount, a
//! privileged grant, a Secret, or no more than a choice of node. It reads the
//! fragment alone; which Step may have such a fragment is decided by the
//! modules beside it.

use crate::names::STEP_CONTAINER;
use serde_json::{Map, Value};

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

/// The Pod annotations that only tell an autoscaler to leave the Pod's node
/// alone. Any other may do more: `iam.amazonaws.com/role` gives a cloud role.
const NODE_ANNOTATIONS: [&str; 2] = [
    "karpenter.sh/do-not-disrupt",
    "cluster-autoscaler.kubernetes.io/safe-to-evict",
];

/// The Pod spec fields that choose a node, or say how the Pod is scheduled,
/// stopped and named in DNS, whatever their value.
const NODE_CHOICE_FIELDS: [&str; 16] = [
    "nodeSelector",
    "tolerations",
    "affinity",
    "topologySpreadConstraints",
    "schedulerName",
    "priorityClassName",
    "priority",
    "preemptionPolicy",
    "terminationGracePeriodSeconds",
    "activeDeadlineSeconds",
    "dnsPolicy",
    "dnsConfig",
    "hostAliases",
    "enableServiceLinks",
    // The kubelet pulls with them. No container can read them.
    "imagePullSecrets",
    "resources",
];

/// The path of the first field of Pod fragment `k8s` that does more than
/// choose nodes and the like; `None` when every field is listed here. What
/// is not listed counts as more: a misspelled key, a field Kubernetes adds
/// later, a `null` that takes away such a field another layer or Scarab set.
/// So a field nobody has looked at is never given to code from a fork.
///
/// Listed though a fork can use it: a literal `env` value, which it can
/// read, and the images an `imagePullSecrets` pulls.
pub(super) fn beyond_node_choice(k8s: &Value) -> Option<String> {
    only_chooses_nodes(k8s).err()
}

/// `Err` holds the path of the first field that is not listed.
type Listed = Result<(), String>;

fn fields<'v>(at: &str, value: &'v Value) -> Result<&'v Map<String, Value>, String> {
    value.as_object().ok_or_else(|| at.to_string())
}

fn items<'v>(at: &str, value: &'v Value) -> Result<&'v [Value], String> {
    value
        .as_array()
        .map(Vec::as_slice)
        .ok_or_else(|| at.to_string())
}

/// `value` is an object with no other keys than `listed`.
fn only(at: &str, value: &Value, listed: &[&str]) -> Listed {
    match fields(at, value)?
        .keys()
        .find(|key| !listed.contains(&key.as_str()))
    {
        Some(key) => Err(format!("{at}.{key}")),
        None => Ok(()),
    }
}

/// `value` is an object that holds at least one of the `kinds`, each an
/// object, and no other keys than those and `beside`. One of them must be
/// there: an item without any merges into an item of the same name in
/// another layer, and with it takes what that one holds.
fn only_kinds(at: &str, value: &Value, kinds: &[&str], beside: &[&str]) -> Listed {
    let mut found = false;
    for (key, held) in fields(at, value)? {
        if kinds.contains(&key.as_str()) && held.is_object() {
            found = true;
        } else if !beside.contains(&key.as_str()) {
            return Err(format!("{at}.{key}"));
        }
    }
    if found {
        Ok(())
    } else {
        Err(at.to_string())
    }
}

fn only_chooses_nodes(k8s: &Value) -> Listed {
    for (key, value) in fields("the fragment", k8s)? {
        match key.as_str() {
            "metadata" => {
                only("metadata", value, &["annotations"])?;
                if let Some(annotations) = value.get("annotations") {
                    only("metadata.annotations", annotations, &NODE_ANNOTATIONS)?;
                }
            }
            "spec" => spec_only_chooses_nodes(value)?,
            other => return Err(other.to_string()),
        }
    }
    Ok(())
}

fn spec_only_chooses_nodes(spec: &Value) -> Listed {
    for (key, value) in fields("spec", spec)? {
        let at = format!("spec.{key}");
        let listed = match key.as_str() {
            field if NODE_CHOICE_FIELDS.contains(&field) => true,
            field if NAME_FIELDS.contains(&field) => value
                .as_str()
                .is_some_and(|n| n.is_empty() || n == DEFAULT_ACCOUNT),
            // `null` is not `false`: without the field Kubernetes mounts the
            // ServiceAccount's token.
            "automountServiceAccountToken" | "hostPID" | "hostIPC" | "hostNetwork" => {
                value == &Value::Bool(false)
            }
            "volumes" => {
                for (i, volume) in items(&at, value)?.iter().enumerate() {
                    volume_holds_no_credential(&format!("{at}[{i}]"), volume)?;
                }
                true
            }
            "containers" => {
                let volumes: Vec<&str> = spec
                    .get("volumes")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                    .filter_map(|v| v.get("name")?.as_str())
                    .collect();
                for (i, container) in items(&at, value)?.iter().enumerate() {
                    step_keeps_its_own(&format!("{at}[{i}]"), container, &volumes)?;
                }
                true
            }
            _ => false,
        };
        if !listed {
            return Err(at);
        }
    }
    Ok(())
}

/// Volume `volume` is an `emptyDir`, a ConfigMap or facts about the Pod.
fn volume_holds_no_credential(at: &str, volume: &Value) -> Listed {
    only_kinds(
        at,
        volume,
        &["emptyDir", "configMap", "downwardAPI", "projected"],
        &["name"],
    )?;
    let Some(projected) = volume.get("projected") else {
        return Ok(());
    };
    let at = format!("{at}.projected");
    only(&at, projected, &["sources", "defaultMode"])?;
    let at = format!("{at}.sources");
    // Required: without it the volume keeps the sources another layer set.
    let sources = items(&at, projected.get("sources").unwrap_or(&Value::Null))?;
    for (i, source) in sources.iter().enumerate() {
        only_kinds(
            &format!("{at}[{i}]"),
            source,
            &["configMap", "downwardAPI"],
            &[],
        )?;
    }
    Ok(())
}

/// Container `container` is the Step's own, with nothing but resources, a
/// pull policy, env that is no Secret, and mounts of the `volumes` this
/// fragment declares. A mount of any other volume may be one the baseline
/// holds a Secret in.
fn step_keeps_its_own(at: &str, container: &Value, volumes: &[&str]) -> Listed {
    if container.get("name").and_then(Value::as_str) != Some(STEP_CONTAINER) {
        return Err(at.to_string());
    }
    for (key, value) in fields(at, container)? {
        let at = format!("{at}.{key}");
        match key.as_str() {
            "name" | "imagePullPolicy" => {}
            // Not `claims`: a device of the node.
            "resources" => only(&at, value, &["requests", "limits"])?,
            "env" => {
                for (i, var) in items(&at, value)?.iter().enumerate() {
                    let at = format!("{at}[{i}]");
                    only(&at, var, &["name", "value", "valueFrom"])?;
                    if let Some(from) = var.get("valueFrom") {
                        only_kinds(
                            &format!("{at}.valueFrom"),
                            from,
                            &["configMapKeyRef", "fieldRef", "resourceFieldRef"],
                            &[],
                        )?;
                    }
                }
            }
            "envFrom" => {
                for (i, from) in items(&at, value)?.iter().enumerate() {
                    only_kinds(&format!("{at}[{i}]"), from, &["configMapRef"], &["prefix"])?;
                }
            }
            "volumeMounts" => {
                for (i, mount) in items(&at, value)?.iter().enumerate() {
                    let at = format!("{at}[{i}]");
                    // Not `mountPropagation`: it shows mounts of the node.
                    only(
                        &at,
                        mount,
                        &["name", "mountPath", "subPath", "subPathExpr", "readOnly"],
                    )?;
                    let name = mount.get("name").and_then(Value::as_str);
                    if !name.is_some_and(|name| volumes.contains(&name)) {
                        return Err(format!("{at}.name"));
                    }
                }
            }
            _ => return Err(at),
        }
    }
    Ok(())
}

/// The ways Pod fragment `k8s` gives a container a Secret to read: a Secret
/// volume, a CSI volume (a secrets store, or a driver that may hold one),
/// `secretKeyRef` and `secretRef`, each as an operator writes it. The pull
/// Secrets of `imagePullSecrets` are not among them: no container can read
/// those.
pub(super) fn secrets_given(k8s: &Value) -> Vec<&'static str> {
    let list = |of: &Value, field: &str| -> Vec<Value> {
        of.get(field)
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default()
    };
    let set = |of: &Value, pointer: &str| of.pointer(pointer).is_some_and(|v| !v.is_null());
    let spec = k8s.get("spec").unwrap_or(&Value::Null);
    let volumes = list(spec, "volumes");
    let containers: Vec<Value> = ["containers", "initContainers"]
        .iter()
        .flat_map(|field| list(spec, field))
        .collect();
    let projected = |v: &Value| {
        v.get("projected")
            .is_some_and(|p| list(p, "sources").iter().any(|s| set(s, "/secret")))
    };
    [
        (
            "a `secret` volume",
            volumes.iter().any(|v| set(v, "/secret") || projected(v)),
        ),
        ("a `csi` volume", volumes.iter().any(|v| set(v, "/csi"))),
        (
            "`secretKeyRef`",
            containers.iter().any(|c| {
                list(c, "env")
                    .iter()
                    .any(|e| set(e, "/valueFrom/secretKeyRef"))
            }),
        ),
        (
            "`secretRef`",
            containers
                .iter()
                .any(|c| list(c, "envFrom").iter().any(|e| set(e, "/secretRef"))),
        ),
    ]
    .into_iter()
    .filter_map(|(what, given)| given.then_some(what))
    .collect()
}
