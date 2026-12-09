//! The cloud identity signing key files (ADR-0090): read at boot into the
//! signer, and written by `scarab-server identity keygen`.

use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

use rsa::pkcs8::{EncodePrivateKey, LineEnding};
use scarab_cloud_identity::signing::{
    ca_certificate, CertificateAuthority, CloudIdentitySigner, TokenIssuer, TokenKeys,
};

use crate::base::config::CloudIdentityConfig;

/// The size of a token key `keygen` writes, in bits.
const TOKEN_KEY_BITS: usize = 3072;

/// The longest install name: a certificate CN holds at most 64 characters,
/// and the CA's is `Scarab cloud identity CA <install name>`.
const MAX_INSTALL_NAME_CHARS: usize = 64 - "Scarab cloud identity CA ".len();

/// The files `keygen` writes into its directory.
pub const TOKEN_KEY_FILE: &str = "token-key.pem";
pub const CA_FILE: &str = "ca.pem";
pub const CA_KEY_FILE: &str = "ca-key.pem";

/// Read the three files `config` names and build the signer. A file that
/// cannot be read, a key under 2048 bits, a CA certificate that is not a CA
/// or a CA key that is not the first certificate's is an error naming the
/// setting, never a key's bytes.
pub fn load_signer(config: &CloudIdentityConfig) -> Result<CloudIdentitySigner, String> {
    let read = |setting: &str, path: &str| {
        std::fs::read_to_string(path).map_err(|e| format!("cannot read {setting} {path}: {e}"))
    };
    let issuer = TokenIssuer::parse(&config.issuer)
        .map_err(|e| format!("SCARAB_CLOUD_IDENTITY_ISSUER: {e}"))?;
    let tokens = TokenKeys::from_pem(&read(
        "SCARAB_CLOUD_IDENTITY_TOKEN_KEY_FILE",
        &config.token_key_file,
    )?)
    .map_err(|e| {
        format!(
            "SCARAB_CLOUD_IDENTITY_TOKEN_KEY_FILE {}: {e}",
            config.token_key_file
        )
    })?;
    let ca = CertificateAuthority::from_pem(
        &read("SCARAB_CLOUD_IDENTITY_CA_FILE", &config.ca_file)?,
        &read("SCARAB_CLOUD_IDENTITY_CA_KEY_FILE", &config.ca_key_file)?,
    )
    .map_err(|e| {
        format!(
            "SCARAB_CLOUD_IDENTITY_CA_FILE {} / SCARAB_CLOUD_IDENTITY_CA_KEY_FILE {}: {e}",
            config.ca_file, config.ca_key_file
        )
    })?;
    Ok(CloudIdentitySigner::new(issuer, tokens, ca))
}

/// The paths `keygen` wrote.
#[derive(Debug)]
pub struct KeyFiles {
    pub token_key: PathBuf,
    pub ca: PathBuf,
    pub ca_key: PathBuf,
}

/// Write a new RSA token key ([`TOKEN_KEY_BITS`]), a P-256 CA key and the
/// CA's certificate (`Scarab cloud identity CA <install_name>`, 10 years)
/// into `dir`, each readable by its owner only (0600). `dir` is created if
/// missing. Refuses to replace a file that exists: a new CA or token key
/// means every cloud's trust has to be changed.
pub fn keygen(dir: &Path, install_name: &str) -> Result<KeyFiles, String> {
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
    let files = KeyFiles {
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
