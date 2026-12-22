//! What the chart did about the cloud's node metadata service (git-bug
//! dc03e80), as the operator reads it at start: whether its NetworkPolicy
//! closes the service to the Pods of Runs, and to which orgs' it stays open.

use super::error::ConfigError;

/// `SCARAB_NODE_METADATA` and `SCARAB_NODE_METADATA_ORGS`, which the chart
/// sets from `scarab.nodeMetadata`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct NodeMetadata {
    /// `blocked` (`true`) or `open` (`false`). `None` when unset: an install
    /// without the chart, whose network Scarab knows nothing about.
    pub blocked: Option<bool>,
    /// The orgs whose Pods may reach the service, as the operator wrote
    /// them. The k8s executor labels their Pods.
    pub orgs: Vec<String>,
}

impl NodeMetadata {
    pub(super) fn from_env(env: &impl Fn(&str) -> Option<String>) -> Result<Self, ConfigError> {
        let blocked = match env("SCARAB_NODE_METADATA").as_deref().map(str::trim) {
            None | Some("") => None,
            Some("blocked") => Some(true),
            Some("open") => Some(false),
            Some(other) => return Err(ConfigError::InvalidNodeMetadata(other.to_string())),
        };
        let orgs = env("SCARAB_NODE_METADATA_ORGS")
            .unwrap_or_default()
            .split(',')
            .map(str::trim)
            .filter(|o| !o.is_empty())
            .map(str::to_string)
            .collect();
        Ok(Self { blocked, orgs })
    }

    /// The startup report's line. It says what the chart rendered and not
    /// that the service is out of reach: a cluster whose network does not
    /// enforce NetworkPolicy ignores the policy, and Scarab does not check.
    pub(super) fn report(&self) -> String {
        match self.blocked {
            None => "node metadata: SCARAB_NODE_METADATA is not set, so Scarab does not know \
                     whether a step can reach the cloud's node metadata service and take the \
                     node's role"
                .to_string(),
            Some(false) => "node metadata: open, a step can take the cloud role of the node it \
                            runs on (scarab.nodeMetadata.block is false)"
                .to_string(),
            Some(true) => {
                let except = if self.orgs.is_empty() {
                    String::new()
                } else {
                    format!(", except the Pods of {}", self.orgs.join(", "))
                };
                format!(
                    "node metadata: a NetworkPolicy closes the cloud's node metadata addresses \
                     to step Pods{except}. It works only when the cluster's network enforces \
                     NetworkPolicy, which Scarab did not check"
                )
            }
        }
    }
}
