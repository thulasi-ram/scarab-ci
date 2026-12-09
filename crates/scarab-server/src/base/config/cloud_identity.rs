//! The cloud identity signing keys (ADR-0090): the settings that say where
//! they are (the token issuer, the token key file, the CA bundle and the CA
//! key), reading those files into the signer at boot, and writing a new set
//! (`scarab-server identity keygen`). Files, never Postgres.

use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

use rsa::pkcs8::{EncodePrivateKey, LineEnding};
use scarab_cloud_identity::signing::{
    ca_certificate, CertificateAuthority, CloudIdentitySigner, TokenIssuer, TokenKeys,
};

use crate::base::config::error::ConfigError;

/// The four settings, all set. With none set, cloud identities are off.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CloudIdentityConfig {
    /// `SCARAB_CLOUD_IDENTITY_ISSUER`: every token's `iss`, an `https://`
    /// URL. Nothing fetches it.
    pub issuer: String,
    /// `SCARAB_CLOUD_IDENTITY_TOKEN_KEY_FILE`: RSA private keys (PEM); the
    /// first signs, every one is published.
    pub token_key_file: String,
    /// `SCARAB_CLOUD_IDENTITY_CA_FILE`: CA certificates (PEM); the first
    /// signs, every one is published.
    pub ca_file: String,
    /// `SCARAB_CLOUD_IDENTITY_CA_KEY_FILE`: the first CA certificate's
    /// private key (PKCS#8 PEM).
    pub ca_key_file: String,
}

const KEYS: [&str; 4] = [
    "SCARAB_CLOUD_IDENTITY_ISSUER",
    "SCARAB_CLOUD_IDENTITY_TOKEN_KEY_FILE",
    "SCARAB_CLOUD_IDENTITY_CA_FILE",
    "SCARAB_CLOUD_IDENTITY_CA_KEY_FILE",
];

impl CloudIdentityConfig {
    /// `None` when none of the four is set (empty is unset); all four or a
    /// refusal naming the missing ones; the issuer must be an `https://`
    /// URL.
    pub fn resolve(env: &impl Fn(&str) -> Option<String>) -> Result<Option<Self>, ConfigError> {
        let values: Vec<Option<String>> = KEYS
            .iter()
            .map(|k| env(k).filter(|v| !v.trim().is_empty()))
            .collect();
        if values.iter().all(Option::is_none) {
            return Ok(None);
        }
        let missing: Vec<&str> = KEYS
            .iter()
            .zip(&values)
            .filter(|(_, v)| v.is_none())
            .map(|(k, _)| *k)
            .collect();
        if !missing.is_empty() {
            return Err(ConfigError::PartialCloudIdentity(missing.join(", ")));
        }
        let [issuer, token_key_file, ca_file, ca_key_file]: [String; 4] = values
            .into_iter()
            .flatten()
            .collect::<Vec<_>>()
            .try_into()
            .expect("four values, each set");
        TokenIssuer::parse(&issuer)
            .map_err(|_| ConfigError::InvalidCloudIdentityIssuer(issuer.clone()))?;
        Ok(Some(Self {
            issuer,
            token_key_file,
            ca_file,
            ca_key_file,
        }))
    }

    /// Read the three files these settings name and build the signer. A
    /// file that cannot be read, a key under 2048 bits, a CA certificate
    /// that is not a CA or a CA key that is not the first certificate's is
    /// an error naming the setting, never a key's bytes.
    pub fn load_signer(&self) -> Result<CloudIdentitySigner, String> {
        let read = |setting: &str, path: &str| {
            std::fs::read_to_string(path).map_err(|e| format!("cannot read {setting} {path}: {e}"))
        };
        let issuer = TokenIssuer::parse(&self.issuer)
            .map_err(|e| format!("SCARAB_CLOUD_IDENTITY_ISSUER: {e}"))?;
        let tokens = TokenKeys::from_pem(&read(
            "SCARAB_CLOUD_IDENTITY_TOKEN_KEY_FILE",
            &self.token_key_file,
        )?)
        .map_err(|e| {
            format!(
                "SCARAB_CLOUD_IDENTITY_TOKEN_KEY_FILE {}: {e}",
                self.token_key_file
            )
        })?;
        let ca = CertificateAuthority::from_pem(
            &read("SCARAB_CLOUD_IDENTITY_CA_FILE", &self.ca_file)?,
            &read("SCARAB_CLOUD_IDENTITY_CA_KEY_FILE", &self.ca_key_file)?,
        )
        .map_err(|e| {
            format!(
                "SCARAB_CLOUD_IDENTITY_CA_FILE {} / SCARAB_CLOUD_IDENTITY_CA_KEY_FILE {}: {e}",
                self.ca_file, self.ca_key_file
            )
        })?;
        Ok(CloudIdentitySigner::new(issuer, tokens, ca))
    }
}

/// The size of a token key [`generate_cloud_identity_keys`] writes, in bits.
const TOKEN_KEY_BITS: usize = 3072;

/// The longest install name: a certificate CN holds at most 64 characters,
/// and the CA's is `Scarab cloud identity CA <install name>`.
const MAX_INSTALL_NAME_CHARS: usize = 64 - "Scarab cloud identity CA ".len();

/// The files [`generate_cloud_identity_keys`] writes into its directory.
pub const TOKEN_KEY_FILE: &str = "token-key.pem";
pub const CA_FILE: &str = "ca.pem";
pub const CA_KEY_FILE: &str = "ca-key.pem";

/// The paths [`generate_cloud_identity_keys`] wrote.
#[derive(Debug)]
pub struct CloudIdentityKeyFiles {
    pub token_key: PathBuf,
    pub ca: PathBuf,
    pub ca_key: PathBuf,
}

/// Write a new RSA token key ([`TOKEN_KEY_BITS`]), a P-256 CA key and the
/// CA's certificate (`Scarab cloud identity CA <install_name>`, 10 years)
/// into `dir`, each readable by its owner only (0600). `dir` is created if
/// missing. Refuses to replace a file that exists: a new CA or token key
/// means every cloud's trust has to be changed.
pub fn generate_cloud_identity_keys(
    dir: &Path,
    install_name: &str,
) -> Result<CloudIdentityKeyFiles, String> {
    let name_ok = !install_name.trim().is_empty()
        && install_name.chars().count() <= MAX_INSTALL_NAME_CHARS
        && !install_name.chars().any(char::is_control);
    if !name_ok {
        return Err(format!(
            "the install name must be 1-{MAX_INSTALL_NAME_CHARS} characters, without control \
             characters"
        ));
    }
    let mut rng = rand::rngs::OsRng;
    let token_key = rsa::RsaPrivateKey::new(&mut rng, TOKEN_KEY_BITS)
        .map_err(|e| format!("generating the token key: {e}"))?
        .to_pkcs8_pem(LineEnding::LF)
        .map_err(|e| format!("encoding the token key: {e}"))?
        .to_string();
    let ca_key = rcgen::KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256)
        .map_err(|e| format!("generating the CA key: {e}"))?
        .serialize_pem();
    let mut serial = [0u8; 16];
    rand::RngCore::fill_bytes(&mut rng, &mut serial);
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_err(|e| format!("the clock is before 1970: {e}"))?
        .as_secs() as i64;
    let ca = ca_certificate(&ca_key, install_name, now, serial).map_err(|e| e.to_string())?;

    std::fs::create_dir_all(dir).map_err(|e| format!("cannot create {}: {e}", dir.display()))?;
    let files = CloudIdentityKeyFiles {
        token_key: dir.join(TOKEN_KEY_FILE),
        ca: dir.join(CA_FILE),
        ca_key: dir.join(CA_KEY_FILE),
    };
    let writes = [
        (&files.token_key, &token_key),
        (&files.ca, &ca),
        (&files.ca_key, &ca_key),
    ];
    if let Some((taken, _)) = writes.iter().find(|(path, _)| path.exists()) {
        return Err(format!(
            "{} exists; keygen never replaces a key (choose an empty directory)",
            taken.display()
        ));
    }
    for (i, (path, contents)) in writes.iter().enumerate() {
        if let Err(e) = write_owner_only(path, contents) {
            // Leave no half-written set behind.
            for (written, _) in &writes[..i] {
                let _ = std::fs::remove_file(written);
            }
            return Err(format!("cannot write {}: {e}", path.display()));
        }
    }
    Ok(files)
}

/// Create `path` (never replacing it) with mode 0600 and write `contents`.
/// A file this call created and could not finish writing is removed.
fn write_owner_only(path: &Path, contents: &str) -> std::io::Result<()> {
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)?;
    let written = file
        .write_all(contents.as_bytes())
        .and_then(|()| file.sync_all());
    if written.is_err() {
        let _ = std::fs::remove_file(path);
    }
    written
}
