//! # scarab-secrets — secret provider port
//!
//! Pure domain crate. Defines the [`SecretProvider`] port and the scoping
//! model. Real backends (Postgres, Vault, cloud KMS…) live in adapters.

use async_trait::async_trait;
use serde::{Deserialize, Serialize};

/// A resolved secret value plus its metadata.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Secret {
    pub key: String,
    pub value: Vec<u8>,
}

// Avoid leaking secret material through Debug output.
impl std::fmt::Debug for Secret {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Secret")
            .field("key", &self.key)
            .field("value", &"<redacted>")
            .finish()
    }
}

/// The scope at which a secret is defined; more specific scopes win.
///
/// The Project of a [`SecretScope::Repo`] or [`SecretScope::EnvironmentProject`]
/// scope is matched ignoring ASCII case ([`scarab_forge::project_name_key`],
/// the rule every Project-keyed lookup uses): a value set for `web-api` is
/// `Web-API`'s. A store reads, writes and deletes by
/// [`project_folded`](SecretScope::project_folded); the org and the
/// Environment are matched exactly.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum SecretScope {
    Org {
        org: String,
    },
    Repo {
        org: String,
        repo: String,
    },
    /// One Project within one Environment — ADR-0071 §6's
    /// **EnvironmentProjectSecretScope**, which is ADR-0037's per-repo
    /// environment scope renamed now that the Environment is org-level.
    ///
    /// The rename is **name-only**: adapters keep encoding it exactly as they
    /// encoded `Environment { org, repo, environment }` (Postgres:
    /// `env:{org}/{project}/{environment}`, also the AEAD associated data),
    /// so no stored ciphertext moves and no value changes visibility. The
    /// serde aliases read the old wire form (`Environment`, `repo`) — the
    /// shape every per-repo environment stored as its secret scope before
    /// ADR-0071.
    #[serde(alias = "Environment")]
    EnvironmentProject {
        org: String,
        /// The Project's name — its repo's forge name (1:1 in v1).
        #[serde(alias = "repo")]
        project: String,
        environment: String,
    },
    /// One Environment, every Project of its org: the value an org admin
    /// sets once for, say, production, which every repository's Runs in that
    /// Environment get unless the repository sets its own for it. Named
    /// `OrgEnvironment` rather than `Environment` because `Environment` is
    /// the old wire name [`SecretScope::EnvironmentProject`] still reads.
    OrgEnvironment {
        org: String,
        environment: String,
    },
}

impl SecretScope {
    /// This scope with its Project's name folded by
    /// [`scarab_forge::project_name_key`]: two scopes are one scope exactly
    /// when these are equal. The org and the Environment are kept as they
    /// are.
    pub fn project_folded(&self) -> SecretScope {
        match self {
            SecretScope::Repo { org, repo } => SecretScope::Repo {
                org: org.clone(),
                repo: scarab_forge::project_name_key(repo),
            },
            SecretScope::EnvironmentProject {
                org,
                project,
                environment,
            } => SecretScope::EnvironmentProject {
                org: org.clone(),
                project: scarab_forge::project_name_key(project),
                environment: environment.clone(),
            },
            SecretScope::Org { .. } | SecretScope::OrgEnvironment { .. } => self.clone(),
        }
    }

    /// The flat key a store keys this scope by: `org:{org}`,
    /// `repo:{org}/{project}`, `orgenv:{org}/{environment}` or
    /// `env:{org}/{project}/{environment}`. [`SecretScope::of_scope_key`]
    /// reads it back.
    pub fn scope_key(&self) -> String {
        match self {
            SecretScope::Org { org } => format!("org:{org}"),
            SecretScope::Repo { org, repo } => format!("repo:{org}/{repo}"),
            SecretScope::EnvironmentProject {
                org,
                project,
                environment,
            } => format!("env:{org}/{project}/{environment}"),
            SecretScope::OrgEnvironment { org, environment } => {
                format!("orgenv:{org}/{environment}")
            }
        }
    }

    /// The scope of `org` that `scope_key` names ([`SecretScope::scope_key`]),
    /// or `None` for a key of another org or of no scope.
    pub fn of_scope_key(scope_key: &str, org: &str) -> Option<SecretScope> {
        scope_of_key(scope_key, org)
    }

    /// The `(org, Environment)` of the two scopes that live only while their
    /// Environment does; `None` for an Org or Project scope.
    pub fn environment(&self) -> Option<(&str, &str)> {
        match self {
            SecretScope::EnvironmentProject {
                org, environment, ..
            }
            | SecretScope::OrgEnvironment { org, environment } => {
                Some((org.as_str(), environment.as_str()))
            }
            SecretScope::Org { .. } | SecretScope::Repo { .. } => None,
        }
    }

    /// The Project of a Project or Environment+Project scope.
    pub fn project(&self) -> Option<&str> {
        match self {
            SecretScope::Repo { repo, .. } => Some(repo),
            SecretScope::EnvironmentProject { project, .. } => Some(project),
            SecretScope::Org { .. } | SecretScope::OrgEnvironment { .. } => None,
        }
    }

    /// The org every scope belongs to.
    pub fn org(&self) -> &str {
        match self {
            SecretScope::Org { org }
            | SecretScope::Repo { org, .. }
            | SecretScope::EnvironmentProject { org, .. }
            | SecretScope::OrgEnvironment { org, .. } => org,
        }
    }

    /// The lookup chain from most to least specific (ADR-0014, 0037): an
    /// `EnvironmentProject` scope falls back to its Environment's
    /// `OrgEnvironment` scope, then its Project's `Repo` scope, then `Org`;
    /// a `Repo` or `OrgEnvironment` scope falls back to its `Org`. `resolve`
    /// walks this in order, first hit wins, so a value shared across
    /// environments lives once at the repo/org level.
    ///
    /// The org's value for an Environment comes before the repository's
    /// default: a platform team's production credential is not quietly
    /// replaced by a repository default meant for every other Environment.
    /// A repository that needs its own value there sets it for that
    /// Environment.
    pub fn resolution_chain(&self) -> Vec<SecretScope> {
        match self {
            SecretScope::Org { .. } => vec![self.clone()],
            SecretScope::Repo { org, .. } | SecretScope::OrgEnvironment { org, .. } => {
                vec![self.clone(), SecretScope::Org { org: org.clone() }]
            }
            SecretScope::EnvironmentProject {
                org,
                project: repo,
                environment,
            } => vec![
                self.clone(),
                SecretScope::OrgEnvironment {
                    org: org.clone(),
                    environment: environment.clone(),
                },
                SecretScope::Repo {
                    org: org.clone(),
                    repo: repo.clone(),
                },
                SecretScope::Org { org: org.clone() },
            ],
        }
    }
}

/// The scope of `org` that `scope_key` names, or `None` for any other key.
/// `scope_key` is the flat form both stores key a scope by: `org:{org}`,
/// `repo:{org}/{project}`, `orgenv:{org}/{environment}` and
/// `env:{org}/{project}/{environment}`.
///
/// A Project is a forge repository name, so it is non-empty and holds no
/// `/`. In an `env:` key it is the part up to the first `/` after the org
/// and the Environment is the rest, so a key of Environment `prod/eu` is
/// never read as Project `web/prod` of Environment `eu`.
fn scope_of_key(scope_key: &str, org: &str) -> Option<SecretScope> {
    let org_owned = || org.to_string();
    if let Some(rest) = scope_key.strip_prefix("org:") {
        return (rest == org).then(|| SecretScope::Org { org: org_owned() });
    }
    let (kind, rest) = scope_key.split_once(':')?;
    let rest = rest.strip_prefix(org)?.strip_prefix('/')?;
    let is_project = |p: &str| !p.is_empty() && !p.contains('/');
    match kind {
        "repo" => is_project(rest).then(|| SecretScope::Repo {
            org: org_owned(),
            repo: rest.to_string(),
        }),
        "orgenv" => (!rest.is_empty()).then(|| SecretScope::OrgEnvironment {
            org: org_owned(),
            environment: rest.to_string(),
        }),
        "env" => {
            let (project, environment) = rest.split_once('/')?;
            (is_project(project) && !environment.is_empty()).then(|| {
                SecretScope::EnvironmentProject {
                    org: org_owned(),
                    project: project.to_string(),
                    environment: environment.to_string(),
                }
            })
        }
        _ => None,
    }
}

/// Where a scope stands in [`SecretProvider::secret_scopes`]' order: the
/// org's own, each Environment's org values by Environment, each Project's
/// defaults by Project, then each Project's values for an Environment by
/// Project and Environment.
fn listing_order(scope: &SecretScope) -> (u8, &str, &str) {
    match scope {
        SecretScope::Org { .. } => (0, "", ""),
        SecretScope::OrgEnvironment { environment, .. } => (1, environment, ""),
        SecretScope::Repo { repo, .. } => (2, repo, ""),
        SecretScope::EnvironmentProject {
            project,
            environment,
            ..
        } => (3, project, environment),
    }
}

/// `rows` (`(scope key, secret key)`) as the scopes of `org` with their
/// keys. Rows of any other key are left out.
///
/// One Project's scope may be stored in several spellings (`web-api` and
/// `Web-API`, written before a Project was matched ignoring case, each
/// holding other keys). It is listed once, under the spelling first in byte
/// order, with the keys of all of them.
fn scopes_with_keys(org: &str, rows: Vec<(String, String)>) -> Vec<(SecretScope, Vec<String>)> {
    let stored: Vec<(SecretScope, String)> = rows
        .into_iter()
        .filter_map(|(scope_key, key)| Some((scope_of_key(&scope_key, org)?, key)))
        .collect();
    let mut shown: std::collections::HashMap<SecretScope, SecretScope> =
        std::collections::HashMap::new();
    for (scope, _) in &stored {
        let entry = shown
            .entry(scope.project_folded())
            .or_insert_with(|| scope.clone());
        if listing_order(scope) < listing_order(entry) {
            *entry = scope.clone();
        }
    }
    let mut parsed: Vec<(SecretScope, String)> = stored
        .into_iter()
        .map(|(scope, key)| (shown[&scope.project_folded()].clone(), key))
        .collect();
    parsed.sort_by(|(a, ak), (b, bk)| (listing_order(a), ak).cmp(&(listing_order(b), bk)));
    parsed.dedup();
    let mut out: Vec<(SecretScope, Vec<String>)> = Vec::new();
    for (scope, key) in parsed {
        match out.last_mut() {
            Some((last, keys)) if *last == scope => keys.push(key),
            _ => out.push((scope, vec![key])),
        }
    }
    out
}

/// Errors from secret operations.
#[derive(Debug, thiserror::Error)]
pub enum SecretError {
    #[error("secret not found")]
    NotFound,
    #[error("access denied for scope")]
    Denied,
    #[error("secret backend error: {0}")]
    Backend(String),
}

/// Outbound port to a secret backend.
///
/// Adapters implement only exact-scope [`get`](SecretProvider::get); inheritance
/// is layered on top by the provided [`resolve`](SecretProvider::resolve).
#[async_trait]
pub trait SecretProvider: Send + Sync {
    /// Fetch a secret at *exactly* `scope`. Returns [`SecretError::NotFound`] if
    /// no value is defined at that precise scope (no fallback).
    async fn get(&self, scope: &SecretScope, key: &str) -> Result<Secret, SecretError>;
    async fn put(&self, scope: &SecretScope, secret: Secret) -> Result<(), SecretError>;
    /// Store `secret` at `scope` only when the scope holds no value for its
    /// key, or holds an empty one, and say whether this call stored it. What
    /// makes one value of a generated secret stand when two callers make one
    /// at once: each reads back what is stored and uses that. An empty
    /// value counts as none, as a reader of a generated secret takes it, so
    /// the caller has a value to read back.
    ///
    /// Every adapter decides in one step (no default: a read, then a write,
    /// would let two callers at once both write, and the later value would
    /// stand while the earlier caller signs with its own).
    async fn put_if_absent(&self, scope: &SecretScope, secret: Secret)
        -> Result<bool, SecretError>;
    async fn list_scoped(&self, scope: &SecretScope) -> Result<Vec<String>, SecretError>;
    /// Delete a secret at `scope`. Idempotent: deleting an absent key is Ok.
    async fn delete(&self, scope: &SecretScope, key: &str) -> Result<(), SecretError>;

    /// Every scope of `org` holding at least one secret, with its keys
    /// (names only, never values), read at once: what finds the secrets of
    /// one Environment, those left under an Environment that no longer
    /// exists, and the repositories that set their own value in front of
    /// the org's.
    ///
    /// In order: the org's own scope, each [`SecretScope::OrgEnvironment`]
    /// by Environment, each [`SecretScope::Repo`] by Project, then each
    /// [`SecretScope::EnvironmentProject`] by Project and Environment. Each
    /// scope's keys are sorted.
    ///
    /// A store that cannot enumerate its scopes answers
    /// [`SecretError::Backend`], so a caller that needs the full list fails
    /// rather than acting on part of it.
    async fn secret_scopes(
        &self,
        org: &str,
    ) -> Result<Vec<(SecretScope, Vec<String>)>, SecretError> {
        Ok(scopes_with_keys(org, self.scope_key_rows(org).await?))
    }

    /// What [`secret_scopes`](Self::secret_scopes) reads: a `(scope key,
    /// secret key)` row for every secret of `org`, in any order, where the
    /// scope key is the flat form `org:{org}`, `repo:{org}/{project}`,
    /// `orgenv:{org}/{environment}` or `env:{org}/{project}/{environment}`.
    /// Rows of other scopes may be among them; they are left out.
    async fn scope_key_rows(&self, _org: &str) -> Result<Vec<(String, String)>, SecretError> {
        Err(SecretError::Backend(
            "this secret store cannot list its scopes".into(),
        ))
    }

    /// Resolve `key` **with inheritance** (ADR-0014, 0037): try each scope in
    /// [`SecretScope::resolution_chain`] from most to least specific, returning
    /// the first hit. A [`NotFound`](SecretError::NotFound) at one scope falls
    /// through to the next; any other error short-circuits. Returns `NotFound`
    /// only if no scope in the chain defines the key.
    async fn resolve(&self, scope: &SecretScope, key: &str) -> Result<Secret, SecretError> {
        for s in scope.resolution_chain() {
            match self.get(&s, key).await {
                Ok(secret) => return Ok(secret),
                Err(SecretError::NotFound) => continue,
                Err(e) => return Err(e),
            }
        }
        Err(SecretError::NotFound)
    }
}

/// Seals small, short-lived payloads under the deployment's
/// key-encryption key (ADR-0073 §5: a StepUpConfirmationRequest's parked
/// request body), and derives purpose-bound keys from it.
///
/// `aad` binds a seal to its row (`"step-up-request:" + id`): the same bytes
/// open only under the same `aad`, so a sealed body cannot be replayed onto
/// another request. An adapter seals the way it seals secrets — a fresh data
/// key per payload, wrapped by the active key-encryption key — so a key
/// rotation leaves every outstanding seal openable.
///
/// Synchronous on purpose: sealing is computation, never I/O.
pub trait Sealer: Send + Sync {
    /// Seal `plaintext`, bound to `aad`.
    fn seal(&self, plaintext: &[u8], aad: &[u8]) -> Result<Vec<u8>, SecretError>;
    /// Open what [`seal`](Sealer::seal) produced under the same `aad`. A
    /// different `aad`, a tampered seal or an unknown key is an error.
    fn open(&self, sealed: &[u8], aad: &[u8]) -> Result<Vec<u8>, SecretError>;
    /// A 32-byte key for `label`, derived from (and only as secret as) the
    /// active key-encryption key: HMAC-SHA256(active key, label). It changes
    /// when the active key rotates.
    fn derive_key(&self, label: &str) -> [u8; 32];
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::sync::Mutex;

    fn env(environment: &str) -> SecretScope {
        SecretScope::EnvironmentProject {
            org: "acme".into(),
            project: "web".into(),
            environment: environment.into(),
        }
    }

    #[test]
    fn resolution_chain_is_most_specific_first() {
        assert_eq!(
            env("prod").resolution_chain(),
            vec![
                env("prod"),
                SecretScope::OrgEnvironment {
                    org: "acme".into(),
                    environment: "prod".into()
                },
                SecretScope::Repo {
                    org: "acme".into(),
                    repo: "web".into()
                },
                SecretScope::Org { org: "acme".into() },
            ]
        );
        assert_eq!(
            SecretScope::OrgEnvironment {
                org: "acme".into(),
                environment: "prod".into()
            }
            .resolution_chain(),
            vec![
                SecretScope::OrgEnvironment {
                    org: "acme".into(),
                    environment: "prod".into()
                },
                SecretScope::Org { org: "acme".into() },
            ]
        );
        assert_eq!(
            SecretScope::Org { org: "acme".into() }.resolution_chain(),
            vec![SecretScope::Org { org: "acme".into() }]
        );
    }

    /// Minimal exact-scope provider so we exercise the default `resolve`.
    #[derive(Default)]
    struct Fake(Mutex<HashMap<String, ()>>);
    impl Fake {
        fn with(self, scope: &SecretScope) -> Self {
            self.0.lock().unwrap().insert(chain_key(scope), ());
            self
        }
    }
    fn chain_key(s: &SecretScope) -> String {
        match s {
            SecretScope::Org { org } => format!("org:{org}"),
            SecretScope::Repo { org, repo } => format!("repo:{org}/{repo}"),
            SecretScope::EnvironmentProject {
                org,
                project: repo,
                environment,
            } => format!("env:{org}/{repo}/{environment}"),
            SecretScope::OrgEnvironment { org, environment } => {
                format!("orgenv:{org}/{environment}")
            }
        }
    }
    #[async_trait]
    impl SecretProvider for Fake {
        async fn get(&self, scope: &SecretScope, key: &str) -> Result<Secret, SecretError> {
            if self.0.lock().unwrap().contains_key(&chain_key(scope)) {
                Ok(Secret {
                    key: key.into(),
                    value: chain_key(scope).into_bytes(),
                })
            } else {
                Err(SecretError::NotFound)
            }
        }
        async fn put(&self, _: &SecretScope, _: Secret) -> Result<(), SecretError> {
            Ok(())
        }
        async fn put_if_absent(&self, _: &SecretScope, _: Secret) -> Result<bool, SecretError> {
            Ok(false)
        }
        async fn list_scoped(&self, _: &SecretScope) -> Result<Vec<String>, SecretError> {
            Ok(vec![])
        }
        async fn delete(&self, _: &SecretScope, _: &str) -> Result<(), SecretError> {
            Ok(())
        }
    }

    #[test]
    fn a_project_environment_scope_is_read_back_only_from_its_own_scope_key() {
        let of = |key: &str| scope_of_key(key, "acme");
        assert_eq!(of("env:acme/web/prod"), Some(env("prod")));
        // The Project ends at the first `/`: Environment `prod/eu`, never
        // Project `web/prod` of Environment `eu`.
        assert_eq!(of("env:acme/web/prod/eu"), Some(env("prod/eu")));
        assert_eq!(of("env:acmex/web/prod"), None);
        assert_eq!(of("env:acme//prod"), None);
        assert_eq!(of("env:acme/web/"), None);
        assert_eq!(of("env:acme/web"), None);
    }

    #[test]
    fn the_old_environment_wire_form_still_deserialises() {
        // Before ADR-0071, every per-repo environment stored its secret scope
        // as `Environment { org, repo, environment }` (ADR-0071 §6 rename).
        let old: SecretScope = serde_json::from_value(serde_json::json!({
            "Environment": { "org": "acme", "repo": "web", "environment": "prod" }
        }))
        .unwrap();
        assert_eq!(old, env("prod"));
    }

    #[tokio::test]
    async fn resolve_prefers_environment_over_repo_over_org() {
        // Value at both env and repo → env wins (most specific).
        let p = Fake::default().with(&env("prod")).with(&SecretScope::Repo {
            org: "acme".into(),
            repo: "web".into(),
        });
        let got = p.resolve(&env("prod"), "K").await.unwrap();
        assert_eq!(got.value, b"env:acme/web/prod");
    }

    #[tokio::test]
    async fn the_org_value_for_an_environment_beats_the_repo_default() {
        let org_env = SecretScope::OrgEnvironment {
            org: "acme".into(),
            environment: "prod".into(),
        };
        let repo = SecretScope::Repo {
            org: "acme".into(),
            repo: "web".into(),
        };
        let p = Fake::default().with(&org_env).with(&repo);
        assert_eq!(
            p.resolve(&env("prod"), "K").await.unwrap().value,
            b"orgenv:acme/prod"
        );
        // Another Environment still gets the repo default.
        assert_eq!(
            p.resolve(&env("staging"), "K").await.unwrap().value,
            b"repo:acme/web"
        );
        // The repository's own value for the Environment beats the org's.
        let p = p.with(&env("prod"));
        assert_eq!(
            p.resolve(&env("prod"), "K").await.unwrap().value,
            b"env:acme/web/prod"
        );
    }

    #[test]
    fn a_project_is_read_back_from_its_repo_scope_key() {
        let of = |key: &str| scope_of_key(key, "acme");
        let repo = |repo: &str| SecretScope::Repo {
            org: "acme".into(),
            repo: repo.into(),
        };
        assert_eq!(of("repo:acme/web"), Some(repo("web")));
        assert_eq!(of("repo:acmex/web"), None);
        assert_eq!(of("repo:acme/"), None);
        assert_eq!(of("repo:acme/web/prod"), None);
    }

    #[test]
    fn an_environment_is_read_back_from_its_org_environment_scope_key() {
        let of = |key: &str| scope_of_key(key, "acme");
        let org_env = |environment: &str| SecretScope::OrgEnvironment {
            org: "acme".into(),
            environment: environment.into(),
        };
        assert_eq!(of("orgenv:acme/prod"), Some(org_env("prod")));
        assert_eq!(of("orgenv:acme/prod/eu"), Some(org_env("prod/eu")));
        assert_eq!(of("orgenv:acmex/prod"), None);
        assert_eq!(of("orgenv:acme/"), None);
    }

    #[test]
    fn the_orgs_own_scope_is_read_back_from_its_exact_key() {
        let of = |key: &str| scope_of_key(key, "acme");
        assert_eq!(
            of("org:acme"),
            Some(SecretScope::Org { org: "acme".into() })
        );
        assert_eq!(of("org:acmex"), None);
        assert_eq!(of("org:acme/web"), None);
        assert_eq!(of("plugin:acme/web"), None);
    }

    #[test]
    fn every_scope_key_reads_back_as_the_scope_it_was_written_for() {
        for scope in [
            SecretScope::Org { org: "acme".into() },
            SecretScope::Repo {
                org: "acme".into(),
                repo: "web".into(),
            },
            SecretScope::OrgEnvironment {
                org: "acme".into(),
                environment: "prod/eu".into(),
            },
            env("prod/eu"),
        ] {
            assert_eq!(scope_of_key(&chain_key(&scope), "acme"), Some(scope));
        }
    }

    #[test]
    fn scopes_are_listed_by_kind_then_name_with_sorted_keys() {
        let row = |scope: &str, key: &str| (scope.to_string(), key.to_string());
        let listed = scopes_with_keys(
            "acme",
            vec![
                row("env:acme/web/prod", "B"),
                row("env:acme/a-b/prod", "A"),
                row("env:acme/a/prod", "A"),
                row("repo:acme/web", "A"),
                row("orgenv:acme/prod", "A"),
                row("org:acme", "B"),
                row("org:acme", "A"),
                row("env:acme/web/prod", "A"),
                row("env:acme/web/prod", "A"),
                row("org:other", "A"),
            ],
        );
        let project = |project: &str| SecretScope::EnvironmentProject {
            org: "acme".into(),
            project: project.into(),
            environment: "prod".into(),
        };
        let keys = |keys: &[&str]| keys.iter().map(|k| k.to_string()).collect::<Vec<_>>();
        assert_eq!(
            listed,
            vec![
                (SecretScope::Org { org: "acme".into() }, keys(&["A", "B"])),
                (
                    SecretScope::OrgEnvironment {
                        org: "acme".into(),
                        environment: "prod".into()
                    },
                    keys(&["A"])
                ),
                (
                    SecretScope::Repo {
                        org: "acme".into(),
                        repo: "web".into()
                    },
                    keys(&["A"])
                ),
                // By Project name, not by scope key: `a` before `a-b`.
                (project("a"), keys(&["A"])),
                (project("a-b"), keys(&["A"])),
                (project("web"), keys(&["A", "B"])),
            ]
        );
    }

    /// A Project stored in two spellings, each with its own keys, is listed
    /// once with all of them; the Environment is matched exactly.
    #[test]
    fn a_project_stored_in_two_spellings_is_listed_once() {
        let row = |scope: &str, key: &str| (scope.to_string(), key.to_string());
        let listed = scopes_with_keys(
            "acme",
            vec![
                row("repo:acme/web-api", "B"),
                row("repo:acme/Web-API", "A"),
                row("env:acme/WEB-API/prod", "A"),
                row("env:acme/web-api/prod", "B"),
                row("env:acme/web-api/Prod", "C"),
            ],
        );
        let keys = |keys: &[&str]| keys.iter().map(|k| k.to_string()).collect::<Vec<_>>();
        let env = |project: &str, environment: &str| SecretScope::EnvironmentProject {
            org: "acme".into(),
            project: project.into(),
            environment: environment.into(),
        };
        assert_eq!(
            listed,
            vec![
                (
                    SecretScope::Repo {
                        org: "acme".into(),
                        repo: "Web-API".into()
                    },
                    keys(&["A", "B"])
                ),
                (env("WEB-API", "prod"), keys(&["A", "B"])),
                (env("web-api", "Prod"), keys(&["C"])),
            ]
        );
    }

    #[tokio::test]
    async fn resolve_falls_back_to_org_when_env_and_repo_missing() {
        let p = Fake::default().with(&SecretScope::Org { org: "acme".into() });
        let got = p.resolve(&env("prod"), "K").await.unwrap();
        assert_eq!(got.value, b"org:acme");
    }

    #[tokio::test]
    async fn resolve_not_found_when_no_scope_defines_key() {
        let p = Fake::default();
        assert!(matches!(
            p.resolve(&env("prod"), "K").await,
            Err(SecretError::NotFound)
        ));
    }
}
