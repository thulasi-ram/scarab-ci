//! The key the CAS GC pass holds for each object it marks: a `trees/<h>` or
//! `blobs/<h>` cold key in 33 bytes instead of a 70-byte heap string.
//!
//! A pass marks every object reachable from every retained workspace, so its
//! sets hold hundreds of thousands of keys. Two keys are equal exactly when
//! their cold keys are equal: a hash becomes bytes only when it is 64
//! lowercase hex digits, which one byte string writes in one way; any other
//! hash is kept as written. The sweep deletes what is not marked, so a key
//! that compared unequal to its own object would delete live data.

use std::fmt;

/// A CAS object's cold key, compact: its namespace and its hash.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub(super) enum GcKey {
    /// 64 lowercase hex digits, as bytes.
    Sha256(Kind, [u8; 32]),
    /// Any other hash, as written.
    Other(Kind, Box<str>),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub(super) enum Kind {
    Tree,
    Blob,
}

/// `hex` as 32 bytes when it is 64 lowercase hex digits.
fn sha256(hex: &str) -> Option<[u8; 32]> {
    let bytes = hex.as_bytes();
    if bytes.len() != 64 {
        return None;
    }
    let mut out = [0u8; 32];
    for (i, pair) in bytes.chunks_exact(2).enumerate() {
        out[i] = (nibble(pair[0])? << 4) | nibble(pair[1])?;
    }
    Some(out)
}

/// A lowercase hex digit's value. An uppercase digit is not one: `AB` and
/// `ab` are different cold keys.
fn nibble(c: u8) -> Option<u8> {
    match c {
        b'0'..=b'9' => Some(c - b'0'),
        b'a'..=b'f' => Some(c - b'a' + 10),
        _ => None,
    }
}

impl GcKey {
    fn new(kind: Kind, hash: &str) -> Self {
        match sha256(hash) {
            Some(bytes) => GcKey::Sha256(kind, bytes),
            None => GcKey::Other(kind, hash.into()),
        }
    }

    pub(super) fn tree(hash: &str) -> Self {
        Self::new(Kind::Tree, hash)
    }

    pub(super) fn blob(hash: &str) -> Self {
        Self::new(Kind::Blob, hash)
    }

    fn kind(&self) -> Kind {
        match self {
            GcKey::Sha256(kind, _) | GcKey::Other(kind, _) => *kind,
        }
    }

    /// The key of a cold object listed as `trees/<h>` or `blobs/<h>`;
    /// `None` for any other key.
    pub(super) fn from_cold_key(key: &str) -> Option<Self> {
        if let Some(hash) = key.strip_prefix("trees/") {
            Some(Self::tree(hash))
        } else {
            key.strip_prefix("blobs/").map(Self::blob)
        }
    }

    pub(super) fn is_blob(&self) -> bool {
        self.kind() == Kind::Blob
    }

    /// The hash as written in the cold key.
    pub(super) fn hash(&self) -> String {
        match self {
            GcKey::Sha256(_, bytes) => {
                const DIGITS: &[u8; 16] = b"0123456789abcdef";
                let mut out = String::with_capacity(64);
                for b in bytes {
                    out.push(DIGITS[usize::from(b >> 4)] as char);
                    out.push(DIGITS[usize::from(b & 0x0f)] as char);
                }
                out
            }
            GcKey::Other(_, hash) => hash.to_string(),
        }
    }
}

/// The cold key: `trees/<h>` or `blobs/<h>`.
impl fmt::Display for GcKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let prefix = match self.kind() {
            Kind::Tree => "trees",
            Kind::Blob => "blobs",
        };
        write!(f, "{prefix}/{}", self.hash())
    }
}

#[cfg(test)]
mod tests {
    use super::GcKey;

    const SHA: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

    #[test]
    fn a_key_writes_back_the_cold_key_it_was_made_from() {
        let upper = SHA.to_uppercase();
        let short = "t1".to_string();
        let mixed = format!("{}A", &SHA[..63]);
        for hash in [SHA, upper.as_str(), short.as_str(), mixed.as_str(), ""] {
            for prefix in ["trees", "blobs"] {
                let cold = format!("{prefix}/{hash}");
                let key = GcKey::from_cold_key(&cold).unwrap();
                assert_eq!(key.to_string(), cold);
                assert_eq!(key.hash(), hash);
            }
        }
        assert_eq!(GcKey::from_cold_key("packs/abc"), None);
    }

    /// The sweep deletes every listed object whose key is not marked: keys
    /// must be equal exactly when the cold keys are.
    #[test]
    fn keys_are_equal_exactly_when_their_cold_keys_are() {
        let upper = SHA.to_uppercase();
        assert_eq!(
            GcKey::blob(SHA),
            GcKey::from_cold_key(&format!("blobs/{SHA}")).unwrap()
        );
        assert_ne!(GcKey::blob(SHA), GcKey::blob(&upper));
        assert_ne!(GcKey::blob(SHA), GcKey::tree(SHA));
        assert_ne!(GcKey::blob("t1"), GcKey::blob("t2"));
        assert_eq!(GcKey::tree("t1"), GcKey::tree("t1"));
    }

    #[test]
    fn a_key_is_40_bytes_and_a_sha256_key_takes_no_heap() {
        assert!(std::mem::size_of::<GcKey>() <= 40);
    }
}
