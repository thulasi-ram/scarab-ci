//! Reading a stored value in chunks ([`ChunkedRead`]), so a caller that only
//! passes the bytes on (a download) never holds the whole value in memory.
//!
//! [`ObjectStore::open`](crate::ObjectStore::open) and
//! [`Cas::open_blob`](crate::Cas::open_blob) answer one. A read that cannot
//! start (no such value, a store that does not answer) is an error from
//! `open`, before any chunk; an error after that comes from
//! [`ChunkedRead::next_chunk`], and the caller must treat the bytes it has
//! passed on as incomplete.
//!
//! No `futures` dependency: a pure domain crate may not name one (ADR-0031),
//! so the source is a pull trait, [`ChunkSource`], which an adapter
//! implements over its own stream and a server turns back into one.

use async_trait::async_trait;
use sha2::{Digest, Sha256};

use crate::StorageError;

/// Where the chunks of one read come from. `Ok(None)` is the end of the
/// value. A source is not read again after it answered the end or an error.
#[async_trait]
pub trait ChunkSource: Send {
    async fn next_chunk(&mut self) -> Result<Option<Vec<u8>>, StorageError>;
}

/// One stored value, read in chunks. `len` is the value's size when the
/// store said it before the first chunk (an object's metadata, an HTTP
/// `Content-Length`), else `None`.
pub struct ChunkedRead {
    len: Option<u64>,
    source: Box<dyn ChunkSource>,
}

impl ChunkedRead {
    /// A read of `len` bytes (when known) from `source`.
    pub fn new(len: Option<u64>, source: Box<dyn ChunkSource>) -> Self {
        Self { len, source }
    }

    /// `bytes`, already in memory, as one chunk. What the default
    /// [`open`](crate::ObjectStore::open) and
    /// [`open_blob`](crate::Cas::open_blob) answer.
    pub fn whole(bytes: Vec<u8>) -> Self {
        Self {
            len: Some(bytes.len() as u64),
            source: Box::new(Whole(Some(bytes))),
        }
    }

    /// The value's size in bytes, when the store said it before the first
    /// chunk.
    pub fn size(&self) -> Option<u64> {
        self.len
    }

    /// The next chunk, never empty; `Ok(None)` at the end of the value.
    pub async fn next_chunk(&mut self) -> Result<Option<Vec<u8>>, StorageError> {
        loop {
            match self.source.next_chunk().await? {
                Some(chunk) if chunk.is_empty() => continue,
                other => return Ok(other),
            }
        }
    }

    /// Every remaining chunk, joined. For tests and for values known to be
    /// small: a download must pass chunks on instead.
    pub async fn read_to_end(mut self) -> Result<Vec<u8>, StorageError> {
        let mut out = Vec::with_capacity(self.len.unwrap_or(0).min(1 << 20) as usize);
        while let Some(chunk) = self.next_chunk().await? {
            out.extend_from_slice(&chunk);
        }
        Ok(out)
    }

    /// This read, checked against `sha256_hex` (lowercase hex) and against
    /// a length: `size` when given, else [`size`](Self::size) when known.
    /// The checked read's `size()` is that length. The last chunk is held
    /// back until the source ends and the checks pass, so a caller that
    /// sends chunks as they come never sends the whole of a value that fails
    /// them: the mismatch is an error in place of the last chunk
    /// ([`StorageError::HashMismatch`]). A source that sends more bytes than
    /// the length fails as soon as it does, so a caller that stops at the
    /// length (an HTTP body with `Content-Length`) never sends a first part
    /// of other bytes as if it were the whole value.
    pub fn verified(self, sha256_hex: &str, size: Option<u64>) -> Self {
        let len = size.or(self.len);
        let conflict = matches!((size, self.len), (Some(a), Some(b)) if a != b);
        Self {
            len,
            source: Box::new(Verified {
                len,
                expected: sha256_hex.to_string(),
                inner: self,
                hasher: Sha256::new(),
                read: 0,
                held: None,
                done: conflict,
                failed: conflict,
            }),
        }
    }

    /// `chunk` back in front of this read: what a caller that read the
    /// first chunk to look at it hands on. The size is unchanged.
    pub fn put_back(self, chunk: Vec<u8>) -> Self {
        Self {
            len: self.len,
            source: Box::new(PutBack {
                first: Some(chunk),
                rest: self,
            }),
        }
    }
}

impl std::fmt::Debug for ChunkedRead {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ChunkedRead")
            .field("len", &self.len)
            .finish_non_exhaustive()
    }
}

/// [`ChunkedRead::whole`]'s source.
struct Whole(Option<Vec<u8>>);

#[async_trait]
impl ChunkSource for Whole {
    async fn next_chunk(&mut self) -> Result<Option<Vec<u8>>, StorageError> {
        Ok(self.0.take())
    }
}

/// [`ChunkedRead::put_back`]'s source.
struct PutBack {
    first: Option<Vec<u8>>,
    rest: ChunkedRead,
}

#[async_trait]
impl ChunkSource for PutBack {
    async fn next_chunk(&mut self) -> Result<Option<Vec<u8>>, StorageError> {
        match self.first.take() {
            Some(chunk) => Ok(Some(chunk)),
            None => self.rest.next_chunk().await,
        }
    }
}

/// [`ChunkedRead::verified`]'s source: hashes and counts every chunk, and
/// holds one chunk back so the last one is handed out only after the
/// checks.
struct Verified {
    inner: ChunkedRead,
    len: Option<u64>,
    expected: String,
    hasher: Sha256,
    read: u64,
    held: Option<Vec<u8>>,
    done: bool,
    /// The read failed a check before it started (two lengths that
    /// differ): the first call answers `HashMismatch`.
    failed: bool,
}

#[async_trait]
impl ChunkSource for Verified {
    async fn next_chunk(&mut self) -> Result<Option<Vec<u8>>, StorageError> {
        if std::mem::take(&mut self.failed) {
            return Err(StorageError::HashMismatch);
        }
        if self.done {
            return Ok(None);
        }
        loop {
            match self.inner.next_chunk().await {
                Ok(Some(chunk)) => {
                    self.hasher.update(&chunk);
                    self.read += chunk.len() as u64;
                    if self.len.is_some_and(|len| self.read > len) {
                        self.done = true;
                        self.held = None;
                        return Err(StorageError::HashMismatch);
                    }
                    if let Some(previous) = self.held.replace(chunk) {
                        return Ok(Some(previous));
                    }
                }
                Ok(None) => {
                    self.done = true;
                    let digest = format!("{:x}", std::mem::take(&mut self.hasher).finalize());
                    let len_ok = self.len.is_none_or(|len| len == self.read);
                    if digest != self.expected || !len_ok {
                        self.held = None;
                        return Err(StorageError::HashMismatch);
                    }
                    return Ok(self.held.take());
                }
                Err(e) => {
                    self.done = true;
                    self.held = None;
                    return Err(e);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A source that hands out `chunks` in order.
    struct Chunks(std::collections::VecDeque<Vec<u8>>);

    #[async_trait]
    impl ChunkSource for Chunks {
        async fn next_chunk(&mut self) -> Result<Option<Vec<u8>>, StorageError> {
            Ok(self.0.pop_front())
        }
    }

    fn read_of(chunks: &[&[u8]], len: Option<u64>) -> ChunkedRead {
        ChunkedRead::new(
            len,
            Box::new(Chunks(chunks.iter().map(|c| c.to_vec()).collect())),
        )
    }

    /// A value whose bytes match comes out whole, in its chunks; one whose
    /// bytes do not ends with `HashMismatch` before its last chunk, so no
    /// caller has sent all of it.
    /// Kills: a check that runs after the last chunk is handed out; a
    /// check that only runs when the length is known.
    #[tokio::test]
    async fn a_verified_read_holds_back_the_last_chunk_until_it_checks_out() {
        let good = crate::sha256_hex(b"hello world");
        let mut read = read_of(&[b"hello", b"", b" world"], None).verified(&good, None);
        assert_eq!(read.next_chunk().await.unwrap().unwrap(), b"hello");
        assert_eq!(read.next_chunk().await.unwrap().unwrap(), b" world");
        assert!(read.next_chunk().await.unwrap().is_none());

        let mut bad = read_of(&[b"hello", b" there"], None).verified(&good, None);
        assert_eq!(bad.next_chunk().await.unwrap().unwrap(), b"hello");
        assert!(matches!(
            bad.next_chunk().await,
            Err(StorageError::HashMismatch)
        ));
        assert!(bad.next_chunk().await.unwrap().is_none());

        // The right bytes under a length the store got wrong.
        let short = read_of(&[b"hello world"], Some(5)).verified(&good, None);
        assert!(matches!(
            short.read_to_end().await,
            Err(StorageError::HashMismatch)
        ));
    }

    /// With the length given, a source that sends no length and too many
    /// bytes fails at the chunk that passes the length, before anything
    /// past it is handed out; a store length that differs from the given
    /// one fails before the first chunk.
    /// Kills: a check that waits for the end, which a caller that stops at
    /// `Content-Length` never reaches.
    #[tokio::test]
    async fn a_verified_read_with_a_length_fails_at_the_first_byte_past_it() {
        let good = crate::sha256_hex(b"hello");
        let mut long = read_of(&[b"hel", b"lo", b" and more"], None).verified(&good, Some(5));
        assert_eq!(long.size(), Some(5));
        assert_eq!(long.next_chunk().await.unwrap().unwrap(), b"hel");
        assert!(matches!(
            long.next_chunk().await,
            Err(StorageError::HashMismatch)
        ));

        let mut differs = read_of(&[b"hello"], Some(6)).verified(&good, Some(5));
        assert!(matches!(
            differs.next_chunk().await,
            Err(StorageError::HashMismatch)
        ));
        assert!(differs.next_chunk().await.unwrap().is_none());
    }
}
