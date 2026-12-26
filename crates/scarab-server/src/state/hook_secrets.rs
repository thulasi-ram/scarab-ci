//! The webhook secrets this replica read, per endpoint that verifies with
//! one (review RT-L4, red team G2 M1 and B5): each Forgejo connection's
//! ([`HookSecretCache`]) and each registered GitHub App's
//! ([`AppHookSecretCache`]). A post to a webhook endpoint is unauthenticated
//! until its signature is checked, and each one would otherwise read the
//! store and decrypt a secret, so a client could make the server do that in
//! a loop. Both are per-replica server state, as the delivery turns are.
//! Where the secrets are stored, and how they are made, is
//! [`crate::base::forge`].

use std::borrow::Borrow;
use std::collections::HashMap;
use std::hash::Hash;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use scarab_secrets::{SecretError, SecretProvider};
use tokio::time::Instant;

use crate::base::forge::github_apps::AppSecrets;

/// A map whose entries answer for `ttl` after they were put, holding at
/// most `cap` of them: a new key past the cap drops the oldest entry, never
/// the whole map.
struct TtlMap<K, V> {
    entries: Arc<Mutex<HashMap<K, (V, Instant)>>>,
    ttl: Duration,
    cap: usize,
}

impl<K, V> Clone for TtlMap<K, V> {
    fn clone(&self) -> Self {
        Self {
            entries: self.entries.clone(),
            ttl: self.ttl,
            cap: self.cap,
        }
    }
}

impl<K: Eq + Hash + Clone, V: Clone> TtlMap<K, V> {
    fn new(ttl: Duration, cap: usize) -> Self {
        Self {
            entries: Default::default(),
            ttl,
            cap,
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<K, (V, Instant)>> {
        self.entries.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// `key`'s value and when it was put, while younger than the TTL.
    fn get<Q>(&self, key: &Q) -> Option<(V, Instant)>
    where
        K: Borrow<Q>,
        Q: Eq + Hash + ?Sized,
    {
        self.lock()
            .get(key)
            .filter(|(_, at)| at.elapsed() < self.ttl)
            .cloned()
    }

    /// Whether `key` has an entry, of any age.
    fn contains(&self, key: &K) -> bool {
        self.lock().contains_key(key)
    }

    fn put(&self, key: K, value: V) {
        let mut entries = self.lock();
        if entries.len() >= self.cap && !entries.contains_key(&key) {
            let oldest = entries
                .iter()
                .min_by_key(|(_, (_, at))| *at)
                .map(|(k, _)| k.clone());
            if let Some(oldest) = oldest {
                entries.remove(&oldest);
            }
        }
        entries.insert(key, (value, Instant::now()));
    }

    fn remove<Q>(&self, key: &Q)
    where
        K: Borrow<Q>,
        Q: Eq + Hash + ?Sized,
    {
        self.lock().remove(key);
    }
}

/// How long a connection's webhook secret, once read, answers its
/// endpoint without a read of the store.
const HOOK_SECRET_TTL: Duration = Duration::from_secs(60);

/// Connections whose secret the cache holds at most.
const HOOK_SECRET_CAP: usize = 1024;

/// The webhook secrets of Forgejo connections this replica read in the
/// last [`HOOK_SECRET_TTL`], for `/webhooks/forgejo/{id}`. Only a secret
/// found for a Forgejo connection is kept, so the entries are bounded by
/// the connections there are (and by [`HOOK_SECRET_CAP`]). A connection's
/// delete drops its entry on this replica; on another, a deleted
/// connection's secret is used for at most the TTL, and its deliveries
/// then reach no repository.
#[derive(Clone)]
pub(crate) struct HookSecretCache(TtlMap<String, String>);

impl Default for HookSecretCache {
    fn default() -> Self {
        Self(TtlMap::new(HOOK_SECRET_TTL, HOOK_SECRET_CAP))
    }
}

impl HookSecretCache {
    /// `connection_id`'s secret, when read less than the TTL ago.
    pub(crate) fn get(&self, connection_id: &str) -> Option<String> {
        self.0.get(connection_id).map(|(secret, _)| secret)
    }

    pub(crate) fn put(&self, connection_id: &str, secret: &str) {
        self.0.put(connection_id.to_string(), secret.to_string());
    }

    pub(crate) fn forget(&self, connection_id: &str) {
        self.0.remove(connection_id);
    }
}

/// How long a replica answers a registered App's deliveries with the
/// secrets it read, without reading them again.
const CACHE_TTL: Duration = Duration::from_secs(60);

/// How old a read must be before a delivery that does not verify against it
/// reads the App's secrets again: a flood of bad signatures reads each App
/// at most once in this time, and a rotation, or a registration, on another
/// replica is seen within it.
pub(crate) const REREAD_AFTER: Duration = Duration::from_secs(2);

/// How long an App id found unregistered is answered from memory, when no
/// signed delivery asks for it to be read again.
const UNKNOWN_TTL: Duration = Duration::from_secs(30);

/// Registered Apps whose secrets the cache holds at most.
const CACHE_CAP: usize = 256;

/// App ids found unregistered the cache holds at most, apart from the
/// registered ones: posts naming made-up ids push out only each other.
const UNKNOWN_CAP: usize = 1024;

/// Reads of the store, at once, for App ids that are neither cached as
/// registered nor in the list of ids with secrets. A post that finds none
/// free is answered as for an unknown App, without a read.
const UNKNOWN_READS: usize = 4;

/// How long the list of App ids with secrets answers whether an id may be
/// registered, before a post naming an id not in it lists them again.
const LISTED_TTL: Duration = Duration::from_secs(30);

/// The secrets a delivery that names a registered App is verified with,
/// and the Org the App serves.
#[derive(Clone)]
pub(crate) struct AppHookSecrets {
    org: String,
    current: Option<Vec<u8>>,
    previous: Option<Vec<u8>>,
    /// Until when (unix ms) `previous` verifies.
    previous_until: Option<i64>,
}

impl AppHookSecrets {
    /// App `app`'s webhook secrets, as stored now.
    pub(crate) async fn read(
        secrets: &dyn SecretProvider,
        app: &scarab_forge::RegisteredGithubApp,
    ) -> Result<Self, SecretError> {
        let (current, previous) = AppSecrets::of(secrets, app.app_id).hooks().await?;
        Ok(Self {
            org: app.org.clone(),
            current,
            previous,
            previous_until: app.previous_hook_secret_until,
        })
    }

    /// Whether `body` is signed (`signature`) with the App's secret, or with
    /// its previous one while that still verifies at `now` (unix ms).
    fn verify(&self, body: &[u8], signature: Option<&str>, now: i64) -> bool {
        let signed = |secret: &Option<Vec<u8>>| {
            secret
                .as_deref()
                .is_some_and(|s| scarab_forge_github::verify_signature(s, body, signature).is_ok())
        };
        signed(&self.current)
            || (self.previous_until.is_some_and(|u| u > now) && signed(&self.previous))
    }

    fn verdict(&self, body: &[u8], signature: Option<&str>, now: i64) -> Verdict {
        if self.verify(body, signature, now) {
            Verdict::Verified {
                org: self.org.clone(),
            }
        } else {
            Verdict::BadSignature
        }
    }
}

/// The verdict on a delivery that names a registered App id.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Verdict {
    /// Signed with the App's secret (or its previous one, while it
    /// verifies); the App serves `org`.
    Verified { org: String },
    /// Not signed with any secret of the App.
    BadSignature,
    /// No App of that id is registered, or this replica is reading too many
    /// ids it has not seen registered to read this one now.
    Unregistered,
}

/// The App ids the store held secrets of when last listed, and when.
struct ListedApps {
    ids: std::collections::BTreeSet<u64>,
    at: Instant,
}

/// The webhook secrets of registered Apps, and the App ids found
/// unregistered, as this replica read them. The two are kept apart, so
/// posts naming made-up ids never push a registered App out.
///
/// A delivery that does not verify against what is cached, or names an id
/// found unregistered, reads the App again only when that read is older
/// than [`REREAD_AFTER`], and one read runs per App at a time: the posts
/// that wait for it are answered from what it read. So a rotation or a
/// registration on another replica is seen within [`REREAD_AFTER`], and a
/// flood of bad signatures reads each App at most once in that time.
///
/// Ids not cached as registered and not among the ids the store holds
/// secrets of (listed at most once per [`LISTED_TTL`]) are read at most
/// [`UNKNOWN_READS`] at a time, so posts naming made-up ids cannot keep the
/// store busy; a registered App's id is in that list, and its first
/// delivery after a restart does not wait for them (round-2 N4).
#[derive(Clone)]
pub(crate) struct AppHookSecretCache {
    registered: TtlMap<u64, AppHookSecrets>,
    unregistered: TtlMap<u64, ()>,
    reads: Arc<Mutex<HashMap<u64, Arc<tokio::sync::Mutex<()>>>>>,
    unknown_reads: Arc<tokio::sync::Semaphore>,
    listed: Arc<tokio::sync::Mutex<Option<ListedApps>>>,
    reread_after: Duration,
}

impl Default for AppHookSecretCache {
    fn default() -> Self {
        Self::new(REREAD_AFTER)
    }
}

impl AppHookSecretCache {
    pub(crate) fn new(reread_after: Duration) -> Self {
        Self {
            registered: TtlMap::new(CACHE_TTL, CACHE_CAP),
            unregistered: TtlMap::new(UNKNOWN_TTL, UNKNOWN_CAP),
            reads: Default::default(),
            unknown_reads: Arc::new(tokio::sync::Semaphore::new(UNKNOWN_READS)),
            listed: Default::default(),
            reread_after,
        }
    }

    /// Forget App `app_id`: rotated or removed on this replica.
    pub(crate) fn forget(&self, app_id: u64) {
        self.registered.remove(&app_id);
        self.unregistered.remove(&app_id);
    }

    /// App `app_id` was registered on this replica: forgotten, and listed
    /// at once, so its deliveries here never wait for the reads of unknown
    /// ids.
    pub(crate) async fn registered_here(&self, app_id: u64) {
        self.forget(app_id);
        if let Some(listed) = self.listed.lock().await.as_mut() {
            listed.ids.insert(app_id);
        }
    }

    /// Whether App `app_id` is among the ids the store holds secrets of,
    /// listed with `list` when the last list is older than [`LISTED_TTL`];
    /// one list runs at a time.
    async fn listed<L, LFut, E>(&self, app_id: u64, list: L) -> Result<bool, E>
    where
        L: FnOnce() -> LFut,
        LFut: std::future::Future<Output = Result<std::collections::BTreeSet<u64>, E>>,
    {
        let mut listed = self.listed.lock().await;
        if let Some(last) = listed.as_ref().filter(|l| l.at.elapsed() < LISTED_TTL) {
            return Ok(last.ids.contains(&app_id));
        }
        let ids = list().await?;
        let known = ids.contains(&app_id);
        *listed = Some(ListedApps {
            ids,
            at: Instant::now(),
        });
        Ok(known)
    }

    /// The lock one read of App `app_id` holds. Past the cap the idle locks
    /// are dropped, never one a post holds or waits on.
    fn read_lock(&self, app_id: u64) -> Arc<tokio::sync::Mutex<()>> {
        let mut reads = self.reads.lock().unwrap_or_else(|e| e.into_inner());
        if reads.len() >= CACHE_CAP + UNKNOWN_CAP && !reads.contains_key(&app_id) {
            reads.retain(|_, lock| Arc::strong_count(lock) > 1);
        }
        reads.entry(app_id).or_default().clone()
    }

    /// The verdict on `body` signed `signature`, naming App `app_id`, at
    /// `now` (unix ms). The caller has checked the signature's shape. `load`
    /// reads the App's secrets from the stores (`None`: not registered); it
    /// runs only when the cache cannot answer. `list` lists the App ids the
    /// store holds secrets of ([`LISTED_TTL`]).
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn verify<L, LFut, F, Fut, E>(
        &self,
        app_id: u64,
        body: &[u8],
        signature: Option<&str>,
        now: i64,
        list: L,
        load: F,
    ) -> Result<Verdict, E>
    where
        L: FnOnce() -> LFut,
        LFut: std::future::Future<Output = Result<std::collections::BTreeSet<u64>, E>>,
        F: FnOnce() -> Fut,
        Fut: std::future::Future<Output = Result<Option<AppHookSecrets>, E>>,
    {
        let asked = Instant::now();
        if let Some((secrets, at)) = self.registered.get(&app_id) {
            let verdict = secrets.verdict(body, signature, now);
            if verdict != Verdict::BadSignature || at.elapsed() < self.reread_after {
                return Ok(verdict);
            }
        } else if let Some(((), at)) = self.unregistered.get(&app_id) {
            // The App may have been registered on another replica since.
            if at.elapsed() < self.reread_after {
                return Ok(Verdict::Unregistered);
            }
        }
        let _unknown_read =
            if self.registered.contains(&app_id) || self.listed(app_id, list).await? {
                None
            } else {
                match self.unknown_reads.clone().try_acquire_owned() {
                    Ok(permit) => Some(permit),
                    Err(_) => return Ok(Verdict::Unregistered),
                }
            };
        let lock = self.read_lock(app_id);
        let _one_read = lock.lock().await;
        // Another post read the App while this one waited: its read answers.
        if let Some((secrets, _)) = self.registered.get(&app_id).filter(|(_, at)| *at >= asked) {
            return Ok(secrets.verdict(body, signature, now));
        }
        if self
            .unregistered
            .get(&app_id)
            .is_some_and(|(_, at)| at >= asked)
        {
            return Ok(Verdict::Unregistered);
        }
        match load().await? {
            Some(secrets) => {
                let verdict = secrets.verdict(body, signature, now);
                self.unregistered.remove(&app_id);
                self.registered.put(app_id, secrets);
                Ok(verdict)
            }
            None => {
                self.registered.remove(&app_id);
                self.unregistered.put(app_id, ());
                Ok(Verdict::Unregistered)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;

    fn secrets(secret: &[u8]) -> AppHookSecrets {
        AppHookSecrets {
            org: "acme".into(),
            current: Some(secret.to_vec()),
            previous: None,
            previous_until: None,
        }
    }

    /// The store holds secrets of the App ids `ids`.
    fn listing(ids: &[u64]) -> impl FnOnce() -> std::future::Ready<Result<BTreeSet<u64>, ()>> {
        let ids: BTreeSet<u64> = ids.iter().copied().collect();
        move || std::future::ready(Ok(ids))
    }

    /// Posts naming more made-up App ids than the cache keeps of them do
    /// not push a registered App out: its next delivery is answered without
    /// a read of the store (red team B5).
    #[tokio::test(start_paused = true)]
    async fn unknown_ids_do_not_push_a_registered_app_out() {
        let cache = AppHookSecretCache::default();
        let body = b"{}";
        let signed = scarab_forge_github::sign_hex(b"right", body);
        let reads = AtomicUsize::new(0);
        let load = |found: Option<AppHookSecrets>| {
            reads.fetch_add(1, Ordering::SeqCst);
            async move { Ok::<_, ()>(found) }
        };

        let first = cache
            .verify(1, body, Some(&signed), 0, listing(&[1]), || {
                load(Some(secrets(b"right")))
            })
            .await;
        assert_eq!(first, Ok(Verdict::Verified { org: "acme".into() }));
        for id in 1000..1000 + UNKNOWN_CAP as u64 + 10 {
            let unknown = cache
                .verify(id, body, Some(&signed), 0, listing(&[1]), || load(None))
                .await;
            assert_eq!(unknown, Ok(Verdict::Unregistered));
        }
        let read = reads.load(Ordering::SeqCst);
        let again = cache
            .verify(1, body, Some(&signed), 0, listing(&[1]), || {
                load(Some(secrets(b"right")))
            })
            .await;
        assert_eq!(again, Ok(Verdict::Verified { org: "acme".into() }));
        assert_eq!(reads.load(Ordering::SeqCst), read, "no read for App 1");
    }

    /// Hold every read an id the store holds no secrets of may take: one
    /// parked load per permit. Returns the tasks and what releases them.
    async fn hold_unknown_reads(
        cache: &AppHookSecretCache,
    ) -> (
        Vec<tokio::task::JoinHandle<Result<Verdict, ()>>>,
        Arc<tokio::sync::Semaphore>,
    ) {
        let started = Arc::new(tokio::sync::Semaphore::new(0));
        let release = Arc::new(tokio::sync::Semaphore::new(0));
        let mut held = Vec::new();
        for id in 1000..1000 + UNKNOWN_READS as u64 {
            let (cache, started, release) = (cache.clone(), started.clone(), release.clone());
            held.push(tokio::spawn(async move {
                cache
                    .verify(id, b"{}", None, 0, listing(&[1]), || async move {
                        started.add_permits(1);
                        release.acquire().await.unwrap().forget();
                        Ok::<_, ()>(None)
                    })
                    .await
            }));
        }
        started
            .acquire_many(UNKNOWN_READS as u32)
            .await
            .unwrap()
            .forget();
        (held, release)
    }

    /// While every read for an id the store holds no secrets of is running,
    /// a post naming another such id is answered as for an unknown App
    /// without a read (red team B5).
    #[tokio::test]
    async fn reads_of_unknown_ids_are_bounded() {
        let cache = AppHookSecretCache::default();
        let (held, release) = hold_unknown_reads(&cache).await;
        let read = AtomicUsize::new(0);
        let refused = cache
            .verify(99, b"{}", None, 0, listing(&[1]), || {
                read.fetch_add(1, Ordering::SeqCst);
                async { Ok::<_, ()>(None) }
            })
            .await;
        assert_eq!(refused, Ok(Verdict::Unregistered));
        assert_eq!(read.load(Ordering::SeqCst), 0, "no read past the bound");
        release.add_permits(UNKNOWN_READS);
        for task in held {
            assert_eq!(task.await.unwrap(), Ok(Verdict::Unregistered));
        }
    }

    /// A registered App not cached yet (the first delivery after a restart)
    /// is read even while made-up ids hold every limited read: its id is
    /// among those the store holds secrets of (round-2 N4).
    #[tokio::test]
    async fn a_registered_app_does_not_wait_for_unknown_ids() {
        let cache = AppHookSecretCache::default();
        let (held, release) = hold_unknown_reads(&cache).await;
        let signed = scarab_forge_github::sign_hex(b"right", b"{}");
        let verdict = cache
            .verify(1, b"{}", Some(&signed), 0, listing(&[1]), || async {
                Ok::<_, ()>(Some(secrets(b"right")))
            })
            .await;
        assert_eq!(verdict, Ok(Verdict::Verified { org: "acme".into() }));
        release.add_permits(UNKNOWN_READS);
        for task in held {
            task.await.unwrap().unwrap();
        }
    }
}
