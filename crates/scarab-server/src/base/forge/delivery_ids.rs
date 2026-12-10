//! The ids webhook deliveries are recorded under (ADR-0083 §7). The
//! registry keys a delivery by forge and id; which endpoint took it is in
//! the id's prefix, so a sender holding one endpoint's secret cannot record,
//! ahead of it, the id another endpoint's delivery will be recorded under.
//! The webhook endpoints build these ids; a connection's "last delivery"
//! reads them back ([`connection_delivery_ids`]).

/// What every id the server records a delivery under during a hook move
/// starts with ([`hook_move_id`]); no sender's delivery id may (the webhook
/// endpoints refuse one).
pub(crate) const HOOK_MOVE_ID_PREFIX: &str = "hook-move:";

/// The id a delivery on connection `connection`'s endpoint is recorded
/// under (flow audit 0.14.0 L28): a sender holding one connection's secret
/// could otherwise record, ahead of it, the id of a delivery another
/// connection's Forgejo will send. The connection id is percent-encoded,
/// so it holds no `:`, and no sender's id does (the endpoints refuse one):
/// the key names one connection and one delivery, and is not a move id,
/// whatever a config-declared connection is called.
pub(crate) fn connection_try_id(connection: &str, delivery_id: &str) -> String {
    format!(
        "{}:{delivery_id}",
        scarab_forge::encode_url_component(connection)
    )
}

/// The id a registered App's delivery is recorded under: `github-app-<id>:`
/// and the delivery's id, which holds no `:`, so it names one App and one
/// delivery and is never another endpoint's id.
pub(crate) fn app_try_id(app_id: u64, delivery_id: &str) -> String {
    format!("github-app-{app_id}:{delivery_id}")
}

/// The id both copies of one event are recorded under while connection
/// `connection`'s hook moves off the shared endpoint: `hex` is the digest of
/// the event's kind and payload.
pub(crate) fn hook_move_id(connection: &str, hex: &str) -> String {
    format!("{HOOK_MOVE_ID_PREFIX}{connection}:{hex}")
}

/// The ids `conn`'s deliveries are recorded under (flow audit 0.18.0 L6),
/// for its "last delivery": a registered GitHub App's ([`app_try_id`]),
/// whichever of its installations a delivery is for; the sender's id alone
/// on `/webhooks/github` for the server's App and token connections, so
/// those share one; a Forgejo connection's own endpoint
/// ([`connection_try_id`]) and its hook moves ([`hook_move_id`]). A delivery
/// to the shared `/webhooks/forgejo` names no connection and counts for
/// none.
pub(crate) fn connection_delivery_ids(
    conn: &scarab_forge::ForgeConnection,
) -> scarab_forge::DeliveryIds {
    let prefixes = match conn.kind {
        scarab_forge::ForgeKind::GitHub => match scarab_forge::github_app_of(conn) {
            Some(app) => vec![app_try_id(app, "")],
            None => vec![String::new()],
        },
        scarab_forge::ForgeKind::Forgejo => {
            vec![connection_try_id(&conn.id, ""), hook_move_id(&conn.id, "")]
        }
    };
    scarab_forge::DeliveryIds::new(prefixes)
}
