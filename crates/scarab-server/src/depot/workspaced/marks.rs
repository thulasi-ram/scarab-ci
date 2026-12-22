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
//! carries one attribute per Org.
//!
//! **A mark can be lost, never forged.** Two PUTs of one address may race
//! and drop each other's marks, a read that fetches an evicted file back
//! from its pack writes it unmarked, and a volume may refuse extended
//! attributes. Each costs a Cache miss or an upload. Only a PUT whose body
//! hashed to the address sets one.

use std::collections::HashMap;
use std::ffi::{CStr, CString};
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

/// How long a Run's Org is remembered. Short, because "no Org yet" is
/// remembered too, and a Cache saved under it is of no use to other Runs.
const RUN_ORG_TTL: Duration = Duration::from_secs(10);

/// How long to wait for a Run's Org. A blob PUT needs Postgres for little
/// else, so it goes on without it.
const RUN_ORG_TIMEOUT: Duration = Duration::from_secs(2);

/// Room for every attribute name of one file: Linux's own limit.
const NAMES_BUF: usize = 64 * 1024;

/// One owner's mark: the attribute's name. A hash, because an Org's name may
/// be longer than an attribute's; its first 96 bits, because a filesystem has
/// little room for names.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Mark(CString);

impl Mark {
    fn of(scope: &str) -> Self {
        let digest = hash_hex(scope.as_bytes());
        Self(CString::new(format!("{MARK_PREFIX}{}", &digest[..24])).expect("hex has no NUL"))
    }
}

/// The marks a Run's fences set and accept: the Org's, and the Run's own for
/// what it stored before its Org was known.
pub(super) struct RunMarks {
    run: Mark,
    org: Option<Mark>,
}

impl RunMarks {
    fn of(run: &str, org: Option<&str>) -> Self {
        Self {
            run: Mark::of(&format!("run:{run}")),
            org: org.map(|org| Mark::of(&format!("org:{org}"))),
        }
    }

    /// The mark this Run's PUTs set.
    fn own(&self) -> &Mark {
        self.org.as_ref().unwrap_or(&self.run)
    }

    /// Is one of this Run's marks among a file's attribute `names`?
    fn accept(&self, names: &[u8]) -> bool {
        [Some(&self.run), self.org.as_ref()]
            .into_iter()
            .flatten()
            .any(|mark| split_names(names).any(|name| name == mark.0.as_bytes()))
    }

    /// Read many files' marks with one buffer. Blocking.
    pub(super) fn reader(self) -> MarkReader {
        MarkReader {
            marks: self,
            buf: vec![0; NAMES_BUF],
        }
    }
}

/// See [`RunMarks::reader`].
pub(super) struct MarkReader {
    marks: RunMarks,
    buf: Vec<u8>,
}

impl MarkReader {
    /// `None` when there is no file at `path`, else whether the Run or its
    /// Org stored it.
    pub(super) fn stored_by_us(&mut self, path: &Path) -> Result<Option<bool>, WsError> {
        let names = attribute_names(path, &mut self.buf)
            .map_err(|e| warm_volume_error("list attributes", path, e))?;
        Ok(names.map(|names| self.marks.accept(names)))
    }
}

/// The Orgs of the Runs this replica heard from lately.
#[derive(Default)]
pub(super) struct RunOrgs(Mutex<HashMap<String, (Instant, Option<String>)>>);

/// The marks of `run`: one primary-key read of its row, at most every
/// [`RUN_ORG_TTL`]. An Org that cannot be read counts as none, so what the
/// Run stores meanwhile is its own only, and a Cache is a miss.
pub(super) async fn run_marks(state: &WorkspaceState, run: &str) -> RunMarks {
    let known = state
        .run_orgs
        .0
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .get(run)
        .filter(|(read_at, _)| read_at.elapsed() < RUN_ORG_TTL)
        .map(|(_, org)| org.clone());
    if let Some(org) = known {
        return RunMarks::of(run, org.as_deref());
    }
    let read = sqlx::query_scalar::<_, Option<String>>("SELECT tenant_org FROM runs WHERE id = $1")
        .bind(run)
        .fetch_optional(&state.db);
    let org = match tokio::time::timeout(RUN_ORG_TIMEOUT, read).await {
        Ok(Ok(row)) => row.flatten(),
        Ok(Err(e)) => {
            pack_rows_error("read a Run's Org", e);
            None
        }
        Err(_) => {
            tracing::warn!(run, "workspace service: reading a Run's Org timed out");
            None
        }
    };
    let found = RunMarks::of(run, org.as_deref());
    let mut orgs = state
        .run_orgs
        .0
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    orgs.retain(|_, (read_at, _)| read_at.elapsed() < RUN_ORG_TTL);
    orgs.insert(run.to_string(), (Instant::now(), org));
    found
}

/// Write `bytes` to the warm tier and, for a fenced PUT, mark them as the
/// Run's Org's. Answers whether the caller may be told they were here
/// already: for a fence, only if its own Org had stored them.
///
/// A warm write replaces the file and so drops its marks, so the marks it had
/// are put back.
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
    let marks = match fence {
        Some(fence) => Some(run_marks(state, &fence.run).await),
        None => None,
    };

    let at = path.clone();
    let before = tokio::task::spawn_blocking(move || {
        let mut buf = vec![0; NAMES_BUF];
        attribute_names(&at, &mut buf)
            .map(|names| names.map(<[u8]>::to_vec))
            .map_err(|e| warm_volume_error("list attributes", &at, e))
    })
    .await
    .map_err(|e| WsError::Backend(format!("reading a warm file's marks: {e}")))??;
    let already = match fence {
        None => before.is_some(),
        Some(_) => matches!((&before, &marks), (Some(names), Some(m)) if m.accept(names)),
    };

    warm_put(state, &format!("{dir}/{hash}"), bytes).await?;

    // This Run's mark first: a filesystem may have room for a few only.
    let mut to_set: Vec<Mark> = marks.iter().map(|m| m.own().clone()).collect();
    for name in before.iter().flat_map(|names| split_names(names)) {
        if name.starts_with(MARK_PREFIX.as_bytes()) {
            let mark = Mark(CString::new(name).expect("split at NUL"));
            if !to_set.contains(&mark) {
                to_set.push(mark);
            }
        }
    }
    if !to_set.is_empty() {
        let _ = tokio::task::spawn_blocking(move || {
            for mark in &to_set {
                if let Err(e) = set_attribute(&path, &mark.0) {
                    mark_not_set(&path, &e);
                    break;
                }
            }
        })
        .await;
    }
    Ok(already)
}

/// A mark was not set. Never the PUT's failure. The volume without extended
/// attributes was reported at boot ([`probe_marks`]).
fn mark_not_set(path: &Path, e: &io::Error) {
    static LAST: AtomicU64 = AtomicU64::new(0);
    let expected = matches!(
        e.kind(),
        io::ErrorKind::NotFound | io::ErrorKind::Unsupported
    );
    if !expected && !is_unsupported(e) && rate_limited(&LAST, 60) {
        tracing::warn!(
            path = %path.display(),
            error = %e,
            "warm tier: a file's Org mark was not set; a Cache that holds the file is a miss"
        );
    }
}

/// Find out at boot whether the warm volume keeps extended attributes, and
/// say what follows when it does not. Nothing else depends on the answer.
pub(super) fn probe_marks(warm_dir: &Path) {
    let path = warm_dir.join(".mark-probe");
    let mark = Mark::of("probe");
    let kept = std::fs::write(&path, b"")
        .and_then(|()| set_attribute(&path, &mark.0))
        .and_then(|()| {
            let mut buf = vec![0; NAMES_BUF];
            let names = attribute_names(&path, &mut buf)?.unwrap_or_default();
            let kept = split_names(names).any(|name| name == mark.0.as_bytes());
            Ok(kept)
        });
    let _ = std::fs::remove_file(&path);
    if !matches!(kept, Ok(true)) {
        tracing::warn!(
            warm_dir = %warm_dir.display(),
            error = ?kept.err(),
            "the warm volume does not keep extended attributes (`user.*`), so the Depot \
             cannot tell which Org stored a file: every Cache restore is a miss and every \
             drain uploads its cache directories again. Use a block or local volume \
             (ext4, xfs) for workspace.persistence, not NFS"
        );
    }
}

/// The names in a list the kernel filled: each ends in a NUL.
fn split_names(names: &[u8]) -> impl Iterator<Item = &[u8]> {
    names.split(|b| *b == 0).filter(|name| !name.is_empty())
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

/// The names of the file's extended attributes, NUL-separated, in `buf`;
/// `None` when there is no file. A filesystem without them has none to list.
fn attribute_names<'b>(path: &Path, buf: &'b mut [u8]) -> io::Result<Option<&'b [u8]>> {
    match sys::list(path, buf) {
        Ok(len) => Ok(Some(&buf[..len])),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) if is_unsupported(&e) => std::fs::metadata(path).map(|_| Some(&buf[..0])),
        Err(e) => Err(e),
    }
}

/// Set an attribute with an empty value: its name is all it says.
fn set_attribute(path: &Path, name: &CStr) -> io::Result<()> {
    sys::set(path, name)
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
mod sys {
    //! The two calls std has no wrapper for.

    use std::ffi::{CStr, CString};
    use std::io;
    use std::os::unix::ffi::OsStrExt;
    use std::path::Path;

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

    pub(super) fn set(path: &Path, name: &CStr) -> io::Result<()> {
        let path = c_path(path)?;
        // SAFETY: both strings are NUL-terminated, and an empty value is
        // never read.
        #[cfg(target_os = "linux")]
        let done = unsafe { libc::setxattr(path.as_ptr(), name.as_ptr(), std::ptr::null(), 0, 0) };
        // SAFETY: as above.
        #[cfg(target_os = "macos")]
        let done =
            unsafe { libc::setxattr(path.as_ptr(), name.as_ptr(), std::ptr::null(), 0, 0, 0) };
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

    pub(super) fn list(_: &Path, _: &mut [u8]) -> io::Result<usize> {
        Err(io::ErrorKind::Unsupported.into())
    }

    pub(super) fn set(_: &Path, _: &CStr) -> io::Result<()> {
        Err(io::ErrorKind::Unsupported.into())
    }
}
