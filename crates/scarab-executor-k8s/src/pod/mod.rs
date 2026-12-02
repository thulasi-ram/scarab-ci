//! Building the bare Pod for a step (see [`build_pod`]).

pub(crate) mod secrets;
pub(crate) mod services;
#[cfg(test)]
mod tests;
pub(crate) mod workspace;

use crate::names::{
    forge_token_secret_name, made_for_process_sandbox, oidc_secret_name, registry_secret_name,
    sanitize_label, ANNOTATION_ARTIFACT_GLOBS, ANNOTATION_BUILDKIT_SUBID, ANNOTATION_CACHE_DIRS,
    ANNOTATION_CACHE_KEY, ANNOTATION_WS_INPUTS, ANNOTATION_WS_OUTPUTS, RESULTS_EGRESS_CONTAINER,
    STEP_CONTAINER, VALUE_LEDGER_LABEL, WORKSPACE_EGRESS_CONTAINER,
};
use crate::pod::secrets::{
    step_registry_dockerconfig, step_secret_env, step_secrets_volume, FORGE_SECRETS_MOUNT_PATH,
    FORGE_SECRETS_VOLUME, OIDC_TOKEN_KEY, OIDC_TOKEN_MOUNT_PATH, OIDC_TOKEN_VOLUME,
    REGISTRY_AUTH_MOUNT_PATH, REGISTRY_AUTH_VOLUME, SECRETS_DIR_ENV, STEP_SECRETS_VOLUME,
};
use crate::pod::services::{
    service_pinned_gid, service_sidecar, service_uses_label, SERVICE_TAKE_LABEL,
};
use crate::pod::workspace::{
    workspace_fetch_container, workspace_token_volume, ARTIFACTS_MOUNT_PATH, ARTIFACTS_VOLUME,
    CTL_MOUNT_PATH, CTL_VOLUME, DEFAULT_WSFETCH_IMAGE, RESULTS_MOUNT_PATH, RESULTS_VOLUME,
    WORKSPACE_GID, WORKSPACE_MOUNT_PATH, WORKSPACE_TERMINATION_GRACE_SECS, WORKSPACE_TOKEN_VOLUME,
    WORKSPACE_VOLUME,
};
use crate::resources::{
    helper_resource_requirements, helper_transfer_budget_bytes, results_egress_resources,
};
use crate::{cache_home, workspace_token};
use k8s_openapi::api::core::v1::{
    Capabilities, Container, DownwardAPIVolumeFile, DownwardAPIVolumeSource, EmptyDirVolumeSource,
    EnvVar, ObjectFieldSelector, Pod, PodSpec, SeccompProfile, SecurityContext, Volume,
    VolumeMount,
};
use k8s_openapi::apimachinery::pkg::apis::meta::v1::ObjectMeta;
use scarab_engine::{StepRun, StepSpec};

/// What a Step Pod needs to fetch its own input snapshots (ADR-0061 s3-feed).
///
/// Present ⇒ a Step with `needs:` gets a **Scarab-owned** init container
/// ([`DEFAULT_WSFETCH_IMAGE`]) that dials the workspace service directly.
/// Absent ⇒ such a Step **cannot be launched at all**
/// ([`workspace_feed_is_satisfiable`]), and that is deliberate: the
/// control-plane `kubectl exec` tar tunnel this replaced is deleted, not kept as
/// a fallback. ADR-0061 D2.3 draws that line explicitly — an eager path is
/// permitted as a *temporally ordered replacement*, never as a runtime branch,
/// because a fallback that works is a fallback that becomes permanent.
///
/// ⚠ **ADR-0061 s3-feed: DELETE ME with the node driver (git-bug 0628369).**
/// This whole type is the stepping stone. The driver mounts a snapshot lazily as
/// a read-only lower layer, at which point there is no fetcher, no image, and no
/// eager copy of anything.
#[derive(Debug, Clone)]
pub struct WorkspaceFetch {
    /// Base URL of the workspace service **as a Pod sees it** (in the chart,
    /// the Depot's Service).
    pub url: String,
    /// HMAC secret the workspace token is minted with — the same secret the
    /// service verifies with. Never the results-egress secret: see
    /// [`workspace_token`] for the three reasons that reuse is refused.
    pub token_secret: Vec<u8>,
    /// The fetcher image. Digest-pin in production, exactly like the clone image.
    pub fetcher_image: String,
    /// Requests==limits for BOTH wsfetch helper containers (the fetch init
    /// container and the egress hold/drain sidecar) — ticket 16a7768 item 1:
    /// the drain hashes and uploads the whole workspace inside the Pod, and a
    /// helper with no requests was invisible to the scheduler and first
    /// against the wall under node pressure (an OOM-kill classifies Transient
    /// and loops). Operator-owned (`SCARAB_WSFETCH_CPU_MILLIS` /
    /// `SCARAB_WSFETCH_MEMORY_MIB`, chart `workspace.helper*`), never
    /// per-pipeline. An axis left empty gets the defaults in
    /// [`helper_resource_requirements`] (git-bug e8b5967: a container with
    /// no requests or memory limit is refused by clusters that enforce a
    /// require-resource-limits policy).
    ///
    /// A configured memory limit also derives the drain's upload byte budget
    /// ([`scarab_workspace_client::TRANSFER_BYTE_BUDGET_ENV`] = half the
    /// limit), so the two cannot be raised apart. Residual, disclosed: the
    /// drain whole-reads each file, so a SINGLE output file approaching the
    /// limit needs the knob raised.
    pub helper_resources: scarab_pipeline::Resources,
    /// Each Cache's home Depot replica (git-bug 12e2f6b). `None` (one Depot
    /// replica, or no per-replica address configured) = caches use `url` like
    /// everything else.
    pub cache_home: Option<cache_home::CacheHome>,
}

impl WorkspaceFetch {
    /// The home URL the drain saves the Step's Cache to: the home of the
    /// Step's own key, when it resolved and the Depot has more than one
    /// replica. A later restore of that key asks the same replica.
    fn cache_save_home_url(&self, spec: &StepSpec) -> Option<String> {
        let key = spec.cache.as_ref()?.key.as_ref()?;
        self.cache_home.as_ref()?.url_for(key)
    }

    /// The home URL the fetcher restores the Step's Cache from: the home of
    /// the key the restore hints were found under. That is the Step's own
    /// key, or the default branch's key when the Run's own scope missed
    /// (`fallback_key`), whose entries were saved to a different replica.
    fn cache_restore_home_url(&self, spec: &StepSpec) -> Option<String> {
        let cache = spec.cache.as_ref()?;
        let own = cache.key.as_ref()?;
        let key = cache.fallback_key.as_ref().unwrap_or(own);
        self.cache_home.as_ref()?.url_for(key)
    }
}

/// Configuration for the trusted per-Pod results-egress sidecar (ADR-0042). When
/// present, each step Pod gains a shared `/scarab/results` volume and a sidecar
/// that reads the step's `<name>.json` files and does a confirmed, fence-token-
/// authenticated write to the control plane's results API. Absent = no capture
/// (the executor's `results` stays empty).
#[derive(Debug, Clone)]
pub struct ResultsEgress {
    /// Base URL of the control-plane results API (e.g. `http://scarab-server`).
    pub base_url: String,
    /// HMAC secret shared with the server; mints the per-step fence token.
    pub token_secret: Vec<u8>,
    /// The sidecar image (sh + curl + jq; its entrypoint script performs the
    /// drain + confirmed POST, see `docker/sidecar`). Kept configurable so the
    /// image is a deploy concern.
    pub sidecar_image: String,
}

/// Build the bare Pod for a step: one container running `spec`, restartPolicy
/// Never, with the fence injected as env vars for cooperating idempotency
/// (ADR-0021) and labels for observability. When `egress` is set, also mounts a
/// shared results volume and adds the trusted results-egress **sidecar**
/// (ADR-0042) — a native sidecar (an `initContainer` with `restartPolicy: Always`)
/// that drains `/scarab/results` to the fence-scoped results API after the step
/// exits. The untrusted step container never holds the token; only the sidecar does.
///
/// `fetch` is the ADR-0061 workspace service. When the workspace flow is on and
/// the Step has input snapshots, it becomes the `scarab-workspace-init` fetcher
/// container. **Precondition:** if `workspace` is true and
/// `spec.workspace_inputs` is non-empty, `fetch` must be `Some` — see
/// [`workspace_feed_is_satisfiable`], which `launch` calls before it ever gets
/// here. Passing `None` anyway builds a Pod with no feed at all, which is why
/// the check is at the launch site and not buried in this assembly.
#[allow(clippy::too_many_arguments)] // the one Pod-assembly point; splitting hides the shape
pub fn build_pod(
    name: &str,
    namespace: &str,
    step: &StepRun,
    spec: &StepSpec,
    egress: Option<&ResultsEgress>,
    default_timeout_secs: u32,
    workspace: bool,
    fetch: Option<&WorkspaceFetch>,
) -> Pod {
    debug_assert!(
        !(workspace && fetch.is_none()),
        "ADR-0061: every workspace Step needs a workspace service (the feed \
         when it has inputs, the drain always); workspace_feed_is_satisfiable() \
         must gate this"
    );
    let attempt = step
        .current_attempt()
        .map(|a| a.id.0.clone())
        .unwrap_or_else(|| "0".to_string());

    let mut env: Vec<EnvVar> = spec
        .env
        .iter()
        .map(|(k, v)| EnvVar {
            name: k.clone(),
            value: Some(v.clone()),
            value_from: None,
        })
        .collect();
    // Fence env vars: hand each Attempt its monotonic {run, step, attempt} token.
    for (k, v) in [
        ("SCARAB_RUN", step.run.0.clone()),
        ("SCARAB_STEP", step.step.0.clone()),
        ("SCARAB_ATTEMPT", attempt.clone()),
    ] {
        env.push(EnvVar {
            name: k.to_string(),
            value: Some(v),
            value_from: None,
        });
    }
    // With egress, tell the step where to write results (ADR-0008 convention).
    if egress.is_some() {
        env.push(EnvVar {
            name: "SCARAB_RESULTS".to_string(),
            value: Some(RESULTS_MOUNT_PATH.to_string()),
            value_from: None,
        });
    }

    let results_mount = egress.map(|_| VolumeMount {
        name: RESULTS_VOLUME.to_string(),
        mount_path: RESULTS_MOUNT_PATH.to_string(),
        ..Default::default()
    });

    // Workspace machinery (ADR-0029/0045): the shared /workspace emptyDir the
    // step runs in, plus the control handshake dir (markers only — never part
    // of the snapshot).
    let workspace_mount = workspace.then(|| VolumeMount {
        name: WORKSPACE_VOLUME.to_string(),
        mount_path: WORKSPACE_MOUNT_PATH.to_string(),
        ..Default::default()
    });
    let ctl_mount = workspace.then(|| VolumeMount {
        name: CTL_VOLUME.to_string(),
        mount_path: CTL_MOUNT_PATH.to_string(),
        ..Default::default()
    });

    // Artifacts of record (ADR-0052): an emptyDir the step publishes into,
    // harvested post-step by the control plane via the workspace egress leg
    // (so it exists only when the workspace flow is on).
    let artifacts_mount = workspace.then(|| VolumeMount {
        name: ARTIFACTS_VOLUME.to_string(),
        mount_path: ARTIFACTS_MOUNT_PATH.to_string(),
        ..Default::default()
    });
    if workspace {
        env.push(EnvVar {
            name: "SCARAB_ARTIFACTS".to_string(),
            value: Some(ARTIFACTS_MOUNT_PATH.to_string()),
            value_from: None,
        });
        // The clone step provisions `/workspace` as its own (non-root) uid, but
        // downstream steps run as whatever uid their image/grant dictates — often
        // a different one. Since git 2.35.2 (CVE-2022-24765) git refuses a repo
        // whose worktree is owned by another uid ("detected dubious ownership"),
        // which would make every git command in a consuming step fail unless the
        // author remembered a `safe.directory` incantation. The workspace is
        // executor-provisioned and the Pod is single-tenant and ephemeral, so the
        // shared-machine threat that check guards against doesn't apply here —
        // mark it trusted for the whole container via git's env-based config
        // (no gitconfig file, no HOME dependency). `*` covers nested paths like
        // submodules, which each get their own ownership check.
        for (k, v) in [
            ("GIT_CONFIG_COUNT", "1"),
            ("GIT_CONFIG_KEY_0", "safe.directory"),
            ("GIT_CONFIG_VALUE_0", "*"),
        ] {
            env.push(EnvVar {
                name: k.to_string(),
                value: Some(v.to_string()),
                value_from: None,
            });
        }
    }

    let mut step_mounts: Vec<VolumeMount> = Vec::new();
    if let Some(m) = results_mount.clone() {
        step_mounts.push(m);
    }
    if let Some(m) = workspace_mount.clone() {
        step_mounts.push(m);
    }
    if let Some(m) = artifacts_mount.clone() {
        step_mounts.push(m);
    }

    // A forge credential (ADR-0076 §9): ONLY as files on a read-only tmpfs
    // Secret volume on the Step container — never env, a URL or argv. The
    // image and command are the Step's own; Run creation decided this Step
    // may hold the credential.
    //
    // The Step's own secrets (ADR-0014) are files in the same directory,
    // from the per-Pod `<pod>-secrets` Secret: one file per secret, and an
    // env var only for an `env: true` secret, read from that Secret by the
    // kubelet (`secretKeyRef`). No value is ever in the Pod spec.
    let has_forge_credential = spec
        .forge_token
        .as_ref()
        .is_some_and(|f| f.credential.is_some());
    let has_step_secrets = !spec.resolved_secrets.is_empty();
    let mut forge_token_volume: Option<Volume> = None;
    if has_forge_credential && !has_step_secrets {
        step_mounts.push(VolumeMount {
            name: FORGE_SECRETS_VOLUME.to_string(),
            mount_path: FORGE_SECRETS_MOUNT_PATH.to_string(),
            read_only: Some(true),
            ..Default::default()
        });
        forge_token_volume = Some(Volume {
            name: FORGE_SECRETS_VOLUME.to_string(),
            secret: Some(k8s_openapi::api::core::v1::SecretVolumeSource {
                secret_name: Some(forge_token_secret_name(name)),
                ..Default::default()
            }),
            ..Default::default()
        });
    } else if has_step_secrets {
        step_mounts.push(VolumeMount {
            name: STEP_SECRETS_VOLUME.to_string(),
            mount_path: FORGE_SECRETS_MOUNT_PATH.to_string(),
            read_only: Some(true),
            ..Default::default()
        });
        forge_token_volume = Some(step_secrets_volume(name, has_forge_credential));
        for (key, _) in spec.resolved_secrets.iter() {
            if spec.secrets.iter().any(|s| s.env && &s.name == key) {
                env.push(step_secret_env(name, key));
            }
        }
    }
    if forge_token_volume.is_some() {
        env.push(EnvVar {
            name: SECRETS_DIR_ENV.to_string(),
            value: Some(FORGE_SECRETS_MOUNT_PATH.to_string()),
            value_from: None,
        });
    }
    let (image, command) = (spec.image.clone(), spec.command.clone());

    // A `registry_auth` Step (ADR-0018, amendment of 2026-11-12): the
    // credential resolved at launch, as a tmpfs file, with `DOCKER_CONFIG`
    // pointing at its directory. Never env.
    let mut registry_volume: Option<Volume> = None;
    if step_registry_dockerconfig(spec).is_some() {
        env.push(EnvVar {
            name: "DOCKER_CONFIG".into(),
            value: Some(REGISTRY_AUTH_MOUNT_PATH.to_string()),
            value_from: None,
        });
        step_mounts.push(VolumeMount {
            name: REGISTRY_AUTH_VOLUME.to_string(),
            mount_path: REGISTRY_AUTH_MOUNT_PATH.to_string(),
            read_only: Some(true),
            ..Default::default()
        });
        registry_volume = Some(Volume {
            name: REGISTRY_AUTH_VOLUME.to_string(),
            secret: Some(k8s_openapi::api::core::v1::SecretVolumeSource {
                secret_name: Some(registry_secret_name(name)),
                ..Default::default()
            }),
            ..Default::default()
        });
    }

    // Per-attempt OIDC token (ADR-0015): tmpfs Secret mount + a pointer env
    // var. The token itself NEVER rides in env or argv.
    let mut oidc_volume: Option<Volume> = None;
    if spec.oidc_token.is_some() {
        env.push(EnvVar {
            name: "SCARAB_OIDC_TOKEN_FILE".to_string(),
            value: Some(format!("{OIDC_TOKEN_MOUNT_PATH}/{OIDC_TOKEN_KEY}")),
            value_from: None,
        });
        step_mounts.push(VolumeMount {
            name: OIDC_TOKEN_VOLUME.to_string(),
            mount_path: OIDC_TOKEN_MOUNT_PATH.to_string(),
            read_only: Some(true),
            ..Default::default()
        });
        oidc_volume = Some(Volume {
            name: OIDC_TOKEN_VOLUME.to_string(),
            secret: Some(k8s_openapi::api::core::v1::SecretVolumeSource {
                secret_name: Some(oidc_secret_name(name)),
                ..Default::default()
            }),
            ..Default::default()
        });
    }

    let container = Container {
        name: STEP_CONTAINER.to_string(),
        image: Some(image),
        command: (!command.is_empty()).then_some(command),
        env: Some(env),
        // A `rootless-buildkit` sandbox (ADR-0018, amendment of 2026-11-12).
        security_context: Some(if spec.sandbox.is_some() {
            sandbox_security_context()
        } else {
            step_security_context(spec)
        }),
        volume_mounts: (!step_mounts.is_empty()).then_some(step_mounts),
        // Steps run in the workspace (ADR-0008 convention).
        working_dir: workspace.then(|| WORKSPACE_MOUNT_PATH.to_string()),
        ..Default::default()
    };

    let mut labels = std::collections::BTreeMap::from([
        (
            "app.kubernetes.io/managed-by".to_string(),
            "scarab".to_string(),
        ),
        ("scarab.io/run".to_string(), sanitize_label(&step.run.0)),
        ("scarab.io/step".to_string(), sanitize_label(&step.step.0)),
        ("scarab.io/attempt".to_string(), sanitize_label(&attempt)),
        (VALUE_LEDGER_LABEL.to_string(), "1".to_string()),
    ]);
    // Shared-service opt-in (ADR-0058): one label per `uses:` name so each named
    // service's NetworkPolicy admits this Pod (least-privilege — a Pod that opts
    // into nothing carries no service label and every service NetworkPolicy
    // denies it). The label key is the service-name-scoped selector the matching
    // `build_network_policy` ingress rule looks for.
    for name in &spec.uses {
        labels.insert(service_uses_label(name), "true".to_string());
    }
    // The Take whose Services this Pod's hosts entries name (git-bug
    // 4f40f09): a Take's service NetworkPolicy admits only that Take's
    // Steps, and its teardown keeps the Service while one may still run.
    if let Some(take) = spec.service_take.filter(|_| !spec.uses.is_empty()) {
        labels.insert(SERVICE_TAKE_LABEL.to_string(), take.to_string());
    }

    // Egress wiring (ADR-0042): a shared emptyDir + the sidecar as a native
    // sidecar (initContainer with restartPolicy Always), so it starts alongside
    // the step and the kubelet terminates it after the step exits — its window to
    // drain results — without blocking the Pod's terminal phase.
    let mut volumes: Vec<Volume> = Vec::new();
    let mut init_containers: Vec<Container> = Vec::new();
    if let Some(e) = egress {
        volumes.push(Volume {
            name: RESULTS_VOLUME.to_string(),
            empty_dir: Some(EmptyDirVolumeSource::default()),
            ..Default::default()
        });
        init_containers.push(egress_sidecar(
            step,
            &attempt,
            results_mount.as_ref().unwrap(),
            e,
        ));
    }
    if let Some(v) = forge_token_volume {
        volumes.push(v);
    }
    if let Some(v) = registry_volume {
        volumes.push(v);
    }
    if let Some(v) = oidc_volume {
        volumes.push(v);
    }
    let mut annotations = std::collections::BTreeMap::new();
    if spec.sandbox.is_some() {
        // AppArmor unconfined for rootless buildkit (user-namespace worker).
        annotations.insert(
            format!("container.apparmor.security.beta.kubernetes.io/{STEP_CONTAINER}"),
            "unconfined".to_string(),
        );
    }
    if workspace {
        volumes.push(Volume {
            name: WORKSPACE_VOLUME.to_string(),
            // ADR-0061 s3-feed: DELETE ME with the driver (git-bug 0628369).
            // ↑ THE one line that chooses the volume kind, and the one line s2b
            // replaces with a `CSIVolumeSource` for `workspace.scarab.io`. An
            // `emptyDir` means the whole snapshot is copied onto this node before
            // the Step starts (eager); the driver mounts it as a read-only lower
            // layer with a pod-local writable upper layer and transfers only what
            // the Step actually reads (lazy). Everything else in this slice is
            // preparation for changing this expression.
            empty_dir: Some(EmptyDirVolumeSource::default()),
            ..Default::default()
        });
        volumes.push(Volume {
            name: CTL_VOLUME.to_string(),
            empty_dir: Some(EmptyDirVolumeSource::default()),
            ..Default::default()
        });
        // The input snapshot roots ride on the Pod as EVIDENCE — what this Pod was
        // fed, readable by anyone with `get pod`, durable across a control-plane
        // restart. Written only when there ARE inputs (git-bug 7f05f39): an
        // always-present-but-sometimes-empty annotation made "is this a workspace
        // Pod" and "does it need a feed" the same key with two meanings.
        // Deliberately NOT control flow any more — the fetcher gets its roots from
        // its own container env, which is the more durable of the two.
        if !spec.workspace_inputs.is_empty() {
            annotations.insert(
                ANNOTATION_WS_INPUTS.to_string(),
                spec.workspace_inputs.join(","),
            );
        }
        // Authored per-path publishing (ADR-0007) rides the Pod too, for the same
        // reason: the egress prune must be identical after a control-plane restart.
        if !spec.workspace_outputs.is_empty() {
            annotations.insert(
                ANNOTATION_WS_OUTPUTS.to_string(),
                spec.workspace_outputs.join(","),
            );
        }
        // The cache context (ADR-0065 s1) rides the Pod for the same reason:
        // the drain's --cache-dirs and the settle-side upsert's key must be
        // identical after a control-plane restart. Written only when the key
        // RESOLVED — a disabled cache (key: None) leaves no trace, so neither
        // the drain exclusion nor the upsert ever fires for it.
        if let Some(cache) = &spec.cache {
            if let Some(key) = &cache.key {
                if !cache.dirs.is_empty() {
                    annotations.insert(ANNOTATION_CACHE_KEY.to_string(), key.clone());
                    annotations.insert(ANNOTATION_CACHE_DIRS.to_string(), cache.dirs.join(","));
                }
            }
        }
        let ws = workspace_mount.clone().unwrap();
        let ctl = ctl_mount.clone().unwrap();
        // The feed (ADR-0061 s3-feed): an init container that FETCHES the merged
        // input snapshots from the workspace service and exits. There is no marker
        // file and no `until [ -f … ]` wait loop, because there is nothing left to
        // wait for — the container does the work itself. A Step with no inputs gets
        // no init container at all, rather than a `busybox` that runs `exit 0` —
        // unless it has cache restore hints (ADR-0065 s1), which the same
        // fetcher materialises after the source (tolerantly: a 404 is a miss).
        let cache_restore: &[(String, String)] = spec
            .cache
            .as_ref()
            .map(|c| c.restore.as_slice())
            .unwrap_or(&[]);
        if !spec.workspace_inputs.is_empty() || !cache_restore.is_empty() {
            if let Some(fetch) = fetch {
                init_containers.push(workspace_fetch_container(
                    name,
                    fetch,
                    &spec.workspace_inputs,
                    cache_restore,
                    fetch.cache_restore_home_url(spec).as_deref(),
                    &ws,
                    // The same resolved number `activeDeadlineSeconds` gets
                    // below — the retry window is a fraction of THIS deadline.
                    spec.timeout_seconds.unwrap_or(default_timeout_secs),
                ));
            }
        }
        // The workspace-token Secret volume, once per Pod: the FETCHER mounts
        // it when there are inputs, and the EGRESS helper mounts it ALWAYS —
        // the drain authenticates to the Depot for every workspace step,
        // inputs or not (ADR-0061 s3-drain). Deliberately decoupled from the
        // fetch container so a step with no inputs still drains.
        if fetch.is_some() {
            volumes.push(workspace_token_volume(name));
        }
        // Native egress sidecar (ADR-0061 s3-drain): the wsfetch helper image
        // — the SAME image (and knob) as the fetcher — held open by
        // `scarab-wsfetch hold`, which ignores SIGTERM and waits for the
        // release marker exactly as the busybox `until [ -f … ]` loop did.
        // The control plane execs `scarab-wsfetch drain` in this container
        // after the step exits; the Depot URL + token file ride its env, the
        // same pair the fetch mode reads.
        let mut egress_env = vec![
            env_var(
                workspace_token::WORKSPACE_TOKEN_FILE_ENV,
                &workspace_token::workspace_token_path(),
            ),
            // The drain's whole-leg retry window is sized off the same
            // resolved step timeout the fetcher's is (ticket e140121).
            env_var(
                scarab_workspace_client::STEP_TIMEOUT_ENV,
                &spec
                    .timeout_seconds
                    .unwrap_or(default_timeout_secs)
                    .to_string(),
            ),
        ];
        // The drain's in-flight byte cap rides the SAME knob as the memory
        // limit (ticket 16a7768 item 1) — half the limit, so raising one
        // raises the other and they cannot drift apart.
        if let Some(budget) = fetch.and_then(|f| helper_transfer_budget_bytes(&f.helper_resources))
        {
            egress_env.push(env_var(
                scarab_workspace_client::TRANSFER_BYTE_BUDGET_ENV,
                &budget.to_string(),
            ));
        }
        let mut egress_mounts = match artifacts_mount.clone() {
            Some(am) => vec![ws, ctl, am],
            None => vec![ws, ctl],
        };
        // `fetch` is Some for every launchable workspace step (the launch
        // gate `workspace_feed_is_satisfiable` refuses the rest); the
        // fallback image only keeps a `debug_assert`-stripped release build
        // from panicking here.
        if let Some(fetch) = fetch {
            egress_env.push(env_var(workspace_token::WORKSPACE_URL_ENV, &fetch.url));
            // The drain sends cache-dir content to the Cache's home replica
            // (git-bug 12e2f6b) — only when the key resolved and dirs are
            // declared, the same condition the drain's --cache-dirs carries.
            if spec.cache.as_ref().is_some_and(|c| !c.dirs.is_empty()) {
                if let Some(url) = fetch.cache_save_home_url(spec) {
                    egress_env.push(env_var(workspace_token::WORKSPACE_CACHE_URL_ENV, &url));
                }
            }
            egress_mounts.push(VolumeMount {
                name: WORKSPACE_TOKEN_VOLUME.to_string(),
                mount_path: workspace_token::WORKSPACE_SECRETS_MOUNT_PATH.to_string(),
                read_only: Some(true),
                ..Default::default()
            });
        }
        init_containers.push(Container {
            name: WORKSPACE_EGRESS_CONTAINER.to_string(),
            image: Some(
                fetch
                    .map(|f| f.fetcher_image.clone())
                    .unwrap_or_else(|| DEFAULT_WSFETCH_IMAGE.to_string()),
            ),
            restart_policy: Some("Always".to_string()),
            command: Some(vec!["scarab-wsfetch".into(), "hold".into()]),
            env: Some(egress_env),
            // Operator helper resources (ticket 16a7768 item 1): with none,
            // this container was invisible to the scheduler and unbounded —
            // the drain's peak tracked workspace content, and node pressure
            // OOM-killed it into a Transient loop with nothing naming why.
            // Defaults when unset (git-bug e8b5967).
            resources: Some(helper_resource_requirements(
                &fetch
                    .map(|f| f.helper_resources.clone())
                    .unwrap_or_default(),
            )),
            // Pinned root, deliberately: root-read is the privilege the drain
            // has ALWAYS had — the busybox barrier this replaces ran as root,
            // and the control plane's `tar` read the workspace through it. A
            // 0600 file left by a `run_as_root` step must not silently vanish
            // from the snapshot because the helper image defaults to uid
            // 65532. No capabilities are dropped here for the same reason:
            // uid 0 reads other-uid files via CAP_DAC_OVERRIDE/DAC_READ_SEARCH,
            // which `drop: ALL` would remove.
            security_context: Some(SecurityContext {
                run_as_user: Some(0),
                run_as_non_root: Some(false),
                ..Default::default()
            }),
            volume_mounts: Some(egress_mounts),
            ..Default::default()
        });
    }
    if workspace {
        volumes.push(Volume {
            name: ARTIFACTS_VOLUME.to_string(),
            empty_dir: Some(EmptyDirVolumeSource::default()),
            ..Default::default()
        });
        if !spec.artifacts.is_empty() {
            annotations.insert(
                ANNOTATION_ARTIFACT_GLOBS.to_string(),
                serde_json::to_string(&spec.artifacts).unwrap_or_default(),
            );
        }
    }
    // Sidecar services (ADR-0058): each declared service co-locates in THIS Pod
    // as a native sidecar (an initContainer with `restartPolicy: Always`, reusing
    // the ADR-0042 machinery), reachable by the step at `localhost:<port>`. Its
    // optional readiness probe becomes the sidecar's **startupProbe**, so the
    // kubelet holds the MAIN step container until the service is ready — the
    // durable replacement for Woodpecker's `sleep 30s`. The service image is
    // author-supplied and runs under the ADR-0039 restricted baseline, **non-root
    // by default** (its own `run_as_user`/`run_as_root` govern it — independent of
    // the step's); governed caps/privileged keyed on a *service* digest are a
    // later slice — fail-closed.
    for (i, svc) in spec.services.iter().enumerate() {
        init_containers.push(service_sidecar(i, svc));
    }

    let volumes = (!volumes.is_empty()).then_some(volumes);
    let init_containers = (!init_containers.is_empty()).then_some(init_containers);

    let mut pod = Pod {
        metadata: ObjectMeta {
            name: Some(name.to_string()),
            namespace: Some(namespace.to_string()),
            labels: Some(labels),
            annotations: (!annotations.is_empty()).then_some(annotations),
            ..Default::default()
        },
        spec: Some(PodSpec {
            containers: vec![container],
            init_containers,
            volumes,
            restart_policy: Some("Never".to_string()),
            // The Step runs author and PR code, so it must not get the
            // namespace ServiceAccount's API token: with it mounted, anything
            // that can read a file could send the token out (git-bug b29cb9b).
            // No container Scarab adds needs it: the results sidecar
            // authenticates with its fence-scoped results token, the workspace
            // fetcher and drain with a minted token from a Secret volume, the
            // forge credential is a Secret volume too. A Step that needs the
            // API gets a ServiceAccount through a placement profile, which
            // sets `serviceAccountName` and `automountServiceAccountToken:
            // true` and is merged after this (ADR-0055).
            automount_service_account_token: Some(false),
            // Step deadline (ADR-0047): enforced by the kubelet, so a hung Pod
            // dies even if the control plane is down. The kubelet counts from
            // the Pod's start, which includes the image pull and the
            // workspace fetch, while the step's `timeout:` counts from the
            // step process starting (git-bug cfb5edb) — and one Pod deadline
            // cannot be split. So this is the outer bound, provisioning plus
            // timeout; the engine enforces each part. Exceeding it surfaces
            // as `DeadlineExceeded` → `Timeout`, or never-started infra when
            // the step container never ran.
            active_deadline_seconds: Some(i64::from(pod_deadline_secs(
                spec.timeout_seconds.unwrap_or(default_timeout_secs),
            ))),
            // Pod-level fsGroup + supplementalGroups.
            //
            // INVARIANT (git-bug 908f534): /workspace ownership is the STEP's
            // contract — a workspace Pod's `fsGroup` is ALWAYS `WORKSPACE_GID`;
            // services get group *membership* (`supplementalGroups`), never
            // *ownership* (`fsGroup`).
            //
            // `fsGroup` is what the kubelet chowns the Pod's volumes to at mount
            // time. The fetcher (uid 65532) materializes the snapshot into the
            // `/workspace` emptyDir and widens it for the workspace group; if a
            // uid-pinning sidecar service (ADR-0058) were allowed to displace
            // `fsGroup` instead, the kubelet would hand `/workspace` to the
            // service's gid and the step would be refused its own workspace
            // before it starts. The displacement bought the service nothing: a
            // sidecar mounts NO volumes in this Pod (its scratch — e.g. postgres
            // PGDATA — is its image's own writable layer, which fsGroup never
            // touches), so its pinned gid is delivered as a supplementalGroup —
            // and `fsGroup` is itself in every container's supplementary groups,
            // so the service keeps group access to anything chowned here.
            //
            // `supplementalGroups` is what decides whether the STEP can write the
            // CAS-restored `/workspace`, which is owned by `WORKSPACE_GID` and made
            // group-writable at feed time. Under the ADR-0039 baseline all caps
            // (incl. `DAC_OVERRIDE`) are dropped, so a step — even an admitted
            // `run_as_root` one at uid 0 — only gets there via group membership.
            // Grant it explicitly on every workspace Pod instead of relying on
            // fsGroup (git-bug b04697f). Costs no capability, changes no ownership.
            security_context: {
                let fs_group = workspace.then_some(WORKSPACE_GID);
                let mut supplemental_groups: Vec<i64> =
                    workspace.then(|| vec![WORKSPACE_GID]).unwrap_or_default();
                for gid in spec.services.iter().filter_map(service_pinned_gid) {
                    if !supplemental_groups.contains(&gid) {
                        supplemental_groups.push(gid);
                    }
                }
                (fs_group.is_some() || !supplemental_groups.is_empty()).then(|| {
                    k8s_openapi::api::core::v1::PodSecurityContext {
                        fs_group,
                        supplemental_groups: (!supplemental_groups.is_empty())
                            .then_some(supplemental_groups),
                        ..Default::default()
                    }
                })
            },
            termination_grace_period_seconds: workspace.then_some(WORKSPACE_TERMINATION_GRACE_SECS),
            ..Default::default()
        }),
        ..Default::default()
    };
    pass_through_k8s_expansion(&mut pod);
    pod
}

/// The results ingest URL for `step` of `run`:
/// `{base}/v1/runs/{run}/steps/{step}/results`, each one percent-encoded
/// path segment ([`scarab_pipeline::url_path_segment`]). `step` is the step's
/// key when it has one (a key is plain base32 and needs no encoding); the
/// authored id, encoded, otherwise.
fn results_ingest_url(base: &str, run: &str, step: &str) -> String {
    format!(
        "{}/v1/runs/{}/steps/{}/results",
        base.trim_end_matches('/'),
        scarab_pipeline::url_path_segment(run),
        scarab_pipeline::url_path_segment(step)
    )
}

/// The trusted results-egress sidecar (ADR-0042). A native sidecar sharing the
/// results volume, carrying the fence-scoped token and the results API URL, that
/// drains `/scarab/results` with a confirmed write after the step exits. The
/// token is `HMAC-SHA256(secret, "{run}:{step}:{attempt}")` — minted here (via
/// `sign_hex`, the same helper the server verifies with) and held only by this
/// container, never the untrusted step.
fn egress_sidecar(
    step: &StepRun,
    attempt: &str,
    results_mount: &VolumeMount,
    egress: &ResultsEgress,
) -> Container {
    let message = format!("{}:{}:{}", step.run.0, step.step.0, attempt);
    let token = scarab_forge_github::sign_hex(&egress.token_secret, message.as_bytes());
    // The token signs the authored step id. The URL names the step by its
    // key, which the server resolves to the step before it checks the
    // token: an authored id such as `amd64/image` needs a `%2F` that a proxy
    // in front of the server may rewrite to `/`. A step without a key (one
    // launched from an outbox message written before keys) falls back to
    // its id, percent-encoded.
    let segment = step.key.as_deref().unwrap_or(&step.step.0);
    let url = results_ingest_url(&egress.base_url, &step.run.0, segment);
    let env = vec![
        env_var("SCARAB_RESULTS", RESULTS_MOUNT_PATH),
        env_var("SCARAB_RESULTS_URL", &url),
        env_var("SCARAB_RESULTS_TOKEN", &token),
        env_var("SCARAB_ATTEMPT", attempt),
    ];
    Container {
        name: RESULTS_EGRESS_CONTAINER.to_string(),
        image: Some(egress.sidecar_image.clone()),
        // Native sidecar: an initContainer that keeps running alongside the step.
        restart_policy: Some("Always".to_string()),
        env: Some(env),
        resources: Some(results_egress_resources()),
        // Read-only view of the step's results.
        volume_mounts: Some(vec![VolumeMount {
            read_only: Some(true),
            ..results_mount.clone()
        }]),
        // The sidecar image's entrypoint (`scarab-results-egress.sh`, an sh +
        // curl + jq script; see docker/sidecar) performs the drain + confirmed
        // POST on shutdown; the command is left to the image.
        ..Default::default()
    }
}

/// Turn off the kubelet's `$(VAR)` expansion on a Pod Scarab built, so every
/// string reaches the container as rendered (see
/// [`scarab_k8s_expansion::pass_through_k8s_expansion`]). Applied once to each
/// Pod: [`build_pod`], [`build_service_pod`] and [`build_debug_pod`]. The
/// operator's placement overlay (ADR-0055) is merged after this and keeps
/// Kubernetes' own rules.
pub(crate) fn pass_through_k8s_expansion(pod: &mut Pod) {
    if let Some(spec) = pod.spec.as_mut() {
        scarab_k8s_expansion::pass_through_k8s_expansion(spec);
    }
}

fn env_var(name: &str, value: &str) -> EnvVar {
    EnvVar {
        name: name.to_string(),
        value: Some(value.to_string()),
        value_from: None,
    }
}

/// The container `SecurityContext` for a step (ADR-0039): a hardened, Kubernetes
/// "restricted"-equivalent **baseline** — `runAsNonRoot`, drop **ALL**
/// capabilities, `RuntimeDefault` seccomp, `allowPrivilegeEscalation: false` — on
/// top of which only the **admitted** grants on `spec` are applied. Anything not
/// admitted stays at the baseline (fail-closed); the executor never escalates
/// beyond what admission blessed.
fn step_security_context(spec: &StepSpec) -> SecurityContext {
    SecurityContext {
        // Baseline non-root; only an admitted `run_as_root` opts out (and then we
        // pin uid 0 explicitly). A Step's own non-zero `run_as_user` is pinned
        // under `runAsNonRoot`, so a stored uid 0 that reached here without the
        // grant fails to start rather than run as root.
        run_as_non_root: Some(!spec.run_as_root),
        run_as_user: if spec.run_as_root {
            Some(0)
        } else {
            spec.run_as_user.map(i64::from)
        },
        // Baseline drops everything; admitted capabilities are added back.
        capabilities: Some(Capabilities {
            drop: Some(vec!["ALL".to_string()]),
            add: (!spec.add_capabilities.is_empty()).then(|| spec.add_capabilities.clone()),
        }),
        // Privilege escalation stays off unless the container is privileged.
        allow_privilege_escalation: Some(spec.privileged),
        privileged: Some(spec.privileged),
        seccomp_profile: Some(SeccompProfile {
            type_: "RuntimeDefault".to_string(),
            ..Default::default()
        }),
        ..Default::default()
    }
}

/// The security context of a `rootless-buildkit` sandbox: rootless BuildKit
/// needs a non-root uid with an unconfined seccomp profile (user-namespace
/// worker), explicitly NOT privileged, and never the author's request (the
/// compiler and [`sandbox_is_launchable`] refuse a grant beside it).
fn sandbox_security_context() -> SecurityContext {
    SecurityContext {
        privileged: Some(false),
        allow_privilege_escalation: Some(true), // setuid newuidmap needs it
        run_as_non_root: Some(true),
        run_as_user: Some(1000),
        seccomp_profile: Some(SeccompProfile {
            type_: "Unconfined".to_string(),
            ..Default::default()
        }),
        ..Default::default()
    }
}

/// The volume holding a `rootless-buildkit` Step's subordinate id file
/// ([`with_buildkit_process_sandbox`]).
const BUILDKIT_SUBID_VOLUME: &str = "scarab-buildkit-subid";

/// The file in [`BUILDKIT_SUBID_VOLUME`].
const BUILDKIT_SUBID_FILE: &str = "subid";

/// The subordinate ids of the build user (`user`, uid 1000, in
/// `moby/buildkit:rootless`) in a Pod with `hostUsers: false`, for both
/// `/etc/subuid` and `/etc/subgid`. The kubelet maps 65536 ids into such a
/// Pod, 0 to 65535. rootlesskit maps uid 1000 to root in BuildKit's user
/// namespace and these 64535 ids, 1001 to 65535, to the rest. The image's own
/// `user:100000:65536` lies outside the Pod's ids, and newuidmap refuses it
/// ("write to uid_map failed: Operation not permitted", measured on EKS 1.35,
/// git-bug dfa1b5f).
///
/// Not final: an EKS probe decides the value, and the sandbox is off by
/// default until it has run. Two changes are open. Ids
/// 64536 to 65535 inside BuildKit are unmapped with this one line, which an
/// image owning files as 65532 or 65534 may need (candidate: two lines,
/// `user:1:999` and `user:1001:64535`). And the line names the user `user`,
/// which an image whose uid 1000 has another name does not match (candidate:
/// the numeric `1000:1001:64535`). The file is this one string: change it
/// here, and the tests that read it follow.
pub(crate) const BUILDKIT_SUBID: &str = "user:1001:64535";

/// A `rootless-buildkit` Step's Pod with BuildKit's process sandbox when `on`
/// (the operator opted in with `SCARAB_BUILDKIT_PROCESS_SANDBOX=true`), or as
/// before it when off, the default (git-bug dfa1b5f). Any other Pod is returned as it
/// is. Applied to the Pod [`build_pod`] made, before the operator's placement
/// is merged.
///
/// With the process sandbox each Dockerfile `RUN` gets its own PID namespace
/// and `/proc`, so it cannot see buildctl, rootlesskit or buildkitd. BuildKit
/// mounts that `/proc` itself, which needs:
/// - `hostUsers: false` on the Pod: every container of the Pod runs in a user
///   namespace of its own, so its uid 0 is not the node's;
/// - `procMount: Unmasked` on the step container only. The helper containers
///   (the workspace fetcher and drain, the results sidecar, services) keep
///   their own security contexts;
/// - `/etc/subuid` and `/etc/subgid` inside the Pod's ids
///   ([`BUILDKIT_SUBID`]). The file comes from a Pod annotation through a
///   downward API volume, mounted read-only over both paths: no ConfigMap, so
///   no object to create, own or delete, and no RBAC beyond creating the Pod.
///   The build image runs as uid 1000 and cannot write `/etc`.
///
/// seccomp and AppArmor stay unconfined and `allowPrivilegeEscalation` stays
/// on, as [`sandbox_security_context`] sets them: rootlesskit cannot start
/// under the runtime's default seccomp profile, and newuidmap is setuid.
///
/// Either way the step container gets
/// [`scarab_pipeline::BUILDKIT_PROCESS_SANDBOX_ENV`], `true` or `false`, so
/// the build library knows which Pod it is in; a stored entry of that name is
/// replaced.
///
/// An author's `k8s_overlay` may still add an emptyDir mounted at `/etc`,
/// as it could before this change. The subid mounts are at deeper paths,
/// and the runtime mounts a deeper path after its parent, so they stay on
/// top. The emptyDir hides the image's own `/etc` (its `/etc/passwd`
/// included), which breaks the author's build and gains them nothing.
/// Left as it was.
pub(crate) fn with_buildkit_process_sandbox(mut pod: Pod, spec: &StepSpec, on: bool) -> Pod {
    // Each sandbox decides for itself: a second one must say whether its
    // Pod gets this.
    match spec.sandbox.as_ref().map(|s| s.sandbox) {
        Some(scarab_pipeline::Sandbox::RootlessBuildkit) => {}
        None => return pod,
    }
    if on {
        pod.metadata
            .annotations
            .get_or_insert_with(Default::default)
            .insert(
                ANNOTATION_BUILDKIT_SUBID.to_string(),
                BUILDKIT_SUBID.to_string(),
            );
    }
    if let Some(ps) = pod.spec.as_mut() {
        if on {
            ps.host_users = Some(false);
            ps.volumes.get_or_insert_with(Vec::new).push(Volume {
                name: BUILDKIT_SUBID_VOLUME.to_string(),
                downward_api: Some(DownwardAPIVolumeSource {
                    items: Some(vec![DownwardAPIVolumeFile {
                        path: BUILDKIT_SUBID_FILE.to_string(),
                        field_ref: Some(ObjectFieldSelector {
                            field_path: format!(
                                "metadata.annotations['{ANNOTATION_BUILDKIT_SUBID}']"
                            ),
                            ..Default::default()
                        }),
                        ..Default::default()
                    }]),
                    ..Default::default()
                }),
                ..Default::default()
            });
        }
        if let Some(step) = ps.containers.iter_mut().find(|c| c.name == STEP_CONTAINER) {
            let env = step.env.get_or_insert_with(Vec::new);
            env.retain(|e| e.name != scarab_pipeline::BUILDKIT_PROCESS_SANDBOX_ENV);
            env.push(env_var(
                scarab_pipeline::BUILDKIT_PROCESS_SANDBOX_ENV,
                if on { "true" } else { "false" },
            ));
            if on {
                step.security_context
                    .get_or_insert_with(sandbox_security_context)
                    .proc_mount = Some("Unmasked".to_string());
                let mounts = step.volume_mounts.get_or_insert_with(Vec::new);
                for path in ["/etc/subuid", "/etc/subgid"] {
                    mounts.push(VolumeMount {
                        name: BUILDKIT_SUBID_VOLUME.to_string(),
                        mount_path: path.to_string(),
                        sub_path: Some(BUILDKIT_SUBID_FILE.to_string()),
                        read_only: Some(true),
                        ..Default::default()
                    });
                }
            }
        }
    }
    pod
}

/// Where the launch checks a Pod made for BuildKit's process sandbox
/// ([`process_sandbox_refusal`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SandboxCheck {
    /// The Pod after the operator's placement, before anything is sent.
    Placed,
    /// The Pod a server-side dry-run create answered: what the API server
    /// would store. Nothing is stored yet.
    DryRun,
    /// The Pod the API server stored, by this launch or an earlier one.
    Stored,
}

/// Why `pod` may not run, when Scarab made it for BuildKit's process sandbox
/// (git-bug dfa1b5f) but it lacks what that needs or carries what Kubernetes
/// does not run with it. `None` for any other Pod.
///
/// A Pod is made for the sandbox when it carries the reserved
/// [`ANNOTATION_BUILDKIT_SUBID`] or the downward API volume that puts
/// [`BUILDKIT_SUBID`] over `/etc/subuid`. Neither an author's `k8s_overlay`
/// (it may add only emptyDir volumes, and no `scarab.io/` annotation) nor an
/// env value can make an ordinary step's Pod one. The hazard is that subid
/// mount in a Pod that is not in a user namespace of its own: the setuid
/// newuidmap would map node uids 1001 to 65535 into BuildKit.
///
/// Refused:
/// - no `hostUsers: false` on the Pod, or no `procMount: Unmasked` on the
///   build container. With `UserNamespacesSupport` or `ProcMountType` off
///   the API server drops those fields and stores the Pod anyway; an
///   operator's placement can set `hostUsers: true` or another `procMount`;
/// - `hostNetwork`, `hostPID` or `hostIPC`, which Kubernetes does not accept
///   with `hostUsers: false`: from the placement, the create would fail with
///   a launch error the scheduler retries until the Run dead-letters.
///
/// `at` words the reason for where the launch found it: before the create
/// ([`SandboxCheck::Placed`], [`SandboxCheck::DryRun`]) no Pod was created;
/// after it ([`SandboxCheck::Stored`]) the caller deletes the Pod.
pub(crate) fn process_sandbox_refusal(pod: &Pod, at: SandboxCheck) -> Option<String> {
    if !made_for_process_sandbox(pod) && !has_subid_volume(pod) {
        return None;
    }
    let spec = pod.spec.as_ref()?;
    let mut faults = Vec::new();
    if spec.host_users != Some(false) {
        faults.push("without `hostUsers: false` on the Pod");
    }
    let proc_mount = spec
        .containers
        .iter()
        .find(|c| c.name == STEP_CONTAINER)
        .and_then(|c| c.security_context.as_ref())
        .and_then(|sc| sc.proc_mount.as_deref());
    if proc_mount != Some("Unmasked") {
        faults.push("without `procMount: Unmasked` on the build container");
    }
    for (set, field) in [
        (spec.host_network, "with `hostNetwork: true`"),
        (spec.host_pid, "with `hostPID: true`"),
        (spec.host_ipc, "with `hostIPC: true`"),
    ] {
        if set == Some(true) {
            faults.push(field);
        }
    }
    if faults.is_empty() {
        return None;
    }
    let faults = faults.join(" and ");
    const OFF: &str = "set the chart value `scarab.build.processSandbox: false` \
                       (`SCARAB_BUILDKIT_PROCESS_SANDBOX=false` on the server)";
    const UNSUPPORTED: &str = "the cluster does not support user namespaces for Pods (the \
                               `UserNamespacesSupport` or `ProcMountType` feature gate is \
                               off), or an admission webhook changed the field";
    Some(match at {
        SandboxCheck::Placed => format!(
            "the build step's Pod is made for BuildKit's process sandbox, but the operator's \
             placement (the baseline or a placement profile) leaves it {faults}. BuildKit's \
             process sandbox needs the Pod in a user namespace of its own, which Kubernetes \
             does not run with a host network, PID or IPC namespace. No Pod was created. \
             Change the placement, or {OFF}"
        ),
        SandboxCheck::DryRun => format!(
            "the build step's Pod is made for BuildKit's process sandbox, but Kubernetes \
             would store it {faults}: {UNSUPPORTED}. No Pod was created. On such a cluster, \
             {OFF}"
        ),
        SandboxCheck::Stored => format!(
            "the build step's Pod was made for BuildKit's process sandbox, but Kubernetes \
             stored it {faults}: {UNSUPPORTED}. The Pod was deleted, as it would run BuildKit \
             in the node's user namespace. On such a cluster, {OFF}"
        ),
    })
}

/// Whether `pod` has the downward API volume [`with_buildkit_process_sandbox`]
/// adds. An author's overlay may add only emptyDir volumes, so one of the
/// same name it adds does not count.
fn has_subid_volume(pod: &Pod) -> bool {
    pod.spec
        .as_ref()
        .and_then(|s| s.volumes.as_ref())
        .into_iter()
        .flatten()
        .any(|v| v.name == BUILDKIT_SUBID_VOLUME && v.downward_api.is_some())
}

/// The Pod's `activeDeadlineSeconds` for a step timeout of `timeout_secs`:
/// the engine's provisioning deadline plus the timeout (git-bug cfb5edb).
pub(crate) fn pod_deadline_secs(timeout_secs: u32) -> u32 {
    timeout_secs.saturating_add(scarab_engine::PROVISIONING_DEADLINE_SECS)
}
