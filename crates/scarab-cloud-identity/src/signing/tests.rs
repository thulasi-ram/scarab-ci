//! The signing rules, checked the way a cloud checks what it is given: a
//! token against the JWKS, a certificate against the CA.

use super::*;
use crate::{CloudIdentityId, CloudIdentityName, CloudIdentityService};
use jsonwebtoken::{Algorithm, DecodingKey, Validation};
use rcgen::{CertificateParams, KeyPair, PKCS_ECDSA_P256_SHA256, PKCS_ECDSA_P384_SHA384};
use rsa::pkcs8::{EncodePrivateKey, LineEnding};
use scarab_secrets::SecretScope;
use x509_parser::prelude::*;

const ISSUER: &str = "https://scarab.example";
const NOW: i64 = 1_800_000_000;
/// Past 2^53: a claim that is a JSON number would lose its last digit.
const REPOSITORY_ID: u64 = 9_007_199_254_740_993;

fn rsa_pem(bits: usize) -> String {
    rsa::PrivateKey::new(&mut getrandom::SysRng, bits)
        .unwrap()
        .to_pkcs8_pem(LineEnding::LF)
        .unwrap()
        .to_string()
}

fn identity(form: CloudIdentityForm) -> CloudIdentity {
    let service = match form {
        CloudIdentityForm::Token => {
            CloudIdentityService::new(form, Some("sts.example".into()), None, None)
        }
        CloudIdentityForm::Certificate => {
            CloudIdentityService::new(form, None, Some("aws".into()), None)
        }
    }
    .unwrap();
    CloudIdentity {
        only_library: None,
        usable_before_approval: false,
        id: CloudIdentityId::from_random_bytes([7; 24]),
        scope: SecretScope::Org { org: "acme".into() },
        name: CloudIdentityName::parse("deploy").unwrap(),
        service,
        created_at: 1,
        updated_at: 1,
        created_by: "amy".into(),
    }
}

/// [`identity`] with the targets `data` and `web`, `data` chosen.
fn identity_for_data(form: CloudIdentityForm) -> CloudIdentity {
    let (plugin, targets) = match form {
        CloudIdentityForm::Token => (
            None,
            serde_json::json!({
                "data": {"audience": "sts.example"},
                "web": {"audience": "web.example"}
            }),
        ),
        CloudIdentityForm::Certificate => (
            Some("aws".into()),
            serde_json::json!({"data": {"role": "data"}, "web": {"role": "web"}}),
        ),
    };
    let service = CloudIdentityService::with_targets(form, plugin, targets).unwrap();
    CloudIdentity {
        service: service.for_target(Some("data")).unwrap(),
        ..identity(form)
    }
}

fn step(environment: CredentialEnvironment) -> CredentialStep {
    CredentialStep {
        org: "acme".into(),
        project: "web".into(),
        repository_id: Some(REPOSITORY_ID),
        environment,
        run_id: "r1".into(),
        attempt: "a1".into(),
        step_id: "deploy".into(),
    }
}

fn prod() -> CredentialEnvironment {
    CredentialEnvironment::Admitted {
        id: prod_id(),
        name: "prod".into(),
    }
}

fn prod_id() -> EnvironmentId {
    EnvironmentId::from_random_bytes([3; 24])
}

/// A CA key and its certificate, from the helper `keygen` uses.
fn ca() -> (String, String) {
    let key = KeyPair::generate_for(&PKCS_ECDSA_P256_SHA256)
        .unwrap()
        .serialize_pem();
    let cert = ca_certificate(&key, "test", NOW, [9; 16]).unwrap();
    (cert, key)
}

fn signer(token_pem: &str) -> CloudIdentitySigner {
    let (cert, key) = ca();
    CloudIdentitySigner::new(
        TokenIssuer::parse(ISSUER).unwrap(),
        TokenKeys::from_pem(token_pem).unwrap(),
        CertificateAuthority::from_pem(&cert, &key).unwrap(),
    )
}

/// `token`'s claims, once it verifies against the JWKS key its header
/// names, as a cloud verifies it (the clock checks left out: the token is
/// signed at a fixed time).
fn verified_claims(token: &str, jwks: &serde_json::Value) -> serde_json::Value {
    let kid = jsonwebtoken::decode_header(token).unwrap().kid.unwrap();
    let key = jwks["keys"]
        .as_array()
        .unwrap()
        .iter()
        .find(|k| k["kid"] == kid.as_str())
        .unwrap_or_else(|| panic!("the JWKS lists the key `{kid}`: {jwks}"));
    let mut validation = Validation::new(Algorithm::RS256);
    validation.set_audience(&["sts.example"]);
    validation.set_issuer(&[ISSUER]);
    validation.validate_exp = false;
    validation.validate_nbf = false;
    let decoding =
        DecodingKey::from_rsa_components(key["n"].as_str().unwrap(), key["e"].as_str().unwrap())
            .unwrap();
    jsonwebtoken::decode::<serde_json::Value>(token, &decoding, &validation)
        .unwrap()
        .claims
}

/// A token verifies against the exported JWKS and says who it is for: the
/// identity id as `sub`, the audience, 10 minutes of life, and the Step,
/// with the Environment by id. Kills: a `sub` that is the name (guessable,
/// and the same for a new identity of the name), the Environment by name
/// (a new `prod` would inherit trust), a longer lifetime, a repository id
/// that is a number, a target's name in a token of an identity with none, or
/// missing from one of an identity that has them.
#[test]
fn a_token_names_the_identity_and_the_environment_id() {
    let signer = signer(&rsa_pem(2048));
    let id = identity(CloudIdentityForm::Token);
    let token = signer.sign_token(&id, &step(prod()), NOW, [1; 16]).unwrap();
    assert_eq!(token.expires_at, NOW + 600);
    let claims = verified_claims(&token.jwt, &signer.trust().jwks);
    assert_eq!(claims["iss"], ISSUER);
    assert_eq!(claims["sub"], id.id.as_str());
    assert_eq!(claims["aud"], "sts.example");
    assert_eq!(claims["iat"], NOW);
    assert_eq!(claims["nbf"], NOW);
    assert_eq!(claims["exp"], NOW + 600);
    assert!(claims["jti"].as_str().is_some_and(|j| !j.is_empty()));
    assert_eq!(
        claims["scarab"],
        serde_json::json!({
            "org": "acme",
            "project": "web",
            "repository_id": "9007199254740993",
            "environment": prod_id().as_str(),
            "environment_name": "prod",
            "run_id": "r1",
            "attempt": "a1",
            "step_id": "deploy",
        })
    );

    let other = signer.sign_token(&id, &step(prod()), NOW, [2; 16]).unwrap();
    assert_ne!(
        verified_claims(&other.jwt, &signer.trust().jwks)["jti"],
        claims["jti"],
        "each token has its own id"
    );

    let for_data = signer
        .sign_token(
            &identity_for_data(CloudIdentityForm::Token),
            &step(prod()),
            NOW,
            [3; 16],
        )
        .unwrap();
    let of_data = verified_claims(&for_data.jwt, &signer.trust().jwks);
    assert_eq!(
        of_data["sub"], claims["sub"],
        "one subject for every target"
    );
    assert_eq!(of_data["scarab"]["target"], "data");
}

/// With no Environment the claim is `none` and no name is sent; with no
/// recorded repository id there is no claim for it. Kills: an empty string
/// or a missing Environment claim, which a trust condition may treat as
/// matching anything; a placeholder repository id, which every repository
/// without one would share.
#[test]
fn a_token_with_no_environment_says_none() {
    let signer = signer(&rsa_pem(2048));
    let token = signer
        .sign_token(
            &identity(CloudIdentityForm::Token),
            &CredentialStep {
                repository_id: None,
                ..step(CredentialEnvironment::None)
            },
            NOW,
            [1; 16],
        )
        .unwrap();
    let scarab = &verified_claims(&token.jwt, &signer.trust().jwks)["scarab"];
    assert_eq!(scarab["environment"], NO_ENVIRONMENT);
    assert!(scarab.get("environment_name").is_none(), "{scarab}");
    assert!(scarab.get("repository_id").is_none(), "{scarab}");
}

/// ADR 0107: an identity usable before approval says so in its token and its
/// certificate, and names the Environment in no other field, so that a trust
/// rule for approved Steps, which may pin the Environment's id or its name
/// alone, never matches. The words are spelled out here: a trust rule in a
/// cloud pins them.
/// Kills: the plain id in either form, the name left in the token, and a
/// change of the words, which would lock every such Step out.
#[test]
fn an_identity_usable_before_approval_never_looks_approved() {
    let signer = signer(&rsa_pem(2048));
    let marked = |form| CloudIdentity {
        usable_before_approval: true,
        ..identity(form)
    };
    let (id, name) = (prod_id(), "prod-eu");
    let governed = Some((&id, name));
    let says = format!("before-approval-{}", id.as_str());

    let token = marked(CloudIdentityForm::Token);
    let of = step(token.credential_environment(governed));
    let signed = signer.sign_token(&token, &of, NOW, [1; 16]).unwrap();
    let claims = verified_claims(&signed.jwt, &signer.trust().jwks);
    assert_eq!(claims["scarab"]["environment"], says);
    let text = claims.to_string();
    assert!(!text.contains(&format!("\"{}\"", id.as_str())), "{text}");
    assert!(!text.contains(name), "{text}");

    let certificate = marked(CloudIdentityForm::Certificate);
    let of = step(certificate.credential_environment(governed));
    let key = KeyPair::generate_for(&PKCS_ECDSA_P256_SHA256).unwrap();
    let csr = CertificateParams::default()
        .serialize_request(&key)
        .unwrap();
    let signed = signer
        .sign_certificate(&certificate, &of, csr.der(), NOW, [1; 16])
        .unwrap();
    let (_, leaf) = parse_x509_certificate(&signed.der).unwrap();
    let units: Vec<&str> = leaf
        .subject()
        .iter_organizational_unit()
        .map(|a| a.as_str().unwrap())
        .collect();
    assert_eq!(units, [says.as_str()]);
}

/// Two keys: the first signs, both are published, the signing key first.
/// Kills: signing with the last key (a key change would sign with a key no
/// cloud has yet), or a JWKS without the next key.
#[test]
fn the_first_token_key_signs_and_every_key_is_published() {
    let first = rsa_pem(2048);
    let second = rsa_pem(2048);
    let keys =
        TokenKeys::from_pem(&format!("the current key\n{first}the next key\n{second}")).unwrap();
    let jwks = keys.jwks();
    let listed = jwks["keys"].as_array().unwrap();
    assert_eq!(listed.len(), 2, "{jwks}");
    assert_eq!(
        keys.kids()[0],
        TokenKeys::from_pem(&first).unwrap().kids()[0]
    );

    let signer = CloudIdentitySigner::new(TokenIssuer::parse(ISSUER).unwrap(), keys, {
        let (cert, key) = ca();
        CertificateAuthority::from_pem(&cert, &key).unwrap()
    });
    let token = signer
        .sign_token(
            &identity(CloudIdentityForm::Token),
            &step(CredentialEnvironment::None),
            NOW,
            [1; 16],
        )
        .unwrap();
    let kid = jsonwebtoken::decode_header(&token.jwt)
        .unwrap()
        .kid
        .unwrap();
    assert_eq!(kid, listed[0]["kid"].as_str().unwrap());
    verified_claims(&token.jwt, &jwks);
}

/// A weak key, a public key, a certificate or no key at all is refused,
/// and the error never holds the block's bytes (it is printed at boot).
#[test]
fn a_bad_token_key_file_is_refused_without_its_bytes() {
    const SECRET: &str = "MIIEvQIBADANBgkqSECRETBYTES";
    for (name, pem) in [
        ("1024-bit", rsa_pem(1024)),
        (
            "public key",
            format!("-----BEGIN PUBLIC KEY-----\n{SECRET}\n-----END PUBLIC KEY-----\n"),
        ),
        (
            "not a key",
            format!("-----BEGIN PRIVATE KEY-----\n{SECRET}\n-----END PRIVATE KEY-----\n"),
        ),
        ("empty", String::new()),
    ] {
        let err = TokenKeys::from_pem(&pem)
            .err()
            .unwrap_or_else(|| panic!("{name}: accepted"))
            .to_string();
        assert!(!err.contains("SECRETBYTES"), "{name}: {err}");
    }
}

/// A leaf's subject is the identity, the Environment id, the org, the
/// Project and the forge's repository id; it lives from a minute before signing to 5 minutes after; it is a client
/// certificate that cannot sign others; and it verifies against the CA.
/// What the CSR asked for (its subject, a name, CA:true) is ignored.
/// Kills: a leaf that copies the CSR's subject or extensions (a Step could
/// name itself anything), the Environment by name, a CA leaf, a UID for an
/// identity with no targets, or none for one that has them.
#[test]
fn a_leaf_names_the_identity_and_ignores_what_the_csr_asks_for() {
    let signer = signer(&rsa_pem(2048));
    let id = identity(CloudIdentityForm::Certificate);
    let leaf_key = KeyPair::generate_for(&PKCS_ECDSA_P256_SHA256).unwrap();
    let mut asked = CertificateParams::new(vec!["admin.example".to_string()]).unwrap();
    asked
        .distinguished_name
        .push(rcgen::DnType::CommonName, "root");
    asked
        .distinguished_name
        .push(rcgen::DnType::LocalityName, "api");
    asked
        .distinguished_name
        .push(rcgen::DnType::StateOrProvinceName, "7");
    asked.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
    let csr = asked.serialize_request(&leaf_key).unwrap();

    let signed = signer
        .sign_certificate(&id, &step(prod()), csr.der(), NOW, [0xab; 16])
        .unwrap();
    assert_eq!(signed.expires_at, NOW + 300);
    let leaf_der = ::pem::parse(&signed.pem).unwrap().into_contents();
    let (_, leaf) = parse_x509_certificate(&leaf_der).unwrap();

    let strings = |it: &mut dyn Iterator<Item = &AttributeTypeAndValue>| {
        it.map(|a| a.as_str().unwrap().to_string())
            .collect::<Vec<_>>()
    };
    let subject = leaf.subject();
    assert_eq!(strings(&mut subject.iter_common_name()), [id.id.as_str()]);
    assert_eq!(
        strings(&mut subject.iter_organizational_unit()),
        [prod_id().as_str()]
    );
    assert_eq!(strings(&mut subject.iter_organization()), ["acme"]);
    assert_eq!(strings(&mut subject.iter_locality()), ["web"]);
    assert_eq!(
        strings(&mut subject.iter_state_or_province()),
        ["9007199254740993"]
    );
    let uid = |leaf: &X509Certificate| {
        let is_uid = |a: &&AttributeTypeAndValue| {
            a.attr_type().to_id_string() == "0.9.2342.19200300.100.1.1"
        };
        strings(&mut leaf.subject().iter_attributes().filter(is_uid))
    };
    assert!(uid(&leaf).is_empty());
    let for_data = signer
        .sign_certificate(
            &identity_for_data(CloudIdentityForm::Certificate),
            &step(prod()),
            csr.der(),
            NOW,
            [0xac; 16],
        )
        .unwrap();
    let (_, of_data) = parse_x509_certificate(&for_data.der).unwrap();
    assert_eq!(uid(&of_data), ["data"]);
    assert_eq!(
        strings(&mut of_data.subject().iter_common_name()),
        [id.id.as_str()],
        "one subject for every target"
    );
    assert_eq!(leaf.validity().not_before.timestamp(), NOW - 60);
    assert_eq!(leaf.validity().not_after.timestamp(), NOW + 300);
    assert!(!leaf.is_ca());
    assert!(leaf.subject_alternative_name().unwrap().is_none());
    let usage = leaf.key_usage().unwrap().unwrap().value;
    assert!(usage.digital_signature() && !usage.key_cert_sign());
    let eku = leaf.extended_key_usage().unwrap().unwrap().value;
    assert!(eku.client_auth && !eku.server_auth);
    assert_eq!(
        leaf.public_key().subject_public_key.data.as_ref(),
        leaf_key.public_key_raw()
    );

    let ca_der = ::pem::parse(&signer.trust().ca_bundle_pem)
        .unwrap()
        .into_contents();
    let (_, ca) = parse_x509_certificate(&ca_der).unwrap();
    leaf.verify_signature(Some(ca.public_key()))
        .expect("the leaf verifies against the exported CA");
    let ski = ca
        .extensions()
        .iter()
        .find_map(|e| match e.parsed_extension() {
            ParsedExtension::SubjectKeyIdentifier(k) => Some(k.0.to_vec()),
            _ => None,
        })
        .unwrap();
    let aki = leaf
        .extensions()
        .iter()
        .find_map(|e| match e.parsed_extension() {
            ParsedExtension::AuthorityKeyIdentifier(k) => {
                k.key_identifier.as_ref().map(|k| k.0.to_vec())
            }
            _ => None,
        })
        .expect("the leaf names its CA's key");
    assert_eq!(aki, ski);
}

/// No Environment: the OU is `none`.
#[test]
fn a_leaf_with_no_environment_says_none() {
    let signer = signer(&rsa_pem(2048));
    let leaf_key = KeyPair::generate_for(&PKCS_ECDSA_P256_SHA256).unwrap();
    let csr = CertificateParams::default()
        .serialize_request(&leaf_key)
        .unwrap();
    let signed = signer
        .sign_certificate(
            &identity(CloudIdentityForm::Certificate),
            &step(CredentialEnvironment::None),
            csr.der(),
            NOW,
            [1; 16],
        )
        .unwrap();
    let der = ::pem::parse(&signed.pem).unwrap().into_contents();
    let (_, leaf) = parse_x509_certificate(&der).unwrap();
    let ou: Vec<&str> = leaf
        .subject()
        .iter_organizational_unit()
        .map(|a| a.as_str().unwrap())
        .collect();
    assert_eq!(ou, [NO_ENVIRONMENT]);
}

/// A Project name of 128 characters is the L whole; a longer one, an empty one
/// and one with a character no repository's name has give no L, and a
/// repository with no recorded id no ST. Kills: a name cut to fit, which
/// another repository can have; an empty or made-up value, which every such
/// repository would share; a name that is a pattern or a path in the cloud's
/// rule.
#[test]
fn a_leaf_leaves_out_a_project_or_repository_id_it_cannot_name() {
    let signer = signer(&rsa_pem(2048));
    let leaf_key = KeyPair::generate_for(&PKCS_ECDSA_P256_SHA256).unwrap();
    let csr = CertificateParams::default()
        .serialize_request(&leaf_key)
        .unwrap();
    for (project, id, named) in [
        ("w".repeat(128), None, true),
        ("Web_app-2.0".into(), Some(7), true),
        ("w".repeat(129), Some(7), false),
        (String::new(), None, false),
        ("web/api".into(), None, false),
        ("*".into(), None, false),
        ("${aws:username}".into(), None, false),
        ("web\n".into(), None, false),
        ("w\u{e9}b".into(), None, false),
    ] {
        let of = CredentialStep {
            project: project.clone(),
            repository_id: id,
            ..step(CredentialEnvironment::None)
        };
        let signed = signer
            .sign_certificate(
                &identity(CloudIdentityForm::Certificate),
                &of,
                csr.der(),
                NOW,
                [1; 16],
            )
            .unwrap();
        let (_, leaf) = parse_x509_certificate(&signed.der).unwrap();
        let subject = leaf.subject();
        let locality: Vec<&str> = subject
            .iter_locality()
            .map(|a| a.as_str().unwrap())
            .collect();
        let expected: Vec<&str> = named.then_some(project.as_str()).into_iter().collect();
        assert_eq!(locality, expected, "{project:?}");
        assert_eq!(
            subject.iter_state_or_province().count(),
            usize::from(id.is_some())
        );
    }
}

/// An RSA key of 2048 bits is accepted; a P-384 key, a CSR whose signature
/// does not verify, and bytes that are no CSR are refused. Kills: a signer
/// that skips the proof of possession (anyone could get a certificate for
/// someone else's public key) or takes any key type.
#[test]
fn only_a_csr_that_proves_its_p256_or_rsa_key_is_signed() {
    let signer = signer(&rsa_pem(2048));
    let id = identity(CloudIdentityForm::Certificate);
    let sign = |der: &[u8]| {
        signer.sign_certificate(&id, &step(CredentialEnvironment::None), der, NOW, [1; 16])
    };

    let rsa_key = KeyPair::from_pem(&rsa_pem(2048)).unwrap();
    let rsa_csr = CertificateParams::default()
        .serialize_request(&rsa_key)
        .unwrap();
    sign(rsa_csr.der()).expect("a 2048-bit RSA key is accepted");

    let p384 = KeyPair::generate_for(&PKCS_ECDSA_P384_SHA384).unwrap();
    let p384_csr = CertificateParams::default()
        .serialize_request(&p384)
        .unwrap();
    assert!(matches!(
        sign(p384_csr.der()),
        Err(SigningError::Refused(_))
    ));

    let p256 = KeyPair::generate_for(&PKCS_ECDSA_P256_SHA256).unwrap();
    let mut forged = CertificateParams::default()
        .serialize_request(&p256)
        .unwrap()
        .der()
        .to_vec();
    // The last byte is in the signature.
    *forged.last_mut().unwrap() ^= 1;
    assert!(matches!(sign(&forged), Err(SigningError::Refused(_))));
    assert!(matches!(sign(b"not a csr"), Err(SigningError::Refused(_))));
}

/// RSA moduli are measured without their sign byte.
#[test]
fn modulus_bits_skips_leading_zeros() {
    use super::certificate::modulus_bits;
    assert_eq!(modulus_bits(&[0x00, 0x80, 0x00]), 16);
    assert_eq!(modulus_bits(&[0x7f, 0xff]), 15);
    assert_eq!(modulus_bits(&[0x00]), 0);
}

/// Each form gets only its own credential.
#[test]
fn a_token_identity_gets_no_certificate_and_a_certificate_identity_no_token() {
    let signer = signer(&rsa_pem(2048));
    assert!(matches!(
        signer.sign_token(
            &identity(CloudIdentityForm::Certificate),
            &step(CredentialEnvironment::None),
            NOW,
            [1; 16]
        ),
        Err(SigningError::Refused(_))
    ));
    let key = KeyPair::generate_for(&PKCS_ECDSA_P256_SHA256).unwrap();
    let csr = CertificateParams::default()
        .serialize_request(&key)
        .unwrap();
    assert!(matches!(
        signer.sign_certificate(
            &identity(CloudIdentityForm::Token),
            &step(CredentialEnvironment::None),
            csr.der(),
            NOW,
            [1; 16]
        ),
        Err(SigningError::Refused(_))
    ));
}

/// The CA helper makes a CA that can sign and nothing else, for 10 years.
#[test]
fn the_ca_certificate_is_a_ca_of_path_length_zero() {
    let (cert, _) = ca();
    let der = ::pem::parse(&cert).unwrap().into_contents();
    let (_, ca) = parse_x509_certificate(&der).unwrap();
    let bc = ca.basic_constraints().unwrap().unwrap().value;
    assert!(bc.ca);
    assert_eq!(bc.path_len_constraint, Some(0));
    let usage = ca.key_usage().unwrap().unwrap().value;
    assert!(usage.key_cert_sign() && usage.crl_sign() && !usage.digital_signature());
    let cn: Vec<&str> = ca
        .subject()
        .iter_common_name()
        .map(|a| a.as_str().unwrap())
        .collect();
    assert_eq!(cn, ["Scarab cloud identity CA test"]);
    assert_eq!(ca.validity().not_before.timestamp(), NOW);
    assert_eq!(ca.validity().not_after.timestamp(), NOW + 3_653 * 86_400);
}

/// A bundle whose first certificate is not a CA, or a key that is not the
/// first certificate's, is refused. Kills: a server that boots with a leaf
/// as its CA (every certificate it signs fails to chain) or with a key
/// that signs certificates no published CA verifies.
#[test]
fn a_ca_that_is_no_ca_or_another_key_is_refused() {
    let (cert, key) = ca();
    let other_key = KeyPair::generate_for(&PKCS_ECDSA_P256_SHA256)
        .unwrap()
        .serialize_pem();
    assert!(matches!(
        CertificateAuthority::from_pem(&cert, &other_key),
        Err(SigningError::Material(_))
    ));

    let leaf_key = KeyPair::generate_for(&PKCS_ECDSA_P256_SHA256).unwrap();
    let not_ca = CertificateParams::default().self_signed(&leaf_key).unwrap();
    assert!(matches!(
        CertificateAuthority::from_pem(&not_ca.pem(), &leaf_key.serialize_pem()),
        Err(SigningError::Material(_))
    ));
    assert!(matches!(
        CertificateAuthority::from_pem(&format!("{cert}{}", not_ca.pem()), &key),
        Err(SigningError::Material(_))
    ));
    assert!(CertificateAuthority::from_pem("", &key).is_err());
}
