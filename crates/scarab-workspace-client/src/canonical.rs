//! The canonical tree bytes and the blob digest: the one place this client
//! decides what a tree hashes to.

use scarab_storage::{StorageError, TreeEntry, TreeHash};

/// The content address of `data`: SHA-256, lowercase hex.
///
/// One definition for the whole system, in the domain crate — this used to be a
/// hand-copy of `scarab-storage-s3`'s private helper, with a comment asking the
/// reader to keep the two in step. A snapshot written through the service must be
/// the *same* snapshot as one written straight to object storage, so the address
/// function is not an adapter's business.
pub(crate) fn hash_hex(data: &[u8]) -> String {
    scarab_storage::sha256_hex(data)
}

/// Canonical tree bytes and the hash they address — [`scarab_storage`]'s
/// definition, for the same reason as [`hash_hex`]: it is the hash **preimage**,
/// so two copies of it is a storage-format fork waiting to happen.
pub(crate) fn canonical_tree(entries: Vec<TreeEntry>) -> Result<(TreeHash, Vec<u8>), StorageError> {
    scarab_storage::canonical_tree(entries)
}

#[cfg(test)]
mod tests {
    use super::*;
    use scarab_storage::{BlobHash, TreeTarget};

    /// The canonical form must not depend on the order entries were collected
    /// in — it is the hash preimage.
    #[test]
    fn canonicalisation_sorts_by_name_and_is_order_independent() {
        let a = TreeEntry::new("a", TreeTarget::Blob(BlobHash("1".into())));
        let b = TreeEntry::new("b", TreeTarget::Blob(BlobHash("2".into())));
        let (h1, bytes1) = canonical_tree(vec![a.clone(), b.clone()]).unwrap();
        let (h2, bytes2) = canonical_tree(vec![b, a]).unwrap();
        assert_eq!(h1, h2);
        assert_eq!(bytes1, bytes2);
    }

    #[test]
    fn the_digest_is_sha256_lowercase_hex() {
        assert_eq!(
            hash_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }
}
