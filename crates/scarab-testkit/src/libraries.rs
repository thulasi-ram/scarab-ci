//! [`InMemoryLibraries`]: the `LibraryStore` port (ADR-0076) without
//! Postgres. The parity suite in
//! `scarab-db-postgres/tests/db/contracts/libraries.rs` holds it to the Postgres
//! adapter's semantics.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Mutex;

use async_trait::async_trait;
use scarab_pipeline::InstalledLibrary;
use scarab_policy::library::{
    pinned_at, trust_key, trust_match_key, InstallGives, LibraryIdentityChoice,
    LibraryInstallation, LibraryStore, LibraryStoreError, LibraryVersion, LibraryYank,
    NewInstallation, Replaces, TrustGrant, TrustedSource,
};

#[derive(Default)]
struct State {
    /// (org, hash) → version.
    versions: BTreeMap<(String, String), LibraryVersion>,
    /// (org, name) → the installation's id and the installation, without the
    /// version's fields.
    installations: BTreeMap<(String, String), (String, NewInstallation)>,
    /// How many ids were minted: the next id is this, in 10 hex. Postgres
    /// mints random ids; a fake needs only distinct ones.
    minted: u64,
    /// (org, hash) → yank.
    yanks: BTreeMap<(String, String), LibraryYank>,
    /// (org, hash) of every version installed at least once.
    installed_once: BTreeSet<(String, String)>,
    /// (org, source match key, grant) → trust: one trust per key, as
    /// Postgres holds it (`trust_match_key`).
    trusted: BTreeMap<(String, String, TrustGrant), TrustedSource>,
    /// (org, source match key, entry) → the identity chosen for it.
    chosen: BTreeMap<(String, String, String), LibraryIdentityChoice>,
}

/// Every read and write of the store, on the state its lock guards: the
/// versions, installations, yanks and trust stay consistent because only
/// these methods touch them.
impl State {
    fn put_version(&mut self, v: &LibraryVersion) -> LibraryVersion {
        let stored = self
            .versions
            .entry((v.org.clone(), v.content_hash.clone()))
            .or_insert_with(|| LibraryVersion {
                resolved_commit: v.commit(),
                ..v.clone()
            });
        // The first fetch's record stays; a fetch from the same file
        // records its own ref and commit.
        if trust_key(&stored.source) == trust_key(&v.source) {
            stored.requested_ref = v.requested_ref.clone();
            stored.resolved_commit = v.commit();
        }
        stored.clone()
    }

    fn version(&self, org: &str, content_hash: &str) -> Option<LibraryVersion> {
        self.versions
            .get(&(org.to_string(), content_hash.to_string()))
            .cloned()
    }

    /// An install with `replaces` checked; the store's lock held.
    fn install(
        &mut self,
        new: &NewInstallation,
        replaces: &Replaces,
    ) -> Result<LibraryInstallation, LibraryStoreError> {
        if !self
            .versions
            .contains_key(&(new.org.clone(), new.content_hash.clone()))
        {
            return Err(LibraryStoreError::UnknownVersion(new.content_hash.clone()));
        }
        let key = (new.org.clone(), new.name.clone());
        let current = self
            .installations
            .get(&key)
            .map(|(_, i)| i.content_hash.clone());
        let ok = match replaces {
            Replaces::Nothing => current.is_none(),
            Replaces::Version(h) => current.as_deref() == Some(h.as_str()),
        };
        if !ok {
            return Err(LibraryStoreError::Conflict);
        }
        // An upgrade keeps the installation's id; a first install mints one.
        let id = match self.installations.get(&key) {
            Some((id, _)) => id.clone(),
            None => {
                self.minted += 1;
                format!("{:010x}", self.minted)
            }
        };
        let row = (id, new.clone());
        self.installations.insert(key, row.clone());
        self.installed_once
            .insert((new.org.clone(), new.content_hash.clone()));
        Ok(self.full(&row))
    }

    /// The trust read and the install under one lock, as Postgres holds
    /// one transaction.
    fn install_giving(
        &mut self,
        new: &NewInstallation,
        replaces: &Replaces,
        carry_grants: &BTreeSet<TrustGrant>,
        gives: &InstallGives,
    ) -> Result<LibraryInstallation, LibraryStoreError> {
        let Some(v) = self
            .versions
            .get(&(new.org.clone(), new.content_hash.clone()))
        else {
            return Err(LibraryStoreError::UnknownVersion(new.content_hash.clone()));
        };
        let key = trust_match_key(&v.source);
        let held: BTreeSet<TrustGrant> = self
            .trusted
            .keys()
            .filter(|(o, s, _)| *o == new.org && *s == key)
            .map(|(_, _, g)| *g)
            .collect();
        if &held != carry_grants {
            return Err(LibraryStoreError::CarriedGrants(held));
        }
        let source = trust_key(&v.source).to_string();
        gives.check_shown(&self.identity_choices(&new.org, &source))?;
        let installed = self.install(new, replaces)?;
        for &grant in &gives.allow {
            self.trust_source(&TrustedSource {
                org: new.org.clone(),
                source: source.clone(),
                grant,
                trusted_by: new.installed_by.clone(),
                trusted_at: new.installed_at,
                step_up_ref: new.step_up_ref.clone(),
            });
        }
        for (request, identity) in &gives.cloud_identities {
            match identity {
                Some(identity) => {
                    self.choose_identity(&LibraryIdentityChoice {
                        org: new.org.clone(),
                        source: source.clone(),
                        request: request.clone(),
                        identity: identity.clone(),
                        chosen_by: new.installed_by.clone(),
                        chosen_at: new.installed_at,
                        step_up_ref: new.step_up_ref.clone(),
                    });
                }
                None => {
                    self.clear_identity(&new.org, &source, request);
                }
            }
        }
        Ok(installed)
    }

    fn identity_choices(&self, org: &str, source: &str) -> BTreeMap<String, LibraryIdentityChoice> {
        let key = trust_match_key(source);
        self.chosen
            .iter()
            .filter(|((o, s, _), _)| o == org && *s == key)
            .map(|((_, _, request), c)| (request.clone(), c.clone()))
            .collect()
    }

    fn choose_identity(&mut self, c: &LibraryIdentityChoice) -> LibraryIdentityChoice {
        let key = (c.org.clone(), trust_match_key(&c.source), c.request.clone());
        let held = self.chosen.entry(key).or_insert_with(|| c.clone());
        if held.identity != c.identity {
            *held = c.clone();
        }
        held.clone()
    }

    fn clear_identity(
        &mut self,
        org: &str,
        source: &str,
        request: &str,
    ) -> Option<LibraryIdentityChoice> {
        self.chosen.remove(&(
            org.to_string(),
            trust_match_key(source),
            request.to_string(),
        ))
    }

    fn full(&self, (id, i): &(String, NewInstallation)) -> LibraryInstallation {
        let v = &self.versions[&(i.org.clone(), i.content_hash.clone())];
        LibraryInstallation {
            id: id.clone(),
            org: i.org.clone(),
            name: i.name.clone(),
            content_hash: i.content_hash.clone(),
            // The version's file at the installation's own commit.
            source: pinned_at(&v.source, &i.resolved_commit),
            installed_by: i.installed_by.clone(),
            installed_at: i.installed_at,
            step_up_ref: i.step_up_ref.clone(),
            requested_ref: i.requested_ref.clone(),
            resolved_commit: i.resolved_commit.clone(),
        }
    }

    fn installation(&self, org: &str, name: &str) -> Option<LibraryInstallation> {
        self.installations
            .get(&(org.to_string(), name.to_string()))
            .map(|i| self.full(i))
    }

    fn installations(&self, org: &str) -> Vec<LibraryInstallation> {
        self.installations
            .iter()
            .filter(|((o, _), _)| o == org)
            .map(|(_, i)| self.full(i))
            .collect()
    }

    fn installed_for_compile(&self, org: &str) -> BTreeMap<String, InstalledLibrary> {
        self.installations
            .iter()
            .filter(|((o, _), _)| o == org)
            .map(|((_, n), (_, i))| {
                let v = &self.versions[&(i.org.clone(), i.content_hash.clone())];
                (
                    n.clone(),
                    InstalledLibrary {
                        content: v.content.clone(),
                        source: pinned_at(&v.source, &i.resolved_commit),
                        cloud_identities: self
                            .identity_choices(org, &v.source)
                            .into_iter()
                            .map(|(request, c)| (request, c.identity))
                            .collect(),
                    },
                )
            })
            .collect()
    }

    fn remove(&mut self, org: &str, id: &str) -> Option<LibraryInstallation> {
        let key = self
            .installations
            .iter()
            .find(|((o, _), (i, _))| o == org && i == id)
            .map(|(k, _)| k.clone());
        let removed = key.and_then(|k| self.installations.remove(&k));
        removed.map(|i| self.full(&i))
    }

    fn prune_never_installed(&mut self, org: &str, keep: usize, except: &str) -> u64 {
        let mut candidates: Vec<(i64, String)> = self
            .versions
            .iter()
            .filter(|((o, h), _)| {
                let key = (o.clone(), h.clone());
                o == org
                    && h != except
                    && !self.installed_once.contains(&key)
                    && !self.yanks.contains_key(&key)
            })
            .map(|((_, h), v)| (v.fetched_at, h.clone()))
            .collect();
        // Newest first; the same order as the Postgres adapter.
        candidates.sort_by(|a, b| b.cmp(a));
        let doomed: Vec<String> = candidates.into_iter().skip(keep).map(|(_, h)| h).collect();
        for h in &doomed {
            self.versions.remove(&(org.to_string(), h.clone()));
        }
        doomed.len() as u64
    }

    fn yank(&mut self, yank: &LibraryYank) -> Result<LibraryYank, LibraryStoreError> {
        let key = (yank.org.clone(), yank.content_hash.clone());
        if !self.versions.contains_key(&key) {
            return Err(LibraryStoreError::UnknownVersion(yank.content_hash.clone()));
        }
        Ok(self
            .yanks
            .entry(key)
            .or_insert_with(|| yank.clone())
            .clone())
    }

    fn unyank(&mut self, org: &str, content_hash: &str) -> Option<LibraryYank> {
        self.yanks
            .remove(&(org.to_string(), content_hash.to_string()))
    }

    fn yanks(&self, org: &str) -> Vec<LibraryYank> {
        let mut out: Vec<LibraryYank> = self
            .yanks
            .values()
            .filter(|y| y.org == org)
            .cloned()
            .collect();
        out.sort_by(|a, b| {
            b.yanked_at
                .cmp(&a.yanked_at)
                .then_with(|| a.content_hash.cmp(&b.content_hash))
        });
        out
    }

    fn yanked(&self, org: &str, content_hashes: &[String]) -> Vec<LibraryYank> {
        self.yanks
            .values()
            .filter(|y| y.org == org && content_hashes.contains(&y.content_hash))
            .cloned()
            .collect()
    }

    fn trusted_sources(&self, org: &str) -> Vec<TrustedSource> {
        self.trusted
            .iter()
            .filter(|((o, _, _), _)| o == org)
            .map(|(_, t)| t.clone())
            .collect()
    }

    fn trust_source(&mut self, t: &TrustedSource) -> TrustedSource {
        self.trusted
            .entry((t.org.clone(), trust_match_key(&t.source), t.grant))
            .or_insert_with(|| t.clone())
            .clone()
    }

    fn untrust_source(
        &mut self,
        org: &str,
        source: &str,
        grant: TrustGrant,
    ) -> Option<TrustedSource> {
        self.trusted
            .remove(&(org.to_string(), trust_match_key(source), grant))
    }
}

#[derive(Default)]
pub struct InMemoryLibraries {
    state: Mutex<State>,
}

impl InMemoryLibraries {
    pub fn new() -> Self {
        Self::default()
    }

    fn state(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap()
    }
}

#[async_trait]
impl LibraryStore for InMemoryLibraries {
    async fn put_version(&self, v: &LibraryVersion) -> Result<LibraryVersion, LibraryStoreError> {
        Ok(self.state().put_version(v))
    }

    async fn version(
        &self,
        org: &str,
        content_hash: &str,
    ) -> Result<Option<LibraryVersion>, LibraryStoreError> {
        Ok(self.state().version(org, content_hash))
    }

    async fn install(
        &self,
        new: &NewInstallation,
        replaces: &Replaces,
    ) -> Result<LibraryInstallation, LibraryStoreError> {
        self.state().install(new, replaces)
    }

    async fn install_giving(
        &self,
        new: &NewInstallation,
        replaces: &Replaces,
        carry_grants: &BTreeSet<TrustGrant>,
        gives: &InstallGives,
    ) -> Result<LibraryInstallation, LibraryStoreError> {
        self.state()
            .install_giving(new, replaces, carry_grants, gives)
    }

    async fn identity_choices(
        &self,
        org: &str,
        source: &str,
    ) -> Result<BTreeMap<String, LibraryIdentityChoice>, LibraryStoreError> {
        Ok(self.state().identity_choices(org, source))
    }

    async fn choose_identity(
        &self,
        choice: &LibraryIdentityChoice,
    ) -> Result<LibraryIdentityChoice, LibraryStoreError> {
        Ok(self.state().choose_identity(choice))
    }

    async fn clear_identity(
        &self,
        org: &str,
        source: &str,
        request: &str,
    ) -> Result<Option<LibraryIdentityChoice>, LibraryStoreError> {
        Ok(self.state().clear_identity(org, source, request))
    }

    async fn installation(
        &self,
        org: &str,
        name: &str,
    ) -> Result<Option<LibraryInstallation>, LibraryStoreError> {
        Ok(self.state().installation(org, name))
    }

    async fn installations(
        &self,
        org: &str,
    ) -> Result<Vec<LibraryInstallation>, LibraryStoreError> {
        Ok(self.state().installations(org))
    }

    async fn installed_for_compile(
        &self,
        org: &str,
    ) -> Result<BTreeMap<String, InstalledLibrary>, LibraryStoreError> {
        Ok(self.state().installed_for_compile(org))
    }

    async fn remove(
        &self,
        org: &str,
        id: &str,
    ) -> Result<Option<LibraryInstallation>, LibraryStoreError> {
        Ok(self.state().remove(org, id))
    }

    async fn prune_never_installed(
        &self,
        org: &str,
        keep: usize,
        except: &str,
    ) -> Result<u64, LibraryStoreError> {
        Ok(self.state().prune_never_installed(org, keep, except))
    }

    async fn yank(&self, yank: &LibraryYank) -> Result<LibraryYank, LibraryStoreError> {
        self.state().yank(yank)
    }

    async fn unyank(
        &self,
        org: &str,
        content_hash: &str,
    ) -> Result<Option<LibraryYank>, LibraryStoreError> {
        Ok(self.state().unyank(org, content_hash))
    }

    async fn yanks(&self, org: &str) -> Result<Vec<LibraryYank>, LibraryStoreError> {
        Ok(self.state().yanks(org))
    }

    async fn yanked(
        &self,
        org: &str,
        content_hashes: &[String],
    ) -> Result<Vec<LibraryYank>, LibraryStoreError> {
        Ok(self.state().yanked(org, content_hashes))
    }

    async fn trusted_sources(&self, org: &str) -> Result<Vec<TrustedSource>, LibraryStoreError> {
        Ok(self.state().trusted_sources(org))
    }

    async fn trust_source(&self, t: &TrustedSource) -> Result<TrustedSource, LibraryStoreError> {
        Ok(self.state().trust_source(t))
    }

    async fn untrust_source(
        &self,
        org: &str,
        source: &str,
        grant: TrustGrant,
    ) -> Result<Option<TrustedSource>, LibraryStoreError> {
        Ok(self.state().untrust_source(org, source, grant))
    }
}
