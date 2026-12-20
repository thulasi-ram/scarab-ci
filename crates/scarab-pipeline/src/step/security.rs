//! The privilege a Step asks for above the restricted baseline, and the
//! sandbox it may run in.

use super::is_false;
use serde::{Deserialize, Serialize};

/// The privilege escalation a step requests above the hardened "restricted"
/// baseline (ADR-0039). This is the author's *request*; the Environment's
/// whitelist decides what is actually admitted.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StepSecurity {
    /// Run as uid 0 (opt out of the baseline `runAsNonRoot`). Self-service —
    /// root inside the caps-dropped, unprivileged, seccomp-confined sandbox does
    /// not escape it.
    #[serde(default, skip_serializing_if = "is_false")]
    pub run_as_root: bool,
    /// Run as this uid, for an image whose default user is root but whose
    /// program runs as any user. A non-zero uid is not a grant: the
    /// container still runs as non-root. `0` asks for root and is the same
    /// request as [`run_as_root`](Self::run_as_root) (see
    /// [`runs_as_root`](Self::runs_as_root)); the two cannot both be set.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_as_user: Option<u32>,
    /// Linux capabilities to add (e.g. `NET_ADMIN`). Governed: each must be
    /// whitelisted for the image digest by the Environment admin.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub add_capabilities: Vec<String>,
    /// Run as a privileged container. Governed and digest-keyed forever — the
    /// node-escape hammer.
    #[serde(default, skip_serializing_if = "is_false")]
    pub privileged: bool,
    /// The sandbox this Step runs in (ADR-0018, amendment of 2026-11-12).
    /// Only a Step from an installed library may ask for one, and Run
    /// creation admits it only when the org trusts that library's source
    /// for the sandbox. It cannot be combined with `run_as_root`,
    /// `run_as_user`, `add_capabilities` or `privileged`. Not an ADR-0039 grant:
    /// [`is_baseline`](Self::is_baseline) does not count it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sandbox: Option<Sandbox>,
}

impl StepSecurity {
    /// Does this request any escalation at all? A non-zero
    /// [`run_as_user`](Self::run_as_user) is not one.
    pub fn is_baseline(&self) -> bool {
        !self.runs_as_root() && !self.privileged && self.add_capabilities.is_empty()
    }

    /// Whether the Step asks to run as uid 0, by `run_as_root: true` or by
    /// `run_as_user: 0`. Both are the one `run-as-root` request: admission,
    /// Policies and the executor read this, never the two fields.
    pub fn runs_as_root(&self) -> bool {
        self.run_as_root || self.run_as_user == Some(0)
    }

    /// The non-zero uid the Step names, which the executor sets as the
    /// container's `runAsUser`. `None` for `run_as_user: 0`, which is
    /// [`runs_as_root`](Self::runs_as_root) and reaches the executor only as
    /// an admitted `run-as-root` grant.
    pub fn non_root_uid(&self) -> Option<u32> {
        self.run_as_user.filter(|&uid| uid != 0)
    }
}

/// A sandbox a Step may run in (ADR-0018, amendment of 2026-11-12). Each
/// value is a fixed Pod shape the executor applies; an author picks one by
/// name and sets nothing else.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Sandbox {
    /// What rootless BuildKit needs: uid 1000, not root, not privileged,
    /// privilege escalation allowed (for the setuid `newuidmap`), seccomp
    /// `Unconfined` and AppArmor `unconfined`.
    #[serde(rename = "rootless-buildkit")]
    RootlessBuildkit,
}

impl Sandbox {
    /// The name an author writes, and the one Policies read.
    pub fn as_str(self) -> &'static str {
        match self {
            Sandbox::RootlessBuildkit => "rootless-buildkit",
        }
    }
}
