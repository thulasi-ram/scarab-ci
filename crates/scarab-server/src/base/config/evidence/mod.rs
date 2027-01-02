//! What the server tells others about itself, and where: events to the address
//! an operator names, metrics on a port of their own, and who read what in its
//! own log. The privacy notice says what it records about people.

mod access_log;
mod event_webhook;
mod metrics_listener;
/// The privacy notice the sign-in page links to.
pub(super) mod privacy_notice;

pub use access_log::AccessLog;
pub use event_webhook::{EventWebhook, SigningKey};
pub(super) use metrics_listener::from_env as metrics_addr_from_env;
