//! Whose drains put a warm file here (git-bug 0543d7c).
//!
//! The warm tier keeps one file per address, whichever Org's drain sent it,
//! so a file being there says nothing about who may know of it. Two places
//! must know: a fenced `/have`, whose warm answer would otherwise tell any
//! token holder what other Orgs have stored, and the restore of a Cache,
//! whose root is a tree the saving Step wrote but whose children it may only
//! have named by hash.
//!
//! Each fenced PUT therefore marks the file with the Run's Org, as an
//! extended attribute: it costs no inode, it leaves with the file, and it
//! survives a restart. Several Orgs may store the same bytes, so a file
//! carries one attribute per Org, up to [`MAX_MARKS`]. The value is when the
//! mark was set, and says only which one to drop: when one more Org stores the
//! file, the oldest goes. The Orgs that share more files than that take turns
//! to miss. In the kernel's order the same few would miss each time. A random
//! one would be another Org's on each file, and one file without its mark is
//! a miss for the whole Cache.
//!
//! What must stay true:
//!
//! - **I1** An Org's mark is set only when a fenced PUT's body hashed to the
//!   address, or when the pack index says the caller's scope durably stored
//!   the blob. Putting back a mark the same file had copies one of those.
//! - **I2** The mark's name comes from `runs.tenant_org`, never from the
//!   request or the token.
//! - **I3** A mark can be lost (two PUTs race, an evicted file comes back from
//!   its pack, the volume refuses attributes). That costs a Cache miss, an
//!   index question or an upload. Never a 500, never a foreign read.
//! - **I4** A fenced `/have` answers "missing" alike for what another Org has,
//!   what nobody has and what never existed. Every tree is missing. Each
//!   address is probed once.
//! - **I5** A Cache restores when every tree and blob under its root is here
//!   and marked, or durable in the fence's scope. That is decided before the
//!   object is read from anywhere but this replica's warm files.
//! - **I6** A PUT answers 200 to a fence only for its own Org's mark. Content
//!   another Org has here is written again, as absent content is.
//! - **I7** A Run without an Org gets no other Run's warm-only content, and
//!   sets no mark.
//!
//! A Cache whose marks are lost is a miss until a Run saves it again. A Run
//! that only restores does not repair it.
//!
//! The scope is the Org's name. A route that deletes or renames an Org must
//! first drop its marks and `dedup_scope` values, or the next owner of the
//! name inherits them.

use std::collections::HashMap;
use std::ffi::CString;
use std::io;
use std::path::Path;
use std::sync::atomic::AtomicU64;
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

use scarab_executor_k8s::workspace_token::Fence;
use scarab_storage_s3::pack::PackMemberKind;

use crate::depot::workspaced::pack::pack_rows_error;
use crate::depot::workspaced::{
    hash_hex, rate_limited, warm_blob_path, warm_put, warm_tree_path, warm_volume_error,
    WorkspaceState, WsError,
};

/// The attribute names' prefix. Linux lets an ordinary process set only
/// attributes under `user.`.
const MARK_PREFIX: &str = "user.scarab.";

/// The most marks one file keeps. ext4 has room for about 70 of them in its
/// 4 KiB block, and `listxattr` fails past 64 KiB of names on xfs.
const MAX_MARKS: usize = 32;

/// How long a Run's Org is remembered, and that Postgres did not answer:
/// otherwise each PUT waits [`RUN_ORG_TIMEOUT`] while it is slow.
const RUN_ORG_TTL: Duration = Duration::from_secs(10);

/// How long "this Run has no Org" is remembered. Short: the Org may be about
/// to be stamped, and what is PUT meanwhile stays unmarked.
const NO_ORG_TTL: Duration = Duration::from_secs(1);

/// How long to wait for a Run's Org. A blob PUT needs Postgres for little
/// else, so it goes on without it.
const RUN_ORG_TIMEOUT: Duration = Duration::from_secs(2);

/// Room for every attribute name of one file: Linux's own limit.
const NAMES_BUF: usize = 64 * 1024;

/// One Org's mark: the attribute's name. A hash, because an Org's name may be
/// longer than an attribute's; its first 96 bits, because a filesystem has
/// little room for names.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Mark(CString);

impl Mark {
    fn of(scope: &str) -> Self {
        let digest = hash_hex(scope.as_bytes());
        Self(CString::new(format!("{MARK_PREFIX}{}", &digest[..24])).expect("hex has no NUL"))
    }
}

/// The mark of a Run's Org, or none for a Run without one (I7).
#[derive(Clone)]
pub(super) struct OrgMark(Option<Mark>);

impl OrgMark {
    fn of(org: Option<&str>) -> Self {
        Self(org.map(|org| Mark::of(&format!("org:{org}"))))
    }

    /// Is this Org's mark among a file's attribute `names`?
    fn accept(&self, names: &[u8]) -> bool {
        self.0
            .as_ref()
            .is_some_and(|mark| split_names(names).any(|name| name == mark.0.as_bytes()))
    }

    /// Read many files' marks with one buffer. Blocking.
    pub(super) fn reader(&self) -> MarkReader {
        MarkReader {
            mark: self.clone(),
            buf: vec![0; NAMES_BUF],
        }
    }
}

/// See [`OrgMark::reader`].
pub(super) struct MarkReader {
    mark: OrgMark,
    buf: Vec<u8>,
}

impl MarkReader {
    /// `None` when there is no file at `path`, else whether the Org stored it.
    pub(super) fn stored_by_us(&mut self, path: &Path) -> Result<Option<bool>, WsError> {
        let names = attribute_names(path, &mut self.buf)
            .map_err(|e| warm_volume_error("list attributes", path, e))?;
        Ok(names.map(|names| self.mark.accept(names)))
    }

    /// Mark a file the pack index says the caller's scope stored (I1), unless
    /// it has [`MAX_MARKS`] already. Best effort: without the mark, the next
    /// restore asks the index again.
    pub(super) fn mark_if_room(&mut self, path: &Path) {
        let Some(mark) = &self.mark.0 else { return };
        if let Ok(Some(names)) = attribute_names(path, &mut self.buf) {
            if marks_in(names).count() < MAX_MARKS {
                let _ = sys::set(path, &mark.0, &stamp_now());
            }
        }
    }
}

/// The Orgs of the Runs this replica heard from lately, and when to forget
/// each.
#[derive(Default)]
pub(super) struct RunOrgs(Mutex<HashMap<String, (Instant, Option<String>)>>);

/// The mark of `run`'s Org: one primary-key read of the Run's row, remembered
/// for a while. An Org that cannot be read counts as none, so what the Run
/// PUTs meanwhile is unmarked. When Postgres is slow, a PUT can wait here up
/// to [`RUN_ORG_TIMEOUT`].
pub(super) async fn org_mark(state: &WorkspaceState, run: &str) -> OrgMark {
    let orgs = || {
        state
            .run_orgs
            .0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    };
    let known = orgs()
        .get(run)
        .filter(|(until, _)| Instant::now() < *until)
        .map(|(_, org)| OrgMark::of(org.as_deref()));
    if let Some(mark) = known {
        return mark;
    }
    let read = sqlx::query_scalar::<_, Option<String>>("SELECT tenant_org FROM runs WHERE id = $1")
        .bind(run)
        .fetch_optional(&state.db);
    let (org, ttl) = match tokio::time::timeout(RUN_ORG_TIMEOUT, read).await {
        Ok(Ok(row)) => match row.flatten() {
            Some(org) => (Some(org), RUN_ORG_TTL),
            None => (None, NO_ORG_TTL),
        },
        Ok(Err(e)) => {
            pack_rows_error("read a Run's Org", e);
            return OrgMark(None);
        }
        Err(_) => {
            tracing::warn!(run, "workspace service: reading a Run's Org timed out");
            (None, RUN_ORG_TTL)
        }
    };
    let mark = OrgMark::of(org.as_deref());
    let now = Instant::now();
    let mut orgs = orgs();
    orgs.retain(|_, (until, _)| now < *until);
    orgs.insert(run.to_string(), (now + ttl, org));
    mark
}

/// Put `bytes` in the warm tier and, for a fenced PUT, mark them as the Run's
/// Org's. Answers whether the caller may be told they were here already: for a
/// fence, only if its own Org had stored them (I6).
///
/// A whole file with the Org's mark is kept, and its mtime set to now. Any
/// other is written. A warm write replaces the file and so drops its marks, so
/// those are put back.
pub(super) async fn seed_warm(
    state: &WorkspaceState,
    kind: PackMemberKind,
    hash: &str,
    bytes: Vec<u8>,
    fence: Option<&Fence>,
) -> Result<bool, WsError> {
    let (dir, path) = match kind {
        PackMemberKind::Blob => ("blobs", warm_blob_path(state, hash)),
        PackMemberKind::Tree => ("trees", warm_tree_path(state, hash)),
    };
    let mark = match fence {
        Some(fence) => org_mark(state, &fence.run).await,
        None => OrgMark(None),
    };

    let (at, ours, len) = (path.clone(), mark.clone(), bytes.len() as u64);
    let before = tokio::task::spawn_blocking(move || {
        let mut buf = vec![0; NAMES_BUF];
        let Some(names) = attribute_names(&at, &mut buf)
            .map_err(|e| warm_volume_error("list attributes", &at, e))?
        else {
            return Ok(Before::default());
        };
        let accepted = ours.accept(names);
        // A file of another length was cut short by a crash. The mtime call
        // also finds out whether the sweep took the file just now.
        let kept = accepted
            && std::fs::metadata(&at).is_ok_and(|meta| meta.len() == len)
            && filetime::set_file_mtime(&at, filetime::FileTime::now()).is_ok();
        let others = if kept {
            Vec::new()
        } else {
            marks_in(names)
                .map(|name| Mark(CString::new(name).expect("split at NUL")))
                .filter(|other| ours.0.as_ref() != Some(other))
                .map(|other| (sys::stamp(&at, &other.0), other))
                .collect()
        };
        Ok::<_, WsError>(Before {
            here: true,
            ours: accepted,
            kept,
            others,
        })
    })
    .await
    .map_err(|e| WsError::Backend(format!("reading a warm file's marks: {e}")))??;
    if before.kept {
        return Ok(true);
    }
    let already = match fence {
        None => before.here,
        Some(_) => before.ours,
    };

    warm_put(state, &format!("{dir}/{hash}"), bytes).await?;

    let _ = tokio::task::spawn_blocking(move || {
        let mut left = MAX_MARKS;
        // This Org's mark first: it is the one this PUT promises.
        if let Some(own) = &mark.0 {
            if let Err(e) = sys::set(&path, &own.0, &stamp_now()) {
                mark_not_set(&path, &e);
                return;
            }
            left -= 1;
        }
        let mut others = before.others;
        others.sort_by_key(|(stamp, _)| std::cmp::Reverse(*stamp));
        for (stamp, other) in others.into_iter().take(left) {
            if sys::set(&path, &other.0, &stamp.unwrap_or_default()).is_err() {
                return;
            }
        }
    })
    .await;
    Ok(already)
}

/// What [`seed_warm`] found at the address before it wrote.
#[derive(Default)]
struct Before {
    here: bool,
    /// It has the Org's mark.
    ours: bool,
    /// It is the Org's, whole and touched: there is nothing to write.
    kept: bool,
    /// The other Orgs' marks, each with when it was set.
    others: Vec<(Option<Stamp>, Mark)>,
}

/// When a mark was set, as its value: microseconds since 1970, big-endian, so
/// that the bytes sort by age. A mark without a readable one is `None`, which
/// sorts as the oldest.
type Stamp = [u8; 8];

fn stamp_now() -> Stamp {
    let since = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default();
    u64::try_from(since.as_micros())
        .unwrap_or(u64::MAX)
        .to_be_bytes()
}

/// The PUT's own mark was not set. Never the PUT's failure. The volume without
/// extended attributes was reported at boot ([`probe_marks`]).
fn mark_not_set(path: &Path, e: &io::Error) {
    static LAST: AtomicU64 = AtomicU64::new(0);
    let expected = e.kind() == io::ErrorKind::NotFound || is_unsupported(e);
    if !expected && rate_limited(&LAST, 60) {
        tracing::warn!(
            path = %path.display(),
            error = %e,
            "warm tier: a file's Org mark was not set; a Cache that holds the file is a miss \
             unless the Org has it in a pack"
        );
    }
}

/// Find out at boot whether the warm volume keeps extended attributes, and
/// say what follows when it does not. Nothing else depends on the answer.
pub(super) fn probe_marks(warm_dir: &Path) {
    let path = warm_dir.join(".mark-probe");
    if let Err(e) = std::fs::write(&path, b"") {
        tracing::warn!(
            warm_dir = %warm_dir.display(),
            error = %e,
            "could not write to the warm volume, so whether it keeps extended attributes \
             is not known"
        );
        return;
    }
    let mark = OrgMark(Some(Mark::of("probe")));
    let mut reader = mark.reader();
    reader.mark_if_room(&path);
    let kept = reader.stored_by_us(&path);
    let _ = std::fs::remove_file(&path);
    if !matches!(kept, Ok(Some(true))) {
        tracing::warn!(
            warm_dir = %warm_dir.display(),
            error = ?kept.err(),
            "the warm volume does not keep extended attributes (`user.*`), so the Depot \
             cannot tell which Org stored a file: a Cache restore is a miss unless the Org \
             also published all of it, and every drain uploads its cache directories \
             again. Use a block or local volume \
             (ext4, xfs) for workspace.persistence, not NFS"
        );
    }
}

/// The names in a list the kernel filled: each ends in a NUL.
fn split_names(names: &[u8]) -> impl Iterator<Item = &[u8]> {
    names.split(|b| *b == 0).filter(|name| !name.is_empty())
}

/// The Org marks among a file's attribute names.
fn marks_in(names: &[u8]) -> impl Iterator<Item = &[u8]> {
    split_names(names).filter(|name| name.starts_with(MARK_PREFIX.as_bytes()))
}

/// Does this error mean the filesystem keeps no extended attributes?
fn is_unsupported(e: &io::Error) -> bool {
    #[cfg(unix)]
    let known = e
        .raw_os_error()
        // One number on Linux, two on macOS.
        .is_some_and(|code| code == libc::ENOTSUP || code == libc::EOPNOTSUPP);
    #[cfg(not(unix))]
    let known = false;
    known || e.kind() == io::ErrorKind::Unsupported
}

/// Does this error mean the file has more names than can be listed?
fn is_too_many(e: &io::Error) -> bool {
    #[cfg(unix)]
    let known = e
        .raw_os_error()
        .is_some_and(|code| code == libc::E2BIG || code == libc::ERANGE);
    #[cfg(not(unix))]
    let known = {
        let _ = e;
        false
    };
    known
}

/// The names of the file's extended attributes, NUL-separated, in `buf`;
/// `None` when there is no file. A filesystem without them has none to list,
/// and a file with too many counts as having none, so that the next PUT writes
/// it again with a short list. Any other error is a sick volume.
fn attribute_names<'b>(path: &Path, buf: &'b mut [u8]) -> io::Result<Option<&'b [u8]>> {
    match sys::list(path, buf) {
        Ok(len) => Ok(Some(&buf[..len])),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) if is_unsupported(&e) || is_too_many(&e) => {
            std::fs::metadata(path).map(|_| Some(&buf[..0]))
        }
        Err(e) => Err(e),
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
mod sys {
    //! The calls std has no wrapper for.

    use std::ffi::{CStr, CString};
    use std::io;
    use std::os::unix::ffi::OsStrExt;
    use std::path::Path;

    use super::Stamp;

    fn c_path(path: &Path) -> io::Result<CString> {
        Ok(CString::new(path.as_os_str().as_bytes())?)
    }

    pub(super) fn list(path: &Path, buf: &mut [u8]) -> io::Result<usize> {
        let path = c_path(path)?;
        let to = buf.as_mut_ptr().cast::<libc::c_char>();
        // SAFETY: `path` is NUL-terminated, and the kernel writes at most
        // `buf.len()` bytes to `to`.
        #[cfg(target_os = "linux")]
        let len = unsafe { libc::listxattr(path.as_ptr(), to, buf.len()) };
        // SAFETY: as above.
        #[cfg(target_os = "macos")]
        let len = unsafe { libc::listxattr(path.as_ptr(), to, buf.len(), 0) };
        usize::try_from(len).map_err(|_| io::Error::last_os_error())
    }

    /// The value of a mark, unless it is missing or not a [`Stamp`].
    pub(super) fn stamp(path: &Path, name: &CStr) -> Option<Stamp> {
        let path = c_path(path).ok()?;
        let mut stamp = Stamp::default();
        let to = stamp.as_mut_ptr().cast::<libc::c_void>();
        // SAFETY: both strings are NUL-terminated, and the kernel writes at
        // most `stamp.len()` bytes to `to`.
        #[cfg(target_os = "linux")]
        let len = unsafe { libc::getxattr(path.as_ptr(), name.as_ptr(), to, stamp.len()) };
        // SAFETY: as above.
        #[cfg(target_os = "macos")]
        let len = unsafe { libc::getxattr(path.as_ptr(), name.as_ptr(), to, stamp.len(), 0, 0) };
        (usize::try_from(len) == Ok(stamp.len())).then_some(stamp)
    }

    pub(super) fn set(path: &Path, name: &CStr, stamp: &Stamp) -> io::Result<()> {
        let path = c_path(path)?;
        let (from, len) = (stamp.as_ptr().cast::<libc::c_void>(), stamp.len());
        // SAFETY: both strings are NUL-terminated, and `from` points to `len`
        // bytes.
        #[cfg(target_os = "linux")]
        let done = unsafe { libc::setxattr(path.as_ptr(), name.as_ptr(), from, len, 0) };
        // SAFETY: as above.
        #[cfg(target_os = "macos")]
        let done = unsafe { libc::setxattr(path.as_ptr(), name.as_ptr(), from, len, 0, 0) };
        if done == 0 {
            Ok(())
        } else {
            Err(io::Error::last_os_error())
        }
    }
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
mod sys {
    use std::ffi::CStr;
    use std::io;
    use std::path::Path;

    use super::Stamp;

    pub(super) fn stamp(_: &Path, _: &CStr) -> Option<Stamp> {
        None
    }

    pub(super) fn list(_: &Path, _: &mut [u8]) -> io::Result<usize> {
        Err(io::ErrorKind::Unsupported.into())
    }

    pub(super) fn set(_: &Path, _: &CStr, _: &Stamp) -> io::Result<()> {
        Err(io::ErrorKind::Unsupported.into())
    }
}
