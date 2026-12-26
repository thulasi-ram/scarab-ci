//! Running a command in a container through the API server's exec, and
//! framing its output so a truncated stream is detected.

use super::K8sExecutor;
use crate::drain::DrainExecOutcome;
use crate::names::WORKSPACE_EGRESS_CONTAINER;
use crate::pod::workspace::WORKSPACE_MOUNT_PATH;
use k8s_openapi::api::core::v1::Pod;
use kube::api::{Api, AttachParams};
use std::collections::HashSet;
use tokio::io::{AsyncRead, AsyncReadExt as _};
use tokio::sync::{Mutex, MutexGuard};

impl K8sExecutor {
    /// Run `sh -c cmd` in `container`, streaming `stdin_bytes` to it.
    /// `cmd` is `&'static str` because a shell parses it: a literal script
    /// cannot carry text from a pipeline file, a parameter or a forge payload.
    pub(crate) async fn exec_with_stdin(
        &self,
        pods: &Api<Pod>,
        pod: &str,
        container: &str,
        cmd: &'static str,
        stdin_bytes: Vec<u8>,
    ) -> Result<(), String> {
        // No read timeout: the command can run quietly for minutes.
        let pods = &self.stream_pods_or(pods);
        use tokio::io::AsyncWriteExt;
        let params = AttachParams::default()
            .container(container)
            .stdin(true)
            .stdout(true)
            .stderr(true);
        let mut proc = pods
            // nosemgrep: shell-c-with-non-literal-command -- cmd is &'static str, a literal script
            .exec(pod, ["sh", "-c", cmd], &params)
            .await
            .map_err(|e| format!("exec in {container}: {e}"))?;
        if let Some(mut stdin) = proc.stdin() {
            stdin
                .write_all(&stdin_bytes)
                .await
                .map_err(|e| e.to_string())?;
            stdin.shutdown().await.ok();
            drop(stdin);
        }
        // Best-effort join, but no longer SILENT. When this exec's command releases
        // a wait-loop (touching a marker), the container exits immediately and the
        // exec's status frame is torn down with it — a benign race, so an error
        // here must not be a verdict. What makes tolerating it safe is that this
        // call carries no DATA: its whole effect is one `touch`, the state machine
        // is derived from the Pod, and a release that did not happen leaves the
        // egress container running so the next poll re-issues it. That is the
        // opposite of `exec_capture_stdout`, whose bytes ARE the evidence and which
        // therefore fails closed (git-bug `a3e7845`).
        //
        // It is logged because "tolerated" and "invisible" are different things: a
        // release failing every poll until the step times out used to leave no
        // trace at all naming this exec.
        if let Err(e) = proc.join().await {
            tracing::debug!(
                pod = %pod,
                container = %container,
                "exec join failed after a control command; the Pod-derived state \
                 machine will re-issue it on the next poll: {e}"
            );
        }
        Ok(())
    }

    /// Run `sh -c cmd` in `container` and capture its stdout **only if the
    /// capture is provably complete** (git-bug `a3e7845`).
    ///
    /// `cmd` is `&'static str` for the reason given on
    /// [`exec_with_stdin`](Self::exec_with_stdin).
    ///
    /// Since ADR-0061 s3-drain this framing survives for **artifacts only**:
    /// [`harvest_artifacts`](Self::harvest_artifacts) is the one remaining
    /// caller (the workspace drain rides the Depot via `scarab-wsfetch drain`
    /// and a DrainRecord). It goes when artifacts ride the Depot too — a
    /// follow-up ticket, not this slice.
    ///
    /// # Why this is not "read the stream and trust it"
    ///
    /// The caller hands the bytes straight to [`unpack_dir`] and indexes the
    /// result as a Step's artifacts of record. A
    /// `tar` that dies partway — the egress container OOM-killed, node pressure,
    /// `SIGPIPE` at a 512-byte record boundary — produces a stdout stream that is
    /// **truncated but not an error**: `tar::Archive::unpack` treats a short read
    /// as end-of-archive and unpacks a *partial tree*, `Cas::ingest` hashes it
    /// happily, and the Attempt goes green claiming a snapshot that is missing
    /// files. That is silent data loss, and the class of thing CONTEXT.md §2 says
    /// this product may not do. The tolerance for a transient `workspace: broken
    /// pipe` in the kind tier (~1-in-9, git-bug `a0b42ad`) is the evidence that
    /// the trigger is real and not theoretical.
    ///
    /// # Two guards, and why neither alone is enough
    ///
    /// 1. **The remote command's exit status.** `AttachedProcess::join()` reports
    ///    only websocket/task failures — the remote `Status` frame arrives on a
    ///    separate channel that only [`kube::api::AttachedProcess::take_status`]
    ///    can see, so the previous code could not have noticed a `tar` that
    ///    exited non-zero. Note `take_status` MUST be called before `join`, which
    ///    drops the receiver.
    /// 2. **A sentinel appended to the stream itself.** `cmd && printf SENTINEL`
    ///    means the sentinel is on stdout *after* the payload, and only if the
    ///    command succeeded. So a stream missing its sentinel is truncated (or
    ///    the command failed) — detectable even when the status frame is lost,
    ///    which is exactly the case the status check cannot cover. The nonce makes
    ///    it unforgeable by the captured content and unmistakable for a leftover
    ///    from an earlier exec.
    ///
    /// The capture is in memory. The second value is held by a large one
    /// ([`LargeCaptures`]); keep it for as long as the bytes. `None` when it
    /// is large and another large one is held.
    ///
    /// It **fails closed**: no complete capture, no `Ok`. The callers turn that
    /// into `DriveErr::Transient`, which holds the egress barrier shut, withholds
    /// the verdict, and re-drains on the next poll — a delayed verdict instead of
    /// a wrong one.
    pub(crate) async fn exec_capture_stdout(
        &self,
        pods: &Api<Pod>,
        pod: &str,
        container: &str,
        cmd: &'static str,
    ) -> Result<Option<Captured<'_>>, String> {
        let Ok(turn) = self.large_captures.turn_if_large(pod) else {
            return Ok(None);
        };
        // No read timeout: the command can run quietly for minutes.
        let pods = &self.stream_pods_or(pods);
        let sentinel = stream_sentinel();
        let framed = framed_command(cmd, &sentinel);
        let params = AttachParams::default()
            .container(container)
            .stdout(true)
            .stderr(false);
        let mut proc = pods
            // nosemgrep: shell-c-with-non-literal-command -- cmd is &'static str; the sentinel is a hex nonce
            .exec(pod, ["sh", "-c", framed.as_str()], &params)
            .await
            .map_err(|e| format!("exec in {container}: {e}"))?;
        // Before `join`, which takes the status receiver away.
        let status = proc.take_status();
        let (out, large) = match proc.stdout() {
            Some(stdout) => {
                let read = self.large_captures.read(pod, stdout, turn).await;
                match read.map_err(|e| e.to_string())? {
                    Some(captured) => captured,
                    None => return Ok(None),
                }
            }
            None => (Vec::new(), None),
        };
        proc.join().await.map_err(|e| format!("exec join: {e}"))?;

        // Guard 1. A `Failure` status is decisive; an ABSENT status is not, because
        // the frame can legitimately be torn down with the container (see
        // `exec_with_stdin`) — and the sentinel below already proves completeness
        // on its own, so refusing on a missing frame would only add false reds.
        let status = match status {
            Some(fut) => fut.await,
            None => None,
        };
        if let Some(s) = &status {
            if s.status.as_deref() != Some("Success") {
                return Err(format!(
                    "exec in {container} reported failure: status={:?} reason={:?} message={:?}",
                    s.status, s.reason, s.message
                ));
            }
        }
        // Guard 2. The sentinel, which is the one that catches a stream cut short.
        let payload = strip_stream_sentinel(out, &sentinel).map_err(|e| {
            format!(
                "{e} (container {container}, remote status {:?}) — refusing to unpack a stream \
                 whose completeness cannot be established (git-bug a3e7845)",
                status.as_ref().map(|s| s.status.clone())
            )
        })?;
        Ok(Some((payload, large)))
    }

    /// Exec `scarab-wsfetch drain` in the egress helper container (ADR-0061
    /// s3-drain) and report what could be OBSERVED of it — never a verdict.
    ///
    /// Argv, not `sh -c`: the helper is the container's own binary and the
    /// globs need no shell (and must not meet one — a glob is data). The argv
    /// is transport only; the authoritative globs live on
    /// [`ANNOTATION_WS_OUTPUTS`] and the caller sourced them from there.
    ///
    /// The Depot URL and token file are NOT passed here: they ride the egress
    /// container's env (`SCARAB_WORKSPACE_URL` / `SCARAB_WORKSPACE_TOKEN_FILE`),
    /// the same pair the fetch mode reads, set in [`build_pod`].
    ///
    /// This deliberately does NOT use the sentinel framing of
    /// [`exec_capture_stdout`](Self::exec_capture_stdout): no payload crosses
    /// this exec. The truth about the drain is the DrainRecord on the Depot;
    /// the caller classifies RECORD-FIRST and uses this outcome only as a hint
    /// when there is no record. The second value is the helper's last output
    /// line ([`helper_last_line`]), for the cause when there is no record.
    pub(crate) async fn exec_drain(
        &self,
        pods: &Api<Pod>,
        pod: &str,
        output_globs: &[String],
        cache_dirs: &[String],
        inherited_paths: &[String],
    ) -> (DrainExecOutcome, Option<String>) {
        // No read timeout: the command can run quietly for minutes.
        let pods = &self.stream_pods_or(pods);
        let cmd = drain_argv(output_globs, cache_dirs, inherited_paths);
        let params = AttachParams::default()
            .container(WORKSPACE_EGRESS_CONTAINER)
            .stdout(true)
            .stderr(true);
        let mut proc = match pods.exec(pod, cmd, &params).await {
            Ok(proc) => proc,
            // The exec never started (container restarting, apiserver blip):
            // nothing ran, so nothing permanent can be concluded.
            Err(e) => return (DrainExecOutcome::StartFailed(e.to_string()), None),
        };
        // Before `join`, which takes the status receiver away.
        let status = proc.take_status();
        // Read stderr to EOF, then stdout — sequential, NOT concurrent. That
        // is sufficient here because the helper's output is a few log lines
        // (its payload goes to the Depot, not this exec), nowhere near enough
        // to fill the exec channel's buffering while the other stream is
        // still open; if it ever grows chatty, these two reads must
        // interleave (join!) or the helper could block on a full pipe. The
        // stderr tail is kept because it is the only human-readable clue when
        // there is no record to read.
        let mut stderr_buf = Vec::new();
        if let Some(mut stderr) = proc.stderr() {
            let _ = stderr.read_to_end(&mut stderr_buf).await;
        }
        let mut stdout_buf = Vec::new();
        if let Some(mut stdout) = proc.stdout() {
            let _ = stdout.read_to_end(&mut stdout_buf).await;
        }
        let line = helper_last_line(&stderr_buf, &stdout_buf);
        if let Err(e) = proc.join().await {
            return (
                DrainExecOutcome::StatusLost(format!("exec join: {e}")),
                line,
            );
        }
        let status = match status {
            Some(fut) => fut.await,
            None => None,
        };
        let Some(status) = status else {
            // The frame can legitimately be torn down with the container (see
            // `exec_with_stdin`) — the record decides; absent one this is
            // indeterminate, never fatal.
            return (
                DrainExecOutcome::StatusLost("no status frame".to_string()),
                line,
            );
        };
        if status.status.as_deref() == Some("Success") {
            return (DrainExecOutcome::Exit(0), line);
        }
        if let Some(code) = exec_status_exit_code(&status) {
            return (DrainExecOutcome::Exit(code), line);
        }
        (
            DrainExecOutcome::Failure(format!(
                "reason={:?} message={:?} stderr_tail={:?}",
                status.reason,
                status.message,
                tail_str(&stderr_buf, 512),
            )),
            line,
        )
    }
}

/// The largest capture that is read whatever else is in memory. Several Steps
/// are saved at once, so this many times that many bytes is what small
/// captures can take together.
const SMALL_CAPTURE_BYTES: u64 = 1024 * 1024;

/// A capture's bytes, and the turn a large one holds.
type Captured<'a> = (Vec<u8>, Option<MutexGuard<'a, ()>>);

/// Keeps one capture over [`SMALL_CAPTURE_BYTES`] in memory at a time. A
/// second one does not wait: its Step would hold a save turn and use up its
/// time limit meanwhile. It is refused, and its Pod is remembered, so the
/// command is not run again before the turn is free.
#[derive(Default)]
pub(super) struct LargeCaptures {
    turn: Mutex<()>,
    /// Pods whose capture was refused. One whose Step was then cancelled
    /// stays: a name each, for as long as the process lives.
    refused: std::sync::Mutex<HashSet<String>>,
}

impl LargeCaptures {
    /// The turn for `pod` if its capture is known to be large. `Err` when it
    /// is and the turn is taken.
    fn turn_if_large(&self, pod: &str) -> Result<Option<MutexGuard<'_, ()>>, ()> {
        if !self.refused().contains(pod) {
            return Ok(None);
        }
        self.turn.try_lock().map(Some).map_err(|_| ())
    }

    /// Read `stdout` of `pod` to its end, with `turn` if it holds one. `None`
    /// when it is large and the turn is taken.
    async fn read<'a>(
        &'a self,
        pod: &str,
        mut stdout: impl AsyncRead + Unpin,
        mut turn: Option<MutexGuard<'a, ()>>,
    ) -> std::io::Result<Option<Captured<'a>>> {
        let mut out = Vec::new();
        let read = (&mut stdout)
            .take(SMALL_CAPTURE_BYTES)
            .read_to_end(&mut out)
            .await?;
        if read as u64 == SMALL_CAPTURE_BYTES {
            if turn.is_none() {
                turn = self.turn.try_lock().ok();
            }
            if turn.is_none() {
                self.refused().insert(pod.to_string());
                return Ok(None);
            }
            stdout.read_to_end(&mut out).await?;
        }
        self.refused().remove(pod);
        Ok(Some((out, turn)))
    }

    fn refused(&self) -> std::sync::MutexGuard<'_, HashSet<String>> {
        self.refused.lock().unwrap_or_else(|p| p.into_inner())
    }
}

/// The exit code inside a k8s exec `Status` frame, when it carries one: a
/// `Failure` with reason `NonZeroExitCode` records it as a `StatusCause` with
/// reason `ExitCode` and the code in `message`.
fn exec_status_exit_code(
    status: &k8s_openapi::apimachinery::pkg::apis::meta::v1::Status,
) -> Option<i32> {
    status
        .details
        .as_ref()?
        .causes
        .as_ref()?
        .iter()
        .find(|c| c.reason.as_deref() == Some("ExitCode"))
        .and_then(|c| c.message.as_deref())
        .and_then(|m| m.trim().parse().ok())
}

/// The last `max` bytes of a stream, lossily decoded — a diagnostic tail.
/// The drain helper's last non-empty output line, stderr first (where
/// `scarab-wsfetch drain` writes why it exits 12), else stdout, at most
/// [`HELPER_LINE_MAX`] characters. `None` when it printed nothing.
fn helper_last_line(stderr: &[u8], stdout: &[u8]) -> Option<String> {
    let last = |b: &[u8]| {
        String::from_utf8_lossy(b)
            .lines()
            .rev()
            .map(str::trim)
            .find(|l| !l.is_empty())
            .map(str::to_string)
    };
    let line = last(stderr).or_else(|| last(stdout))?;
    if line.chars().count() <= HELPER_LINE_MAX {
        return Some(line);
    }
    Some(line.chars().take(HELPER_LINE_MAX).collect::<String>() + "…")
}

/// How much of the helper's line a drain cause carries.
const HELPER_LINE_MAX: usize = 400;

fn tail_str(bytes: &[u8], max: usize) -> String {
    let start = bytes.len().saturating_sub(max);
    String::from_utf8_lossy(&bytes[start..]).into_owned()
}

/// A per-exec end-of-stream sentinel for [`framed_command`].
///
/// Unique per call — wall clock plus a process-wide counter — so it can be
/// neither forged by the captured bytes nor confused with an earlier exec's.
/// It is a framing marker, not a secret; unguessability is not the property
/// being bought, uniqueness is.
fn stream_sentinel() -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or_default();
    let seq = SEQ.fetch_add(1, Ordering::Relaxed);
    format!("__scarab-eos-{nanos:x}-{seq:x}__")
}

/// Wrap `cmd` so its stdout is terminated by `sentinel` **only on success**.
///
/// `&&` is the whole mechanism: if `cmd` fails or is killed, `printf` never runs
/// and the stream has no sentinel. Trailing bytes after a tar archive are
/// harmless — a tar reader stops at the two zero blocks — but they are stripped
/// anyway by [`strip_stream_sentinel`] before anything unpacks the payload.
fn framed_command(cmd: &str, sentinel: &str) -> String {
    format!("{cmd} && printf '%s' '{sentinel}'")
}

/// Verify `out` ends with `sentinel` and return the payload without it.
///
/// The inverse of [`framed_command`], and the truncation detector: a payload that
/// does not end in its own sentinel was cut short (or its command failed), and
/// must never reach [`unpack_dir`].
fn strip_stream_sentinel(mut out: Vec<u8>, sentinel: &str) -> Result<Vec<u8>, String> {
    let marker = sentinel.as_bytes();
    if !out.ends_with(marker) {
        return Err(format!(
            "captured stream is incomplete: {} bytes, no end-of-stream sentinel",
            out.len()
        ));
    }
    out.truncate(out.len() - marker.len());
    Ok(out)
}

/// The argv of `scarab-wsfetch drain` in the egress helper (ADR-0061
/// s3-drain): the authored `outputs:` globs, the cache dirs and the Run's
/// file input paths, each sourced from its Pod annotation by the caller.
/// Argv, not `sh -c`: a glob or a path is data.
pub(crate) fn drain_argv(
    output_globs: &[String],
    cache_dirs: &[String],
    inherited_paths: &[String],
) -> Vec<String> {
    let mut cmd: Vec<String> = vec![
        "scarab-wsfetch".to_string(),
        "drain".to_string(),
        "--workspace".to_string(),
        WORKSPACE_MOUNT_PATH.to_string(),
    ];
    for glob in output_globs {
        cmd.push("--outputs".to_string());
        cmd.push(glob.clone());
    }
    // Cache dirs (ADR-0065 s1): excluded from the published root and
    // reported as saves. Sourced from the Pod annotation, like the
    // outputs — the argv is only the transport of that truth.
    for dir in cache_dirs {
        cmd.push("--cache-dirs".to_string());
        cmd.push(dir.clone());
    }
    // The Run's file input paths (ADR 0096 §4), from the Pod annotation:
    // at each one the drain publishes what the Step inherited, never the
    // file. An image from before the flag exits 10 on it, so a skewed Pod
    // fails instead of publishing the file.
    for path in inherited_paths {
        cmd.push(scarab_workspace_client::INHERITED_PATH_FLAG.to_string());
        cmd.push(path.clone());
    }
    cmd
}

#[cfg(test)]
mod tests {
    use super::{
        drain_argv, framed_command, helper_last_line, stream_sentinel, strip_stream_sentinel,
        LargeCaptures, HELPER_LINE_MAX, SMALL_CAPTURE_BYTES,
    };
    use crate::executor::workspace::unpack_dir;

    /// While one large archive is in memory, small ones are still read. A
    /// second large one is refused at once, and not asked for again until the
    /// first is let go.
    #[tokio::test]
    async fn one_large_capture_is_in_memory_at_a_time_and_nothing_waits_for_it() {
        let bytes = vec![7u8; SMALL_CAPTURE_BYTES as usize + 10];
        let large = LargeCaptures::default();
        let (first, held) = large.read("a", &bytes[..], None).await.unwrap().unwrap();
        assert_eq!(first, bytes);
        assert!(held.is_some());

        let (small, none) = large.read("b", &bytes[..10], None).await.unwrap().unwrap();
        assert_eq!(small.len(), 10);
        assert!(none.is_none());

        assert!(large.turn_if_large("c").unwrap().is_none(), "not known yet");
        assert!(large.read("c", &bytes[..], None).await.unwrap().is_none());
        assert!(large.turn_if_large("c").is_err(), "the command would run");

        drop(held);
        let turn = large.turn_if_large("c").unwrap();
        assert!(turn.is_some());
        let (second, held) = large.read("c", &bytes[..], turn).await.unwrap().unwrap();
        assert_eq!(second, bytes);
        assert!(held.is_some());
    }

    /// The cause of a drain with no record keeps the helper's own reason
    /// (git-bug 068cc0b follow-up: an exit 12 said nothing about which 422).
    /// Stderr's last line wins, stdout is the fallback, and it is bounded.
    #[test]
    fn the_helper_last_line_is_kept_bounded_stderr_first() {
        let stderr = b"scarab-wsfetch: drain: drain state incomplete ... retrying in 500ms: x\n\
                       scarab-wsfetch: drain: record POST still incomplete after 10000ms \xe2\x80\x94 handing over: 422 drain_state_incomplete\n\n";
        assert_eq!(
            helper_last_line(stderr, b"ingest done\n").as_deref(),
            Some("scarab-wsfetch: drain: record POST still incomplete after 10000ms \u{2014} handing over: 422 drain_state_incomplete")
        );
        assert_eq!(
            helper_last_line(b"", b"only stdout\n").as_deref(),
            Some("only stdout")
        );
        assert_eq!(helper_last_line(b"\n  \n", b""), None);
        let long = "\u{e9}".repeat(HELPER_LINE_MAX + 50);
        let got = helper_last_line(long.as_bytes(), b"").unwrap();
        assert_eq!(
            got.chars().count(),
            HELPER_LINE_MAX + 1,
            "bounded, with an ellipsis"
        );
    }

    /// The drain's completeness guard (git-bug `a3e7845`).
    ///
    /// These are unit tests of [`strip_stream_sentinel`] and [`framed_command`]
    /// rather than of a live drain, and that is the point: the hazard is not a
    /// Kubernetes behaviour, it is that **a truncated tar is a valid tar**. Prove
    /// that once, in-process, and the guard that stands in front of it is pinned
    /// for every caller. The live tier's job is the wiring, not the arithmetic.
    mod stream_framing {
        use super::*;

        /// One tar entry: a 512-byte header plus its payload padded to 512, for the
        /// sub-512-byte files below. Cutting the stream at a multiple of this is
        /// cutting it at a record boundary, which is what a killed `tar` does.
        const ENTRY_BYTES: usize = 1024;

        /// A tar of three small files, entries appended in a KNOWN order so the
        /// truncation offsets below are arithmetic rather than guesswork.
        fn tar_of_three_files() -> Vec<u8> {
            let mut builder = tar::Builder::new(Vec::new());
            for name in ["a.txt", "b.txt", "c.txt"] {
                let body = format!("contents of {name}\n").into_bytes();
                let mut header = tar::Header::new_gnu();
                header.set_path(name).expect("path");
                header.set_size(body.len() as u64);
                header.set_mode(0o644);
                header.set_cksum();
                builder.append(&header, body.as_slice()).expect("append");
            }
            builder.into_inner().expect("finish")
        }

        fn unpack_count(bytes: &[u8]) -> Result<usize, String> {
            let out = tempfile::tempdir().expect("tmp");
            unpack_dir(bytes, out.path())?;
            Ok(std::fs::read_dir(out.path())
                .expect("read_dir")
                .filter_map(Result::ok)
                .filter(|e| e.path().is_file())
                .count())
        }

        /// THE HAZARD, demonstrated rather than asserted about. A tar stream cut at
        /// a 512-byte record boundary — an OOM-killed egress container, node
        /// pressure, a `SIGPIPE` — unpacks **without error** into a tree that is
        /// missing files. Nothing downstream can tell that apart from a small
        /// workspace: `Cas::ingest` hashes what it is given, and the Attempt
        /// publishes it as its authoritative snapshot with a green verdict.
        ///
        /// If this test ever starts failing because the `tar` crate learned to
        /// reject a short archive, that is good news — but the guard below is what
        /// this codebase relies on, not that.
        #[test]
        fn a_truncated_tar_unpacks_into_a_partial_tree_without_erroring() {
            let full = tar_of_three_files();
            assert_eq!(unpack_count(&full), Ok(3), "the whole archive has 3 files");

            // Keep the first entry's header + payload and nothing else.
            assert!(full.len() > ENTRY_BYTES);
            let truncated = full[..ENTRY_BYTES].to_vec();

            let partial = unpack_count(&truncated).expect(
                "a truncated tar is a VALID tar to the reader — this is the silent data loss",
            );
            assert!(
                partial < 3,
                "the truncated stream must have produced fewer files than it claimed to carry, \
                 got {partial}"
            );
        }

        /// The regression test for `a3e7845`: the same truncated stream, now framed,
        /// is refused **before** anything unpacks it. Fail-closed — the caller turns
        /// this into a transient drive error, which withholds the verdict rather
        /// than publishing a partial root.
        #[test]
        fn a_truncated_capture_is_rejected_before_it_can_be_unpacked() {
            let sentinel = stream_sentinel();
            let full = tar_of_three_files();
            // What the wire delivers when `tar` dies partway: a prefix of the
            // payload, and — because `framed_command` joins with `&&` — no
            // sentinel, because `printf` never ran.
            let truncated = full[..ENTRY_BYTES].to_vec();

            let err = strip_stream_sentinel(truncated, &sentinel)
                .expect_err("an unterminated stream must not be handed back as a payload");
            assert!(
                err.contains("incomplete"),
                "the error must name the reason: {err}"
            );
        }

        /// An empty capture is the same defect, not a benign empty workspace: a
        /// drain that produced nothing at all still owes its sentinel.
        #[test]
        fn an_empty_capture_is_rejected() {
            let sentinel = stream_sentinel();
            assert!(strip_stream_sentinel(Vec::new(), &sentinel).is_err());
        }

        /// A complete capture yields the payload byte-for-byte — the sentinel is
        /// framing, and must not survive into the bytes that get unpacked.
        #[test]
        fn a_complete_capture_round_trips_to_the_exact_payload() {
            let sentinel = stream_sentinel();
            let payload = tar_of_three_files();
            let mut wire = payload.clone();
            wire.extend_from_slice(sentinel.as_bytes());

            let stripped = strip_stream_sentinel(wire, &sentinel).expect("complete");
            assert_eq!(stripped, payload);
            assert_eq!(unpack_count(&stripped), Ok(3));
        }

        /// A sentinel that merely *appears* in the payload proves nothing: the guard
        /// is about the stream's END. (Contrived — the marker is unique per exec —
        /// but it is the property being claimed, so it is the property tested.)
        #[test]
        fn a_sentinel_in_the_middle_does_not_satisfy_the_guard() {
            let sentinel = stream_sentinel();
            let mut wire = sentinel.as_bytes().to_vec();
            wire.extend_from_slice(b"...more bytes were still arriving...");
            assert!(strip_stream_sentinel(wire, &sentinel).is_err());
        }

        /// The `&&` is the mechanism, so it is asserted: a shape that ran `printf`
        /// unconditionally would emit a sentinel for a `tar` that had just died,
        /// which is precisely the bug wearing the fix's clothes.
        #[test]
        fn the_framed_command_emits_the_sentinel_only_on_success() {
            let framed = framed_command("tar -cf - -C /workspace .", "__mark__");
            assert_eq!(
                framed, "tar -cf - -C /workspace . && printf '%s' '__mark__'",
                "the payload command must gate the sentinel"
            );
            assert!(!framed.contains(';'), "`;` would run printf regardless");
        }

        /// Unique per call: a leftover sentinel from an earlier exec on the same Pod
        /// must never be able to vouch for this one's stream.
        #[test]
        fn sentinels_are_unique_per_capture() {
            let a = stream_sentinel();
            let b = stream_sentinel();
            assert_ne!(a, b);
            // Shell-safe inside the single quotes `framed_command` puts them in.
            for s in [&a, &b] {
                assert!(
                    s.bytes()
                        .all(|c| c.is_ascii_alphanumeric() || c == b'_' || c == b'-'),
                    "{s} must not need shell quoting"
                );
            }
        }
    }

    /// Each flag of the drain argv is followed by its own value, in order,
    /// so a value that starts with `-` stays the value of the flag before
    /// it: the drain's parser takes the next argument as the value.
    ///
    /// Mutation killed: a flag pushed without its value, or values grouped
    /// after their flags.
    #[test]
    fn the_drain_argv_keeps_each_flag_with_its_value() {
        let s = |v: &[&str]| -> Vec<String> { v.iter().map(|x| x.to_string()).collect() };
        let argv = drain_argv(
            &s(&["dist"]),
            &s(&["target"]),
            &s(&["-x", "notes/release.md"]),
        );
        assert_eq!(
            argv,
            s(&[
                "scarab-wsfetch",
                "drain",
                "--workspace",
                "/workspace",
                "--outputs",
                "dist",
                "--cache-dirs",
                "target",
                "--inherited-path",
                "-x",
                "--inherited-path",
                "notes/release.md",
            ])
        );
    }
}
