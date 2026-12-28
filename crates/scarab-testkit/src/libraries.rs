//! [`InMemoryLibraries`]: the `LibraryStore` port (ADR-0076) without
//! Postgres. The parity suite in
//! `scarab-db-postgres/tests/db/contracts/libraries.rs` holds it to the Postgres
//! adapter's semantics.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use scarab_identity::ChangeRecord;
use scarab_pipeline::InstalledLibrary;
use scarab_policy::library::{
    pinned_at, repository_given_to, repository_match_key, trust_key, trust_match_key,
    untrust_record, InstallGives, LibraryIdentityChoice, LibraryInstallation, LibraryStore,
    LibraryStoreError, LibraryVersion, LibraryYank, NewInstallation, Replaces, RepositoryRead,
    StoredRepository, StoredVersion, TrustGrant, TrustedSource, VersionHolds,
};

use crate::step_up::{ChangeLog, InMemorySecurityEvents};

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
    fn is_installed(&self, org: &str, content_hash: &str) -> bool {
        self.installations
            .values()
            .any(|(_, i)| i.org == org && i.content_hash == content_hash)
    }

    fn put_version(&mut self, v: &LibraryVersion) -> LibraryVersion {
        let installed = self.is_installed(&v.org, &v.content_hash);
        let stored = self
            .versions
            .entry((v.org.clone(), v.content_hash.clone()))
            .or_insert_with(|| LibraryVersion {
                resolved_commit: v.commit(),
                ..v.clone()
            });
        // The first fetch's record stays; a fetch from the same file and
        // repository records its own ref and commit, and one of a version
        // with no id that is not installed its repository's id.
        if trust_key(&stored.source) == trust_key(&v.source)
            && (stored.repository_id == v.repository_id
                || (stored.repository_id.is_none() && !installed))
        {
            stored.repository_id = v.repository_id;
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

    fn stored_repositories(&self, org: &str, source: &str) -> Vec<StoredRepository> {
        let (repository, file) = (repository_match_key(source), trust_match_key(source));
        let same = |o: &str, s: &str| o == org && repository_match_key(s) == repository;
        let versions = self.versions.values().filter(|v| same(&v.org, &v.source));
        let grants = self.trusted.values().filter(|t| same(&t.org, &t.source));
        let choices = self.chosen.values().filter(|c| same(&c.org, &c.source));
        versions
            .map(|v| {
                let installed = self.is_installed(&v.org, &v.content_hash);
                StoredRepository {
                    repository_id: v.repository_id,
                    held: installed,
                    version: (trust_match_key(&v.source) == file).then_some(StoredVersion {
                        installed,
                        fetched_at: v.fetched_at,
                    }),
                }
            })
            .chain(
                grants
                    .map(|t| t.repository_id)
                    .chain(choices.map(|c| c.repository_id))
                    .map(|repository_id| StoredRepository {
                        repository_id,
                        held: true,
                        version: None,
                    }),
            )
            .collect()
    }

    fn adopt_repository(&mut self, org: &str, source: &str, repository: &RepositoryRead) -> u64 {
        if self
            .stored_repositories(org, source)
            .iter()
            .any(|r| r.repository_id.is_some_and(|id| id != repository.id))
        {
            return 0;
        }
        let key = repository_match_key(source);
        let mut adopted = 0;
        let mut adopt = |o: &str, s: &str, id: &mut Option<u64>, written_at: i64| {
            if o == org
                && repository_match_key(s) == key
                && id.is_none()
                && repository.existed_at(written_at)
            {
                *id = Some(repository.id);
                adopted += 1;
            }
        };
        for v in self.versions.values_mut() {
            adopt(&v.org, &v.source, &mut v.repository_id, v.fetched_at);
        }
        for t in self.trusted.values_mut() {
            adopt(&t.org, &t.source, &mut t.repository_id, t.trusted_at);
        }
        for c in self.chosen.values_mut() {
            adopt(&c.org, &c.source, &mut c.repository_id, c.chosen_at);
        }
        adopted
    }

    fn held_by_version(&self, v: &LibraryVersion) -> VersionHolds {
        let key = trust_match_key(&v.source);
        VersionHolds {
            source: v.source.clone(),
            repository_id: v.repository_id,
            grants: self
                .trusted
                .iter()
                .filter(|((o, s, _), t)| {
                    *o == v.org && *s == key && t.repository_id == v.repository_id
                })
                .map(|((_, _, g), _)| *g)
                .collect(),
            cloud_identities: self
                .identity_choices(&v.org, &v.source)
                .into_iter()
                .filter(|(_, c)| c.repository_id == v.repository_id)
                .map(|(request, c)| (request, c.identity))
                .collect(),
        }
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
        let held = self.held_by_version(v);
        if &held.grants != carry_grants {
            return Err(LibraryStoreError::CarriedGrants(held.grants));
        }
        let source = trust_key(&v.source).to_string();
        let repository_id = v.repository_id;
        gives.check_shown(&held.cloud_identities)?;
        let installed = self.install(new, replaces)?;
        for &grant in &gives.allow {
            self.write_trust(&TrustedSource {
                org: new.org.clone(),
                source: source.clone(),
                grant,
                trusted_by: new.installed_by.clone(),
                trusted_at: new.installed_at,
                step_up_ref: new.step_up_ref.clone(),
                repository_id,
            });
        }
        for (request, identity) in &gives.cloud_identities {
            match identity {
                Some(identity) => {
                    self.write_choice(&LibraryIdentityChoice {
                        org: new.org.clone(),
                        source: source.clone(),
                        request: request.clone(),
                        identity: identity.clone(),
                        chosen_by: new.installed_by.clone(),
                        chosen_at: new.installed_at,
                        step_up_ref: new.step_up_ref.clone(),
                        repository_id,
                    });
                }
                None if held.cloud_identities.contains_key(request) => {
                    self.clear_identity(&new.org, &source, request);
                }
                None => {}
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

    fn given_to(
        &self,
        org: &str,
        source: &str,
        asked: Option<u64>,
    ) -> Result<Option<u64>, LibraryStoreError> {
        repository_given_to(source, &self.stored_repositories(org, source), asked)
    }

    fn write_choice(&mut self, c: &LibraryIdentityChoice) -> LibraryIdentityChoice {
        let key = (c.org.clone(), trust_match_key(&c.source), c.request.clone());
        let held = self.chosen.entry(key).or_insert_with(|| c.clone());
        if held.identity != c.identity || held.repository_id != c.repository_id {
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
                        cloud_identities: self.held_by_version(v).cloud_identities,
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

    fn write_trust(&mut self, t: &TrustedSource) -> TrustedSource {
        let held = self
            .trusted
            .entry((t.org.clone(), trust_match_key(&t.source), t.grant))
            .or_insert_with(|| t.clone());
        if held.repository_id != t.repository_id {
            *held = t.clone();
        }
        held.clone()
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
    changes: ChangeLog,
}

impl InMemoryLibraries {
    pub fn new() -> Self {
        Self::default()
    }

    /// Write the events of removes, yanks and untrusts to `log`.
    pub fn record_changes_in(&self, log: Arc<InMemorySecurityEvents>) {
        self.changes.wire(log);
    }

    fn write(&self, record: Option<&ChangeRecord>) -> Result<(), LibraryStoreError> {
        self.changes
            .write(record)
            .map_err(|e| LibraryStoreError::Store(e.to_string()))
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

    async fn adopt_repository(
        &self,
        org: &str,
        source: &str,
        repository: &RepositoryRead,
    ) -> Result<u64, LibraryStoreError> {
        Ok(self.state().adopt_repository(org, source, repository))
    }

    async fn stored_repositories(
        &self,
        org: &str,
        source: &str,
    ) -> Result<Vec<StoredRepository>, LibraryStoreError> {
        Ok(self.state().stored_repositories(org, source))
    }

    async fn held_by_versions(
        &self,
        org: &str,
        content_hashes: &BTreeSet<String>,
    ) -> Result<BTreeMap<String, VersionHolds>, LibraryStoreError> {
        let state = self.state();
        Ok(content_hashes
            .iter()
            .filter_map(|h| {
                state
                    .version(org, h)
                    .map(|v| (h.clone(), state.held_by_version(&v)))
            })
            .collect())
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
        let mut state = self.state();
        let repository_id = state.given_to(&choice.org, &choice.source, choice.repository_id)?;
        Ok(state.write_choice(&LibraryIdentityChoice {
            repository_id,
            ..choice.clone()
        }))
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
        record: Option<&ChangeRecord>,
    ) -> Result<Option<LibraryInstallation>, LibraryStoreError> {
        let mut state = self.state();
        let removed = state.remove(org, id);
        if let Some(i) = &removed {
            let record = record.map(|r| r.noting("library", i.name.as_str().into()));
            self.write(record.as_ref())?;
        }
        Ok(removed)
    }

    async fn prune_never_installed(
        &self,
        org: &str,
        keep: usize,
        except: &str,
    ) -> Result<u64, LibraryStoreError> {
        Ok(self.state().prune_never_installed(org, keep, except))
    }

    async fn yank(
        &self,
        yank: &LibraryYank,
        record: Option<&ChangeRecord>,
    ) -> Result<LibraryYank, LibraryStoreError> {
        let mut state = self.state();
        let first = state
            .yanked(&yank.org, std::slice::from_ref(&yank.content_hash))
            .is_empty();
        let yanked = state.yank(yank)?;
        if first {
            self.write(record)?;
        }
        Ok(yanked)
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
        let mut state = self.state();
        let repository_id = state.given_to(&t.org, &t.source, t.repository_id)?;
        Ok(state.write_trust(&TrustedSource {
            repository_id,
            ..t.clone()
        }))
    }

    async fn untrust_source(
        &self,
        org: &str,
        source: &str,
        grants: &[TrustGrant],
        record: Option<&ChangeRecord>,
    ) -> Result<Vec<TrustedSource>, LibraryStoreError> {
        let mut state = self.state();
        let removed: Vec<TrustedSource> = grants
            .iter()
            .filter_map(|g| state.untrust_source(org, source, *g))
            .collect();
        if !removed.is_empty() {
            let record = record.map(|r| untrust_record(r, &removed));
            self.write(record.as_ref())?;
        }
        Ok(removed)
    }
}
