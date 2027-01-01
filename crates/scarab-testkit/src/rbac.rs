//! The role store fake, and the roles a test starts from.

use std::collections::HashMap;
use std::sync::Mutex;

use async_trait::async_trait;
use scarab_identity::IdentityError;

/// [`InMemoryRbac`]'s rows, by [`rbac_key`].
type RoleRows = HashMap<
    (String, String, String),
    (
        Option<scarab_identity::Role>,
        scarab_identity::BindingOrigin,
    ),
>;

/// The highest role `subject` is bound to in `scope`, its Org's inherited.
fn given_role(
    rows: &RoleRows,
    subject: &str,
    scope: &scarab_identity::Scope,
) -> Option<scarab_identity::Role> {
    let at = |scope: &scarab_identity::Scope| {
        rows.get(&rbac_key(subject, scope))
            .and_then(|(role, _)| *role)
    };
    at(scope).max(at(&scarab_identity::Scope::Org(scope.org().to_string())))
}

/// Role bindings a test starts from, over any [`scarab_identity::RbacStore`]:
/// written with a configured owner's authority. The port has no write that
/// skips the rules, so an Org's only Owner is not lowered or revoked here
/// either.
#[async_trait]
pub trait SeedRoles {
    /// Seed `binding`: a role granted in Scarab, or one a forge import gave.
    async fn grant(
        &self,
        binding: &scarab_identity::Binding,
        origin: scarab_identity::BindingOrigin,
    ) -> Result<(), IdentityError>;
    /// Revoke `subject`'s role at `scope` in Scarab.
    async fn revoke(
        &self,
        subject: &str,
        scope: &scarab_identity::Scope,
    ) -> Result<(), IdentityError>;
}

#[async_trait]
impl<S: scarab_identity::RbacStore + ?Sized> SeedRoles for S {
    async fn grant(
        &self,
        binding: &scarab_identity::Binding,
        origin: scarab_identity::BindingOrigin,
    ) -> Result<(), IdentityError> {
        match origin {
            scarab_identity::BindingOrigin::Native => {
                seed_native(self, &binding.subject, &binding.scope, Some(binding.role)).await
            }
            scarab_identity::BindingOrigin::Import => {
                let seeds = [(binding.subject.clone(), binding.role)];
                self.import_seeds(&binding.scope, "seeded by a test", &seeds, false)
                    .await
                    .map(|_| ())
            }
        }
    }

    async fn revoke(
        &self,
        subject: &str,
        scope: &scarab_identity::Scope,
    ) -> Result<(), IdentityError> {
        seed_native(self, subject, scope, None).await
    }
}

async fn seed_native<S: scarab_identity::RbacStore + ?Sized>(
    store: &S,
    subject: &str,
    scope: &scarab_identity::Scope,
    to: Option<scarab_identity::Role>,
) -> Result<(), IdentityError> {
    let change = scarab_identity::RoleChange {
        subject: subject.to_string(),
        scope: scope.clone(),
        to,
        by: scarab_identity::RoleChanger {
            subject: "the test".to_string(),
            global: Some(scarab_identity::Role::Owner),
            ceiling: None,
            caller: "test".to_string(),
        },
        at: 0,
    };
    match store.change_role(&change).await? {
        scarab_identity::RoleChangeOutcome::Changed => Ok(()),
        refused => Err(IdentityError::Conflict(format!("{change:?}: {refused:?}"))),
    }
}

/// An in-memory [`scarab_identity::RbacStore`] with the same origin semantics
/// as the Postgres adapter: native rows are authoritative (imports never
/// clobber them), a native revoke is a tombstone imports cannot resurrect,
/// and `role_of` applies Org→Project inheritance.
#[derive(Default)]
pub struct InMemoryRbac {
    /// (subject, org, project folded to ASCII lower case) → (role, origin);
    /// project "" = org scope; role None = native tombstone. One row per
    /// Project name ignoring case, as Postgres keys it (migration 0129).
    rows: Mutex<RoleRows>,
    /// (subject, org, project) → the provider an import row was seeded via
    /// (ADR-0069 `imported_via`); absent = native, or pre-provenance.
    via: Mutex<HashMap<(String, String, String), String>>,
    /// The Project's name as the row's last write spelled it, by the same
    /// key: what a listing shows.
    names: Mutex<HashMap<(String, String, String), String>>,
    /// The roles on all orgs, by person.
    all_orgs: Mutex<std::collections::BTreeMap<String, scarab_identity::AllOrgsRole>>,
    /// The orgs on record, which those roles count in.
    known_orgs: Mutex<std::collections::BTreeSet<String>>,
    /// How many times a role was read.
    role_reads: std::sync::atomic::AtomicUsize,
}

impl InMemoryRbac {
    pub fn new() -> Self {
        Self::default()
    }

    /// Put `org` on record, as the Postgres adapter reads it from the orgs the
    /// server knows: a role on all orgs counts in it from now on. Not in a name
    /// that starts with `_`, which is no org of anybody's.
    pub fn know_org(&self, org: &str) {
        if !org.starts_with('_') {
            self.known_orgs.lock().unwrap().insert(org.to_string());
        }
    }

    /// How many times a role was read: what a page that asks for each row
    /// would grow.
    pub fn role_reads(&self) -> usize {
        self.role_reads.load(std::sync::atomic::Ordering::SeqCst)
    }

    fn count_role_read(&self) {
        self.role_reads
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    }

    /// The role `subject` holds on all orgs, where it counts: in the orgs on
    /// record.
    fn role_on_all_orgs(&self, subject: &str) -> Option<scarab_identity::Role> {
        self.all_orgs.lock().unwrap().get(subject).map(|g| g.role)
    }

    fn live_role(
        &self,
        rows: &RoleRows,
        subject: &str,
        scope: &scarab_identity::Scope,
    ) -> Option<scarab_identity::Role> {
        let known = self.known_orgs.lock().unwrap().contains(scope.org());
        given_role(rows, subject, scope).max(self.role_on_all_orgs(subject).filter(|_| known))
    }
}

fn rbac_key(subject: &str, scope: &scarab_identity::Scope) -> (String, String, String) {
    match scope {
        scarab_identity::Scope::Org(org) => (subject.to_string(), org.clone(), String::new()),
        scarab_identity::Scope::Project { org, name } => {
            (subject.to_string(), org.clone(), name.to_ascii_lowercase())
        }
    }
}

impl InMemoryRbac {
    /// Delete every `import` row for `subject` seeded through `via`, in
    /// every scope: what an unlink of `subject`'s account on `via` drops
    /// (`InMemoryIdentities::with_rbac`). Native rows are untouched.
    pub(crate) fn drop_imports(&self, subject: &str, via: &str) {
        let mut rows = self.rows.lock().unwrap();
        let mut vias = self.via.lock().unwrap();
        rows.retain(|key, (_, origin)| {
            let doomed = key.0 == subject
                && *origin == scarab_identity::BindingOrigin::Import
                && vias.get(key).map(String::as_str) == Some(via);
            if doomed {
                vias.remove(key);
            }
            !doomed
        });
    }

    /// Record `scope`'s Project spelling for the row `key`.
    fn spell(&self, key: &(String, String, String), scope: &scarab_identity::Scope) {
        if let scarab_identity::Scope::Project { name, .. } = scope {
            self.names.lock().unwrap().insert(key.clone(), name.clone());
        }
    }

    /// The Project name the row `key` shows.
    fn spelled(&self, key: &(String, String, String)) -> String {
        self.names
            .lock()
            .unwrap()
            .get(key)
            .cloned()
            .unwrap_or_else(|| key.2.clone())
    }
}

#[async_trait]
impl scarab_identity::RbacStore for InMemoryRbac {
    async fn change_role(
        &self,
        change: &scarab_identity::RoleChange,
    ) -> Result<scarab_identity::RoleChangeOutcome, IdentityError> {
        let key = rbac_key(&change.subject, &change.scope);
        // One lock from the read to the write, as Postgres holds its own.
        let mut rows = self.rows.lock().unwrap();
        let changers = scarab_identity::ChangersRoles {
            live: self.live_role(&rows, &change.by.subject, &change.scope),
            given: given_role(&rows, &change.by.subject, &change.scope),
        };
        let current = rows.get(&key).and_then(|(role, _)| *role);
        // Whether anyone can sign in as another Owner is the identity
        // store's to know: here each one counts.
        let another_owner = rows.iter().any(|((subject, org, project), (role, _))| {
            subject != &change.subject
                && org == change.scope.org()
                && project.is_empty()
                && *role == Some(scarab_identity::Role::Owner)
        });
        let outcome = change.decide(changers, current, another_owner);
        if outcome == scarab_identity::RoleChangeOutcome::Changed {
            rows.insert(
                key.clone(),
                (change.to, scarab_identity::BindingOrigin::Native),
            );
            self.spell(&key, &change.scope);
        }
        Ok(outcome)
    }

    async fn role_of(
        &self,
        subject: &str,
        scope: &scarab_identity::Scope,
    ) -> Result<Option<scarab_identity::Role>, IdentityError> {
        self.count_role_read();
        Ok(self.live_role(&self.rows.lock().unwrap(), subject, scope))
    }

    async fn given_role_of(
        &self,
        subject: &str,
        scope: &scarab_identity::Scope,
    ) -> Result<Option<scarab_identity::Role>, IdentityError> {
        Ok(given_role(&self.rows.lock().unwrap(), subject, scope))
    }

    async fn all_orgs_roles(&self) -> Result<Vec<scarab_identity::AllOrgsRole>, IdentityError> {
        Ok(self.all_orgs.lock().unwrap().values().cloned().collect())
    }

    async fn all_orgs_role_of(
        &self,
        subject: &str,
    ) -> Result<Option<scarab_identity::Role>, IdentityError> {
        Ok(self.role_on_all_orgs(subject))
    }

    async fn grant_all_orgs_role(
        &self,
        grant: &scarab_identity::AllOrgsRole,
    ) -> Result<bool, IdentityError> {
        if !scarab_identity::AllOrgsRole::may_be(grant.role) {
            return Err(IdentityError::Conflict(
                "no role to hold on all orgs".into(),
            ));
        }
        let mut all = self.all_orgs.lock().unwrap();
        if all
            .get(&grant.subject)
            .is_some_and(|g| g.role == grant.role)
        {
            return Ok(false);
        }
        all.insert(grant.subject.clone(), grant.clone());
        Ok(true)
    }

    async fn revoke_all_orgs_role(&self, subject: &str) -> Result<bool, IdentityError> {
        Ok(self.all_orgs.lock().unwrap().remove(subject).is_some())
    }

    async fn max_role(
        &self,
        subject: &str,
    ) -> Result<Option<scarab_identity::Role>, IdentityError> {
        Ok(self
            .rows
            .lock()
            .unwrap()
            .iter()
            .filter(|((s, _, _), _)| s == subject)
            .filter_map(|(_, (role, _))| *role)
            .chain(self.role_on_all_orgs(subject))
            .max())
    }

    async fn bindings(
        &self,
        org: &str,
    ) -> Result<Vec<(scarab_identity::Binding, scarab_identity::BindingOrigin)>, IdentityError>
    {
        let rows = self.rows.lock().unwrap();
        let mut out: Vec<(scarab_identity::Binding, scarab_identity::BindingOrigin)> = rows
            .iter()
            .filter(|((_, o, _), (role, _))| o == org && role.is_some())
            .map(|(key @ (subject, o, p), (role, origin))| {
                (
                    scarab_identity::Binding {
                        subject: subject.clone(),
                        scope: if p.is_empty() {
                            scarab_identity::Scope::Org(o.clone())
                        } else {
                            scarab_identity::Scope::Project {
                                org: o.clone(),
                                name: self.spelled(key),
                            }
                        },
                        role: role.unwrap(),
                    },
                    *origin,
                )
            })
            .collect();
        out.sort_by(|a, b| a.0.subject.cmp(&b.0.subject));
        Ok(out)
    }

    async fn orgs_of(&self, subject: &str) -> Result<Vec<String>, IdentityError> {
        self.count_role_read();
        let mut orgs: std::collections::BTreeSet<String> = self
            .rows
            .lock()
            .unwrap()
            .iter()
            .filter(|((s, _, _), (role, _))| s == subject && role.is_some())
            .map(|((_, org, _), _)| org.clone())
            .collect();
        if self.role_on_all_orgs(subject).is_some() {
            orgs.extend(self.known_orgs.lock().unwrap().iter().cloned());
        }
        Ok(orgs.into_iter().collect())
    }

    async fn bindings_of(
        &self,
        subject: &str,
    ) -> Result<Vec<scarab_identity::Binding>, IdentityError> {
        self.count_role_read();
        let rows = self.rows.lock().unwrap();
        let on_all_orgs = self.role_on_all_orgs(subject);
        let known = self.known_orgs.lock().unwrap();
        let everywhere = on_all_orgs.into_iter().flat_map(|role| {
            known.iter().map(move |org| scarab_identity::Binding {
                subject: subject.to_string(),
                scope: scarab_identity::Scope::Org(org.clone()),
                role,
            })
        });
        Ok(rows
            .iter()
            .filter_map(|(key @ (s, org, project), (role, _))| {
                let role = (*role)?;
                if s != subject {
                    return None;
                }
                Some(scarab_identity::Binding {
                    subject: s.clone(),
                    scope: if project.is_empty() {
                        scarab_identity::Scope::Org(org.clone())
                    } else {
                        scarab_identity::Scope::Project {
                            org: org.clone(),
                            name: self.spelled(key),
                        }
                    },
                    role,
                })
            })
            .chain(everywhere)
            .collect())
    }

    async fn import_seeds(
        &self,
        scope: &scarab_identity::Scope,
        via: &str,
        seeds: &[(String, scarab_identity::Role)],
        prune: bool,
    ) -> Result<u64, IdentityError> {
        let mut rows = self.rows.lock().unwrap();
        let mut vias = self.via.lock().unwrap();
        for (subject, role) in seeds {
            let key = rbac_key(subject, scope);
            if !matches!(
                rows.get(&key),
                Some((_, scarab_identity::BindingOrigin::Native))
            ) {
                rows.insert(
                    key.clone(),
                    (Some(*role), scarab_identity::BindingOrigin::Import),
                );
                self.spell(&key, scope);
                vias.insert(key, via.to_string());
            }
        }
        let mut pruned = 0;
        if prune {
            let (_, org, project) = rbac_key("", scope);
            let doomed: Vec<_> = rows
                .iter()
                .filter(|((s, o, p), (_, origin))| {
                    o == &org
                        && p == &project
                        && *origin == scarab_identity::BindingOrigin::Import
                        && vias
                            .get(&(s.clone(), o.clone(), p.clone()))
                            .is_none_or(|v| v == via)
                        && !seeds.iter().any(|(keep, _)| keep == s)
                })
                .map(|(k, _)| k.clone())
                .collect();
            for k in doomed {
                rows.remove(&k);
                vias.remove(&k);
                pruned += 1;
            }
        }
        Ok(pruned)
    }

    async fn drop_org_imports(
        &self,
        subject: &str,
        org: &str,
    ) -> Result<Vec<scarab_identity::Binding>, IdentityError> {
        let doomed: Vec<_> = {
            let rows = self.rows.lock().unwrap();
            rows.iter()
                .filter(|((s, o, _), (role, origin))| {
                    s == subject
                        && o == org
                        && role.is_some()
                        && *origin == scarab_identity::BindingOrigin::Import
                })
                .map(|(k, (role, _))| (k.clone(), role.expect("filtered")))
                .collect()
        };
        let mut out = Vec::new();
        for (key, role) in doomed {
            let scope = if key.2.is_empty() {
                scarab_identity::Scope::Org(key.1.clone())
            } else {
                scarab_identity::Scope::Project {
                    org: key.1.clone(),
                    name: self.spelled(&key),
                }
            };
            self.rows.lock().unwrap().remove(&key);
            self.via.lock().unwrap().remove(&key);
            out.push(scarab_identity::Binding {
                subject: subject.to_string(),
                scope,
                role,
            });
        }
        Ok(out)
    }
}
