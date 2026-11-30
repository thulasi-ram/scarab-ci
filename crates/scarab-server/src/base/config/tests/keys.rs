//! The master keys: refusing a boot without one, the key list and its
//! active member, and the legacy single key (git-bug f37463a).

use base64::Engine;

use crate::base::config::error::ConfigError;
use crate::base::config::*;

use crate::base::config::tests::{cli, dev_env, no_env};

#[test]
fn missing_master_key_refuses_without_the_dev_flag() {
    let err = Config::resolve_from(&cli(Some("postgres://l/scarab")), no_env).unwrap_err();
    assert_eq!(err, ConfigError::MissingMasterKey);
}

#[test]
fn missing_master_key_boots_ephemeral_under_dev_insecure_with_loud_warnings() {
    let cfg = Config::resolve_from(&cli(Some("postgres://l/scarab")), dev_env(&[])).unwrap();
    assert!(cfg.master_keys.is_none());
    let warnings = cfg.boot_warnings().join("\n");
    assert!(warnings.contains("AUTH DISABLED"), "{warnings}");
    assert!(warnings.contains("EPHEMERAL SECRET KEY"), "{warnings}");
}

#[test]
fn invalid_master_key_refuses_even_under_dev_insecure() {
    let env = |k: &str| match k {
        "SCARAB_DEV_INSECURE" => Some("1".to_string()),
        "SCARAB_MASTER_KEY" => Some("not-base64!!".to_string()),
        _ => None,
    };
    let err = Config::resolve_from(&cli(Some("postgres://l/scarab")), env).unwrap_err();
    assert_eq!(err, ConfigError::InvalidMasterKey);

    // Right length prefix but wrong byte count also refuses.
    let short = base64::engine::general_purpose::STANDARD.encode([1u8; 16]);
    let env = move |k: &str| match k {
        "SCARAB_DEV_INSECURE" => Some("1".to_string()),
        "SCARAB_MASTER_KEY" => Some(short.clone()),
        _ => None,
    };
    let err = Config::resolve_from(&cli(Some("postgres://l/scarab")), env).unwrap_err();
    assert_eq!(err, ConfigError::InvalidMasterKey);
}

// --- master-key rotation config (git-bug f37463a) -----------------------

fn b64_key(byte: u8) -> String {
    base64::engine::general_purpose::STANDARD.encode([byte; 32])
}

fn fp(byte: u8) -> String {
    scarab_secrets_postgres::fingerprint(&[byte; 32])
}

pub(super) fn key_env(pairs: Vec<(&'static str, String)>) -> impl Fn(&str) -> Option<String> {
    move |k: &str| {
        if k == "SCARAB_DEV_INSECURE" {
            return Some("1".to_string());
        }
        pairs
            .iter()
            .find(|(key, _)| *key == k)
            .map(|(_, v)| v.clone())
    }
}

#[test]
fn master_keys_list_parses_with_the_first_member_active() {
    let env = key_env(vec![(
        "SCARAB_MASTER_KEYS",
        format!("{}, {}", b64_key(2), b64_key(1)),
    )]);
    let cfg = Config::resolve_from(&cli(Some("postgres://l/scarab")), env).unwrap();
    assert_eq!(cfg.master_keys, Some(vec![[2u8; 32], [1u8; 32]]));
    assert!(cfg.master_key_warnings.is_empty());
    // The startup report names both fingerprints, active first.
    let report = cfg.startup_report().join("\n");
    assert!(
        report.contains(&format!("active={} decrypt-only=[{}]", fp(2), fp(1))),
        "{report}"
    );
}

#[test]
fn master_keys_rejects_malformed_or_empty_members_even_under_dev_insecure() {
    for list in ["not-base64!!", &format!("{},", b64_key(1)), ",", " , "] {
        let env = key_env(vec![("SCARAB_MASTER_KEYS", list.to_string())]);
        let got = Config::resolve_from(&cli(Some("postgres://l/scarab")), env);
        // A fully-empty value is "unset" (dev boots ephemeral); a list
        // with a malformed/empty MEMBER refuses.
        if list.trim().is_empty() {
            continue;
        }
        assert_eq!(
            got.unwrap_err(),
            ConfigError::InvalidMasterKeys,
            "list={list:?}"
        );
    }
}

/// The active key listed again as a "decrypt-only" member is a duplicate:
/// refused by fingerprint, so a fake in-progress rotation cannot boot.
#[test]
fn master_keys_rejects_duplicate_members_including_the_active_key_relisted() {
    let env = key_env(vec![(
        "SCARAB_MASTER_KEYS",
        format!("{},{},{}", b64_key(1), b64_key(2), b64_key(1)),
    )]);
    let err = Config::resolve_from(&cli(Some("postgres://l/scarab")), env).unwrap_err();
    assert_eq!(err, ConfigError::DuplicateMasterKey(fp(1)));
    let msg = err.to_string();
    assert!(msg.contains(&fp(1)), "{msg}");
    assert!(
        !msg.contains(&b64_key(1)),
        "no key material in errors: {msg}"
    );
}

/// Both vars, legacy names a NON-active member: the list is authoritative,
/// boot proceeds with the list's first key as the writer, and the operator
/// is told to drop the legacy var.
#[test]
fn legacy_var_naming_a_nonactive_member_boots_with_a_warning() {
    let env = key_env(vec![
        (
            "SCARAB_MASTER_KEYS",
            format!("{},{}", b64_key(2), b64_key(1)),
        ),
        ("SCARAB_MASTER_KEY", b64_key(1)),
    ]);
    let cfg = Config::resolve_from(&cli(Some("postgres://l/scarab")), env).unwrap();
    assert_eq!(cfg.master_keys, Some(vec![[2u8; 32], [1u8; 32]]));
    let warnings = cfg.boot_warnings().join("\n");
    assert!(warnings.contains("drop SCARAB_MASTER_KEY"), "{warnings}");
    assert!(warnings.contains(&fp(1)), "{warnings}");
    assert!(
        warnings.contains(&fp(2)),
        "names the actual writer: {warnings}"
    );
}

/// Both vars, legacy names the ACTIVE member: harmless redundancy, no warn.
#[test]
fn legacy_var_naming_the_active_member_is_silent() {
    let env = key_env(vec![
        (
            "SCARAB_MASTER_KEYS",
            format!("{},{}", b64_key(2), b64_key(1)),
        ),
        ("SCARAB_MASTER_KEY", b64_key(2)),
    ]);
    let cfg = Config::resolve_from(&cli(Some("postgres://l/scarab")), env).unwrap();
    assert_eq!(cfg.master_keys, Some(vec![[2u8; 32], [1u8; 32]]));
    assert!(cfg.master_key_warnings.is_empty());
}

/// Both vars, legacy key NOT a list member: true ambiguity — hard refusal
/// naming BOTH fingerprints (and never key material).
#[test]
fn legacy_var_outside_the_list_refuses_naming_both_fingerprints() {
    let env = key_env(vec![
        (
            "SCARAB_MASTER_KEYS",
            format!("{},{}", b64_key(2), b64_key(1)),
        ),
        ("SCARAB_MASTER_KEY", b64_key(3)),
    ]);
    let err = Config::resolve_from(&cli(Some("postgres://l/scarab")), env).unwrap_err();
    assert_eq!(
        err,
        ConfigError::ConflictingMasterKeys {
            legacy: fp(3),
            configured: format!("{}, {}", fp(2), fp(1)),
        }
    );
    let msg = err.to_string();
    assert!(
        msg.contains(&fp(3)) && msg.contains(&fp(2)) && msg.contains(&fp(1)),
        "{msg}"
    );
    assert!(
        !msg.contains(&b64_key(3)),
        "no key material in errors: {msg}"
    );
}

/// The single legacy var still works: it is a one-key list.
#[test]
fn legacy_single_var_is_a_one_key_list() {
    let env = key_env(vec![("SCARAB_MASTER_KEY", b64_key(7))]);
    let cfg = Config::resolve_from(&cli(Some("postgres://l/scarab")), env).unwrap();
    assert_eq!(cfg.master_keys, Some(vec![[7u8; 32]]));
    let report = cfg.startup_report().join("\n");
    assert!(
        report.contains(&format!("active={} decrypt-only=[]", fp(7))),
        "{report}"
    );
}
