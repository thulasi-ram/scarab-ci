//! Local filesystem helpers: safe joins, writing entries with their mode and
//! mtime, and reading a blob back from where the scan found it.

use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;

use scarab_storage::content::FlatEntry;
use scarab_storage::{system_time_from_unix_ms, StorageError};

// ---------------------------------------------------------------------------
// Local filesystem helpers
// ---------------------------------------------------------------------------
//
// These mirror the metadata handling in `scarab_storage_s3` (mode/mtime restore
// order, symlink-as-blob, unlink-before-write). They are duplicated because
// those helpers are private to that adapter and `scarab-storage` is a pure crate
// that cannot hold filesystem code. Lifting them into a shared place is a filed
// follow-up; until then `crates/scarab-storage-s3/tests/fidelity.rs` and
// `tests/service_roundtrip.rs` are the two proofs that they agree.

pub(crate) fn io_err(e: std::io::Error) -> StorageError {
    StorageError::Backend(e.to_string())
}

/// Join a manifest path onto the workspace root, refusing anything that could
/// escape it.
///
/// The manifest comes from the service, which is not the trust boundary a Step
/// Pod should rely on. `..` in a path would let a compromised or buggy service
/// write anywhere the Pod can reach.
pub(crate) fn safe_join(
    root: &std::path::Path,
    path: &str,
) -> Result<std::path::PathBuf, StorageError> {
    let mut out = root.to_path_buf();
    for segment in path.split('/') {
        match segment {
            "" | "." => continue,
            ".." => {
                return Err(StorageError::Backend(format!(
                    "refusing manifest path that escapes the workspace: {path}"
                )))
            }
            s => out.push(s),
        }
    }
    if out == root {
        return Err(StorageError::Backend(format!(
            "refusing empty manifest path: {path:?}"
        )));
    }
    Ok(out)
}

/// Write one file (or symlink) and restore its metadata.
pub(crate) fn write_entry(
    root: &std::path::Path,
    entry: &FlatEntry,
    data: &[u8],
) -> Result<(), StorageError> {
    let target = safe_join(root, &entry.path)?;
    if let Some(parent) = target.parent() {
        std::fs::create_dir_all(parent).map_err(io_err)?;
    }
    // Unlink first, always: an overlaying input must be able to replace a
    // read-only file (which `write` cannot open) or a symlink (which `symlink`
    // cannot create over), and unlinking needs permission on the directory
    // rather than the file. It also stops a write leaking through a link.
    if std::fs::symlink_metadata(&target).is_ok() {
        std::fs::remove_file(&target).map_err(io_err)?;
    }
    let is_symlink = matches!(entry.mode, Some(m) if m & 0o170_000 == scarab_storage::MODE_SYMLINK);
    if is_symlink {
        // The blob's content IS the link target path.
        let dest = std::path::Path::new(std::ffi::OsStr::from_bytes(data));
        std::os::unix::fs::symlink(dest, &target).map_err(io_err)?;
        // No chmod/utimes on a link itself: `std` has no `lutimes` and a link's
        // own mode is meaningless.
        return Ok(());
    }
    write_file(
        &target,
        data,
        entry.mode.map(|m| m & 0o7777),
        entry.mtime_ms,
    )
}

/// Write one file of a checkout with its metadata, through a single open handle.
///
/// This is `S3Storage::write_file`, for the same reason: `fs::write` +
/// reopen-for-`futimens` + path-`chmod` is five syscalls per file, and doing all
/// three on the handle we already have is three. ADR-0061 s2 recorded that win
/// against the adapter, and the client is the code path that *replaces* the
/// adapter on the feed leg — so the win only carries over if it lives here too.
///
/// The **ordering** s7 established is unchanged and still load-bearing: write,
/// then mtime, then mode. A `0o444` file chmod-ed before the time set could not
/// be reopened, and any write after `set_times` would bump the mtime back to now.
fn write_file(
    path: &std::path::Path,
    data: &[u8],
    mode: Option<u32>,
    mtime_ms: Option<i64>,
) -> Result<(), StorageError> {
    use std::io::Write;
    let mut file = std::fs::File::options()
        .write(true)
        .create(true)
        .truncate(true)
        .open(path)
        .map_err(io_err)?;
    file.write_all(data).map_err(io_err)?;
    if let Some(ms) = mtime_ms {
        file.set_times(std::fs::FileTimes::new().set_modified(system_time_from_unix_ms(ms)))
            .map_err(io_err)?;
    }
    if let Some(bits) = mode {
        // `fchmod` on the open handle, not a second path lookup.
        file.set_permissions(std::fs::Permissions::from_mode(bits))
            .map_err(io_err)?;
    }
    Ok(())
}

/// Restore `mtime_ms` then `mode` on an existing **directory**. Order matters:
/// chmod-ing to `0o500` first would make it impossible to reopen for the time
/// set. Files do not come through here — [`write_file`] does the same two
/// operations on the handle it already holds.
pub(crate) fn apply_metadata(
    path: &std::path::Path,
    mode: Option<u32>,
    mtime_ms: Option<i64>,
) -> Result<(), StorageError> {
    if let Some(ms) = mtime_ms {
        // A directory cannot be opened for writing; owning the fd is enough for
        // `futimens` either way.
        let dir = std::fs::File::open(path).map_err(io_err)?;
        dir.set_times(std::fs::FileTimes::new().set_modified(system_time_from_unix_ms(ms)))
            .map_err(io_err)?;
    }
    if let Some(bits) = mode {
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(bits)).map_err(io_err)?;
    }
    Ok(())
}

/// Where a blob's bytes come from during `ingest`.
#[derive(Clone)]
pub(crate) enum BlobSource {
    File {
        path: std::path::PathBuf,
        /// Size from the scan's `lstat` — what the upload byte budget charges
        /// BEFORE reading, so the read itself can never overshoot the budget.
        len: u64,
    },
    /// A symlink's target path, already read.
    Link(Vec<u8>),
}

impl BlobSource {
    pub(crate) fn len(&self) -> u64 {
        match self {
            BlobSource::File { len, .. } => *len,
            BlobSource::Link(bytes) => bytes.len() as u64,
        }
    }
}

/// `tokio::fs`, not `std::fs`: this runs inside a `buffer_unordered`, and a
/// blocking read there would serialise the very uploads it is feeding.
///
/// Whole-file, on purpose (ticket 16a7768 item 1): a streamed `PUT` body would
/// drop the Content-Length (chunked encoding — a wire change the Depot and
/// anything fronting it would have to be re-proven against) for a peak the
/// byte budget in [`ingest_report_inner`] already bounds. The residual is a
/// SINGLE file larger than the budget: it is read whole (its acquire is
/// clamped), so the helper's memory limit must exceed the largest single
/// output file — disclosed on the `workspace.helperMemoryMib` knob.
pub(crate) async fn read_blob_source(source: &BlobSource) -> Result<Vec<u8>, StorageError> {
    match source {
        BlobSource::File { path, .. } => tokio::fs::read(path).await.map_err(io_err),
        BlobSource::Link(bytes) => Ok(bytes.clone()),
    }
}

/// A file's mtime as unix-ms. Pre-epoch timestamps come back negative rather
/// than being dropped.
pub(crate) fn mtime_ms(meta: &std::fs::Metadata) -> Option<i64> {
    let modified = meta.modified().ok()?;
    scarab_storage::unix_ms_from_system_time(modified)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A manifest is not a trust boundary: the service could be buggy or hostile
    /// and a Step Pod must not write outside its own workspace either way.
    #[test]
    fn a_manifest_path_cannot_escape_the_workspace() {
        let root = std::path::Path::new("/w");
        assert!(safe_join(root, "src/main.rs").is_ok());
        assert!(safe_join(root, "../etc/passwd").is_err());
        assert!(safe_join(root, "a/../../b").is_err());
        assert!(safe_join(root, "").is_err());
        // A leading slash is stripped, not honoured — the manifest contract says
        // paths are workspace-relative.
        assert_eq!(
            safe_join(root, "/abs").unwrap(),
            std::path::Path::new("/w/abs")
        );
    }

    // -- fan-in fold (ticket 2e1a458) ---------------------------------------
}
