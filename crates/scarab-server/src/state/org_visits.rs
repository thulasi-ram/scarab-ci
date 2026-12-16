//! Who opened an org: a person signed in through the browser who reads the
//! org's repositories, a repository's Runs or a Run is recorded for the
//! org's admins, who list the people among them that hold no role
//! (`GET /v1/orgs/{org}/visitors`). Opening an org grants nothing.
//!
//! The page that polls a Run asks every second or so, so each replica tries
//! a person and org at most once every [`ORG_VISIT_WINDOW_MS`] and answers
//! every other request from memory without touching the store.

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::Duration;

use scarab_identity::Role;

use crate::auth::Caller;
use crate::state::AppState;

/// How long a replica waits before it tries again to record the same person
/// opening the same org: 15 minutes, so a listed time can be up to 15
/// minutes early.
pub(crate) const ORG_VISIT_WINDOW_MS: i64 = 15 * 60 * 1000;

/// How long the visit's write may take before the request goes on without
/// it: a slow store must not hold up the page.
const ORG_VISIT_WRITE_TIMEOUT: Duration = Duration::from_secs(2);

/// When this replica last tried to record each (Principal id, org), in
/// milliseconds. Entries older than the window are dropped whenever one is
/// added, so the map holds only the pairs tried in the last 15 minutes.
#[derive(Default)]
pub(crate) struct OrgVisits {
    noted: Mutex<HashMap<(String, String), i64>>,
}

impl OrgVisits {
    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<(String, String), i64>> {
        self.noted.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Take the pair's turn at `now_ms`: `true` when no request took it in
    /// the window before, and then it is taken, under one lock, so of two
    /// requests at once only one goes on. Drops every entry past the window.
    fn claim(&self, key: (String, String), now_ms: i64) -> bool {
        let mut noted = self.lock();
        if noted
            .get(&key)
            .is_some_and(|at| now_ms - at < ORG_VISIT_WINDOW_MS)
        {
            return false;
        }
        noted.retain(|_, at| now_ms - *at < ORG_VISIT_WINDOW_MS);
        noted.insert(key, now_ms);
        true
    }

    /// Give back the turn taken at `at_ms`, so the next request tries
    /// again; a turn taken since is kept.
    fn release(&self, key: &(String, String), at_ms: i64) {
        let mut noted = self.lock();
        if noted.get(key) == Some(&at_ms) {
            noted.remove(key);
        }
    }
}

impl AppState {
    /// Record that `caller` opened `org`, when the caller is a person in a
    /// browser session whose server-wide role is at most Viewer (everyone
    /// who signs in is a Viewer; a configured owner is not listed) and `org`
    /// is an org this server knows, spelled exactly. A token, a Bearer
    /// session or the dev-insecure caller records nothing.
    ///
    /// Each (person, org) is tried at most once every 15 minutes on this
    /// replica, whatever the outcome: an org the server does not know, or a
    /// failed org list, is not asked about again until then. A failed or
    /// slow write (over 2 seconds) is logged and gives the turn back, so a
    /// later request tries again; the request goes on either way.
    pub(crate) async fn note_org_visit(&self, caller: &Caller, org: &str) {
        if !caller.is_browser_session() || caller.principal.roles.iter().any(|r| *r > Role::Viewer)
        {
            return;
        }
        let (Some(identities), Some(connections)) =
            (self.identities.as_deref(), self.connections.as_deref())
        else {
            return;
        };
        let now_ms = self.clock.now().await.0;
        let key = (caller.principal.subject.clone(), org.to_string());
        if !self.org_visits.claim(key.clone(), now_ms) {
            return;
        }
        match connections.list_orgs().await {
            Ok(orgs) if orgs.iter().any(|o| o == org) => {}
            Ok(_) => return,
            Err(e) => {
                tracing::warn!(error = %e, org, "listing orgs to record a visit");
                return;
            }
        }
        let write = identities.record_org_visit(org, &caller.principal.subject, now_ms);
        match tokio::time::timeout(ORG_VISIT_WRITE_TIMEOUT, write).await {
            Ok(Ok(())) => {}
            Ok(Err(e)) => {
                tracing::warn!(error = %e, org, "recording an org visit");
                self.org_visits.release(&key, now_ms);
            }
            Err(_) => {
                tracing::warn!(org, "recording an org visit took over 2 seconds");
                self.org_visits.release(&key, now_ms);
            }
        }
    }
}
