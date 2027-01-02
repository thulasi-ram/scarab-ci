//! The forge registry's stores: forge connections and the repositories
//! bound through them, the GitHub Apps Orgs registered for their
//! connections, and the Diagnoses of their repositories.

/// `ForgeConnectionStore`: forge connections, their orgs and bound repos.
mod connections;
/// `DeclaredConnectionStore`: the `connections:` block, written whole.
mod declared;
/// `DiagnosisStore` (git-bug 38f1443): Diagnoses, and the transaction a
/// Repair is.
mod diagnoses;
/// `GithubAppStore`: the GitHub Apps Orgs registered (git-bug 0765b19).
mod github_apps;
/// The roles the forge gave in an Org: what ends with its last connection.
mod given_roles;
/// Everything the repositories of an Org set for themselves, and who changed it
/// last.
pub(crate) mod repository_settings;
