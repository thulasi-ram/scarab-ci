mod api;
mod broker_connections;
mod broker_proxy;
mod connection_waits;
mod connections;
mod endpoint;
mod exchange_host;
mod frame;
mod gate_connections;
mod gates;
mod install;
mod redteam_gates_r1;

use scarab_db_postgres::PostgresDb;
use scarab_identity::{OAuthGrant, OAuthStore, PrincipalToken};

/// Store `oauth` access token `token` with the grant it was minted for
/// (`grant-<token id>`), as a consent does. The grant's installation is the
/// one the token's audience names.
async fn put_granted_token(pg: &PostgresDb, token: &PrincipalToken, plaintext: &str) {
    let audience = token.audience.clone().unwrap_or_default();
    let installation_id = audience
        .split_once("/plugin-installations/")
        .and_then(|(_, rest)| rest.split('/').next())
        .unwrap_or_default()
        .to_string();
    let grant = OAuthGrant {
        id: format!("grant-{}", token.id),
        org: token.scope.org().to_string(),
        installation_id,
        endpoint_path: None,
        resource: audience,
        client_id: token.oauth_client.clone().unwrap_or_default(),
        client_host: "claude.ai".into(),
        principal_subject: token.owner_subject.clone(),
        operations: token.operations.clone().unwrap_or_default(),
        role: token.role,
        created_at: token.created_at,
        last_used_at: token.created_at,
        expires_at: token.expires_at,
        generation: 0,
        rotated_at: None,
        access_token_id: Some(token.id.clone()),
        retried: false,
        revoked_at: None,
        revoked_reason: None,
        loopback_redirect: Some(false),
    };
    assert!(OAuthStore::put_oauth_grant(pg, &grant).await.unwrap());
    OAuthStore::put_oauth_access_token(pg, token, &token.stored_hash(plaintext), &grant.id)
        .await
        .unwrap();
}
