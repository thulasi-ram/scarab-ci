//! The handlers of the public API, grouped by area. `serve::routes` registers
//! them; nothing below this layer calls them.

pub mod auth;
/// Cloud identities (ADR-0090): the named cloud roles a Step may ask for.
pub mod cloud_identities;
pub mod forge;
/// The groups an Environment's approvers may name: an org's own and its
/// forge's teams.
pub mod groups;
/// Org-installed libraries (ADR-0076): fetch, install, trust, yank.
pub mod libraries;
/// ADR-0071: the org-level Environment — its admin and read API.
pub mod org_environments;
/// Plugins (ADR-0072, ADR-0086): installations, endpoints, their OAuth
/// server, the gate API and the PluginApi middleware.
pub mod plugin;
/// ADR-0075: the Policy API — org Policies, Project typed settings, the
/// decision logs and the policy test API.
pub mod policies;
/// An org's Diagnoses and their Repairs (git-bug 38f1443).
pub mod repairs;
/// What an org's repositories set differently from it, as a list and as CSV.
/// Runs: create, read, logs, rerun, gates, results and the Run page views.
pub mod runs;
/// A Project's cron schedules and their fires.
pub mod schedules;
/// Secrets: writing, listing and deleting them, their coverage matrix, and
/// the leak check that compares pasted text with them.
pub mod secrets;
/// Step-up (ADR-0073): the passkey ceremonies, confirmation requests, the
/// security event log, passkey resets and the guard middleware.
pub mod step_up;
pub mod system;
