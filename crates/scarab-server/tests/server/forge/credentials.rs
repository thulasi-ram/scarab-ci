//! ForgeConnection credentials resolve at USE-time from SecretProvider
//! (ADR-0046): the connection row carries only `credential_ref`; the material
//! lives under the reserved `_forge` org scope and never on the connection.

use scarab_forge::{ForgeConnection, ForgeKind};
use scarab_secrets::SecretScope;
use scarab_server::forge::connections_config::{
    resolve_connection_credential, CredentialOverrides,
};
use scarab_server::FORGE_CREDENTIALS_ORG;
use scarab_testkit::FakeSecrets;

fn conn(credential_ref: &str) -> ForgeConnection {
    ForgeConnection {
        id: "gh-acme".into(),
        kind: ForgeKind::GitHub,
        base_url: "https://api.github.com".into(),
        credential_ref: credential_ref.into(),
        org: None,
        installation_id: None,
        account_id: None,
        account_login: None,
    }
}

#[tokio::test]
async fn credential_material_resolves_by_handle_at_use_time() {
    let scope = SecretScope::Org {
        org: FORGE_CREDENTIALS_ORG.to_string(),
    };
    let secrets = FakeSecrets::new().with_secret(&scope, "gh-acme-app-pem", b"PEM BYTES");
    let store: Option<&dyn scarab_secrets::SecretProvider> = Some(&secrets);

    let bytes =
        resolve_connection_credential(&CredentialOverrides::new(), store, &conn("gh-acme-app-pem"))
            .await
            .expect("credential resolves");
    assert_eq!(bytes, b"PEM BYTES");

    // A dangling handle fails loudly — never a silent empty credential.
    assert!(
        resolve_connection_credential(&CredentialOverrides::new(), store, &conn("missing"))
            .await
            .is_err()
    );
}
