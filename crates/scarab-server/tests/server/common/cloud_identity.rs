//! The cloud identity signer (ADR-0090) the tests share.

use std::sync::Arc;

use rsa::pkcs8::{EncodePrivateKey, LineEnding};
use scarab_cloud_identity::signing::{
    ca_certificate, CertificateAuthority, CloudIdentitySigner, TokenIssuer, TokenKeys,
};

/// The two primes of the tests' 2048-bit token key. Not a secret: nothing
/// outside the tests trusts it. It is fixed because a debug build takes
/// seconds to find the primes `identity keygen` would, in every test.
const P: &str = "cdb52822a48428cc371ed1a0ab3886404193ee83b60921d10bdc7e06d21a15f8\
                 c5d8641b6108979503901478cababc73ddfe29a67540ce55ecdad2b6e7582905\
                 5c0c102e72fc59704d9308ba06fe42b46e2cd8ce756dafb33284175949c8a705\
                 cf06c1c0399ba8b855db69e3fd46236692f1f8cc436f6dbcaf28c31264fce6c1";
const Q: &str = "f52da8232bcb617721cc9d2cc16647fd959d044812e34bf5f855c04a32372d94\
                 d922bdc40797b501487504fcadfae07dfc9969fa2d5c9535b8c926c388b57bd1\
                 7ac8600c12bee0e646df9cebb5c762210f473995302a1818ab56b29642a1adc4\
                 164c3cca7c90e29ef64423cd41c1dfcaa887bf4ff66ea2baeb153d3171a7e089";

/// A signer for `https://scarab.example`, with a CA of its own.
pub fn signer() -> Arc<CloudIdentitySigner> {
    let prime = |hex: &str| rsa::BigUint::parse_bytes(hex.as_bytes(), 16).unwrap();
    let token_key = rsa::RsaPrivateKey::from_p_q(prime(P), prime(Q), 65_537u32.into())
        .unwrap()
        .to_pkcs8_pem(LineEnding::LF)
        .unwrap();
    let ca_key = rcgen::KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256)
        .unwrap()
        .serialize_pem();
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64;
    let ca = ca_certificate(&ca_key, "test", now, [1; 16]).unwrap();
    Arc::new(CloudIdentitySigner::new(
        TokenIssuer::parse("https://scarab.example").unwrap(),
        TokenKeys::from_pem(&token_key).unwrap(),
        CertificateAuthority::from_pem(&ca, &ca_key).unwrap(),
    ))
}
