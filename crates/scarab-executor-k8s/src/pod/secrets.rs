//! The Secrets a step Pod mounts (forge token, step secrets, registry
//! credential, cloud identity tokens) and the volumes that
//! mount them as files.

use crate::names::{
    forge_token_secret_name, identity_secret_name, registry_secret_name, step_secrets_secret_name,
    ANNOTATION_FORGE_MINTED, ANNOTATION_FORGE_NAME, ANNOTATION_FORGE_OWNER,
};
use std::collections::BTreeMap;

use k8s_openapi::api::core::v1::{EnvVar, Pod, Volume};
use k8s_openapi::apimachinery::pkg::apis::meta::v1::ObjectMeta;
use k8s_openapi::ByteString;
use scarab_engine::StepSpec;

/// The forge-token Secret for `spec`'s credential, or `None` when the
/// launch carries none.
pub(crate) fn forge_token_secret(
    pod_name: &str,
    namespace: &str,
    pod: &Pod,
    spec: &StepSpec,
) -> Option<k8s_openapi::api::core::v1::Secret> {
    let config = spec.forge_token.as_ref()?;
    let cred = config.credential.as_ref()?;
    Some(k8s_openapi::api::core::v1::Secret {
        metadata: ObjectMeta {
            name: Some(forge_token_secret_name(pod_name)),
            namespace: Some(namespace.to_string()),
            annotations: Some(std::collections::BTreeMap::from([
                (ANNOTATION_FORGE_OWNER.to_string(), config.owner.clone()),
                (ANNOTATION_FORGE_NAME.to_string(), config.name.clone()),
                (ANNOTATION_FORGE_MINTED.to_string(), cred.minted.to_string()),
            ])),
            owner_references: pod.metadata.uid.clone().map(|uid| {
                vec![
                    k8s_openapi::apimachinery::pkg::apis::meta::v1::OwnerReference {
                        api_version: "v1".into(),
                        kind: "Pod".into(),
                        name: pod_name.to_string(),
                        uid,
                        ..Default::default()
                    },
                ]
            }),
            ..Default::default()
        },
        string_data: Some(std::collections::BTreeMap::from([
            (FORGE_TOKEN_KEY.to_string(), cred.token.clone()),
            (FORGE_USERNAME_KEY.to_string(), cred.username.clone()),
        ])),
        ..Default::default()
    })
}

/// Where a Step's forge credential is mounted (ADR-0076 §9): a per-Pod k8s
/// Secret volume (tmpfs on the node), read-only, on the Step container only.
/// The token is never in env, a URL or argv.
pub const FORGE_SECRETS_MOUNT_PATH: &str = scarab_pipeline::SECRETS_DIR;

pub(crate) const FORGE_SECRETS_VOLUME: &str = "scarab-forge-token";

/// The file names the token and the username live under. The Pipeline check
/// refuses a Step secret with either name (`RESERVED_SECRET_FILES`), so a
/// Step's own secrets can share the directory.
pub const FORGE_TOKEN_KEY: &str = scarab_pipeline::FORGE_TOKEN_FILE;

pub const FORGE_USERNAME_KEY: &str = scarab_pipeline::FORGE_USERNAME_FILE;

/// The volume carrying a Step's own secrets (ADR-0014) at
/// [`FORGE_SECRETS_MOUNT_PATH`]: the per-Pod `<pod>-secrets` Secret, and the
/// forge credential's Secret beside it when the Step has one (a projected
/// volume, since one path takes one mount).
pub(crate) const STEP_SECRETS_VOLUME: &str = "scarab-secrets";

/// The env var that names the secrets directory, set when it is mounted.
pub const SECRETS_DIR_ENV: &str = "SCARAB_SECRETS";

/// The volume at [`FORGE_SECRETS_MOUNT_PATH`] for a Step with its own
/// secrets: the `<pod>-secrets` Secret, projected together with the forge
/// credential's Secret when the Step also has one. The Pipeline check keeps
/// the two key sets apart (`RESERVED_SECRET_FILES`).
pub(crate) fn step_secrets_volume(pod_name: &str, with_forge_credential: bool) -> Volume {
    use k8s_openapi::api::core::v1::{ProjectedVolumeSource, SecretProjection, VolumeProjection};
    let project = |secret: String| VolumeProjection {
        secret: Some(SecretProjection {
            name: secret,
            ..Default::default()
        }),
        ..Default::default()
    };
    let mut sources = vec![project(step_secrets_secret_name(pod_name))];
    if with_forge_credential {
        sources.push(project(forge_token_secret_name(pod_name)));
    }
    Volume {
        name: STEP_SECRETS_VOLUME.to_string(),
        projected: Some(ProjectedVolumeSource {
            sources: Some(sources),
            ..Default::default()
        }),
        ..Default::default()
    }
}

/// The env var `key` of an `env: true` secret: a reference the kubelet
/// resolves from the per-Pod Secret, never the value.
pub(crate) fn step_secret_env(pod_name: &str, key: &str) -> EnvVar {
    use k8s_openapi::api::core::v1::{EnvVarSource, SecretKeySelector};
    EnvVar {
        name: key.to_string(),
        value: None,
        value_from: Some(EnvVarSource {
            secret_key_ref: Some(SecretKeySelector {
                name: step_secrets_secret_name(pod_name),
                key: key.to_string(),
                optional: None,
            }),
            ..Default::default()
        }),
    }
}

/// The per-Pod Secret holding a Step's resolved secret values (ADR-0014),
/// one key per secret. `None` when the launch resolved none (no deploy
/// context, a locked-out Run, or no `secrets:`): then no volume or env var
/// refers to it either.
pub(crate) fn step_secrets_secret(
    pod_name: &str,
    namespace: &str,
    pod: &Pod,
    spec: &StepSpec,
) -> Option<k8s_openapi::api::core::v1::Secret> {
    if spec.resolved_secrets.is_empty() {
        return None;
    }
    Some(k8s_openapi::api::core::v1::Secret {
        metadata: ObjectMeta {
            name: Some(step_secrets_secret_name(pod_name)),
            namespace: Some(namespace.to_string()),
            owner_references: pod.metadata.uid.clone().map(|uid| {
                vec![
                    k8s_openapi::apimachinery::pkg::apis::meta::v1::OwnerReference {
                        api_version: "v1".into(),
                        kind: "Pod".into(),
                        name: pod_name.to_string(),
                        uid,
                        ..Default::default()
                    },
                ]
            }),
            ..Default::default()
        },
        // `data`, not `stringData`: a value is bytes and reaches the file
        // unchanged.
        data: Some(
            spec.resolved_secrets
                .iter()
                .map(|(k, v)| (k.clone(), k8s_openapi::ByteString(v.clone())))
                .collect(),
        ),
        ..Default::default()
    })
}

/// Where the registry dockerconfigjson is mounted (`DOCKER_CONFIG` points
/// here); a per-Pod Secret volume — tmpfs on the node, never env (ADR-0018).
pub(crate) const REGISTRY_AUTH_MOUNT_PATH: &str = "/scarab/registry";

pub(crate) const REGISTRY_AUTH_VOLUME: &str = "scarab-registry-auth";

/// The file name inside the mount — what `DOCKER_CONFIG` clients expect.
const REGISTRY_AUTH_KEY: &str = "config.json";

/// The names of every Secret `pod` references: Secret and projected
/// volumes, `secretKeyRef` and `envFrom` of every container and init
/// container, and image pull Secrets.
#[cfg(test)]
fn pod_secret_names(pod: &Pod) -> std::collections::BTreeSet<String> {
    let mut names = std::collections::BTreeSet::new();
    let Some(spec) = &pod.spec else {
        return names;
    };
    for volume in spec.volumes.iter().flatten() {
        if let Some(name) = volume.secret.as_ref().and_then(|s| s.secret_name.clone()) {
            names.insert(name);
        }
        let projected = volume.projected.as_ref().and_then(|p| p.sources.as_ref());
        for source in projected.into_iter().flatten() {
            if let Some(secret) = &source.secret {
                names.insert(secret.name.clone());
            }
        }
    }
    let containers = spec
        .containers
        .iter()
        .chain(spec.init_containers.iter().flatten());
    for container in containers {
        for env in container.env.iter().flatten() {
            let from = env
                .value_from
                .as_ref()
                .and_then(|v| v.secret_key_ref.as_ref());
            if let Some(selector) = from {
                names.insert(selector.name.clone());
            }
        }
        for env_from in container.env_from.iter().flatten() {
            if let Some(secret) = &env_from.secret_ref {
                names.insert(secret.name.clone());
            }
        }
    }
    for pull in spec.image_pull_secrets.iter().flatten() {
        names.insert(pull.name.clone());
    }
    names
}

/// The per-Pod Secret carrying a `registry_auth` Step's dockerconfigjson,
/// or `None` when the launch carries no registry credential.
pub(crate) fn registry_secret(
    pod_name: &str,
    namespace: &str,
    pod: &Pod,
    spec: &StepSpec,
) -> Option<k8s_openapi::api::core::v1::Secret> {
    let config_json = step_registry_dockerconfig(spec)?;
    Some(k8s_openapi::api::core::v1::Secret {
        metadata: pod_owned_meta(registry_secret_name(pod_name), namespace, pod_name, pod),
        string_data: Some(std::collections::BTreeMap::from([(
            REGISTRY_AUTH_KEY.to_string(),
            config_json,
        )])),
        ..Default::default()
    })
}

/// Where a Step's cloud identity credentials are mounted (ADR-0090): the
/// per-Pod identity Secret as a whole volume (tmpfs on the node, no
/// `subPath`, so the kubelet writes a refreshed credential into the running
/// container), on the Step container only. A `token` identity's token is the
/// file `<name>/token`; a `certificate` identity's credential document is
/// `<name>/credentials.json`.
pub(crate) const IDENTITY_MOUNT_PATH: &str = scarab_pipeline::CLOUD_IDENTITY_DIR;

pub(crate) const IDENTITY_VOLUME: &str = "scarab-identity";

/// The key of `a`'s credential in the identity Secret, and the file it is
/// under [`IDENTITY_MOUNT_PATH`].
fn identity_key_and_path(a: &scarab_engine::AdmittedCloudIdentity) -> (String, String) {
    match a.credential {
        scarab_engine::AdmittedCredential::Token(_) => {
            (format!("{}.token", a.name), format!("{}/token", a.name))
        }
        scarab_engine::AdmittedCredential::Document { .. } => (
            format!("{}.credentials", a.name),
            format!("{}/credentials.json", a.name),
        ),
    }
}

/// One key per admitted identity of `spec`, its credential the value.
fn identity_credential_data(spec: &StepSpec) -> impl Iterator<Item = (String, ByteString)> + '_ {
    spec.admitted_identities.iter().map(|a| {
        (
            identity_key_and_path(a).0,
            ByteString(match &a.credential {
                scarab_engine::AdmittedCredential::Token(t) => t.clone().into_bytes(),
                scarab_engine::AdmittedCredential::Document { document, .. } => document.clone(),
            }),
        )
    })
}

/// The data of the identity Secret a launch of `spec` creates: one key per
/// admitted identity, and the credential server's token when the launch
/// drew one ([`CREDENTIAL_SERVER_TOKEN_KEY`]).
pub(crate) fn identity_secret_data(spec: &StepSpec) -> BTreeMap<String, ByteString> {
    identity_credential_data(spec)
        .chain(spec.credential_server_token.as_ref().map(|t| {
            (
                CREDENTIAL_SERVER_TOKEN_KEY.to_string(),
                ByteString(t.clone().into_bytes()),
            )
        }))
        .collect()
}

/// The identity Secret's data when a launch of `spec` finds it there
/// already (a redelivered launch of a Pod that exists), from `existing`,
/// the data it holds: the launch's data, and every other key kept, emptied.
/// The existing Pod's volume names the keys of the identities its first
/// launch admitted; a key missing from the Secret would hold the Pod in
/// `FailedMount`.
pub(crate) fn relaunched_identity_data(
    existing: BTreeMap<String, ByteString>,
    spec: &StepSpec,
) -> BTreeMap<String, ByteString> {
    let mut data: BTreeMap<String, ByteString> = existing
        .into_keys()
        .map(|key| (key, ByteString(Vec::new())))
        .collect();
    data.extend(identity_secret_data(spec));
    data
}

/// The identity Secret's data after a refresh of `spec`'s identities, from
/// `existing`, the data it holds: each refreshed identity's key replaced,
/// the credential server's token kept (a refresh carries none), and every
/// other key emptied: an identity the refresh stopped renewing (withheld,
/// the Step no longer admitted, its name now another identity) must not
/// keep a credential the Step can still read until it expires. The key
/// stays, empty, because the Pod's volume names it.
pub(crate) fn refreshed_identity_data(
    existing: BTreeMap<String, ByteString>,
    spec: &StepSpec,
) -> BTreeMap<String, ByteString> {
    let mut data: BTreeMap<String, ByteString> = existing
        .into_iter()
        .map(|(key, value)| match key.as_str() {
            CREDENTIAL_SERVER_TOKEN_KEY => (key, value),
            _ => (key, ByteString(Vec::new())),
        })
        .collect();
    data.extend(identity_credential_data(spec));
    data
}

/// The key of the credential server's token in the identity Secret, and
/// its file under [`IDENTITY_MOUNT_PATH`]: the last part of
/// [`scarab_pipeline::CLOUD_IDENTITY_SERVER_TOKEN_FILE`]. It starts with
/// `.`, so it is never an identity's key (`<name>.token`, `<name>.credentials`).
pub(crate) const CREDENTIAL_SERVER_TOKEN_KEY: &str = ".server-token";

/// The per-Pod Secret carrying `spec`'s cloud identity tokens, or `None`
/// when the launch admitted no identity.
pub(crate) fn identity_secret(
    pod_name: &str,
    namespace: &str,
    pod: &Pod,
    spec: &StepSpec,
) -> Option<k8s_openapi::api::core::v1::Secret> {
    if spec.admitted_identities.is_empty() {
        return None;
    }
    Some(k8s_openapi::api::core::v1::Secret {
        metadata: pod_owned_meta(identity_secret_name(pod_name), namespace, pod_name, pod),
        data: Some(identity_secret_data(spec)),
        ..Default::default()
    })
}

/// The volume at [`IDENTITY_MOUNT_PATH`] for `spec`'s admitted identities:
/// key `<name>.token` of the identity Secret as the file `<name>/token`, key
/// `<name>.credentials` as `<name>/credentials.json`, and the credential
/// server's token, when the launch drew one, as `.server-token`.
pub(crate) fn identity_volume(pod_name: &str, spec: &StepSpec) -> Volume {
    use k8s_openapi::api::core::v1::{KeyToPath, SecretVolumeSource};
    Volume {
        name: IDENTITY_VOLUME.to_string(),
        secret: Some(SecretVolumeSource {
            secret_name: Some(identity_secret_name(pod_name)),
            items: Some(
                spec.admitted_identities
                    .iter()
                    .map(|a| {
                        let (key, path) = identity_key_and_path(a);
                        KeyToPath {
                            key,
                            path,
                            mode: None,
                        }
                    })
                    .chain(spec.credential_server_token.as_ref().map(|_| KeyToPath {
                        key: CREDENTIAL_SERVER_TOKEN_KEY.to_string(),
                        path: CREDENTIAL_SERVER_TOKEN_KEY.to_string(),
                        mode: None,
                    }))
                    .collect(),
            ),
            ..Default::default()
        }),
        ..Default::default()
    }
}

/// Metadata for a per-Pod object named `name`: owner-referenced to the Pod
/// (when it has a uid), so it is garbage-collected with it.
fn pod_owned_meta(name: String, namespace: &str, pod_name: &str, pod: &Pod) -> ObjectMeta {
    ObjectMeta {
        name: Some(name),
        namespace: Some(namespace.to_string()),
        owner_references: pod.metadata.uid.clone().map(|uid| {
            vec![
                k8s_openapi::apimachinery::pkg::apis::meta::v1::OwnerReference {
                    api_version: "v1".into(),
                    kind: "Pod".into(),
                    name: pod_name.to_string(),
                    uid,
                    ..Default::default()
                },
            ]
        }),
        ..Default::default()
    }
}

/// The dockerconfigjson for a `registry_auth` Step's Pod (ADR-0018), if the
/// launch resolved one.
pub(crate) fn step_registry_dockerconfig(spec: &StepSpec) -> Option<String> {
    spec.registry_auth
        .as_ref()
        .and_then(|r| registry_dockerconfig(r.registry_auth_json.as_ref(), r.derived_auth.as_ref()))
}

/// A registry dockerconfigjson (ADR-0018): the scoped secret's JSON
/// verbatim when present, else synthesized from the forge-derived
/// credential, which names only that credential's registry.
fn registry_dockerconfig(
    json: Option<&String>,
    derived: Option<&scarab_engine::RegistryCredential>,
) -> Option<String> {
    if let Some(json) = json {
        return Some(json.clone());
    }
    derived.map(|cred| {
        use base64::Engine;
        let auth = base64::engine::general_purpose::STANDARD
            .encode(format!("{}:{}", cred.username, cred.token));
        serde_json::json!({ "auths": { cred.registry.clone(): { "auth": auth } } }).to_string()
    })
}

#[cfg(test)]
mod tests {
    use super::{
        forge_token_secret, identity_secret, identity_secret_data, pod_secret_names,
        refreshed_identity_data, registry_secret, relaunched_identity_data, step_secrets_secret,
        CREDENTIAL_SERVER_TOKEN_KEY, FORGE_SECRETS_VOLUME, FORGE_TOKEN_KEY, STEP_SECRETS_VOLUME,
    };
    use crate::executor::logs::has_value_ledger_label;
    use crate::names::{
        registry_secret_name, unit_secret_names, workspace_secret_name, ANNOTATION_FORGE_MINTED,
        STEP_CONTAINER,
    };
    use crate::overlay::apply_placement;
    use crate::placement::PlacementConfig;
    use crate::pod::services::build_service_pod;
    use crate::pod::workspace::DEFAULT_STEP_TIMEOUT_SECS;
    use crate::pod::{build_pod, ResultsEgress, WorkspaceFetch};
    use crate::test_support::{busybox, sample_fetch, step_with_attempt};
    use k8s_openapi::api::core::v1::Pod;
    use scarab_engine::StepSpec;

    /// ADR-0076 §9: a Step with a forge credential runs its own image and
    /// command, and gets the token and username as files on a read-only
    /// tmpfs Secret volume on its own container — never as env.
    #[test]
    fn build_pod_mounts_a_forge_token_as_files_never_env() {
        use scarab_engine::{ForgeCredential, ForgeTokenConfig};
        let step = step_with_attempt("run-1", "checkout/git", "a1");
        let mut spec = busybox();
        spec.image = "ghcr.io/acme/scarab-clone@sha256:abc".into();
        spec.forge_token = Some(ForgeTokenConfig {
            access: scarab_pipeline::ForgeToken::Read,
            owner: "acme".into(),
            name: "web".into(),
            read_only: false,
            trusted_library: None,
            credential: Some(ForgeCredential {
                username: "x-access-token".into(),
                token: "sekret-token".into(),
                minted: true,
            }),
        });
        let fetch = sample_fetch();
        let pod = build_pod(
            "scarab-x",
            "ns",
            &step,
            &spec,
            None,
            DEFAULT_STEP_TIMEOUT_SECS,
            true,
            Some(&fetch),
        );
        let ps = pod.spec.as_ref().unwrap();
        let c = &ps.containers[0];
        assert_eq!(
            c.image.as_deref(),
            Some("ghcr.io/acme/scarab-clone@sha256:abc")
        );
        let env = c.env.as_ref().unwrap();
        assert!(
            env.iter()
                .all(|e| e.value.as_deref() != Some("sekret-token") && !e.name.contains("TOKEN")),
            "no env var carries or names the forge token: {env:?}"
        );
        let m = c
            .volume_mounts
            .as_ref()
            .unwrap()
            .iter()
            .find(|m| m.name == FORGE_SECRETS_VOLUME)
            .unwrap();
        assert_eq!(m.mount_path, "/scarab/secrets");
        assert_eq!(m.read_only, Some(true));
        let v = ps
            .volumes
            .as_ref()
            .unwrap()
            .iter()
            .find(|v| v.name == FORGE_SECRETS_VOLUME)
            .unwrap();
        assert_eq!(
            v.secret.as_ref().unwrap().secret_name.as_deref(),
            Some("scarab-x-v-token")
        );
        // Only the Step container mounts it: no helper container does.
        for helper in ps.init_containers.iter().flatten() {
            assert!(helper
                .volume_mounts
                .iter()
                .flatten()
                .all(|m| m.name != FORGE_SECRETS_VOLUME));
        }
        // The token is in no part of the Pod spec.
        assert!(!serde_json::to_string(&pod)
            .unwrap()
            .contains("sekret-token"));

        // No credential minted: no volume.
        spec.forge_token.as_mut().unwrap().credential = None;
        let pod = build_pod(
            "scarab-x",
            "ns",
            &step,
            &spec,
            None,
            DEFAULT_STEP_TIMEOUT_SECS,
            true,
            Some(&fetch),
        );
        assert!(pod
            .spec
            .as_ref()
            .unwrap()
            .volumes
            .iter()
            .flatten()
            .all(|v| v.name != FORGE_SECRETS_VOLUME));
    }

    /// ADR-0014 (git-bug bcf2c11): a Step's own secrets reach it as files
    /// at `/scarab/secrets/<name>` from a per-Pod Secret, and as env only
    /// for an `env: true` secret, through `secretKeyRef`. No resolved value
    /// is anywhere in the Pod spec.
    #[test]
    fn build_pod_mounts_step_secrets_as_files_and_never_puts_a_value_in_the_spec() {
        let step = step_with_attempt("run-1", "deploy", "a1");
        let mut spec = busybox();
        spec.secrets = vec![
            "DB_PASSWORD".into(),
            scarab_pipeline::SecretRef::file_and_env("ARGOCD_AUTH_TOKEN"),
        ];
        spec.resolved_secrets = scarab_engine::ResolvedSecrets(vec![
            ("DB_PASSWORD".into(), "sekret-db-pw".into()),
            ("ARGOCD_AUTH_TOKEN".into(), "sekret-argo".into()),
        ]);
        let pod = build_pod(
            "scarab-x",
            "ns",
            &step,
            &spec,
            None,
            DEFAULT_STEP_TIMEOUT_SECS,
            false,
            None,
        );
        let json = serde_json::to_string(&pod).unwrap();
        for value in ["sekret-db-pw", "sekret-argo"] {
            assert!(!json.contains(value), "{value} is in the Pod spec: {json}");
        }
        let ps = pod.spec.as_ref().unwrap();
        let c = &ps.containers[0];
        let m = c
            .volume_mounts
            .iter()
            .flatten()
            .find(|m| m.name == STEP_SECRETS_VOLUME)
            .expect("secrets volume mounted");
        assert_eq!(m.mount_path, "/scarab/secrets");
        assert_eq!(m.read_only, Some(true));
        let v = ps
            .volumes
            .iter()
            .flatten()
            .find(|v| v.name == STEP_SECRETS_VOLUME)
            .unwrap();
        let sources = v.projected.as_ref().unwrap().sources.as_ref().unwrap();
        let names: Vec<&str> = sources
            .iter()
            .map(|p| p.secret.as_ref().unwrap().name.as_str())
            .collect();
        assert_eq!(
            names,
            ["scarab-x-v-secrets"],
            "no forge credential: one source"
        );

        let env = c.env.as_ref().unwrap();
        assert!(
            env.iter().all(|e| e.name != "DB_PASSWORD"),
            "file only: {env:?}"
        );
        let argo = env.iter().find(|e| e.name == "ARGOCD_AUTH_TOKEN").unwrap();
        assert_eq!(argo.value, None);
        let r = argo
            .value_from
            .as_ref()
            .unwrap()
            .secret_key_ref
            .as_ref()
            .unwrap();
        assert_eq!(
            (r.name.as_str(), r.key.as_str()),
            ("scarab-x-v-secrets", "ARGOCD_AUTH_TOKEN")
        );
        assert!(env
            .iter()
            .any(|e| e.name == "SCARAB_SECRETS" && e.value.as_deref() == Some("/scarab/secrets")));

        // The Secret the volume and the reference name holds every value.
        let secret = step_secrets_secret("scarab-x", "ns", &Pod::default(), &spec).unwrap();
        assert_eq!(secret.metadata.name.as_deref(), Some("scarab-x-v-secrets"));
        assert!(secret.string_data.is_none(), "values are bytes, in `data`");
        let data = secret.data.unwrap();
        assert_eq!(data["DB_PASSWORD"].0, b"sekret-db-pw");
        assert_eq!(data["ARGOCD_AUTH_TOKEN"].0, b"sekret-argo");

        // Nothing resolved (no deploy context, a locked-out Run): no Secret,
        // so no volume or reference to one that would never exist.
        spec.resolved_secrets = Default::default();
        assert!(step_secrets_secret("scarab-x", "ns", &Pod::default(), &spec).is_none());
        let pod = build_pod(
            "scarab-x",
            "ns",
            &step,
            &spec,
            None,
            DEFAULT_STEP_TIMEOUT_SECS,
            false,
            None,
        );
        let ps = pod.spec.as_ref().unwrap();
        assert!(ps
            .volumes
            .iter()
            .flatten()
            .all(|v| v.name != STEP_SECRETS_VOLUME));
        assert!(ps.containers[0]
            .env
            .iter()
            .flatten()
            .all(|e| e.value_from.is_none()));
    }

    /// A Step with a forge credential and its own secrets gets both in
    /// `/scarab/secrets`: one projected volume over the two Secrets.
    #[test]
    fn step_secrets_and_a_forge_credential_share_the_secrets_directory() {
        use scarab_engine::{ForgeCredential, ForgeTokenConfig};
        let step = step_with_attempt("run-1", "push", "a1");
        let mut spec = busybox();
        spec.forge_token = Some(ForgeTokenConfig {
            access: scarab_pipeline::ForgeToken::Write,
            owner: "acme".into(),
            name: "web".into(),
            read_only: false,
            trusted_library: None,
            credential: Some(ForgeCredential {
                username: "x-access-token".into(),
                token: "sekret-token".into(),
                minted: true,
            }),
        });
        spec.secrets = vec!["NPM_TOKEN".into()];
        spec.resolved_secrets =
            scarab_engine::ResolvedSecrets(vec![("NPM_TOKEN".into(), "sekret-npm".into())]);
        let pod = build_pod(
            "scarab-x",
            "ns",
            &step,
            &spec,
            None,
            DEFAULT_STEP_TIMEOUT_SECS,
            false,
            None,
        );
        let json = serde_json::to_string(&pod).unwrap();
        assert!(!json.contains("sekret-token") && !json.contains("sekret-npm"));
        let ps = pod.spec.as_ref().unwrap();
        let mounts: Vec<&str> = ps.containers[0]
            .volume_mounts
            .iter()
            .flatten()
            .filter(|m| m.mount_path == "/scarab/secrets")
            .map(|m| m.name.as_str())
            .collect();
        assert_eq!(mounts, [STEP_SECRETS_VOLUME], "one mount at the path");
        let v = ps
            .volumes
            .iter()
            .flatten()
            .find(|v| v.name == STEP_SECRETS_VOLUME)
            .unwrap();
        let names: Vec<&str> = v
            .projected
            .as_ref()
            .unwrap()
            .sources
            .iter()
            .flatten()
            .map(|p| p.secret.as_ref().unwrap().name.as_str())
            .collect();
        assert_eq!(names, ["scarab-x-v-secrets", "scarab-x-v-token"]);
    }

    /// The forge-token Secret carries the token and the username as mounted
    /// files, and the repository and whether it was minted as annotations
    /// the Step does not see.
    #[test]
    fn the_forge_token_secret_holds_the_credential() {
        use scarab_engine::{ForgeCredential, ForgeTokenConfig};
        let mut spec = busybox();
        spec.forge_token = Some(ForgeTokenConfig {
            access: scarab_pipeline::ForgeToken::Read,
            owner: "acme".into(),
            name: "web".into(),
            read_only: false,
            trusted_library: None,
            credential: Some(ForgeCredential {
                username: "x-access-token".into(),
                token: "ghs_minted".into(),
                minted: true,
            }),
        });
        let secret = forge_token_secret("scarab-x", "ns", &Pod::default(), &spec).unwrap();
        assert_eq!(secret.metadata.name.as_deref(), Some("scarab-x-v-token"));
        let data = secret.string_data.unwrap();
        assert_eq!(data[FORGE_TOKEN_KEY], "ghs_minted");
        assert_eq!(
            secret.metadata.annotations.unwrap()[ANNOTATION_FORGE_MINTED],
            "true"
        );
        // No credential on the launch: no Secret.
        spec.forge_token.as_mut().unwrap().credential = None;
        assert!(forge_token_secret("scarab-x", "ns", &Pod::default(), &spec).is_none());
    }

    /// A refresh replaces each refreshed identity's key, keeps the
    /// credential server's token, which the refresh does not carry, and
    /// empties the key of an identity it stopped.
    /// Kills: a replace that writes only the refreshed keys, so the volume
    /// loses `.server-token`; one that leaves a stopped identity's
    /// credential readable until it expires.
    #[test]
    fn a_refresh_replaces_the_identity_keys_and_keeps_the_server_token() {
        let launched = credentialed_spec();
        let mut launched_with_server = launched.clone();
        launched_with_server.credential_server_token = Some("server-token".into());
        let existing = identity_secret_data(&launched_with_server);
        let mut refreshed = launched.clone();
        refreshed.admitted_identities[0].credential =
            scarab_engine::AdmittedCredential::Token("eyJ.renewed.sig".into());
        let data = refreshed_identity_data(existing, &refreshed);
        assert_eq!(
            data.keys().map(String::as_str).collect::<Vec<_>>(),
            [CREDENTIAL_SERVER_TOKEN_KEY, "deploy-aws.token"]
        );
        assert_eq!(data["deploy-aws.token"].0, b"eyJ.renewed.sig");
        assert_eq!(data[CREDENTIAL_SERVER_TOKEN_KEY].0, b"server-token");

        // Stopped (no identity left to renew): its key stays, emptied.
        refreshed.admitted_identities.clear();
        let data = refreshed_identity_data(data, &refreshed);
        assert_eq!(data["deploy-aws.token"].0, b"");
        assert_eq!(data[CREDENTIAL_SERVER_TOKEN_KEY].0, b"server-token");
    }

    /// A redelivered launch that admits another set keeps each key the
    /// existing Pod's volume names, emptied.
    /// Kills: a replace with the new launch's data alone, which leaves the
    /// Pod in `FailedMount` on the key it no longer has.
    #[test]
    fn a_relaunch_keeps_every_key_the_existing_pod_names() {
        let first = credentialed_spec();
        let existing = identity_secret_data(&first);
        let mut second = first.clone();
        second.admitted_identities[0].name = "deploy-gcp".into();
        let data = relaunched_identity_data(existing, &second);
        assert_eq!(
            data.keys().map(String::as_str).collect::<Vec<_>>(),
            ["deploy-aws.token", "deploy-gcp.token"]
        );
        assert_eq!(data["deploy-aws.token"].0, b"");
        assert_eq!(data["deploy-gcp.token"].0, b"eyJ.identity.sig");
    }

    /// A step spec that carries every credential a launch can mount, and a
    /// sidecar service.
    fn credentialed_spec() -> StepSpec {
        use scarab_engine::{ForgeCredential, ForgeTokenConfig, RegistryAuthConfig};
        let mut spec = busybox();
        spec.forge_token = Some(ForgeTokenConfig {
            access: scarab_pipeline::ForgeToken::Read,
            owner: "acme".into(),
            name: "web".into(),
            read_only: false,
            trusted_library: None,
            credential: Some(ForgeCredential {
                username: "x-access-token".into(),
                token: "ghs_minted".into(),
                minted: true,
            }),
        });
        spec.secrets = vec![
            "NPM_TOKEN".into(),
            scarab_pipeline::SecretRef {
                input: None,
                name: "DB_PASS".into(),
                env: true,
            },
        ];
        spec.resolved_secrets = scarab_engine::ResolvedSecrets(vec![
            ("NPM_TOKEN".into(), "sekret-npm".into()),
            ("DB_PASS".into(), "sekret-db".into()),
        ]);
        spec.registry_auth = Some(RegistryAuthConfig {
            registry_auth_json: Some(
                r#"{"auths":{"registry.corp":{"auth":"Y2k6czNjcmV0"}}}"#.into(),
            ),
            ..Default::default()
        });
        spec.admitted_identities = vec![scarab_engine::AdmittedCloudIdentity {
            usable_before_approval: false,
            name: "deploy-aws".into(),
            id: "ci0123456789abcdefghijklmnop".into(),
            environment: Some("env0123456789abcdefghijklmn".into()),
            credential: scarab_engine::AdmittedCredential::Token("eyJ.identity.sig".into()),
            issued_at: 1_700_000_000,
            expires_at: 1_700_000_600,
        }];
        spec.services = vec![scarab_pipeline::ServiceSpec {
            image: "postgres:16".into(),
            ..Default::default()
        }];
        spec
    }

    /// Every value of every Secret `pod`'s `step` and `service-N` containers
    /// can read (mounted volumes and `secretKeyRef`s), from the Secrets the
    /// launch writes, and the names of every Secret they read.
    fn readable_secret_values(
        pod: &Pod,
        written: &[k8s_openapi::api::core::v1::Secret],
    ) -> (Vec<Vec<u8>>, Vec<String>) {
        let spec = pod.spec.as_ref().unwrap();
        let volume_secrets = |volume: &str| -> Vec<String> {
            let Some(v) = spec.volumes.iter().flatten().find(|v| v.name == volume) else {
                return Vec::new();
            };
            let mut names: Vec<String> = v
                .secret
                .as_ref()
                .and_then(|s| s.secret_name.clone())
                .into_iter()
                .collect();
            for src in v
                .projected
                .as_ref()
                .and_then(|p| p.sources.as_ref())
                .into_iter()
                .flatten()
            {
                if let Some(s) = &src.secret {
                    names.push(s.name.clone());
                }
            }
            names
        };
        let mut names = Vec::new();
        let readers = spec
            .containers
            .iter()
            .chain(spec.init_containers.iter().flatten())
            .filter(|c| c.name == STEP_CONTAINER || c.name.starts_with("service-"));
        for c in readers {
            for m in c.volume_mounts.iter().flatten() {
                names.extend(volume_secrets(&m.name));
            }
            for e in c.env.iter().flatten() {
                if let Some(r) = e
                    .value_from
                    .as_ref()
                    .and_then(|v| v.secret_key_ref.as_ref())
                {
                    names.push(r.name.clone());
                }
            }
            for f in c.env_from.iter().flatten() {
                if let Some(r) = &f.secret_ref {
                    names.push(r.name.clone());
                }
            }
        }
        names.sort();
        names.dedup();
        let mut values = Vec::new();
        for name in &names {
            let secret = written
                .iter()
                .find(|s| s.metadata.name.as_deref() == Some(name.as_str()))
                .unwrap_or_else(|| panic!("the launch writes no Secret named {name}"));
            values.extend(secret.data.iter().flatten().map(|(_, v)| v.0.clone()));
            values.extend(
                secret
                    .string_data
                    .iter()
                    .flatten()
                    .map(|(_, v)| v.clone().into_bytes()),
            );
        }
        (values, names)
    }

    /// I1a (85b29e0 J-1, no cluster): every value of every Secret a labelled
    /// Pod's `step` and `service-N` containers can read is in
    /// `mounted_secret_values()`, the set the value ledger records before
    /// the Secrets are written; the workspace and results tokens are read by
    /// neither. Checked on the Pod after placement is applied, as launched.
    /// Kills: a value kind missing from `mounted_secret_values`; an uncovered
    /// Secret key or `secretKeyRef`.
    #[test]
    fn every_mounted_value_is_in_mounted_secret_values() {
        let spec = credentialed_spec();
        let step = step_with_attempt("run-1", "deploy", "a1");
        let fetch = WorkspaceFetch {
            url: "http://depot".into(),
            token_secret: b"k".to_vec(),
            fetcher_image: "wsfetch".into(),
            helper_resources: Default::default(),
            cache_home: Default::default(),
        };
        let built = build_pod(
            "scarab-x",
            "ns",
            &step,
            &spec,
            Some(&ResultsEgress {
                sidecar_image: "egress".into(),
                base_url: "http://results".into(),
                token_secret: b"r".to_vec(),
            }),
            DEFAULT_STEP_TIMEOUT_SECS,
            true,
            Some(&fetch),
        );
        let pod = apply_placement(built, "deploy", &spec, &PlacementConfig::default()).unwrap();
        assert!(has_value_ledger_label(&pod));
        let p = Pod::default();
        let written: Vec<_> = [
            step_secrets_secret("scarab-x", "ns", &p, &spec),
            registry_secret("scarab-x", "ns", &p, &spec),
            forge_token_secret("scarab-x", "ns", &p, &spec),
            identity_secret("scarab-x", "ns", &p, &spec),
        ]
        .into_iter()
        .flatten()
        .collect();
        let (values, names) = readable_secret_values(&pod, &written);
        assert!(!values.is_empty());
        let ledger: Vec<Vec<u8>> = spec
            .mounted_secret_values()
            .into_iter()
            .map(|v| v.value)
            .collect();
        for v in &values {
            if v == b"x-access-token" {
                continue; // the forge username is not a credential
            }
            assert!(
                ledger.contains(v),
                "{} is readable but not in the ledger",
                String::from_utf8_lossy(v)
            );
        }
        assert!(
            !names
                .iter()
                .any(|n| n == &workspace_secret_name("scarab-x")),
            "the step must not read the workspace token: {names:?}"
        );
    }

    /// I1a: a Pod this version builds carries the value-ledger label and
    /// mounts none of the Secret names an earlier version wrote (those can
    /// be rewritten by a 0.6.x process); a shared-service Pod is labelled
    /// too. Kills: an old-named mount; a missing label.
    #[test]
    fn a_labelled_pod_mounts_only_v_named_secrets() {
        let spec = credentialed_spec();
        let built = build_pod(
            "scarab-x",
            "ns",
            &step_with_attempt("run-1", "deploy", "a1"),
            &spec,
            None,
            DEFAULT_STEP_TIMEOUT_SECS,
            false,
            None,
        );
        let pod = apply_placement(built, "deploy", &spec, &PlacementConfig::default()).unwrap();
        assert!(has_value_ledger_label(&pod));
        let referenced = pod_secret_names(&pod);
        assert!(
            referenced.iter().any(|n| n.contains("-v-")),
            "{referenced:?}"
        );
        for legacy in ["secrets", "registry", "token", "oidc"] {
            let old = format!("scarab-x-{legacy}");
            assert!(
                !referenced.contains(&old),
                "{old} is mounted: {referenced:?}"
            );
        }
        let service = build_service_pod("run-1", "db", 1, "ns", &Default::default());
        assert!(has_value_ledger_label(&service));
        // Deleting a unit's Secrets covers both naming schemes, and the
        // cloud identity Secret.
        let names = unit_secret_names("scarab-x");
        assert!(names.contains(&"scarab-x-v-token".to_string()));
        assert!(names.contains(&format!("scarab-x-{}", "token")));
        assert!(names.contains(&"scarab-x-v-identity".to_string()));
    }

    /// The `-v-` Secrets the launch writes for `spec` on Pod `scarab-x`.
    fn written_v_secrets(spec: &StepSpec) -> Vec<k8s_openapi::api::core::v1::Secret> {
        let p = Pod::default();
        [
            step_secrets_secret("scarab-x", "ns", &p, spec),
            registry_secret("scarab-x", "ns", &p, spec),
            forge_token_secret("scarab-x", "ns", &p, spec),
            identity_secret("scarab-x", "ns", &p, spec),
        ]
        .into_iter()
        .flatten()
        .collect()
    }

    /// RT-M3 (85b29e0): a step whose registry credential Scarab derives
    /// from the forge (a token that can write packages) mounts a
    /// dockerconfigjson the executor builds; the value ledger builds its
    /// own copy of that JSON. Every value of every `-v-` Secret the launch
    /// writes is in `mounted_secret_values()`. Kills: the derived branch of
    /// `mounted_secret_values` removed; the ledger's JSON drifting from
    /// `registry_dockerconfig`'s.
    #[test]
    fn a_forge_derived_registry_credential_is_in_mounted_secret_values() {
        let mut spec = credentialed_spec();
        spec.registry_auth = Some(scarab_engine::RegistryAuthConfig {
            owner: "acme".into(),
            name: "web".into(),
            derived_auth: Some(scarab_engine::RegistryCredential {
                registry: "ghcr.io".into(),
                username: "x-access-token".into(),
                token: "ghs_registry_write".into(),
            }),
            ..Default::default()
        });
        let written = written_v_secrets(&spec);
        assert!(
            written
                .iter()
                .any(|s| s.metadata.name.as_deref() == Some(&registry_secret_name("scarab-x"))),
            "the derived credential's Secret is written"
        );
        let ledger: Vec<Vec<u8>> = spec
            .mounted_secret_values()
            .into_iter()
            .map(|v| v.value)
            .collect();
        for secret in &written {
            let name = secret.metadata.name.clone().unwrap_or_default();
            assert!(name.starts_with("scarab-x-v-"), "{name}");
            let values = secret
                .string_data
                .iter()
                .flatten()
                .map(|(k, v)| (k.clone(), v.clone().into_bytes()))
                .chain(
                    secret
                        .data
                        .iter()
                        .flatten()
                        .map(|(k, v)| (k.clone(), v.0.clone())),
                );
            for (key, value) in values {
                if value == b"x-access-token" {
                    continue; // the forge username is not a credential
                }
                assert!(
                    ledger.contains(&value),
                    "{name}/{key} is written but not in the ledger: {}",
                    String::from_utf8_lossy(&value)
                );
            }
        }
        let pod = build_pod(
            "scarab-x",
            "ns",
            &step_with_attempt("run-1", "push", "a1"),
            &spec,
            None,
            DEFAULT_STEP_TIMEOUT_SECS,
            false,
            None,
        );
        assert!(pod_secret_names(&pod).contains(&registry_secret_name("scarab-x")));
    }

    /// The `ownSecrets` CEL expression of the chart's step Pod admission
    /// policy, as written in the template (it is not templated).
    fn admission_policy_own_secrets() -> String {
        let template = std::fs::read_to_string(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../deploy/helm/scarab/templates/admission-policy.yaml"
        ))
        .expect("the admission policy template");
        let mut lines = template
            .lines()
            .skip_while(|l| l.trim() != "- name: ownSecrets")
            .skip(1);
        let header = lines.next().expect("the ownSecrets expression");
        assert_eq!(header.trim(), "expression: >-", "{header}");
        let indent = |l: &str| l.len() - l.trim_start().len();
        let base = indent(header);
        let expression = lines
            .take_while(|l| indent(l) > base)
            .map(str::trim)
            .collect::<Vec<_>>()
            .join(" ");
        assert!(
            !expression.is_empty() && !expression.contains("{{"),
            "{expression}"
        );
        expression
    }

    /// RT-M3 (fcf59617, no cluster): the Secret names the chart's admission
    /// policy lets a step Pod mount, evaluated with the CEL interpreter for
    /// a Pod named `scarab-x`, are exactly the names a Pod this version
    /// builds with every credential and a workspace refers to, plus the four
    /// names a server before 0.7 wrote and the `-v-oidc` Secret 0.17 and
    /// earlier wrote (a Pod an older replica creates during an upgrade). Another Pod's `-v-` Secret is not
    /// one of them. Kills: a `-v-` name missing from the policy (every such
    /// Pod refused on upgrade); a new per-Pod Secret the policy does not
    /// know.
    #[test]
    fn the_admission_policy_allows_exactly_the_secrets_a_step_pod_mounts() {
        let program = cel::Program::compile(&admission_policy_own_secrets()).expect("CEL");
        let mut ctx = cel::Context::default();
        ctx.add_variable(
            "object",
            serde_json::json!({ "metadata": { "name": "scarab-x" } }),
        )
        .expect("bind object");
        let allowed: std::collections::BTreeSet<String> = serde_json::from_value(
            program
                .execute(&ctx)
                .expect("evaluates")
                .json()
                .expect("JSON"),
        )
        .expect("a list of names");

        let spec = credentialed_spec();
        let fetch = WorkspaceFetch {
            url: "http://depot".into(),
            token_secret: b"k".to_vec(),
            fetcher_image: "wsfetch".into(),
            helper_resources: Default::default(),
            cache_home: Default::default(),
        };
        let built = build_pod(
            "scarab-x",
            "ns",
            &step_with_attempt("run-1", "deploy", "a1"),
            &spec,
            Some(&ResultsEgress {
                sidecar_image: "egress".into(),
                base_url: "http://results".into(),
                token_secret: b"r".to_vec(),
            }),
            DEFAULT_STEP_TIMEOUT_SECS,
            true,
            Some(&fetch),
        );
        let pod = apply_placement(built, "deploy", &spec, &PlacementConfig::default()).unwrap();
        let mut expected = pod_secret_names(&pod);
        for referenced in &expected {
            assert!(
                allowed.contains(referenced),
                "the policy refuses {referenced}: {allowed:?}"
            );
        }
        expected.extend(
            ["secrets", "token", "registry", "oidc", "v-oidc"]
                .iter()
                .map(|s| format!("scarab-x-{s}")),
        );
        assert_eq!(allowed, expected);
        assert!(!allowed.contains("scarab-y-v-secrets"));
        assert!(!allowed.iter().any(|n| !n.starts_with("scarab-x-")));
    }
}
