//! The durability label each CAS PUT carries, and the plan that assigns one
//! to every hash of a drain.

/// The durability-label header on CAS PUTs (ADR-0067 part 6). Duplicated from
/// `scarab_server::workspaced` as a literal for the same reason as the token
/// header below: this crate speaks HTTP to the Depot without linking the
/// server, and the acceptance tests drive both ends of the wire.
pub(crate) const DURABILITY_HEADER: &str = "x-scarab-durability";

/// One PUT's durability label (ADR-0067 part 6): what of a drain the Depot
/// streams into the fence's pack (`Durable`) versus keeps warm-only,
/// unpromised and evictable (`CacheOnly`).
///
/// `CacheDir` (git-bug 12e2f6b) is content under a declared cache dir: on the
/// wire it is `cache-only` like any scratch, but the drain sends it to the
/// Cache's **home** Depot replica instead of the ClusterIP, so the save lands
/// whole on the one replica a later restore asks. `CacheOnly` keeps covering
/// the rest of the scratch (the remainder of a pruned `outputs:` drain), which
/// nothing restores, so it has no home.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Label {
    Durable,
    CacheOnly,
    CacheDir,
}

impl Label {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Label::Durable => "durable",
            Label::CacheOnly | Label::CacheDir => "cache-only",
        }
    }
}

/// Where a drain's cache-dir content went (git-bug 12e2f6b) — reported so
/// the drain's log line says whether the save can hit.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum CacheSaveRoute {
    /// No home was given (replica count 1, or no cache dir present): every
    /// PUT went through the one service URL, as before homes existed.
    #[default]
    Service,
    /// Every cache-dir PUT went to the home replica.
    Home,
    /// The home could not be reached; the remaining cache-dir PUTs went
    /// through the service URL. The save is then spread across replicas and a
    /// later restore from the home misses — slower, never a failed Step.
    FellBack(String),
}

/// How a scan's uploads are labelled — decided BEFORE anything is uploaded,
/// because the Depot cannot infer the trim from arriving trees (children
/// first, root last — ADR-0067 part 6) while the pod has the whole tree in
/// hand from the scan.
pub(crate) enum LabelPlan {
    /// The feed-path ingest: no labels at all — the Depot's fence-dependent
    /// absent-header default carries it (fenced = durable, fenceless =
    /// cache-only), and there is no drain here to pack anything.
    Unlabelled,
    /// A drain with no `outputs:`: the whole closure is the publish.
    AllDurable,
    /// A drain trimmed by `outputs:`: the pruned closure's addresses (bare
    /// hex, trees and blobs alike) are durable, everything else is scratch.
    Pruned(std::collections::HashSet<String>),
}

impl LabelPlan {
    pub(crate) fn label_of(&self, hash: &str) -> Option<Label> {
        match self {
            LabelPlan::Unlabelled => None,
            LabelPlan::AllDurable => Some(Label::Durable),
            LabelPlan::Pruned(durable) => Some(if durable.contains(hash) {
                Label::Durable
            } else {
                Label::CacheOnly
            }),
        }
    }
}
