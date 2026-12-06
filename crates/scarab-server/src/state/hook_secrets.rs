//! The cache of Forgejo connections' webhook secrets this replica holds
//! (review RT-L4). It is per-replica server state, as the delivery slots
//! are: the connection's webhook endpoint
//! ([`crate::api::forge::webhooks`]) reads a secret through it, and a
//! connection's delete drops its entry. Where a secret is stored, and how
//! it is made, is [`crate::api::forge::hooks`].

/// How long a connection's webhook secret, once read, answers its
/// endpoint without a read of the store.
const HOOK_SECRET_TTL: std::time::Duration = std::time::Duration::from_secs(60);

/// Connections whose secret the cache holds at most; past it the cache
/// starts again empty.
const HOOK_SECRET_CAP: usize = 1024;

/// The webhook secrets of Forgejo connections this replica read in the
/// last [`HOOK_SECRET_TTL`]. A post to
/// `/webhooks/forgejo/{id}` is unauthenticated until its signature is
/// checked, and each one read the connection and decrypted its secret, so
/// a client could make the server do that in a loop. Only a secret found
/// for a Forgejo connection is kept, so the entries are bounded by the
/// connections there are (and by [`HOOK_SECRET_CAP`]). A connection's
/// delete drops its entry on this replica; on another, a deleted
/// connection's secret is used for at most the TTL, and its deliveries
/// then reach no repository.
#[derive(Clone, Default)]
pub(crate) struct HookSecretCache {
    entries: std::sync::Arc<
        std::sync::Mutex<std::collections::HashMap<String, (String, std::time::Instant)>>,
    >,
}

impl HookSecretCache {
    /// `connection_id`'s secret, when read less than the TTL ago.
    pub(crate) fn get(&self, connection_id: &str) -> Option<String> {
        let entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        entries
            .get(connection_id)
            .filter(|(_, at)| at.elapsed() < HOOK_SECRET_TTL)
            .map(|(secret, _)| secret.clone())
    }

    pub(crate) fn put(&self, connection_id: &str, secret: &str) {
        let mut entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        if entries.len() >= HOOK_SECRET_CAP && !entries.contains_key(connection_id) {
            entries.clear();
        }
        entries.insert(
            connection_id.to_string(),
            (secret.to_string(), std::time::Instant::now()),
        );
    }

    pub(crate) fn forget(&self, connection_id: &str) {
        let mut entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        entries.remove(connection_id);
    }
}
