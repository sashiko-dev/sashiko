// Copyright 2026 The Sashiko Authors
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     https://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

//! Running git subprocesses with a bound on what they can return.
//!
//! A tool asks git a question on behalf of a model, and the model chooses the
//! question. A pattern the model expected to be narrow can match most of the
//! tree, and `Command::output` will hold every byte of that in memory before
//! the tool gets a chance to cut it down to a context budget. Capturing
//! through [`capped_output`] instead stops reading once the answer is already
//! far larger than any budget can use, and stops the command with it.

use anyhow::{Context, Result};
use std::process::{ExitStatus, Stdio};
use std::time::Duration;
use tokio::io::AsyncReadExt;
use tokio::process::Command;
use tokio::time::timeout;

/// Bytes of stdout kept from a git subprocess.
///
/// Tool budgets are tens of kilobytes, so this leaves two orders of magnitude
/// of headroom for a legitimately large answer while keeping a pathological
/// one from growing without limit.
pub const MAX_CAPTURED_STDOUT: usize = 8 * 1024 * 1024;

/// Bytes of stderr kept from a git subprocess. Only ever used for messages.
const MAX_CAPTURED_STDERR: usize = 64 * 1024;

/// Bytes kept from a single stdout line when streaming line by line.
const MAX_LINE_BYTES: usize = 64 * 1024;

/// What a git subprocess produced, with stdout bounded.
pub struct CappedOutput {
    pub status: ExitStatus,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
    /// Set when the command produced more than [`MAX_CAPTURED_STDOUT`] and was
    /// stopped. The status then reflects the signal used to stop it, not the
    /// result of the command.
    pub stdout_capped: bool,
    /// Set when the command was killed after exceeding its wall-clock bound.
    /// The captured stdout/stderr still hold whatever was read before the kill.
    pub timed_out: bool,
}

impl CappedOutput {
    /// Whether the command answered the question, either by succeeding or by
    /// producing all the output a caller can use.
    pub fn is_usable(&self) -> bool {
        self.status.success() || self.stdout_capped
    }
}

/// How long one tool command may run. The model chooses the arguments, and a
/// grep pattern is PCRE, so without a bound one call can backtrack until the
/// whole review times out.
pub const TOOL_COMMAND_TIMEOUT: Duration = Duration::from_secs(120);

/// Aborts a spawned task when dropped, so an early return, an error, or a
/// cancelled (timed-out) future does not leave a drain task holding the pipe
/// open and buffering output from descendants that outlive the call.
struct AbortOnDrop(tokio::task::AbortHandle);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

struct LiveGroupGuard {
    pgid: i32,
    armed: bool,
}

impl LiveGroupGuard {
    fn new(pgid: i32) -> Self {
        crate::ai::cli_common::register_live_group(pgid);
        Self { pgid, armed: true }
    }

    fn disarm(&mut self) {
        if self.armed {
            self.armed = false;
            crate::ai::cli_common::unregister_live_group(self.pgid);
        }
    }
}

impl Drop for LiveGroupGuard {
    fn drop(&mut self) {
        if self.armed {
            kill_process_group(self.pgid);
            crate::ai::cli_common::unregister_live_group(self.pgid);
        }
    }
}

/// Marker error for a command that exceeded its wall-clock bound, so callers
/// can recognise a timeout without matching on message text.
#[derive(Debug)]
pub struct TimedOut(pub Duration);

impl std::fmt::Display for TimedOut {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "command timed out after {:?}", self.0)
    }
}

impl std::error::Error for TimedOut {}

fn kill_process(pid: i32) {
    if pid > 1
        && let Some(pid) = rustix::process::Pid::from_raw(pid)
    {
        let _ = rustix::process::kill_process(pid, rustix::process::Signal::KILL);
    }
}

fn kill_process_group(pgid: i32) {
    if pgid > 1
        && let Some(pid) = rustix::process::Pid::from_raw(pgid)
    {
        let _ = rustix::process::kill_process_group(pid, rustix::process::Signal::KILL);
    }
}

/// Runs a command and captures its output, giving up on stdout beyond
/// [`MAX_CAPTURED_STDOUT`] bytes and killing the command after
/// [`TOOL_COMMAND_TIMEOUT`].
///
/// A capped capture is cut back to the last complete line so callers never
/// have to reason about a partial one.
pub async fn capped_output(cmd: &mut Command) -> Result<CappedOutput> {
    capped_output_within(cmd, TOOL_COMMAND_TIMEOUT).await
}

/// Runs a command and captures its output, killing it after `limit` and
/// giving up on stdout beyond `max_stdout` bytes. When `keep_tail` is
/// true the stderr capture keeps the trailing bytes instead of the head. When
/// `group` is true the command runs in its own process group, which is killed
/// whole on timeout or when the stdout bound is hit.
pub async fn capped_output_with_timeout_and_limit(
    cmd: &mut Command,
    limit: Duration,
    max_stdout: usize,
    keep_tail: bool,
    group: bool,
) -> Result<CappedOutput> {
    cmd.kill_on_drop(true);
    if group {
        cmd.process_group(0);
    }
    let pgid = std::sync::Arc::new(std::sync::atomic::AtomicI32::new(0));
    let pgid_for_capture = Some(pgid.clone());
    let capture =
        capped_output_with_limit_inner(cmd, max_stdout, keep_tail, group, pgid_for_capture);
    tokio::pin!(capture);
    match tokio::time::timeout(limit, &mut capture).await {
        Ok(res) => res,
        Err(_) => {
            let pg = pgid.load(std::sync::atomic::Ordering::Relaxed);
            if pg > 1 {
                if group {
                    kill_process_group(pg);
                } else {
                    kill_process(pg);
                }
            }
            if !group {
                // A read-only tool that timed out must surface an error, not a
                // partial capture: callers treat an unusable capture as "no
                // matches", which would be a false negative.
                return Err(anyhow::Error::new(TimedOut(limit)));
            }
            // Kill the process, then let the capture finish: the pipes close
            // and the partial stdout/stderr are preserved for the model.
            match tokio::time::timeout(Duration::from_secs(5), &mut capture).await {
                Ok(Ok(mut out)) => {
                    out.timed_out = true;
                    Ok(out)
                }
                // The pipes never closed (a detached helper holds them); the
                // partial buffers are unreachable, so report a bare timeout.
                _ => Err(anyhow::Error::new(TimedOut(limit))),
            }
        }
    }
}

async fn capped_output_within(cmd: &mut Command, limit: Duration) -> Result<CappedOutput> {
    capped_output_with_timeout_and_limit(cmd, limit, MAX_CAPTURED_STDOUT, false, false).await
}

/// Runs a command and streams its stdout line by line to `on_line`, killing
/// the command after [`TOOL_COMMAND_TIMEOUT`].
///
/// Unlike [`capped_output`], this does not stop the command at
/// [`MAX_CAPTURED_STDOUT`] bytes of raw output, so tools like `git_find_files`
/// can filter a full `git ls-tree` stream in process while keeping memory
/// bounded to one line plus whatever `on_line` retains.
pub async fn for_each_line<F>(cmd: &mut Command, on_line: F) -> Result<CappedOutput>
where
    F: FnMut(&str),
{
    for_each_line_within(cmd, TOOL_COMMAND_TIMEOUT, on_line).await
}

async fn for_each_line_within<F>(
    cmd: &mut Command,
    limit: Duration,
    mut on_line: F,
) -> Result<CappedOutput>
where
    F: FnMut(&str),
{
    cmd.kill_on_drop(true);
    timeout(limit, async {
        let mut child = cmd
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .context("failed to spawn command")?;

        let mut out_pipe = child
            .stdout
            .take()
            .context("command stdout was not captured")?;
        let err_pipe = child
            .stderr
            .take()
            .context("command stderr was not captured")?;

        let stderr_drain = tokio::spawn(drain_capped(err_pipe, MAX_CAPTURED_STDERR));
        let _stderr_guard = AbortOnDrop(stderr_drain.abort_handle());

        let mut line_buf = Vec::new();
        let mut chunk = [0u8; 8192];
        loop {
            let n = out_pipe
                .read(&mut chunk)
                .await
                .context("failed to read command stdout")?;
            if n == 0 {
                if !line_buf.is_empty() {
                    emit_line(&line_buf, &mut on_line);
                }
                break;
            }
            let mut slice = &chunk[..n];
            while let Some(pos) = slice.iter().position(|&b| b == b'\n') {
                append_capped(&mut line_buf, &slice[..pos], MAX_LINE_BYTES);
                emit_line(&line_buf, &mut on_line);
                line_buf.clear();
                slice = &slice[pos + 1..];
            }
            append_capped(&mut line_buf, slice, MAX_LINE_BYTES);
        }

        let status = child.wait().await.context("failed to wait for command")?;
        let stderr = stderr_drain
            .await
            .context("stderr drain panicked")?
            .context("failed to read command stderr")?;

        Ok(CappedOutput {
            status,
            stdout: Vec::new(),
            stderr,
            stdout_capped: false,
            timed_out: false,
        })
    })
    .await
    .with_context(|| format!("command timed out after {limit:?}"))?
}

fn append_capped(buf: &mut Vec<u8>, slice: &[u8], cap: usize) {
    if buf.len() < cap {
        let room = cap - buf.len();
        buf.extend_from_slice(&slice[..slice.len().min(room)]);
    }
}

fn emit_line<F: FnMut(&str)>(raw: &[u8], on_line: &mut F) {
    let raw = raw.strip_suffix(b"\r").unwrap_or(raw);
    let line = String::from_utf8_lossy(raw);
    on_line(&line);
}

/// Runs a command and captures its output, giving up on stdout beyond
/// `max_stdout` bytes and terminating the child process early when the limit is
/// exceeded.
pub async fn capped_output_with_limit(
    cmd: &mut Command,
    max_stdout: usize,
) -> Result<CappedOutput> {
    capped_output_with_limit_inner(cmd, max_stdout, false, false, None).await
}

async fn capped_output_with_limit_inner(
    cmd: &mut Command,
    max_stdout: usize,
    keep_tail: bool,
    group: bool,
    pgid_out: Option<std::sync::Arc<std::sync::atomic::AtomicI32>>,
) -> Result<CappedOutput> {
    let mut child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("failed to spawn command")?;
    if let Some(pgid_out) = &pgid_out {
        pgid_out.store(
            child.id().unwrap_or(0) as i32,
            std::sync::atomic::Ordering::Relaxed,
        );
    }
    let mut group_guard = if pgid_out.is_some() && group {
        let pgid = child.id().unwrap_or(0) as i32;
        Some(LiveGroupGuard::new(pgid))
    } else {
        None
    };

    let out_pipe = child
        .stdout
        .take()
        .context("command stdout was not captured")?;
    let err_pipe = child
        .stderr
        .take()
        .context("command stderr was not captured")?;

    // stderr has to be drained for the whole life of the child even though
    // only the first part of it is worth keeping, because a child blocked
    // writing to a pipe nobody reads never exits.
    let stderr_drain = tokio::spawn(async move {
        if keep_tail {
            let (buf, _) = drain_capped_tail(err_pipe, MAX_CAPTURED_STDERR).await?;
            Ok(buf)
        } else {
            drain_capped(err_pipe, MAX_CAPTURED_STDERR).await
        }
    });
    let _stderr_guard = AbortOnDrop(stderr_drain.abort_handle());

    // When keep_tail, drain to completion keeping only the tail; otherwise read
    // one byte past the limit so a capture that lands exactly on it is not
    // mistaken for a truncated one.
    let mut stdout = Vec::new();
    let mut tail_truncated = false;
    if keep_tail {
        let (tail, truncated) = drain_capped_tail(out_pipe, max_stdout).await?;
        stdout = tail;
        tail_truncated = truncated;
    } else {
        let mut out_reader = out_pipe.take(max_stdout as u64 + 1);
        out_reader
            .read_to_end(&mut stdout)
            .await
            .context("failed to read command stdout")?;
        // Close the stdout read end before killing the child: a forked
        // grandchild that inherits the pipe must get SIGPIPE/EPIPE, not block
        // on an open, unread end that only this reader still holds.
        drop(out_reader);
    }

    let stdout_capped = tail_truncated || stdout.len() > max_stdout;
    if stdout_capped {
        if !keep_tail {
            // A head capture can end mid-line, so cut back to the last complete
            // line. A tail capture already ends at the real end of the log.
            let end = stdout[..max_stdout]
                .iter()
                .rposition(|b| *b == b'\n')
                .map_or(max_stdout, |i| i + 1);
            stdout.truncate(end);
        }

        // A head capture stopped reading early, so stop the command too. A tail
        // capture already drained stdout to EOF and must not be killed here.
        if !keep_tail
            && let Some(pid) = child.id()
            && pid > 1
        {
            if group {
                kill_process_group(pid as i32);
            } else {
                // The child shares our process group; killing the group would
                // kill sashiko itself.
                kill_process(pid as i32);
            }
        }
        if !keep_tail {
            let _ = child.start_kill();
        }
    }

    // Drain stderr first: it returns when the pipe closes, and only then is it
    // safe to reap the leader and disarm the group. Reaping first would let the
    // kernel reuse the pgid while a detached descendant still holds the pipe.
    let stderr = stderr_drain
        .await
        .context("stderr drain panicked")?
        .context("failed to read command stderr")?;
    let status = child.wait().await.context("failed to wait for command")?;
    if let Some(pgid_out) = &pgid_out {
        pgid_out.store(0, std::sync::atomic::Ordering::Relaxed);
    }
    if let Some(g) = &mut group_guard {
        g.disarm();
    }

    Ok(CappedOutput {
        status,
        stdout,
        stderr,
        stdout_capped,
        timed_out: false,
    })
}

/// Reads a pipe to its end, keeping only the first `keep` bytes.
///
/// The remainder is read and dropped rather than left unread, so the writer is
/// never blocked on a full pipe.
async fn drain_capped<R>(mut reader: R, keep: usize) -> std::io::Result<Vec<u8>>
where
    R: tokio::io::AsyncRead + Unpin,
{
    let mut kept = Vec::new();
    let mut chunk = [0u8; 8192];
    loop {
        let n = reader.read(&mut chunk).await?;
        if n == 0 {
            return Ok(kept);
        }
        if kept.len() < keep {
            let room = keep - kept.len();
            kept.extend_from_slice(&chunk[..n.min(room)]);
        }
    }
}

/// Reads a pipe to its end, keeping only the last `keep` bytes.
async fn drain_capped_tail<R>(mut reader: R, keep: usize) -> std::io::Result<(Vec<u8>, bool)>
where
    R: tokio::io::AsyncRead + Unpin,
{
    let mut buf = Vec::new();
    let mut truncated = false;
    let mut chunk = [0u8; 8192];
    loop {
        let n = reader.read(&mut chunk).await?;
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&chunk[..n]);
        if buf.len() > keep * 2 {
            let excess = buf.len() - keep;
            buf.copy_within(excess.., 0);
            buf.truncate(keep);
            truncated = true;
        }
    }
    if buf.len() > keep {
        let excess = buf.len() - keep;
        buf.copy_within(excess.., 0);
        buf.truncate(keep);
        truncated = true;
    }
    Ok((buf, truncated))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every case here must finish promptly. A capture bug shows up as a hang,
    /// and a hang is far more expensive to diagnose than a failure.
    async fn run(cmd: &mut Command) -> CappedOutput {
        tokio::time::timeout(Duration::from_secs(30), capped_output(cmd))
            .await
            .expect("capture should not block")
            .expect("capture should succeed")
    }

    #[tokio::test]
    async fn gives_up_on_a_command_that_runs_too_long() {
        // sleep 30 is the stand-in for a grep pattern that backtracks.
        let mut cmd = Command::new("sleep");
        cmd.arg("30");

        let started = std::time::Instant::now();
        // For a read-only capture a timeout is an error, not a partial result:
        // "no matches" from a killed grep would be a false negative.
        let err = capped_output_within(&mut cmd, Duration::from_millis(200))
            .await
            .err()
            .expect("a command past its limit is an error");
        assert!(err.to_string().contains("timed out"), "{err:#}");
        assert!(started.elapsed() < Duration::from_secs(10));
    }

    #[tokio::test]
    async fn kills_the_command_it_gives_up_on() {
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("still-running");
        let mut cmd = Command::new("sh");
        cmd.arg("-c")
            .arg(format!("sleep 0.2 && touch {}", marker.display()));

        let _ = capped_output_within(&mut cmd, Duration::from_millis(50)).await;
        tokio::time::sleep(Duration::from_millis(350)).await;

        assert!(!marker.exists(), "the command outlived its timeout");
    }

    #[tokio::test]
    async fn keeps_small_output_whole() {
        let mut cmd = Command::new("printf");
        cmd.arg("one\ntwo\n");

        let out = run(&mut cmd).await;

        assert!(out.status.success());
        assert!(!out.stdout_capped);
        assert!(out.is_usable());
        assert_eq!(String::from_utf8_lossy(&out.stdout), "one\ntwo\n");
    }

    #[tokio::test]
    async fn caps_output_that_never_ends() {
        // yes(1) produces output until it is stopped, which is the bounded
        // stand-in for a grep that matches most of a tree.
        let mut cmd = Command::new("yes");
        cmd.arg("matching line of output");

        let out = run(&mut cmd).await;

        assert!(out.stdout_capped);
        assert!(out.is_usable());
        assert!(out.stdout.len() <= MAX_CAPTURED_STDOUT);
        assert!(out.stdout.ends_with(b"\n"), "should end on a line boundary");
    }

    #[tokio::test]
    async fn survives_a_child_that_floods_stderr() {
        // More stderr than is worth keeping. It still has to be read, or the
        // child blocks on a full pipe and never exits.
        let mut cmd = Command::new("sh");
        cmd.arg("-c")
            .arg("head -c 200000 /dev/zero | tr '\\0' 'e' >&2; echo done");

        let out = run(&mut cmd).await;

        assert!(out.status.success());
        assert!(!out.stdout_capped);
        assert_eq!(String::from_utf8_lossy(&out.stdout), "done\n");
        assert_eq!(out.stderr.len(), MAX_CAPTURED_STDERR);
    }

    #[tokio::test]
    async fn reports_failure_of_a_small_command() {
        let mut cmd = Command::new("false");

        let out = run(&mut cmd).await;

        assert!(!out.status.success());
        assert!(!out.stdout_capped);
        assert!(!out.is_usable());
    }

    #[tokio::test]
    async fn tail_mode_reports_truncation_and_bounds_output() {
        let mut cmd = Command::new("sh");
        cmd.arg("-c")
            .arg("head -c 100000 /dev/zero | tr '\\0' 'a'; printf ZZZTAIL");
        let out = capped_output_with_timeout_and_limit(
            &mut cmd,
            Duration::from_secs(30),
            1024,
            true,
            true,
        )
        .await
        .expect("capture should succeed");
        assert!(out.stdout_capped, "a 100 KB log should be marked truncated");
        assert!(out.stdout.len() <= 1024);
        assert!(
            out.stdout.ends_with(b"ZZZTAIL"),
            "tail mode must keep the end, not the head: {:?}",
            String::from_utf8_lossy(&out.stdout)
        );
    }

    #[tokio::test]
    async fn streams_lines_and_bounds_slow_commands() {
        let mut cmd = Command::new("printf");
        cmd.arg("alpha\r\nbeta\ngamma");
        let mut lines = Vec::new();
        let out = for_each_line(&mut cmd, |l| lines.push(l.to_string()))
            .await
            .expect("for_each_line should succeed");
        assert!(out.status.success());
        assert_eq!(lines, vec!["alpha", "beta", "gamma"]);
    }
}
