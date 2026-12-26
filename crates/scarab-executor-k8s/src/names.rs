//! The names Scarab gives a step Pod and the objects around it: container,
//! volume and mount names, annotation and label keys, and the Pod and Secret
//! names derived from a step's fence.

use k8s_openapi::api::core::v1::Pod;
use scarab_engine::StepRun;

/// The step container's name in every step Pod (see [`build_pod`]). The log tail
/// pins the source to this container so a results-egress sidecar (ADR-0042) never
/// pollutes the step's log stream.
pub(crate) const STEP_CONTAINER: &str = "step";

/// The container name in a standalone shared-service Pod (see [`build_service_pod`]).
/// The service log tail pins its source to this container (ADR-0058 evidence).
pub(crate) const SERVICE_POD_CONTAINER: &str = "service";

/// The per-Pod Secret carrying a Step's forge credential (owner-referenced to
/// the Pod, so it is garbage-collected with it).
pub(crate) fn forge_token_secret_name(pod_name: &str) -> String {
    format!("{pod_name}-v-token")
}

/// The label this version stamps on every step and shared-service Pod it
/// creates. Only a server that writes the unit's value ledger before any of
/// its Secrets sets it, and Scarab's per-Pod Secrets of a labelled Pod carry
/// the `-v-` names, which only such a server writes (an operator's placement
/// profile may mount Secrets of its own; their values are the operator's):
/// the log of a labelled Pod is redacted with a complete value set. A Pod
/// without it is not read.
pub const VALUE_LEDGER_LABEL: &str = "scarab.io/value-ledger";

/// Every per-Pod Secret name a unit's credentials may be stored under: the
/// names this version writes, and the names an earlier version wrote (the
/// `oidc` Secrets held the per-step OIDC token, which 0.17 and earlier
/// wrote; a unit an older replica launched may still have one). The cloud
/// identity Secret has only its `-v-` name: no earlier version wrote one.
pub(crate) fn unit_secret_names(pod_name: &str) -> Vec<String> {
    let mut names: Vec<String> = ["secrets", "registry", "token", "oidc"]
        .iter()
        .flat_map(|s| [format!("{pod_name}-v-{s}"), format!("{pod_name}-{s}")])
        .chain([identity_secret_name(pod_name)])
        .collect();
    names.sort();
    names
}

/// Annotations on the forge-token Secret: the repository the credential is
/// for, and whether the forge minted it. Annotations, not data keys, so
/// they are not mounted into the Step. Whichever control plane sees the
/// Attempt end reads them back to revoke a minted token (ADR-0076 §9).
pub(crate) const ANNOTATION_FORGE_OWNER: &str = "scarab.io/forge-repo-owner";

pub(crate) const ANNOTATION_FORGE_NAME: &str = "scarab.io/forge-repo-name";

pub(crate) const ANNOTATION_FORGE_MINTED: &str = "scarab.io/forge-token-minted";

/// The results-egress native sidecar's container name (ADR-0042).
pub(crate) const RESULTS_EGRESS_CONTAINER: &str = "scarab-results-egress";

/// The credential server's container name (ADR-0090): the first native
/// sidecar of a Step Pod whose cloud identity is read through it.
pub(crate) const CREDENTIAL_SERVER_CONTAINER: &str = "scarab-credential-server";

/// Deterministic Pod name for a step's fence `{run, step, attempt}`. Because it
/// is a pure function of the fence, the same step always maps to the same Pod
/// name across process restarts — which is what makes `launch` re-attach rather
/// than relaunch. A short content hash keeps distinct fences from colliding
/// after DNS-1123 sanitisation, and the whole thing stays within 63 chars.
pub fn pod_name(step: &StepRun) -> String {
    let attempt = step
        .current_attempt()
        .map(|a| a.id.0.as_str())
        .unwrap_or("0");
    pod_name_for(&step.run.0, &step.step.0, attempt)
}

/// The step Pod's name for the fence `{run, step, attempt}`; see [`pod_name`].
pub(crate) fn pod_name_for(run: &str, step: &str, attempt: &str) -> String {
    let fence = format!("{run}/{step}/{attempt}");
    let hash = fnv1a(&fence);
    let slug = truncate(&sanitize_dns(&format!("{step}-{attempt}")), 40);
    // `scarab-` prefix + slug + 8-hex hash; always a valid DNS-1123 label.
    format!("scarab-{slug}-{hash:08x}")
}

/// The per-Pod Secret holding a Step's own secret values (ADR-0014).
pub(crate) fn step_secrets_secret_name(pod_name: &str) -> String {
    format!("{pod_name}-v-secrets")
}

// `WORKSPACE_HELPER_IMAGE` (`busybox:1.36`) lived here: the egress barrier's
// doorstop image. Dead with ADR-0061 s3-drain — the egress container is the
// wsfetch image now (`scarab-wsfetch hold` + the in-Pod `drain`), one knob
// with the fetcher (`SCARAB_WSFETCH_IMAGE` / chart `workspace.fetcherImage`).
/// Names of the workspace helper containers.
pub(crate) const WORKSPACE_INIT_CONTAINER: &str = "scarab-workspace-init";

pub(crate) const WORKSPACE_EGRESS_CONTAINER: &str = "scarab-workspace-egress";

/// The per-Pod Secret carrying the workspace token (owner-referenced to the Pod,
/// so it is garbage-collected with it).
pub(crate) fn workspace_secret_name(pod_name: &str) -> String {
    format!("{pod_name}-workspace")
}

/// Pod annotations: the input CAS roots (set at build, read at feed time so a
/// resumed control plane needs no in-memory state) and the ingested output
/// root (patched after egress; `Executor::output` reads it — durable with the
/// Pod across control-plane restarts).
pub(crate) const ANNOTATION_WS_INPUTS: &str = "scarab.io/workspace-inputs";

/// The Pod annotation carrying the harvested artifacts' metadata (ADR-0052) —
/// JSON `[{name,size,content_type,object_key}]`, durable with the Pod.
pub(crate) const ANNOTATION_ARTIFACTS: &str = "scarab.io/artifacts";

/// The Pod annotation carrying the step's artifact publication globs.
pub(crate) const ANNOTATION_ARTIFACT_GLOBS: &str = "scarab.io/artifact-globs";

pub(crate) const ANNOTATION_WS_ROOT: &str = "scarab.io/workspace-root";

/// The Pod annotation carrying the published snapshot's **content identity**
/// (ADR-0061 s8): the merkle fold with mtimes dropped — *what* the workspace
/// holds, as against `ANNOTATION_WS_ROOT`'s *where the bytes are*. This is what
/// restart invalidation compares, and the two are separate because a tree hash
/// moves with every file's mtime, so a re-run can never reproduce its own root
/// (git-bug `945b1f4`). Empty when the store computed none.
pub(crate) const ANNOTATION_WS_IDENTITY: &str = "scarab.io/snapshot-identity";

/// The Pod annotation carrying the step's authored `outputs:` paths (ADR-0007),
/// comma-separated. Absent/empty = publish the whole workspace. Read at egress,
/// so an adopted Pod prunes identically with no in-memory state.
pub(crate) const ANNOTATION_WS_OUTPUTS: &str = "scarab.io/workspace-outputs";

/// The Run's file inputs a Step receives (ADR 0096 §4), JSON
/// `[{"path", "root"}]`, written at Pod creation. Evidence of what the Pod
/// was fed and the transport of the drain's `--inherited-path` flags, like
/// [`ANNOTATION_WS_OUTPUTS`]: an adopted Pod drains the same way.
pub(crate) const ANNOTATION_FILE_INPUTS: &str = "scarab.io/file-inputs";

/// The launch-resolved cache KEY (ADR-0065 s1), written at Pod creation.
/// Evidence + transport for the settle-side upsert: `cache_saves` reads it
/// back, so an adopted Pod records under the same key after a control-plane
/// restart without recomputing anything.
pub(crate) const ANNOTATION_CACHE_KEY: &str = "scarab.io/cache-key";

/// The authored cache dirs (csv), written at Pod creation — the drain argv's
/// transport, exactly like [`ANNOTATION_WS_OUTPUTS`]: the annotation is the
/// truth, the exec argv only carries it, so an adopted Pod drains identically.
pub(crate) const ANNOTATION_CACHE_DIRS: &str = "scarab.io/cache-dirs";

/// The drain-reported cache saves (JSON `{dir: subtree_root}`), patched by
/// the drain leg in the same patch as the root — what `cache_saves` reports
/// to the scheduler for the best-effort mapping upsert.
pub(crate) const ANNOTATION_CACHE_ROOTS: &str = "scarab.io/cache-roots";

/// The Pod annotation recording (epoch ms) the FIRST time this Pod's workspace
/// drain failed against the Depot (ADR-0064 control-plane half, ticket
/// 4cf03d7). Written once, only if absent — it anchors the wall-clock bound in
/// [`drain_failure_verdict`], so a Depot outage escalates to
/// [`DriveErr::EvidenceLost`] after [`WS_DRAIN_ESCALATION_MS`] instead of
/// grinding until the step-budget timeout. Durable with the Pod, so a
/// control-plane restart mid-outage neither resets nor loses the clock. Only
/// drain-leg failures (ingest / prune / record against the Depot) touch it;
/// artifact-harvest failures keep their own transient loop.
pub(crate) const ANNOTATION_WS_DRAIN_FIRST_FAILURE: &str = "scarab.dev/ws-drain-first-failure-ms";

/// Set (to `"true"`) on a Pod whose drain the Data Depot refused because its
/// warm tier is out of space (the drain helper's exit 13, git-bug 6daae1d).
/// The settle rule reads it when the egress sidecar is gone before the drain
/// recorded a root, so the Attempt's failure names the full Depot instead of
/// a lost sidecar. Written once, only if absent; a later successful drain
/// makes it moot (the root annotation wins).
pub(crate) const ANNOTATION_WS_DRAIN_DEPOT_FULL: &str = "scarab.dev/ws-drain-depot-warm-full";

/// Name prefix for a sidecar service container (ADR-0058); the index makes each
/// service in a Step deterministic and unique (`service-0`, `service-1`, …).
pub(crate) const SERVICE_CONTAINER_PREFIX: &str = "service-";

/// The per-Pod Secret carrying the registry dockerconfigjson.
pub(crate) fn registry_secret_name(pod_name: &str) -> String {
    format!("{pod_name}-v-registry")
}

/// The per-Pod Secret carrying a Step's cloud identity tokens (ADR-0090),
/// one key per identity, whose data a refresh replaces.
pub(crate) fn identity_secret_name(pod_name: &str) -> String {
    format!("{pod_name}-v-identity")
}

/// The Pod annotation holding the seconds an Unschedulable step Pod waits
/// before it fails (git-bug 1166c30). Absent or unreadable: `0`, so a Pod
/// created before the setting existed fails as it did then.
pub(crate) const ANNOTATION_UNSCHEDULABLE_GRACE: &str = "scarab.io/unschedulable-grace-secs";

/// The Pod annotation a `rootless-buildkit` Step's `/etc/subuid` and
/// `/etc/subgid` are read from, through a downward API volume, when the Pod
/// runs BuildKit with its process sandbox (git-bug dfa1b5f). Under
/// `scarab.io/`, so an author's `k8s_overlay` cannot set it.
pub(crate) const ANNOTATION_BUILDKIT_SUBID: &str = "scarab.io/buildkit-subid";

/// Whether Scarab made `pod` for BuildKit's process sandbox: it carries
/// [`ANNOTATION_BUILDKIT_SUBID`]. Only Scarab sets that key, so neither an
/// author's `k8s_overlay` nor an operator's `hostUsers: false` on an
/// ordinary step makes a Pod one (git-bug dfa1b5f).
pub(crate) fn made_for_process_sandbox(pod: &Pod) -> bool {
    pod.metadata
        .annotations
        .as_ref()
        .is_some_and(|a| a.contains_key(ANNOTATION_BUILDKIT_SUBID))
}

/// Lowercase, DNS-1123-label-safe slug: `[a-z0-9-]`, collapsed dashes, trimmed.
pub(crate) fn sanitize_dns(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut last_dash = false;
    for c in s.chars() {
        let c = c.to_ascii_lowercase();
        if c.is_ascii_alphanumeric() {
            out.push(c);
            last_dash = false;
        } else if !last_dash {
            out.push('-');
            last_dash = true;
        }
    }
    out.trim_matches('-').to_string()
}

/// A label *value*: like a DNS slug but bounded to 63 chars.
pub(crate) fn sanitize_label(s: &str) -> String {
    truncate(&sanitize_dns(s), 63)
}

pub(crate) fn truncate(s: &str, max: usize) -> String {
    s.chars()
        .take(max)
        .collect::<String>()
        .trim_matches('-')
        .to_string()
}

/// FNV-1a 32-bit — a tiny, fully deterministic hash (no `std` RNG variance), so
/// Pod names are stable across builds and restarts.
pub(crate) fn fnv1a(s: &str) -> u32 {
    let mut hash: u32 = 0x811c_9dc5;
    for b in s.bytes() {
        hash ^= b as u32;
        hash = hash.wrapping_mul(0x0100_0193);
    }
    hash
}

#[cfg(test)]
mod tests {
    use super::pod_name;
    use crate::test_support::{busybox, pod_for, step_with_attempt};

    // ADR-0058: an opt-in step's Pod carries the per-service `uses` label so the
    // service NetworkPolicy admits it; a step that opts into nothing does not.
    #[test]
    fn step_pod_carries_uses_opt_in_labels() {
        let mut spec = busybox();
        spec.uses = vec!["db".to_string()];
        let labels = pod_for(&spec).metadata.labels.unwrap();
        assert_eq!(
            labels.get("scarab.io/uses.db").map(String::as_str),
            Some("true")
        );

        let plain = busybox();
        let plain_labels = pod_for(&plain).metadata.labels.unwrap();
        assert!(!plain_labels
            .keys()
            .any(|k| k.starts_with("scarab.io/uses.")));
    }

    #[test]
    fn pod_name_is_deterministic_per_fence() {
        let a = step_with_attempt("run-1", "build", "a1");
        // Same fence -> same name (this is what lets launch re-attach).
        assert_eq!(
            pod_name(&a),
            pod_name(&step_with_attempt("run-1", "build", "a1"))
        );
        // Different attempt -> different name.
        assert_ne!(
            pod_name(&a),
            pod_name(&step_with_attempt("run-1", "build", "a2"))
        );
        // Different step -> different name.
        assert_ne!(
            pod_name(&a),
            pod_name(&step_with_attempt("run-1", "test", "a1"))
        );

        let name = pod_name(&a);
        assert!(name.starts_with("scarab-"));
        assert!(name.len() <= 63, "name must be a valid DNS-1123 label");
        assert!(
            name.chars()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-'),
            "name {name} must be DNS-1123-safe"
        );
    }

    #[test]
    fn pod_name_sanitizes_messy_ids() {
        let s = step_with_attempt("Run/With CAPS", "step_under.score", "att#1");
        let name = pod_name(&s);
        assert!(name.starts_with("scarab-"));
        assert!(name
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-'));
        assert!(!name.contains("--"));
    }
}
