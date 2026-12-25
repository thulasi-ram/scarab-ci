//! One check of a connection's Projects at a time for each Org on this
//! replica (`POST /v1/orgs/{org}/diagnoses/bulk-moves`). A check asks the
//! forge about 20 repositories, so several at once would spend the forge's
//! rate limit, which the Org's Runs need too.

use std::collections::HashSet;
use std::sync::{Arc, Mutex};

/// The Orgs whose Projects this replica is checking now.
#[derive(Default)]
pub(crate) struct MoveChecks {
    orgs: Arc<Mutex<HashSet<String>>>,
}

impl MoveChecks {
    /// `org`'s turn, held until it is dropped; `None` while another check
    /// holds it. Never waits.
    pub(crate) fn try_begin(&self, org: &str) -> Option<MoveCheck> {
        let mut orgs = self.orgs.lock().unwrap_or_else(|e| e.into_inner());
        orgs.insert(org.to_string()).then(|| MoveCheck {
            orgs: Arc::clone(&self.orgs),
            org: org.to_string(),
        })
    }
}

/// A check in progress. Dropping it, also when the client went away, lets
/// the Org check again.
pub(crate) struct MoveCheck {
    orgs: Arc<Mutex<HashSet<String>>>,
    org: String,
}

impl Drop for MoveCheck {
    fn drop(&mut self) {
        let mut orgs = self.orgs.lock().unwrap_or_else(|e| e.into_inner());
        orgs.remove(&self.org);
    }
}
