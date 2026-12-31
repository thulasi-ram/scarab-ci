//! A unit's redaction values: the generations of mounted values a log is
//! redacted against, their size limits, and the automata built from them
//! under the server-wide build budget.

use std::sync::{Arc, Weak};

use scarab_engine::MountedValue;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

#[cfg(test)]
use crate::base::config::AUTOMATA_BUDGET_BYTES;
use crate::base::text::redact::{Sam, Trie};

/// A cloud identity a unit holds a credential for, as its value ledger
/// records it ([`ValueSet::newest_identity_tokens`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HeldIdentity {
    pub identity: scarab_engine::MountedIdentity,
    /// A token core signed, or a `certificate` identity's credential
    /// document.
    pub form: scarab_cloud_identity::CloudIdentityForm,
}

/// The secret values of one unit, as its ledger holds them at generation
/// `gen`: the union of every generation `1..=gen`, less the values that had
/// expired when it was loaded ([`EXPIRED_VALUE_GRACE_SECS`]). Built only
/// from a loaded ledger (there is no empty default).
pub struct ValueSet {
    pub(super) gen: i64,
    /// Every entry of every generation, expired ones included.
    entries: Vec<MountedValue>,
    /// The values a log is redacted with: each distinct value of `entries`
    /// that has not expired.
    pub(super) values: Vec<Vec<u8>>,
    generations: Vec<LedgerGeneration>,
    /// The bytes of the `values` that count toward the cap, added up.
    value_bytes: usize,
    /// The bytes of all `values`: what the automata are built from.
    built_bytes: usize,
    /// The redaction automata while a reader holds them, shared with a
    /// later load of the same generation ([`ValueSet::keep_automata_of`]).
    cells: Arc<Cells>,
    /// The process's limits on building and keeping automata.
    limits: Arc<AutomataLimits>,
}

impl std::fmt::Debug for ValueSet {
    // No value bytes: a value set is printed in traces.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ValueSet")
            .field("gen", &self.gen)
            .field("values", &self.values.len())
            .field("value_bytes", &self.value_bytes)
            .finish()
    }
}

/// The automata of a value set, held weakly: they live while a reader (a
/// [`StreamRedactor`], a failure cause being redacted) holds them, and are
/// freed with their share of the budget when the last one ends. The
/// value cache keeps the values, not the automata.
#[derive(Default)]
struct Cells {
    trie: tokio::sync::Mutex<Weak<Built<Trie>>>,
    sam: tokio::sync::Mutex<Weak<Built<Sam>>>,
}

/// A built automaton and its share of the process budget, freed together.
pub(crate) struct Built<T> {
    pub(super) value: Arc<T>,
    _budget: OwnedSemaphorePermit,
}

/// How many value sets the process builds automata for at once.
pub const CONCURRENT_BUILDS: usize = 2;

/// The process's limits on the redaction automata. A build first reserves
/// the most its automata can take (52 bytes per value byte) from the
/// budget, waiting while the budget is full, then takes one of
/// [`CONCURRENT_BUILDS`] build slots, which bounds the memory a build uses
/// only while it runs. Nothing is ever redacted without its automata.
pub(crate) struct AutomataLimits {
    /// KiB of built automata.
    pub(super) budget: Arc<Semaphore>,
    budget_kib: usize,
    pub(super) builds: Semaphore,
}

impl AutomataLimits {
    /// One of the process's automata build slots, held while a build runs.
    async fn build_slot(&self) -> Result<tokio::sync::SemaphorePermit<'_>, PrepareError> {
        self.builds
            .acquire()
            .await
            .map_err(|e| PrepareError::Build(e.to_string()))
    }

    pub(super) fn new(budget_bytes: usize) -> Self {
        let budget_kib = budget_bytes.div_ceil(1024).max(1);
        Self {
            budget: Arc::new(Semaphore::new(budget_kib)),
            budget_kib,
            builds: Semaphore::new(CONCURRENT_BUILDS),
        }
    }

    /// Reserve `bytes` of the budget, waiting for room. A reservation over
    /// the whole budget takes the whole budget.
    async fn reserve(&self, bytes: usize) -> Result<OwnedSemaphorePermit, PrepareError> {
        let kib = bytes.div_ceil(1024).clamp(1, self.budget_kib);
        self.budget
            .clone()
            .acquire_many_owned(kib as u32)
            .await
            .map_err(|e| PrepareError::Build(e.to_string()))
    }
}

/// The most bytes a built trie of `n` value bytes keeps: at most `n + 1`
/// nodes of 21 bytes (an offset, an edge byte and target, the failure
/// link, `best` and `pend`).
fn trie_bound(n: usize) -> usize {
    21 * n + 64
}

/// The most bytes a built suffix automaton of `n` value bytes keeps: at
/// most `2n` states of 8 bytes and `3n` transitions of 5.
fn sam_bound(n: usize) -> usize {
    31 * n + 64
}

/// One generation of a unit's ledger as loaded: the values one launch
/// mounted, and when its minted forge tokens were revoked (so they are not
/// revoked again).
#[derive(Debug, Clone)]
pub struct LedgerGeneration {
    pub gen: i64,
    pub revoked_at: Option<i64>,
    pub entries: Vec<MountedValue>,
}

impl LedgerGeneration {
    /// The minted forge tokens in this generation, once each.
    pub fn minted_forge_tokens(&self) -> Vec<&MountedValue> {
        minted_once(&self.entries)
    }
}

/// The id of the cloud identity whose credential `e` is (a token, a
/// document, or a string recorded from one); `None` for any other value.
fn credential_identity_id(e: &MountedValue) -> Option<&str> {
    e.identity
        .as_ref()
        .filter(|_| e.kind.is_cloud_identity())
        .map(|i| i.id.as_str())
}

fn minted_once(entries: &[MountedValue]) -> Vec<&MountedValue> {
    let mut out: Vec<&MountedValue> = Vec::new();
    for e in entries {
        if e.kind == scarab_engine::MountedValueKind::ForgeToken
            && e.minted == Some(true)
            && !out.iter().any(|o| o.value == e.value)
        {
            out.push(e);
        }
    }
    out
}

impl ValueSet {
    /// A set of one generation `gen` holding `entries`.
    #[cfg(test)]
    pub(super) fn new(gen: i64, entries: Vec<MountedValue>) -> Self {
        Self::from_generations(
            gen,
            vec![LedgerGeneration {
                gen,
                revoked_at: None,
                entries,
            }],
            Arc::new(AutomataLimits::new(AUTOMATA_BUDGET_BYTES)),
            0,
        )
    }

    /// The set of `generations` at generation `gen`, as loaded at `now`
    /// (unix seconds).
    ///
    /// A value is redacted until [`MountedValue::redacted_until`] plus
    /// [`EXPIRED_VALUE_GRACE_SECS`], and counts toward the size
    /// [`MAX_VALUE_BYTES`] checks until its expiry
    /// ([`MountedValue::expires_at`]) plus the same grace. A cloud identity
    /// credential (a token, a document, a string recorded from one) also
    /// stops counting once a newer generation holds a credential of the
    /// same identity (by id): the refresh replaced it in the Pod. Every
    /// refresh of a cloud identity adds a generation with a new credential,
    /// so a Step that runs for hours would otherwise pass the cap and lose
    /// the rest of its log. A string inside a JSON secret
    /// ([`MountedValueKind::SecretString`]) never counts: the secret it is in
    /// does, and a secret under the cap must not pass it by its own strings.
    /// An expired token cannot be used, and its claims
    /// (identity id, Run, Step) are not secret, so printing it reveals
    /// nothing a reader could use: it leaves the set at its expiry. A
    /// credential document's expiry is the plugin's word: the document
    /// stops counting then, and stays redacted for the longest life core
    /// accepts, so a plugin that reports too early leaves no working cloud
    /// credential unredacted. Every entry is kept: which identities a unit
    /// holds is read from the entries.
    ///
    /// [`MountedValueKind::SecretString`]: scarab_engine::MountedValueKind::SecretString
    /// [`MountedValue::redacted_until`]: scarab_engine::MountedValue::redacted_until
    /// [`MountedValue::expires_at`]: scarab_engine::MountedValue::expires_at
    pub(super) fn from_generations(
        gen: i64,
        generations: Vec<LedgerGeneration>,
        limits: Arc<AutomataLimits>,
        now: i64,
    ) -> Self {
        let entries: Vec<MountedValue> = generations
            .iter()
            .flat_map(|g| g.entries.iter().cloned())
            .collect();
        // The newest generation holding a credential of each identity id.
        let mut newest: std::collections::HashMap<&str, i64> = std::collections::HashMap::new();
        for g in &generations {
            for id in g.entries.iter().filter_map(credential_identity_id) {
                let at = newest.entry(id).or_insert(g.gen);
                *at = (*at).max(g.gen);
            }
        }
        let superseded = |gen: i64, e: &MountedValue| {
            credential_identity_id(e).is_some_and(|id| newest.get(id).is_some_and(|n| *n > gen))
        };
        // One pass with a map (a `contains` per value was quadratic: 87,381
        // distinct 3-byte values took about 30 s on an async worker). The
        // size the cap checks is known here, before any automaton work.
        let past = |at: Option<i64>| {
            at.is_some_and(|at| at.saturating_add(EXPIRED_VALUE_GRACE_SECS) < now)
        };
        let mut seen: std::collections::HashMap<&[u8], usize> = std::collections::HashMap::new();
        let mut values: Vec<Vec<u8>> = Vec::new();
        let mut counted: Vec<bool> = Vec::new();
        for (gen, e) in generations
            .iter()
            .flat_map(|g| g.entries.iter().map(move |e| (g.gen, e)))
        {
            if e.value.is_empty() || past(e.redacted_until()) {
                continue;
            }
            let i = *seen.entry(e.value.as_slice()).or_insert_with(|| {
                values.push(e.value.clone());
                counted.push(false);
                values.len() - 1
            });
            counted[i] |= e.kind != scarab_engine::MountedValueKind::SecretString
                && !past(e.expires_at())
                && !superseded(gen, e);
        }
        drop(seen);
        drop(newest);
        let value_bytes = values
            .iter()
            .zip(&counted)
            .filter(|(_, counted)| **counted)
            .map(|(v, _)| v.len())
            .sum();
        let built_bytes = values.iter().map(Vec::len).sum();
        Self {
            gen,
            entries,
            values,
            generations,
            value_bytes,
            built_bytes,
            cells: Arc::default(),
            limits,
        }
    }

    /// Share `other`'s automata (while a reader holds them) when it is the
    /// same generation with the same values.
    pub(super) fn keep_automata_of(&mut self, other: &ValueSet) {
        if other.gen == self.gen && other.values == self.values {
            self.cells = other.cells.clone();
        }
    }

    /// The bytes of every value that counts toward the cap, added up (see
    /// [`Self::from_generations`]).
    pub fn value_bytes(&self) -> usize {
        self.value_bytes
    }

    /// The cloud identities the newest generation holding any cloud
    /// identity credential (a token or a credential document) names, each
    /// once, with the earliest expiry it records for it and the form of
    /// its credential: the credentials the unit's last launch or refresh
    /// recorded. An identity a refresh stopped
    /// ([`MountedValueKind::CloudIdentityStopped`] in any generation) is
    /// not in it.
    ///
    /// [`MountedValueKind::CloudIdentityStopped`]: scarab_engine::MountedValueKind::CloudIdentityStopped
    pub fn newest_identity_tokens(&self) -> Vec<HeldIdentity> {
        let stopped: Vec<&str> = self
            .entries
            .iter()
            .filter(|e| e.kind == scarab_engine::MountedValueKind::CloudIdentityStopped)
            .filter_map(|e| e.identity.as_ref().map(|i| i.name.as_str()))
            .collect();
        let newest = self
            .generations
            .iter()
            .rev()
            .find(|g| g.entries.iter().any(|e| e.kind.is_cloud_identity()));
        let mut out: Vec<HeldIdentity> = Vec::new();
        for (kind, identity) in newest
            .into_iter()
            .flat_map(|g| g.entries.iter())
            .filter(|e| e.kind.is_cloud_identity())
            .filter_map(|e| e.identity.as_ref().map(|i| (e.kind, i)))
            .filter(|(_, i)| !stopped.contains(&i.name.as_str()))
        {
            match out.iter_mut().find(|o| o.identity.name == identity.name) {
                Some(o) => o.identity.expires_at = o.identity.expires_at.min(identity.expires_at),
                None => out.push(HeldIdentity {
                    identity: identity.clone(),
                    form: match kind {
                        scarab_engine::MountedValueKind::CloudIdentityCredential => {
                            scarab_cloud_identity::CloudIdentityForm::Certificate
                        }
                        _ => scarab_cloud_identity::CloudIdentityForm::Token,
                    },
                }),
            }
        }
        out
    }

    pub(super) fn check_size(&self) -> Result<(), ValuesTooLarge> {
        if self.value_bytes > MAX_VALUE_BYTES {
            return Err(ValuesTooLarge {
                bytes: self.value_bytes,
            });
        }
        Ok(())
    }

    /// Build the automata `want` asks for (trie, suffix automaton) in one
    /// of the process's build slots: on a blocking thread when the values
    /// are over 16 KiB, else here. A build that did not finish (a panic,
    /// the runtime shutting down) is an error: nothing is built inline on
    /// an async worker in its place.
    async fn build(
        self: &Arc<Self>,
        want: (bool, bool),
    ) -> Result<(Option<Trie>, Option<Sam>), PrepareError> {
        let _slot = self.limits.build_slot().await?;
        let build = move |values: &[Vec<u8>]| {
            (
                want.0.then(|| Trie::build(values)),
                want.1.then(|| Sam::build(values)),
            )
        };
        if self.built_bytes <= BUILD_INLINE_BYTES {
            return Ok(build(&self.values));
        }
        let set = self.clone();
        tokio::task::spawn_blocking(move || build(&set.values))
            .await
            .map_err(|e| PrepareError::Build(format!("the automata build did not finish: {e}")))
    }

    /// The trie, built (within the budget) if no reader holds it. What
    /// [`redact_text_with`] needs.
    pub(crate) async fn text_automaton(self: &Arc<Self>) -> Result<Arc<Built<Trie>>, PrepareError> {
        self.check_size()?;
        let mut cell = self.cells.trie.lock().await;
        if let Some(t) = cell.upgrade() {
            return Ok(t);
        }
        let budget = self.limits.reserve(trie_bound(self.built_bytes)).await?;
        let (trie, _) = self.build((true, false)).await?;
        let built = Arc::new(Built {
            value: Arc::new(trie.expect("asked for")),
            _budget: budget,
        });
        *cell = Arc::downgrade(&built);
        Ok(built)
    }

    /// The trie and the suffix automaton, built (within the budget) if no
    /// reader holds them. Both are reserved in one wait, so two readers
    /// never each hold half of what they need while the budget is full.
    pub(super) async fn stream_automata(
        self: &Arc<Self>,
    ) -> Result<(Arc<Built<Trie>>, Arc<Built<Sam>>), PrepareError> {
        self.check_size()?;
        // Always the trie's lock first, as in `text_automaton`.
        let mut tcell = self.cells.trie.lock().await;
        let mut scell = self.cells.sam.lock().await;
        let (t, s) = (tcell.upgrade(), scell.upgrade());
        if let (Some(t), Some(s)) = (&t, &s) {
            return Ok((t.clone(), s.clone()));
        }
        let n = self.built_bytes;
        let need_t = if t.is_none() { trie_bound(n) } else { 0 };
        let need_s = if s.is_none() { sam_bound(n) } else { 0 };
        let budget = self.limits.reserve(need_t + need_s).await?;
        let (trie, sam) = self.build((t.is_none(), s.is_none())).await?;
        // Each built automaton keeps its own share of the reservation, so
        // either can be freed first.
        let mut budget = Some(budget);
        let t = match t {
            Some(t) => t,
            None => {
                let own = if s.is_none() {
                    let b = budget.as_mut().expect("not taken yet");
                    let share = need_t.div_ceil(1024).min(b.num_permits());
                    b.split(share).expect("the share is within the reservation")
                } else {
                    budget.take().expect("not taken yet")
                };
                let built = Arc::new(Built {
                    value: Arc::new(trie.expect("asked for")),
                    _budget: own,
                });
                *tcell = Arc::downgrade(&built);
                built
            }
        };
        let s = match s {
            Some(s) => s,
            None => {
                let built = Arc::new(Built {
                    value: Arc::new(sam.expect("asked for")),
                    _budget: budget.take().expect("the rest of the reservation"),
                });
                *scell = Arc::downgrade(&built);
                built
            }
        };
        Ok((t, s))
    }

    /// Which automata a reader holds now: (trie, suffix automaton). Only
    /// when no build or wait holds the cell (a locked cell panics).
    #[cfg(test)]
    pub(super) fn built(&self) -> (bool, bool) {
        fn alive<T>(c: &tokio::sync::Mutex<Weak<T>>) -> bool {
            c.try_lock()
                .expect("no build or wait holds the cell")
                .strong_count()
                > 0
        }
        (alive(&self.cells.trie), alive(&self.cells.sam))
    }

    /// Whether `other` shares this set's automata.
    #[cfg(test)]
    pub(super) fn shares_automata_with(&self, other: &ValueSet) -> bool {
        Arc::ptr_eq(&self.cells, &other.cells)
    }

    /// Each generation, oldest first.
    pub fn generations(&self) -> &[LedgerGeneration] {
        &self.generations
    }

    /// The oldest generation that holds `value`, if any.
    pub fn generation_holding(&self, value: &[u8]) -> Option<i64> {
        self.generations
            .iter()
            .find(|g| g.entries.iter().any(|e| e.value == value))
            .map(|g| g.gen)
    }

    /// The ledger generation this set is.
    pub fn gen(&self) -> i64 {
        self.gen
    }

    /// Every value to redact.
    pub fn values(&self) -> &[Vec<u8>] {
        &self.values
    }

    /// Every entry, with its kind (forge tokens carry their repository and
    /// whether they were minted).
    pub fn entries(&self) -> &[MountedValue] {
        &self.entries
    }

    /// The minted forge tokens in the ledger, once each: what is revoked.
    pub fn minted_forge_tokens(&self) -> Vec<&MountedValue> {
        minted_once(&self.entries)
    }
}

/// The most value bytes (every value of a unit that has not expired, added
/// up) a log is redacted with. A unit over it has its log not stored
/// ([`NotStoredReason::ValuesTooLarge`]) and its failure causes replaced
/// with [`CAUSE_NOT_STORED`]: a value is never redacted in part.
///
/// Why 256 KiB: the automata keep at most 52 bytes per value byte (21 for
/// the trie, at most 31 for the suffix automaton at 2 states and 3
/// transitions per byte; 44 measured on random bytes), so at most 13 MiB
/// per unit being read, and about 36 MiB while the suffix automaton is
/// built (its lookup map). A PEM key is about 3 KiB, a kubeconfig under
/// 10 KiB, the Mozilla CA bundle about 220 KiB.
pub const MAX_VALUE_BYTES: usize = 256 * 1024;

/// How long after its expiry a value is still redacted: a cloud may accept
/// a token for a few minutes past its `exp` (clock skew), and this server's
/// clock may run ahead of the cloud's.
pub const EXPIRED_VALUE_GRACE_SECS: i64 = 300;

/// A value set over this many bytes is built on a blocking thread, not on
/// an async worker.
const BUILD_INLINE_BYTES: usize = 16 * 1024;

/// A unit's values are over [`MAX_VALUE_BYTES`]: nothing is redacted with
/// them and nothing they cover is stored.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("the unit's secret values are {bytes} bytes in all, over the {MAX_VALUE_BYTES} bytes a log is redacted with")]
pub struct ValuesTooLarge {
    pub bytes: usize,
}

/// Why a value set has no automata for a reader.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum PrepareError {
    /// Over [`MAX_VALUE_BYTES`], for every replica: the log is not stored.
    #[error(transparent)]
    TooLarge(#[from] ValuesTooLarge),
    /// The build did not finish here (a panic, the runtime shutting down):
    /// local to this replica, the read is retried.
    #[error("{0}")]
    Build(String),
}

#[cfg(test)]
mod tests {
    use scarab_engine::MountedValue;

    use super::*;
    use scarab_engine::MountedValueKind;

    /// The minted forge tokens of a ledger, once each.
    #[test]
    fn minted_tokens_are_listed_once() {
        let token = |v: &str, minted| MountedValue {
            kind: MountedValueKind::ForgeToken,
            value: v.as_bytes().to_vec(),
            repo: None,
            minted: Some(minted),
            identity: None,
        };
        let s = ValueSet::new(
            2,
            vec![
                token("t1", true),
                token("t2", true),
                token("t1", true),
                token("ll", false),
            ],
        );
        let minted: Vec<_> = s
            .minted_forge_tokens()
            .iter()
            .map(|m| m.value.clone())
            .collect();
        assert_eq!(minted, vec![b"t1".to_vec(), b"t2".to_vec()]);
    }

    /// A string inside a JSON secret is redacted and does not count toward
    /// the cap, unless it is also a secret of its own.
    /// Kills: a secret under the cap whose strings push the unit over it,
    /// so that its log is not stored.
    #[test]
    fn a_string_inside_a_secret_is_redacted_and_not_counted() {
        let entry = |kind, v: &str| MountedValue {
            kind,
            value: v.as_bytes().to_vec(),
            repo: None,
            minted: None,
            identity: None,
        };
        let s = ValueSet::new(
            1,
            vec![
                entry(MountedValueKind::Secret, "whole"),
                entry(MountedValueKind::SecretString, "inner"),
                entry(MountedValueKind::SecretString, "both"),
                entry(MountedValueKind::Secret, "both"),
            ],
        );
        assert_eq!(
            s.values(),
            &[b"whole".to_vec(), b"inner".to_vec(), b"both".to_vec()]
        );
        assert_eq!(s.value_bytes(), 5 + 4);
    }

    /// A cloud identity token stops counting toward the cap, and stops
    /// being redacted, once it has expired; its entry stays.
    #[test]
    fn an_expired_identity_token_is_not_redacted_or_counted() {
        let token = |v: &str, expires_at| MountedValue {
            kind: MountedValueKind::CloudIdentityToken,
            value: v.as_bytes().to_vec(),
            repo: None,
            minted: None,
            identity: Some(scarab_engine::MountedIdentity {
                name: "deploy".into(),
                id: "cideploy".into(),
                issued_at: expires_at - 600,
                expires_at,
            }),
        };
        let secret = MountedValue {
            kind: MountedValueKind::Secret,
            value: b"hunter2".to_vec(),
            repo: None,
            minted: None,
            identity: None,
        };
        let now = 10_000;
        let s = ValueSet::from_generations(
            1,
            vec![LedgerGeneration {
                gen: 1,
                revoked_at: None,
                entries: vec![
                    token("old", now - EXPIRED_VALUE_GRACE_SECS - 1),
                    token("skew", now - 1),
                    token("live", now + 600),
                    secret,
                ],
            }],
            Arc::new(AutomataLimits::new(AUTOMATA_BUDGET_BYTES)),
            now,
        );
        assert_eq!(
            s.values(),
            &[b"skew".to_vec(), b"live".to_vec(), b"hunter2".to_vec()]
        );
        assert_eq!(s.value_bytes(), 4 + 4 + 7);
        assert_eq!(s.entries().len(), 4);
    }

    /// A credential document stays redacted until 12 hours after it was
    /// issued, whatever expiry its plugin reported; past that expiry it
    /// only stops counting toward the cap.
    /// Kills: a plugin that reports an early expiry and leaves live cloud
    /// credentials unredacted.
    #[test]
    fn a_credential_document_is_redacted_for_its_longest_life() {
        let now = 100_000;
        let document = |v: &str, issued_at, expires_at| MountedValue {
            kind: MountedValueKind::CloudIdentityCredential,
            value: v.as_bytes().to_vec(),
            repo: None,
            minted: None,
            identity: Some(scarab_engine::MountedIdentity {
                name: "aws".into(),
                id: "ciaws".into(),
                issued_at,
                expires_at,
            }),
        };
        let max = scarab_engine::MAX_CREDENTIAL_DOCUMENT_LIFETIME_SECS;
        let s = ValueSet::from_generations(
            1,
            vec![LedgerGeneration {
                gen: 1,
                revoked_at: None,
                entries: vec![
                    // Reported expired long ago, issued an hour ago.
                    document("early", now - 3600, now - 3000),
                    document("live", now - 60, now + 840),
                    // Issued more than 12 hours (and the grace) ago.
                    document("old", now - max - EXPIRED_VALUE_GRACE_SECS - 1, now - max),
                ],
            }],
            Arc::new(AutomataLimits::new(AUTOMATA_BUDGET_BYTES)),
            now,
        );
        assert_eq!(s.values(), &[b"early".to_vec(), b"live".to_vec()]);
        assert_eq!(s.value_bytes(), 4, "only `live` counts toward the cap");
    }

    /// Kills: a Step that runs for hours losing its log because every
    /// refresh's credential counted toward the cap until it expired.
    #[test]
    fn a_refreshed_credential_stops_counting_but_stays_redacted() {
        let now = 100_000;
        let doc_bytes = 4 * 1024;
        let credential = |kind, id: &str, n: i64| MountedValue {
            kind,
            // Each generation's credential differs.
            value: format!("{id}-{n:0>width$}", width = doc_bytes).into_bytes(),
            repo: None,
            minted: None,
            identity: Some(scarab_engine::MountedIdentity {
                name: id.into(),
                id: id.into(),
                issued_at: now - 60 * (200 - n),
                // Every one declares an hour of life left.
                expires_at: now + 3600,
            }),
        };
        // 200 refreshes, each a document of `ciaws` and a token of `cigcp`,
        // and in the first generation only, a document of `ciold`.
        let mut generations: Vec<LedgerGeneration> = (1..=200)
            .map(|n| LedgerGeneration {
                gen: n,
                revoked_at: None,
                entries: vec![
                    credential(MountedValueKind::CloudIdentityCredential, "ciaws", n),
                    credential(MountedValueKind::CloudIdentityToken, "cigcp", n),
                ],
            })
            .collect();
        generations[0].entries.push(credential(
            MountedValueKind::CloudIdentityCredential,
            "ciold",
            1,
        ));
        let s = ValueSet::from_generations(
            200,
            generations,
            Arc::new(AutomataLimits::new(AUTOMATA_BUDGET_BYTES)),
            now,
        );
        // Only the newest of each identity counts, and `ciold`, which no
        // later generation replaced.
        let one = "ciaws-".len() + doc_bytes;
        assert_eq!(s.value_bytes(), 3 * one);
        assert!(s.check_size().is_ok());
        // Every document within its 12 hours is still redacted. The tokens
        // are redacted until their declared expiry, which is ahead.
        assert_eq!(s.values().len(), 2 * 200 + 1);
    }
}
