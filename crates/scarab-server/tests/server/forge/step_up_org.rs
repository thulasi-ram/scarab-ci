//! The step-up guard reads a connection request's `org` as the handler does:
//! trimmed (flow audit C15). It read it as sent, so a confirmation for
//! `{"org": " acme"}` was recorded under ` acme`, an Org that does not exist,
//! while the connection was made for `acme`.

use std::sync::Arc;

use serde_json::json;

use scarab_testkit::InMemoryDb;

use crate::step_up_harness::*;

#[tokio::test]
async fn a_connection_confirmation_is_recorded_under_the_org_the_handler_uses() {
    let h = harness_with(|st| st.with_forge_connections(Arc::new(InMemoryDb::new())));
    let s = h.browser_session(owner("amy")).await;
    let mut soft = passkey();
    h.enroll(&s, &mut soft, "Laptop").await;
    h.open_window(&s, &mut soft).await;

    let (st, b) = h
        .cookie(
            "POST",
            "/v1/connections",
            Some(json!({
                "org": " acme ",
                "kind": "forgejo",
                "base_url": "https://git.acme.test",
                "credential": "t",
            })),
            &s,
        )
        .await;
    assert_eq!(st.as_u16(), 201, "{b}");
    let authorised = h.events_of("op.authorised");
    let last = authorised.last().expect("op.authorised recorded");
    assert_eq!(last.op.as_deref(), Some("connection.create"));
    assert_eq!(last.org.as_deref(), Some("acme"));
}
