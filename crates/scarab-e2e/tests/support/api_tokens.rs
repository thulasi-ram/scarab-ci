//! API tokens put straight into the release's Postgres, for the cases where
//! nobody signs in with a browser.

use std::io::Read as _;
use std::time::{SystemTime, UNIX_EPOCH};

use scarab_identity::{PrincipalToken, PrincipalTokenKind, Role, Scope, API_TOKEN_PREFIX};

pub const HOUR_MS: i64 = 60 * 60 * 1000;

pub fn now_ms() -> i64 {
    let now = SystemTime::now().duration_since(UNIX_EPOCH);
    now.expect("clock").as_millis() as i64
}

/// 32 hex characters no one can guess: the tokens work until they expire.
pub fn random_hex() -> String {
    let mut bytes = [0u8; 16];
    std::fs::File::open("/dev/urandom")
        .and_then(|mut f| f.read_exact(&mut bytes))
        .expect("read /dev/urandom");
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// What the holder of a new API token sends.
pub fn secret() -> String {
    format!("{API_TOKEN_PREFIX}{}", random_hex())
}

/// An API token of `person` for an hour, as they would mint one for
/// themselves.
pub fn api_token(person: &str, org: &str, role: Role, name: &str) -> PrincipalToken {
    let now = now_ms();
    PrincipalToken {
        id: format!("e2e-{}", random_hex()),
        name: name.into(),
        owner_subject: person.into(),
        scope: Scope::Org(org.into()),
        role,
        expires_at: now + HOUR_MS,
        created_by: person.into(),
        created_at: now,
        last_used_at: None,
        use_count: 0,
        revoked_at: None,
        kind: PrincipalTokenKind::Issued,
        operations: None,
        audience: None,
        oauth_client: None,
    }
}
