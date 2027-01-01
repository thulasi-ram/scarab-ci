//! Identity fakes: the authenticator, sessions, API tokens, identities,
//! RBAC grants and OAuth state.

use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use scarab_identity::{
    Authenticator, ChangeRecord, IdentityError, Principal, Session, SessionStore, SignInFilter,
    SignInLog, SignInRecord,
};

use crate::step_up::{ChangeLog, InMemorySecurityEvents};

/// An [`Authenticator`] that maps a seeded credential string to a [`Principal`]
/// — the login boundary mocked for tests (no real OAuth round-trip).
#[derive(Default)]
pub struct FakeAuthenticator {
    principals: Mutex<HashMap<String, Principal>>,
}

impl FakeAuthenticator {
    pub fn new() -> Self {
        Self::default()
    }

    /// Seed `credential` to resolve to `principal`.
    pub fn with_credential(self, credential: impl Into<String>, principal: Principal) -> Self {
        self.principals
            .lock()
            .unwrap()
            .insert(credential.into(), principal);
        self
    }
}

#[async_trait]
impl Authenticator for FakeAuthenticator {
    async fn authenticate(&self, credential: &str) -> Result<Principal, IdentityError> {
        self.principals
            .lock()
            .unwrap()
            .get(credential)
            .cloned()
            .ok_or(IdentityError::AuthFailed)
    }
}

/// An in-memory [`SessionStore`] with the Postgres adapter's semantics:
/// keyed by `session_id_hash(id)`, the id itself never held (git-bug
/// 51d6bcb); `get` hands back the id it was asked for. It is the
/// [`SignInLog`] of its sessions too.
#[derive(Default)]
pub struct InMemorySessions {
    sessions: Mutex<HashMap<String, Session>>,
    /// The [`SignInLog`]: each row's `seq` is its place here, from 1.
    sign_ins: Mutex<Vec<SignInRecord>>,
}

impl InMemorySessions {
    pub fn new() -> Self {
        Self::default()
    }

    /// Every sign-in row, oldest first.
    pub fn sign_ins(&self) -> Vec<SignInRecord> {
        self.sign_ins.lock().unwrap().clone()
    }

    fn append(&self, row: SignInRecord) {
        let mut log = self.sign_ins.lock().unwrap();
        let seq = log.last().map_or(1, |r| r.seq + 1);
        log.push(SignInRecord { seq, ..row });
    }
}

#[async_trait]
impl SignInLog for InMemorySessions {
    async fn append_refused(&self, row: &SignInRecord) -> Result<(), IdentityError> {
        self.append(row.clone());
        Ok(())
    }

    async fn list_sign_ins(&self, f: &SignInFilter) -> Result<Vec<SignInRecord>, IdentityError> {
        let log = self.sign_ins.lock().unwrap();
        let about = |r: &SignInRecord| {
            f.principals.is_empty()
                || (r.principal_id.as_ref()).is_some_and(|p| f.principals.contains(p))
        };
        Ok(log
            .iter()
            .rev()
            .filter(|r| about(r))
            .filter(|r| f.kind.is_none_or(|k| k.as_str() == r.kind))
            .filter(|r| f.before_seq.is_none_or(|b| r.seq < b))
            .take(f.limit as usize)
            .cloned()
            .collect())
    }

    async fn delete_sign_ins_before(
        &self,
        cutoff_ms: i64,
        limit: u32,
    ) -> Result<u64, IdentityError> {
        let mut log = self.sign_ins.lock().unwrap();
        let had = log.len();
        let oldest: Vec<i64> = log.iter().take(limit as usize).map(|r| r.seq).collect();
        log.retain(|r| r.at >= cutoff_ms || !oldest.contains(&r.seq));
        Ok((had - log.len()) as u64)
    }
}

#[async_trait]
impl SessionStore for InMemorySessions {
    async fn put(&self, session: &Session, provider: Option<&str>) -> Result<(), IdentityError> {
        self.append(SignInRecord::signed_in(session, provider));
        let stored = Session {
            id: String::new(),
            ..session.clone()
        };
        self.sessions
            .lock()
            .unwrap()
            .insert(scarab_identity::session_id_hash(&session.id), stored);
        Ok(())
    }

    async fn get(&self, id: &str) -> Result<Option<Session>, IdentityError> {
        Ok(self
            .sessions
            .lock()
            .unwrap()
            .get(&scarab_identity::session_id_hash(id))
            .map(|s| Session {
                id: id.to_string(),
                ..s.clone()
            }))
    }

    async fn binding_by_id_hash(
        &self,
        id_hash: &str,
    ) -> Result<Option<scarab_identity::SessionBinding>, IdentityError> {
        Ok(self
            .sessions
            .lock()
            .unwrap()
            .get(id_hash)
            .map(|s| scarab_identity::SessionBinding {
                principal: s.principal.clone(),
                expires_at: s.expires_at,
            }))
    }

    async fn delete(&self, id: &str, now_ms: i64) -> Result<(), IdentityError> {
        let ended = self
            .sessions
            .lock()
            .unwrap()
            .remove(&scarab_identity::session_id_hash(id));
        if let Some(s) = ended.filter(|s| s.is_valid(now_ms)) {
            let who = Some(s.principal.subject);
            self.append(SignInRecord::signed_out(id, who, s.login_kind, now_ms));
        }
        Ok(())
    }

    async fn end_sessions(
        &self,
        end: &scarab_identity::EndSessions,
        now_ms: i64,
    ) -> Result<u64, IdentityError> {
        let mut sessions = self.sessions.lock().unwrap();
        let mut ended: Vec<String> = sessions
            .iter()
            .filter(|(_, s)| end.of.contains(&s.principal.subject) && s.is_valid(now_ms))
            .map(|(id, _)| id.clone())
            .filter(|id| end.keep.as_ref() != Some(id))
            .collect();
        ended.sort();
        for id in &ended {
            if let Some(s) = sessions.remove(id) {
                let who = &s.principal.subject;
                self.append(SignInRecord::ended(id, who, s.login_kind, &end.by, now_ms));
            }
        }
        Ok(ended.len() as u64)
    }

    async fn delete_expired_sessions(&self, now_ms: i64, limit: u32) -> Result<u64, IdentityError> {
        let mut sessions = self.sessions.lock().unwrap();
        let expired = sessions.iter().filter(|(_, s)| !s.is_valid(now_ms));
        let batch: Vec<String> = expired
            .take(limit as usize)
            .map(|(id, _)| id.clone())
            .collect();
        for id in &batch {
            sessions.remove(id);
        }
        Ok(batch.len() as u64)
    }
}

/// An in-memory [`scarab_identity::ApiTokenStore`] with the same semantics as
/// the Postgres adapter: keyed on the hash of the plaintext (never the
/// plaintext), revocation idempotent-but-honest, and `touch` monotonic in
/// `last_used_at` while it always adds its `uses` to the count.
#[derive(Default)]
pub struct InMemoryApiTokens {
    /// hash → record. The hash is the key here for the same reason it is the
    /// unique index there: lookup by digest is the whole verification step.
    tokens: Mutex<HashMap<String, scarab_identity::ApiToken>>,
    /// Idempotency key digest → (request digest, token id, when its token was
    /// created). Kept when the token is deleted. Taken before `tokens` where
    /// both are.
    mint_keys: Mutex<HashMap<String, (String, String, i64)>>,
    after_key_lookup: Mutex<Option<Pin<Box<dyn Future<Output = ()> + Send>>>>,
    /// While set, `touch` fails, as it does while the store is away.
    touches_fail: std::sync::atomic::AtomicBool,
    changes: ChangeLog,
}

impl InMemoryApiTokens {
    pub fn new() -> Self {
        Self::default()
    }

    /// Write the event of each revocation to `log`.
    pub fn record_changes_in(&self, log: Arc<InMemorySecurityEvents>) {
        self.changes.wire(log);
    }

    /// Make `touch` fail while `fail` holds.
    pub fn fail_touches(&self, fail: bool) {
        self.touches_fail
            .store(fail, std::sync::atomic::Ordering::SeqCst);
    }

    /// Run `then` inside the next `by_mint_key`, once it has read its answer:
    /// what another request does between this request's lookup and its write.
    pub fn after_next_key_lookup(&self, then: impl Future<Output = ()> + Send + 'static) {
        *self.after_key_lookup.lock().unwrap() = Some(Box::pin(then));
    }

    /// Revoke every token not yet revoked whose id is one `which` picks, and
    /// return how many. One revoked before keeps its time.
    fn revoke_live(&self, now_ms: i64, which: impl Fn(&str) -> bool) -> usize {
        let mut tokens = self.tokens.lock().unwrap();
        let live = tokens
            .values_mut()
            .filter(|t| t.revoked_at.is_none() && which(&t.id));
        live.map(|t| t.revoked_at = Some(now_ms)).count()
    }

    fn held_by(&self, key: &str) -> Option<scarab_identity::UsedMintKey> {
        let keys = self.mint_keys.lock().unwrap();
        let (request, id, _) = keys.get(key)?;
        let tokens = self.tokens.lock().unwrap();
        let minted = tokens.iter().find(|(_, t)| t.id == *id);
        Some(scarab_identity::UsedMintKey {
            request: request.clone(),
            token: minted.map(|(hash, token)| scarab_identity::KeyedToken {
                token: token.clone(),
                stored_hash: hash.clone(),
            }),
        })
    }
}

#[async_trait]
impl scarab_identity::ApiTokenStore for InMemoryApiTokens {
    async fn put(
        &self,
        token: &scarab_identity::ApiToken,
        hash: &str,
    ) -> Result<(), IdentityError> {
        self.tokens
            .lock()
            .unwrap()
            .insert(hash.to_string(), token.clone());
        Ok(())
    }

    async fn put_keyed(
        &self,
        token: &scarab_identity::ApiToken,
        hash: &str,
        key: &scarab_identity::MintKey,
    ) -> Result<bool, IdentityError> {
        let mut keys = self.mint_keys.lock().unwrap();
        if keys.contains_key(&key.key) {
            return Ok(false);
        }
        let used = (key.request.clone(), token.id.clone(), token.created_at);
        keys.insert(key.key.clone(), used);
        self.tokens
            .lock()
            .unwrap()
            .insert(hash.to_string(), token.clone());
        Ok(true)
    }

    async fn by_mint_key(
        &self,
        key: &str,
    ) -> Result<Option<scarab_identity::UsedMintKey>, IdentityError> {
        let held = self.held_by(key);
        let then = self.after_key_lookup.lock().unwrap().take();
        if let Some(then) = then {
            then.await;
        }
        Ok(held)
    }

    async fn replace_unused_value(
        &self,
        id: &str,
        seen: &str,
        hash: &str,
    ) -> Result<bool, IdentityError> {
        let mut tokens = self.tokens.lock().unwrap();
        let unused = tokens
            .get(seen)
            .is_some_and(|t| t.id == id && t.last_used_at.is_none() && t.revoked_at.is_none());
        if unused {
            if let Some(token) = tokens.remove(seen) {
                tokens.insert(hash.to_string(), token);
            }
        }
        Ok(unused)
    }

    async fn by_hash(
        &self,
        plain_hash: &str,
        restricted_hash: &str,
    ) -> Result<Option<scarab_identity::ApiToken>, IdentityError> {
        // The Postgres adapter's rule: a row matches only under the hash its
        // restrictions call for.
        let tokens = self.tokens.lock().unwrap();
        let plain = tokens.get(plain_hash).filter(|t| !t.is_restricted());
        let restricted = tokens.get(restricted_hash).filter(|t| t.is_restricted());
        Ok(plain.or(restricted).cloned())
    }

    async fn by_id(&self, id: &str) -> Result<Option<scarab_identity::ApiToken>, IdentityError> {
        Ok(self
            .tokens
            .lock()
            .unwrap()
            .values()
            .find(|t| t.id == id)
            .cloned())
    }

    async fn list(&self, org: &str) -> Result<Vec<scarab_identity::ApiToken>, IdentityError> {
        let mut out: Vec<scarab_identity::ApiToken> = self
            .tokens
            .lock()
            .unwrap()
            .values()
            .filter(|t| t.scope.org() == org)
            .cloned()
            .collect();
        out.sort_by(|a, b| b.created_at.cmp(&a.created_at).then(a.id.cmp(&b.id)));
        Ok(out)
    }

    async fn list_owned(
        &self,
        owner: &str,
    ) -> Result<Vec<scarab_identity::ApiToken>, IdentityError> {
        let mut out: Vec<scarab_identity::ApiToken> = self
            .tokens
            .lock()
            .unwrap()
            .values()
            .filter(|t| t.owner_subject == owner)
            .cloned()
            .collect();
        out.sort_by(|a, b| b.created_at.cmp(&a.created_at).then(a.id.cmp(&b.id)));
        Ok(out)
    }

    async fn revoke(
        &self,
        id: &str,
        now_ms: i64,
        record: Option<&ChangeRecord>,
    ) -> Result<bool, IdentityError> {
        let revoked = self.revoke_live(now_ms, |t| t == id) > 0;
        if revoked {
            self.changes.write(record)?;
        }
        Ok(revoked)
    }

    async fn touch(&self, id: &str, now_ms: i64, uses: u64) -> Result<(), IdentityError> {
        if self.touches_fail.load(std::sync::atomic::Ordering::SeqCst) {
            return Err(IdentityError::Issuance("the store is away".into()));
        }
        let mut rows = self.tokens.lock().unwrap();
        if let Some(t) = rows.values_mut().find(|t| t.id == id) {
            if t.last_used_at.is_none_or(|prev| prev < now_ms) {
                t.last_used_at = Some(now_ms);
            }
            t.use_count = t.use_count.saturating_add(uses);
        }
        Ok(())
    }

    async fn delete_ended_tokens(
        &self,
        now_ms: i64,
        kept_ms: i64,
        limit: u32,
    ) -> Result<u64, IdentityError> {
        let mut rows = self.tokens.lock().unwrap();
        let ended = |t: &scarab_identity::ApiToken| {
            t.revoked_at.unwrap_or(i64::MAX).min(t.expires_at) <= now_ms - kept_ms
        };
        let batch: Vec<String> = rows
            .iter()
            .filter(|(_, t)| ended(t))
            .take(limit as usize)
            .map(|(hash, _)| hash.clone())
            .collect();
        for hash in &batch {
            rows.remove(hash);
        }
        Ok(batch.len() as u64)
    }

    async fn delete_old_mint_keys(
        &self,
        now_ms: i64,
        kept_ms: i64,
        limit: u32,
    ) -> Result<u64, IdentityError> {
        let mut keys = self.mint_keys.lock().unwrap();
        let tokens = self.tokens.lock().unwrap();
        let there = |id: &String| tokens.values().any(|t| t.id == *id);
        let batch: Vec<String> = keys
            .iter()
            .filter(|(_, (_, id, at))| *at <= now_ms - kept_ms && !there(id))
            .take(limit as usize)
            .map(|(key, _)| key.clone())
            .collect();
        for key in &batch {
            keys.remove(key);
        }
        Ok(batch.len() as u64)
    }
}

/// An in-memory [`scarab_identity::IdentityStore`] with the Postgres adapter's
/// rules (ADR-0069, ADR-0080): an identity is keyed by `(provider,
/// external_id)`, a new one always mints a NEW Principal with a new id, and a
/// handle is never re-minted, in any case. Ids come from a counter, not a
/// CSPRNG: a fake needs them distinct, not secret.
#[derive(Default)]
pub struct InMemoryIdentities {
    inner: Mutex<IdentitiesState>,
    /// The role bindings an unlink drops the imported rows of, as the
    /// Postgres adapter does in its transaction (one database there). An
    /// unlink with none wired is refused.
    rbac: Option<Arc<InMemoryRbac>>,
    /// While set, reading a Principal, its aliases or its identities fails, as
    /// a store that cannot be reached does.
    reads_fail: std::sync::atomic::AtomicBool,
}

/// The Principals and the identities pinned to them. Every change goes
/// through a method here, so a Principal and its identities always agree.
#[derive(Default)]
struct IdentitiesState {
    /// id → record
    principals: HashMap<String, scarab_identity::PrincipalRecord>,
    /// (provider, external_id) → (principal id, identity)
    identities: HashMap<(String, String), (String, scarab_identity::ProviderIdentity)>,
    /// Ids of legacy placeholders (migration 0093) not adopted yet.
    placeholders: std::collections::HashSet<String>,
    /// (org, principal id, provider) → seen_at: the forge org memberships
    /// sign-ins reported (git-bug 205c39b).
    memberships: std::collections::BTreeMap<(String, String, String), i64>,
    /// (org, principal id) → (first_seen_at, last_seen_at): who opened
    /// which org.
    visits: std::collections::BTreeMap<(String, String), (i64, i64)>,
    minted: u64,
}

impl IdentitiesState {
    fn next_id(&mut self) -> String {
        self.minted += 1;
        let mut bytes = [0u8; 16];
        bytes[8..].copy_from_slice(&self.minted.to_be_bytes());
        scarab_identity::principal_id_from_bytes(bytes)
    }

    fn handle_taken(&self, handle: &str) -> bool {
        let lower = handle.to_lowercase();
        self.principals
            .values()
            .any(|p| p.handle.to_lowercase() == lower)
    }

    fn seed(&mut self, handle: &str, identity: &scarab_identity::ProviderIdentity) -> String {
        self.principals.insert(
            handle.to_string(),
            scarab_identity::PrincipalRecord {
                id: handle.to_string(),
                handle: handle.to_string(),
                display_name: identity.display_name.clone(),
                created_at: 0,
                claimed_at: Some(0),
                merged_into: None,
                kind: scarab_identity::PrincipalKind::Person,
            },
        );
        self.identities.insert(
            (identity.provider.clone(), identity.external_id.clone()),
            (handle.to_string(), identity.clone()),
        );
        handle.to_string()
    }

    fn seed_placeholder(&mut self, handle: &str) -> String {
        let id = self.next_id();
        self.principals.insert(
            id.clone(),
            scarab_identity::PrincipalRecord {
                id: id.clone(),
                handle: handle.to_string(),
                display_name: None,
                created_at: 0,
                claimed_at: None,
                merged_into: None,
                kind: scarab_identity::PrincipalKind::Person,
            },
        );
        self.placeholders.insert(id.clone());
        id
    }

    fn pin_or_mint(
        &mut self,
        identity: &scarab_identity::ProviderIdentity,
        base_handle: &str,
        placeholder: scarab_identity::Placeholder,
        now_ms: i64,
        claim: bool,
    ) -> scarab_identity::PrincipalRecord {
        let key = (identity.provider.clone(), identity.external_id.clone());
        if let Some((id, held)) = self.identities.get(&key).cloned() {
            let refreshed = if claim {
                identity.clone()
            } else {
                scarab_identity::ProviderIdentity {
                    handle: identity.handle.clone(),
                    ..held
                }
            };
            self.identities.insert(key, (id.clone(), refreshed));
            if claim {
                if let Some(p) = self.principals.get_mut(&id) {
                    if identity.display_name.is_some() {
                        p.display_name = identity.display_name.clone();
                    }
                    p.claimed_at.get_or_insert(now_ms);
                }
            }
            return self.principals[&id].clone();
        }
        let adopt = (placeholder == scarab_identity::Placeholder::AdoptExact)
            .then(|| {
                self.principals
                    .values()
                    .find(|p| {
                        p.handle == base_handle
                            && self.placeholders.contains(&p.id)
                            && p.claimed_at.is_none()
                            && p.merged_into.is_none()
                    })
                    .map(|p| p.id.clone())
            })
            .flatten();
        let id = match adopt {
            Some(id) => {
                self.placeholders.remove(&id);
                let p = self.principals.get_mut(&id).expect("just found");
                if identity.display_name.is_some() {
                    p.display_name = identity.display_name.clone();
                }
                p.claimed_at = claim.then_some(now_ms);
                id
            }
            None => {
                let handle = (1..)
                    .map(|n| scarab_identity::handle_candidate(base_handle, n))
                    .find(|c| !self.handle_taken(c))
                    .expect("an unbounded candidate sequence always has a free handle");
                let id = self.next_id();
                self.principals.insert(
                    id.clone(),
                    scarab_identity::PrincipalRecord {
                        id: id.clone(),
                        handle,
                        display_name: identity.display_name.clone(),
                        created_at: now_ms,
                        claimed_at: claim.then_some(now_ms),
                        merged_into: None,
                        kind: scarab_identity::PrincipalKind::Person,
                    },
                );
                id
            }
        };
        self.identities.insert(key, (id.clone(), identity.clone()));
        self.principals[&id].clone()
    }

    fn pinned(&self, provider: &str, external_id: &str) -> Option<String> {
        self.identities
            .get(&(provider.to_string(), external_id.to_string()))
            .map(|(id, _)| id.clone())
    }

    fn link(
        &mut self,
        principal: &str,
        identity: &scarab_identity::ProviderIdentity,
    ) -> Result<scarab_identity::LinkOutcome, IdentityError> {
        let key = (identity.provider.clone(), identity.external_id.clone());
        let holder = self.identities.get(&key).map(|(p, _)| p.clone());
        if holder.as_deref() == Some(principal) {
            return Ok(scarab_identity::LinkOutcome::AlreadyLinked);
        }
        if let Some((_, (_, held))) = self
            .identities
            .iter()
            .find(|((prov, _), (p, _))| prov == &identity.provider && p == principal)
        {
            return Err(IdentityError::Conflict(format!(
                "you already have a {} account linked (`{}`) — unlink it first",
                identity.provider, held.handle
            )));
        }
        match holder {
            None => {
                self.identities
                    .insert(key, (principal.to_string(), identity.clone()));
                Ok(scarab_identity::LinkOutcome::Attached)
            }
            Some(from) => {
                let held = self.identities.values().filter(|(p, _)| *p == from).count();
                if held > 1 {
                    let from = self
                        .principals
                        .get(&from)
                        .map_or(from.clone(), |p| p.handle.clone());
                    return Err(IdentityError::Conflict(format!(
                        "that {} account belongs to `{from}`, which also signs in another way",
                        identity.provider
                    )));
                }
                Err(IdentityError::Issuance(
                    "merging Principals needs the Postgres adapter (one transaction across \
                     bindings, approvers, tokens and sessions)"
                        .into(),
                ))
            }
        }
    }

    fn unlink(
        &mut self,
        principal: &str,
        provider: &str,
        keep_one_of: &[&str],
    ) -> Result<(), IdentityError> {
        let mine: Vec<_> = self
            .identities
            .iter()
            .filter(|(_, (p, _))| p == principal)
            .map(|(k, _)| k.clone())
            .collect();
        let held: Vec<String> = mine.iter().map(|(prov, _)| prov.clone()).collect();
        if let Some(why) = scarab_identity::unlink_refusal(&held, provider, keep_one_of) {
            return Err(IdentityError::Conflict(why));
        }
        let Some(key) = mine.into_iter().find(|(prov, _)| prov == provider) else {
            return Err(IdentityError::Conflict(format!(
                "no {provider} account is linked"
            )));
        };
        self.identities.remove(&key);
        self.memberships
            .retain(|(_, p, prov), _| !(p == principal && prov == provider));
        Ok(())
    }

    fn replace_forge_org_memberships(
        &mut self,
        principal: &str,
        provider: &str,
        orgs: &[String],
        kept: &[String],
        now_ms: i64,
    ) {
        self.memberships.retain(|(org, p, prov), _| {
            !(p == principal && prov == provider) || kept.contains(org)
        });
        for org in orgs {
            self.memberships.insert(
                (org.clone(), principal.to_string(), provider.to_string()),
                now_ms,
            );
        }
    }

    fn replace_org_forge_members(
        &mut self,
        org: &str,
        provider: &str,
        external_ids: &[String],
        now_ms: i64,
    ) {
        let members: Vec<String> = external_ids
            .iter()
            .filter_map(|id| {
                self.identities
                    .get(&(provider.to_string(), id.clone()))
                    .map(|(p, _)| p.clone())
            })
            .collect();
        self.memberships
            .retain(|(o, p, prov), _| !(o == org && prov == provider) || members.contains(p));
        for p in members {
            // Never back, as Postgres's GREATEST.
            let seen = self
                .memberships
                .entry((org.to_string(), p, provider.to_string()))
                .or_insert(now_ms);
            *seen = (*seen).max(now_ms);
        }
    }

    fn has_forge_org_membership(&self, principal: &str, provider: &str, orgs: &[String]) -> bool {
        self.memberships
            .keys()
            .any(|(o, p, prov)| p == principal && prov == provider && orgs.contains(o))
    }

    fn forge_org_memberships(&self, org: &str) -> Vec<scarab_identity::ForgeOrgMembership> {
        self.memberships
            .iter()
            .filter(|((o, p, _), _)| {
                o == org
                    && self
                        .principals
                        .get(p)
                        .is_some_and(|r| r.merged_into.is_none())
            })
            .map(
                |((_, p, prov), seen_at)| scarab_identity::ForgeOrgMembership {
                    principal: p.clone(),
                    provider: prov.clone(),
                    seen_at: *seen_at,
                },
            )
            .collect()
    }

    /// A Principal this store never minted is refused, as Postgres's
    /// foreign key refuses it.
    fn record_org_visit(
        &mut self,
        org: &str,
        principal: &str,
        at_ms: i64,
    ) -> Result<(), IdentityError> {
        if !self.principals.contains_key(principal) {
            return Err(IdentityError::Issuance(format!(
                "no principal `{principal}`"
            )));
        }
        // Never back, as Postgres's GREATEST; the first visit is kept.
        let seen = self
            .visits
            .entry((org.to_string(), principal.to_string()))
            .or_insert((at_ms, at_ms));
        seen.1 = seen.1.max(at_ms);
        let cutoff = at_ms - scarab_identity::ORG_VISIT_RETENTION_MS;
        self.visits
            .retain(|(o, _), (_, last)| o != org || *last >= cutoff);
        Ok(())
    }

    fn org_visits(&self, org: &str, since_ms: i64) -> Vec<scarab_identity::OrgVisit> {
        self.visits
            .iter()
            .filter(|((o, p), (_, last))| {
                o == org
                    && *last >= since_ms
                    && self
                        .principals
                        .get(p)
                        .is_some_and(|r| r.merged_into.is_none())
            })
            .map(|((_, p), (first, last))| scarab_identity::OrgVisit {
                principal: p.clone(),
                first_seen_at: *first,
                last_seen_at: *last,
            })
            .collect()
    }

    fn aliases_of(&self, id: &str) -> Vec<scarab_identity::PrincipalRecord> {
        let mut out: Vec<scarab_identity::PrincipalRecord> = Vec::new();
        let mut frontier = vec![id.to_string()];
        while let Some(target) = frontier.pop() {
            for p in self.principals.values() {
                if p.merged_into.as_deref() == Some(target.as_str())
                    && !out.iter().any(|o| o.id == p.id)
                {
                    out.push(p.clone());
                    frontier.push(p.id.clone());
                }
            }
        }
        out.sort_by(|a, b| a.handle.cmp(&b.handle));
        out
    }

    fn principal(&self, id: &str) -> Option<scarab_identity::PrincipalRecord> {
        self.principals.get(id).cloned()
    }

    fn by_handle(&self, handle: &str) -> Vec<scarab_identity::PrincipalRecord> {
        if let Some(p) = self.principals.values().find(|p| p.handle == handle) {
            return vec![p.clone()];
        }
        let lower = handle.to_lowercase();
        let mut out: Vec<_> = self
            .principals
            .values()
            .filter(|p| p.handle.to_lowercase() == lower)
            .cloned()
            .collect();
        out.sort_by(|a, b| a.handle.cmp(&b.handle));
        out
    }

    fn identities_of(&self, id: &str) -> Vec<scarab_identity::ProviderIdentity> {
        let mut out: Vec<_> = self
            .identities
            .values()
            .filter(|(p, _)| p == id)
            .map(|(_, i)| i.clone())
            .collect();
        out.sort_by(|a, b| a.provider.cmp(&b.provider));
        out
    }

    fn search(
        &self,
        query: &str,
        among: &[String],
        limit: usize,
    ) -> Vec<scarab_identity::PrincipalMatch> {
        let q = query.to_lowercase();
        let mut found: Vec<(String, String)> = self
            .principals
            .values()
            .filter(|p| p.merged_into.is_none() && among.contains(&p.id))
            .filter(|p| {
                p.handle.to_lowercase().starts_with(&q)
                    || p.display_name
                        .as_deref()
                        .is_some_and(|d| d.to_lowercase().contains(&q))
                    || self
                        .identities
                        .values()
                        .any(|(pid, i)| pid == &p.id && i.handle.to_lowercase().starts_with(&q))
            })
            .map(|p| (p.handle.clone(), p.id.clone()))
            .collect();
        found.sort();
        found.truncate(limit);
        found
            .into_iter()
            .map(|(_, id)| {
                let p = &self.principals[&id];
                scarab_identity::PrincipalMatch {
                    id: id.clone(),
                    handle: p.handle.clone(),
                    display_name: p.display_name.clone(),
                    claimed: p.claimed_at.is_some(),
                    identities: self.identities_of(&id),
                }
            })
            .collect()
    }
}

impl InMemoryIdentities {
    pub fn new() -> Self {
        Self::default()
    }

    /// The store over `rbac`'s role bindings: an unlink drops the rows
    /// imported through the account it removes, as Postgres does.
    pub fn with_rbac(rbac: Arc<InMemoryRbac>) -> Self {
        Self {
            rbac: Some(rbac),
            ..Self::default()
        }
    }

    fn state(&self) -> std::sync::MutexGuard<'_, IdentitiesState> {
        self.inner.lock().unwrap()
    }

    /// A claimed Principal whose **id is its handle**, pinned to
    /// `identity`: for tests about grants and sessions that name people by
    /// readable strings. Minted ids are `p_` + 32 hex (ADR-0080).
    pub fn seed(&self, handle: &str, identity: &scarab_identity::ProviderIdentity) -> String {
        self.state().seed(handle, identity)
    }

    /// A Principal with `handle` and no identity — what migration 0093
    /// leaves for a pre-0052 binding subject that named nobody (ADR-0080 §6).
    pub fn seed_placeholder(&self, handle: &str) -> String {
        self.state().seed_placeholder(handle)
    }

    /// Make [`principal`](scarab_identity::IdentityStore::principal),
    /// [`aliases_of`](scarab_identity::IdentityStore::aliases_of) and
    /// [`identities_of`](scarab_identity::IdentityStore::identities_of) fail
    /// while `fail` holds.
    pub fn fail_reads(&self, fail: bool) {
        self.reads_fail
            .store(fail, std::sync::atomic::Ordering::SeqCst);
    }

    fn read_failure(&self) -> Result<(), IdentityError> {
        if self.reads_fail.load(std::sync::atomic::Ordering::SeqCst) {
            return Err(IdentityError::Issuance(
                "the identity store is unavailable".into(),
            ));
        }
        Ok(())
    }
}

#[async_trait]
impl scarab_identity::IdentityStore for InMemoryIdentities {
    async fn pinned(
        &self,
        provider: &str,
        external_id: &str,
    ) -> Result<Option<String>, IdentityError> {
        Ok(self.state().pinned(provider, external_id))
    }

    async fn sign_in(
        &self,
        identity: &scarab_identity::ProviderIdentity,
        base_handle: &str,
        placeholder: scarab_identity::Placeholder,
        now_ms: i64,
    ) -> Result<scarab_identity::PrincipalRecord, IdentityError> {
        Ok(self
            .state()
            .pin_or_mint(identity, base_handle, placeholder, now_ms, true))
    }

    async fn pin(
        &self,
        identity: &scarab_identity::ProviderIdentity,
        base_handle: &str,
        placeholder: scarab_identity::Placeholder,
        now_ms: i64,
    ) -> Result<scarab_identity::PrincipalRecord, IdentityError> {
        Ok(self
            .state()
            .pin_or_mint(identity, base_handle, placeholder, now_ms, false))
    }

    /// Attach / already-linked / conflict, exactly as Postgres. A **merge**
    /// is refused here: it rewrites bindings, approver lists, tokens and
    /// sessions in one transaction across tables this fake cannot see, and a
    /// fake that half-merged would let a test pass that production fails.
    async fn link(
        &self,
        principal: &str,
        identity: &scarab_identity::ProviderIdentity,
        _now_ms: i64,
        _folded: &scarab_identity::FoldedPasskey,
    ) -> Result<scarab_identity::LinkOutcome, IdentityError> {
        self.state().link(principal, identity)
    }

    async fn unlink(
        &self,
        principal: &str,
        provider: &str,
        keep_one_of: &[&str],
    ) -> Result<(), IdentityError> {
        // Lock order: identities, then the role bindings. The refusal is
        // decided and the imported rows dropped under the identities lock,
        // so a refused unlink keeps them and no other unlink interleaves.
        let mut state = self.state();
        let Some(rbac) = self.rbac.as_deref() else {
            return Err(IdentityError::Conflict(
                "this store has no role bindings to drop the imported roles from; \
                 build it with `InMemoryIdentities::with_rbac`"
                    .into(),
            ));
        };
        state.unlink(principal, provider, keep_one_of)?;
        // A row may be keyed by the handle (written before ADR-0080).
        let handle = state.principal(principal).map(|p| p.handle);
        rbac.drop_imports(principal, provider);
        if let Some(handle) = handle {
            rbac.drop_imports(&handle, provider);
        }
        Ok(())
    }

    async fn aliases_of(
        &self,
        id: &str,
    ) -> Result<Vec<scarab_identity::PrincipalRecord>, IdentityError> {
        self.read_failure()?;
        Ok(self.state().aliases_of(id))
    }

    async fn principal(
        &self,
        id: &str,
    ) -> Result<Option<scarab_identity::PrincipalRecord>, IdentityError> {
        self.read_failure()?;
        Ok(self.state().principal(id))
    }

    async fn by_handle(
        &self,
        handle: &str,
    ) -> Result<Vec<scarab_identity::PrincipalRecord>, IdentityError> {
        Ok(self.state().by_handle(handle))
    }

    async fn identities_of(
        &self,
        id: &str,
    ) -> Result<Vec<scarab_identity::ProviderIdentity>, IdentityError> {
        self.read_failure()?;
        Ok(self.state().identities_of(id))
    }

    // `identities_of_many` keeps the trait's default (one `identities_of` per
    // id), so the in-memory contract runs cover it; Postgres overrides it
    // with one query.

    async fn search(
        &self,
        query: &str,
        among: &[String],
        limit: usize,
    ) -> Result<Vec<scarab_identity::PrincipalMatch>, IdentityError> {
        Ok(self.state().search(query, among, limit))
    }

    async fn replace_forge_org_memberships(
        &self,
        principal: &str,
        provider: &str,
        orgs: &[String],
        kept: &[String],
        now_ms: i64,
    ) -> Result<(), IdentityError> {
        self.state()
            .replace_forge_org_memberships(principal, provider, orgs, kept, now_ms);
        Ok(())
    }

    async fn forge_org_memberships(
        &self,
        org: &str,
    ) -> Result<Vec<scarab_identity::ForgeOrgMembership>, IdentityError> {
        Ok(self.state().forge_org_memberships(org))
    }

    async fn replace_org_forge_members(
        &self,
        org: &str,
        provider: &str,
        external_ids: &[String],
        now_ms: i64,
    ) -> Result<(), IdentityError> {
        self.state()
            .replace_org_forge_members(org, provider, external_ids, now_ms);
        Ok(())
    }

    async fn has_forge_org_membership(
        &self,
        principal: &str,
        provider: &str,
        orgs: &[String],
    ) -> Result<bool, IdentityError> {
        Ok(self
            .state()
            .has_forge_org_membership(principal, provider, orgs))
    }

    async fn record_org_visit(
        &self,
        org: &str,
        principal: &str,
        at_ms: i64,
    ) -> Result<(), IdentityError> {
        self.state().record_org_visit(org, principal, at_ms)
    }

    async fn org_visits(
        &self,
        org: &str,
        since_ms: i64,
    ) -> Result<Vec<scarab_identity::OrgVisit>, IdentityError> {
        Ok(self.state().org_visits(org, since_ms))
    }
}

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
    /// ([`InMemoryIdentities::with_rbac`]). Native rows are untouched.
    fn drop_imports(&self, subject: &str, via: &str) {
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

/// An in-memory [`scarab_identity::OAuthStore`] with the Postgres adapter's
/// rules: a code is spent once, only before it expires and only by its
/// client, redirect and challenge; a rotation moves only the generation and
/// access token it names; one retry per rotation; a revocation happens once
/// and revokes every access token minted for the grant. Access tokens go
/// into the [`InMemoryApiTokens`] it was given.
#[derive(Default)]
pub struct InMemoryOAuth {
    state: Mutex<InMemoryOAuthState>,
    tokens: Arc<InMemoryApiTokens>,
    changes: ChangeLog,
}

#[derive(Default)]
struct InMemoryOAuthState {
    hosts: Vec<scarab_identity::OAuthClientMetadataHost>,
    /// org → its loopback-redirect switch; absent is on.
    loopback_redirects: HashMap<String, bool>,
    /// code hash → (code, consumed).
    codes: HashMap<String, (scarab_identity::OAuthAuthorizationCode, bool)>,
    grants: HashMap<String, scarab_identity::OAuthGrant>,
    /// access token id → the grant it was minted for.
    token_grants: HashMap<String, String>,
}

impl InMemoryOAuth {
    pub fn new() -> Self {
        Self::default()
    }

    /// One whose access tokens are stored in `tokens`, the store the server
    /// authenticates with.
    pub fn with_api_tokens(tokens: Arc<InMemoryApiTokens>) -> Self {
        Self {
            tokens,
            ..Self::default()
        }
    }

    /// Write the event of each change that carries one to `log`.
    pub fn record_changes_in(&self, log: Arc<InMemorySecurityEvents>) {
        self.changes.wire(log);
    }

    /// Revoke every live access token minted for one of `grant_ids`.
    fn revoke_grant_tokens(&self, st: &InMemoryOAuthState, grant_ids: &[String], now_ms: i64) {
        self.tokens.revoke_live(now_ms, |id| {
            st.token_grants
                .get(id)
                .is_some_and(|g| grant_ids.contains(g))
        });
    }
}

#[async_trait]
impl scarab_identity::OAuthStore for InMemoryOAuth {
    async fn client_metadata_hosts(
        &self,
        org: &str,
    ) -> Result<Vec<scarab_identity::OAuthClientMetadataHost>, IdentityError> {
        let mut out: Vec<_> = self
            .state
            .lock()
            .unwrap()
            .hosts
            .iter()
            .filter(|h| h.org == org)
            .cloned()
            .collect();
        out.sort_by(|a, b| a.host.cmp(&b.host));
        Ok(out)
    }

    async fn put_client_metadata_host(
        &self,
        host: &scarab_identity::OAuthClientMetadataHost,
    ) -> Result<(), IdentityError> {
        let mut st = self.state.lock().unwrap();
        if !st
            .hosts
            .iter()
            .any(|h| h.org == host.org && h.host == host.host)
        {
            st.hosts.push(host.clone());
        }
        Ok(())
    }

    async fn delete_client_metadata_host(
        &self,
        org: &str,
        host: &str,
        now_ms: i64,
    ) -> Result<bool, IdentityError> {
        let mut st = self.state.lock().unwrap();
        let before = st.hosts.len();
        st.hosts.retain(|h| !(h.org == org && h.host == host));
        if st.hosts.len() == before {
            return Ok(false);
        }
        let mut revoked = Vec::new();
        for g in st.grants.values_mut() {
            if g.org == org && g.client_host == host && g.revoked_at.is_none() {
                g.revoked_at = Some(now_ms);
                g.revoked_reason = Some("client metadata host removed".to_string());
                revoked.push(g.id.clone());
            }
        }
        self.revoke_grant_tokens(&st, &revoked, now_ms);
        Ok(true)
    }

    async fn loopback_redirects_allowed(&self, org: &str) -> Result<bool, IdentityError> {
        let st = self.state.lock().unwrap();
        Ok(st.loopback_redirects.get(org).copied().unwrap_or(true))
    }

    async fn set_loopback_redirects(
        &self,
        org: &str,
        allowed: bool,
        expected_old: bool,
        _by: &str,
        now_ms: i64,
        record: Option<&ChangeRecord>,
    ) -> Result<scarab_identity::LoopbackRedirectsSet, IdentityError> {
        let mut st = self.state.lock().unwrap();
        let old = st.loopback_redirects.get(org).copied().unwrap_or(true);
        if old != expected_old {
            return Ok(scarab_identity::LoopbackRedirectsSet {
                changed: false,
                revoked_grants: 0,
            });
        }
        let turned_off = old && !allowed;
        let live_loopback = |g: &scarab_identity::OAuthGrant| {
            g.org == org && g.revoked_at.is_none() && g.loopback_redirect != Some(false)
        };
        let ending = st
            .grants
            .values()
            .filter(|g| turned_off && live_loopback(g));
        let record = record.map(|r| r.noting("grants_revoked", ending.count().into()));
        self.changes.write(record.as_ref())?;
        st.loopback_redirects.insert(org.to_string(), allowed);
        let mut revoked = Vec::new();
        if turned_off {
            for g in st.grants.values_mut() {
                if live_loopback(g) {
                    g.revoked_at = Some(now_ms);
                    g.revoked_reason = Some("loopback redirects turned off".to_string());
                    revoked.push(g.id.clone());
                }
            }
            self.revoke_grant_tokens(&st, &revoked, now_ms);
        }
        Ok(scarab_identity::LoopbackRedirectsSet {
            changed: true,
            revoked_grants: revoked.len() as u64,
        })
    }

    async fn put_authorization_code(
        &self,
        code: &scarab_identity::OAuthAuthorizationCode,
        code_hash: &str,
    ) -> Result<(), IdentityError> {
        self.state
            .lock()
            .unwrap()
            .codes
            .insert(code_hash.to_string(), (code.clone(), false));
        Ok(())
    }

    async fn consume_authorization_code(
        &self,
        code_hash: &str,
        client_id: &str,
        redirect_uri: &str,
        code_challenge: &str,
        now_ms: i64,
    ) -> Result<Option<scarab_identity::OAuthAuthorizationCode>, IdentityError> {
        let mut st = self.state.lock().unwrap();
        match st.codes.get_mut(code_hash) {
            Some((code, consumed))
                if !*consumed
                    && code.expires_at > now_ms
                    && code.client_id == client_id
                    && code.redirect_uri == redirect_uri
                    && code.code_challenge == code_challenge =>
            {
                *consumed = true;
                Ok(Some(code.clone()))
            }
            _ => Ok(None),
        }
    }

    async fn pending_authorization_code(
        &self,
        code_hash: &str,
        client_id: &str,
        redirect_uri: &str,
        code_challenge: &str,
        now_ms: i64,
    ) -> Result<Option<scarab_identity::OAuthAuthorizationCode>, IdentityError> {
        let st = self.state.lock().unwrap();
        Ok(match st.codes.get(code_hash) {
            Some((code, false))
                if code.expires_at > now_ms
                    && code.client_id == client_id
                    && code.redirect_uri == redirect_uri
                    && code.code_challenge == code_challenge =>
            {
                Some(code.clone())
            }
            _ => None,
        })
    }

    async fn replayed_authorization_code(
        &self,
        code_hash: &str,
        client_id: &str,
        redirect_uri: &str,
        code_challenge: &str,
    ) -> Result<Option<String>, IdentityError> {
        let st = self.state.lock().unwrap();
        Ok(match st.codes.get(code_hash) {
            Some((code, true))
                if code.client_id == client_id
                    && code.redirect_uri == redirect_uri
                    && code.code_challenge == code_challenge =>
            {
                Some(code.grant_id.clone())
            }
            _ => None,
        })
    }

    async fn delete_expired_authorization_codes(&self, now_ms: i64) -> Result<u64, IdentityError> {
        let mut st = self.state.lock().unwrap();
        let before = st.codes.len();
        st.codes.retain(|_, (c, _)| c.expires_at > now_ms);
        Ok((before - st.codes.len()) as u64)
    }

    async fn put_oauth_grant(
        &self,
        grant: &scarab_identity::OAuthGrant,
    ) -> Result<bool, IdentityError> {
        let mut st = self.state.lock().unwrap();
        let allowed = st
            .loopback_redirects
            .get(&grant.org)
            .copied()
            .unwrap_or(true);
        if grant.loopback_redirect != Some(false) && !allowed {
            return Ok(false);
        }
        st.grants.insert(grant.id.clone(), grant.clone());
        Ok(true)
    }

    async fn put_oauth_access_token(
        &self,
        token: &scarab_identity::PrincipalToken,
        stored_hash: &str,
        grant_id: &str,
    ) -> Result<(), IdentityError> {
        scarab_identity::ApiTokenStore::put(self.tokens.as_ref(), token, stored_hash).await?;
        self.state
            .lock()
            .unwrap()
            .token_grants
            .insert(token.id.clone(), grant_id.to_string());
        Ok(())
    }

    async fn oauth_grant(
        &self,
        id: &str,
    ) -> Result<Option<scarab_identity::OAuthGrant>, IdentityError> {
        Ok(self.state.lock().unwrap().grants.get(id).cloned())
    }

    async fn oauth_grant_of_token(
        &self,
        token_id: &str,
    ) -> Result<Option<scarab_identity::OAuthGrant>, IdentityError> {
        let st = self.state.lock().unwrap();
        let grant = st.token_grants.get(token_id);
        Ok(grant.and_then(|id| st.grants.get(id)).cloned())
    }

    async fn oauth_grants_of(
        &self,
        principal: &str,
    ) -> Result<Vec<scarab_identity::OAuthGrant>, IdentityError> {
        let mut out: Vec<_> = self
            .state
            .lock()
            .unwrap()
            .grants
            .values()
            .filter(|g| g.principal_subject == principal)
            .cloned()
            .collect();
        out.sort_by(|a, b| b.created_at.cmp(&a.created_at).then(a.id.cmp(&b.id)));
        Ok(out)
    }

    async fn rotate_oauth_grant(
        &self,
        id: &str,
        from_generation: i64,
        previous_access_token_id: Option<&str>,
        access_token_id: &str,
        now_ms: i64,
    ) -> Result<bool, IdentityError> {
        let mut st = self.state.lock().unwrap();
        match st.grants.get_mut(id) {
            Some(g)
                if g.generation == from_generation
                    && g.revoked_at.is_none()
                    && g.access_token_id.as_deref() == previous_access_token_id =>
            {
                g.generation += 1;
                g.rotated_at = Some(now_ms);
                g.last_used_at = now_ms;
                g.access_token_id = Some(access_token_id.to_string());
                g.retried = false;
                Ok(true)
            }
            _ => Ok(false),
        }
    }

    async fn replace_oauth_grant_access_token(
        &self,
        id: &str,
        generation: i64,
        previous_access_token_id: Option<&str>,
        access_token_id: &str,
        now_ms: i64,
    ) -> Result<bool, IdentityError> {
        let mut st = self.state.lock().unwrap();
        match st.grants.get_mut(id) {
            Some(g)
                if g.generation == generation
                    && g.revoked_at.is_none()
                    && !g.retried
                    && g.access_token_id.as_deref() == previous_access_token_id =>
            {
                g.access_token_id = Some(access_token_id.to_string());
                g.last_used_at = now_ms;
                g.retried = true;
                Ok(true)
            }
            _ => Ok(false),
        }
    }

    async fn revoke_oauth_grant(
        &self,
        id: &str,
        reason: &str,
        now_ms: i64,
        record: Option<&ChangeRecord>,
    ) -> Result<Option<scarab_identity::OAuthGrant>, IdentityError> {
        let mut st = self.state.lock().unwrap();
        let revoked = match st.grants.get_mut(id) {
            Some(g) if g.revoked_at.is_none() => {
                g.revoked_at = Some(now_ms);
                g.revoked_reason = Some(reason.to_string());
                Some(g.clone())
            }
            _ => None,
        };
        if revoked.is_some() {
            self.revoke_grant_tokens(&st, &[id.to_string()], now_ms);
            self.changes.write(record)?;
        }
        Ok(revoked)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A reference that is a Principal's id finds it by id, before any
    /// handle lookup (ADR-0080): a placeholder's minted id is found.
    #[tokio::test]
    async fn lookup_principal_finds_a_principal_by_its_id() {
        let ids = InMemoryIdentities::new();
        let id = ids.seed_placeholder("old.handle");
        assert!(scarab_identity::is_principal_id(&id));
        let found = scarab_identity::lookup_principal(&ids, &id)
            .await
            .unwrap()
            .expect("the id names a Principal");
        assert_eq!(found.id, id);
        assert_eq!(found.handle, "old.handle");
    }
}
