//! What the operator declares in configuration and Scarab then owns: forge
//! connections, and the Environments and Policies of the Helm chart.

pub(super) mod connections;
mod org_settings;

pub(crate) use connections::forge_base_url;
pub use connections::{connections_from_env, connections_without_credentials, ConnectionSpec};
pub use org_settings::org_settings_from_env;
