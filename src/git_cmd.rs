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

//! Construction of git commands whose target repository cannot be hijacked.
//!
//! Git looks at its environment before it looks at the working directory when
//! it decides which repository a command operates on. A command that reads as
//! if it were anchored, for example one built with current_dir(worktree), is
//! therefore silently redirected whenever the process that spawned it exports
//! GIT_DIR or one of its relatives.
//!
//! Git itself is such a process: a command started from a linked worktree by
//! rebase with the exec option, by bisect run, or by a hook inherits a GIT_DIR
//! pointing at the worktree metadata of the surrounding repository. Running
//! the test suite that way once let fixtures that create throwaway
//! repositories in temporary directories reinitialise the repository the
//! suite itself was running in, which rewrote its configuration and hid every
//! branch.
//!
//! Every git command in this crate is built here so that the directory handed
//! to the constructor, and nothing inherited from the outside, decides which
//! repository is touched, and so that the output settings pinned below, the
//! ones that shape how commits, diffs and branch lists are printed, do not
//! follow the user's git config.

use std::path::Path;

/// Environment variables through which a parent process can point git at a
/// repository, an index, an object store, or extra configuration.
///
/// They are removed from every command this module builds. Whatever a call
/// site genuinely needs is passed as an argument or set on the returned
/// command, where it is visible in the code.
const INHERITED_LOCATION_VARS: [&str; 11] = [
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    "GIT_CEILING_DIRECTORIES",
    "GIT_COMMON_DIR",
    "GIT_CONFIG_COUNT",
    "GIT_CONFIG_PARAMETERS",
    "GIT_DIR",
    "GIT_INDEX_FILE",
    "GIT_NAMESPACE",
    "GIT_OBJECT_DIRECTORY",
    "GIT_PREFIX",
    "GIT_WORK_TREE",
];

/// Settings that change how git prints commits, diffs and branch lists,
/// each pinned to the value git uses when it is unset. The color settings
/// and log.decorate default to auto, which already means off on a pipe, so
/// they are pinned to false.
///
/// The user's and the system's git config are still read, and any of these
/// set there would otherwise reshape output that sashiko parses or hands to
/// a model: a one-line format.pretty cuts every commit message down to its
/// subject line, log.date=relative turns dates into "2 days ago", and
/// color.ui=always puts escape codes into a pipe. Options a call site passes
/// itself, such as --format, still take precedence over these. Settings that
/// run other programs, such as diff.external, are not pinned here.
const PINNED_OUTPUT_CONFIG: [&str; 15] = [
    "color.branch=false",
    "color.diff=false",
    "color.grep=false",
    "color.ui=false",
    "column.ui=never",
    "diff.dstPrefix=b/",
    "diff.mnemonicPrefix=false",
    "diff.noprefix=false",
    "diff.srcPrefix=a/",
    "format.pretty=medium",
    "log.abbrevCommit=false",
    "log.date=default",
    "log.decorate=false",
    "log.showRoot=true",
    "log.showSignature=false",
];

/// Configuration files the test suite reads, as opposed to the developer's.
///
/// Production code has to honour the caller's configuration: it decides which
/// credentials a fetch uses and which URL a remote really points at. The tests
/// build throwaway repositories and compare git's answers against the values
/// they set up themselves, and a global `url.<base>.insteadOf` rewrite changes
/// those answers because `git remote -v` prints the rewritten URL. Point both
/// files at `/dev/null` so that only the repository's own configuration is in
/// play during unit tests.
#[cfg(test)]
const TEST_CONFIG_FILES: [(&str, &str); 2] = [
    ("GIT_CONFIG_GLOBAL", "/dev/null"),
    ("GIT_CONFIG_SYSTEM", "/dev/null"),
];

/// Builds a git command of the given type with the inherited location
/// variables removed and the output settings pinned, optionally anchored to
/// a directory.
macro_rules! git_command {
    ($command:ty, $directory:expr) => {{
        let mut command = <$command>::new("git");
        for variable in INHERITED_LOCATION_VARS {
            command.env_remove(variable);
        }
        #[cfg(test)]
        {
            for (variable, value) in TEST_CONFIG_FILES {
                command.env(variable, value);
            }
        }
        for setting in PINNED_OUTPUT_CONFIG {
            command.arg("-c").arg(setting);
        }
        if let Some(directory) = $directory {
            command.current_dir(directory);
        }
        command
    }};
}

/// Builds a blocking git command that runs in `directory`.
pub fn in_dir(directory: impl AsRef<Path>) -> std::process::Command {
    git_command!(std::process::Command, Some(directory.as_ref()))
}

#[cfg(test)]
tokio::task_local! {
    // A stalled Git fixture must not change PATH for parallel tests.
    pub(crate) static TEST_GIT_PATH: std::path::PathBuf;
}

/// Builds an asynchronous git command that runs in `directory`.
///
/// `kill_on_drop(true)` is enabled by default so that cancelling or timing out
/// an awaiting future terminates the underlying `git` child process instead of
/// leaking an orphan (matching the explicit `kill_on_drop(true)` already used
/// by `git_ops` fetches and `worker::prefetch`). Callers that need a child to
/// outlive the handle may override this with `command.kill_on_drop(false)`.
pub fn in_dir_async(directory: impl AsRef<Path>) -> tokio::process::Command {
    let mut command = git_command!(tokio::process::Command, Some(directory.as_ref()));
    #[cfg(test)]
    let _ = TEST_GIT_PATH.try_with(|path| {
        command.env("PATH", path);
    });
    command.kill_on_drop(true);
    command
}

/// Builds an asynchronous git command that is not anchored anywhere.
///
/// This is for the few operations that name every path they touch as an
/// argument, such as cloning into a directory that does not exist yet. Use
/// [`in_dir_async`] for anything that works on an existing repository.
///
/// `kill_on_drop(true)` is enabled by default so that cancelling or timing out
/// an awaiting future terminates the underlying `git` child process instead of
/// leaking an orphan. Callers that need a child to outlive the handle may
/// override this with `command.kill_on_drop(false)`.
pub fn detached_async() -> tokio::process::Command {
    let mut command = git_command!(tokio::process::Command, None::<&Path>);
    command.kill_on_drop(true);
    command
}

tokio::task_local! {
    static ISOLATE_PROCESSES: Isolation;
}

#[derive(Clone, Copy)]
enum Isolation {
    Cancellable,
    SharedWriter,
}

/// Daemon preparation owns its Git hooks and transports. Other callers retain
/// the foreground process group for terminal prompts and terminal signals.
#[allow(dead_code)]
pub(crate) async fn with_isolated_processes<F: std::future::Future>(future: F) -> F::Output {
    ISOLATE_PROCESSES
        .scope(Isolation::Cancellable, future)
        .await
}

pub(crate) async fn with_shared_writer_processes<F: std::future::Future>(future: F) -> F::Output {
    ISOLATE_PROCESSES
        .scope(Isolation::SharedWriter, future)
        .await
}

pub(crate) fn processes_are_isolated() -> bool {
    ISOLATE_PROCESSES.try_with(|_| ()).is_ok()
}

/// Observe exit without releasing the leader's PID, then stop any descendants
/// still holding pipes before reaping it. Waiting for EOF first can deadlock
/// with a hook waiting for the Git process to disappear.
async fn wait_for_exit(
    child: &mut tokio::process::Child,
    group: &mut crate::process_group::GroupGuard,
    isolated: bool,
) -> std::io::Result<std::process::ExitStatus> {
    if isolated {
        use rustix::process::{Pid, WaitId, WaitIdOptions, waitid};
        let pid = child
            .id()
            .and_then(|id| Pid::from_raw(id as i32))
            .ok_or_else(|| std::io::Error::other("Git child has no PID"))?;
        let mut signal = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::child())?;
        loop {
            match waitid(
                WaitId::Pid(pid),
                WaitIdOptions::EXITED | WaitIdOptions::NOHANG | WaitIdOptions::NOWAIT,
            ) {
                Ok(Some(_)) => break,
                Ok(None) => {
                    signal.recv().await.ok_or_else(|| {
                        std::io::Error::other("SIGCHLD stream closed while waiting for Git")
                    })?;
                }
                Err(rustix::io::Errno::INTR) => continue,
                Err(error) => return Err(error.into()),
            }
        }
        // The unreaped leader still reserves the group ID. No group signal
        // may follow child.wait(), which releases that reservation.
        group.kill();
    }
    child.wait().await
}

/// Feed stdin, drain both output pipes, and observe exit concurrently. Only
/// daemon preparation isolates the process group; cancellation elsewhere keeps
/// the existing kill-on-drop policy without changing terminal job control.
pub(crate) async fn output(
    command: &mut tokio::process::Command,
    input: Option<&[u8]>,
) -> std::io::Result<std::process::Output> {
    output_with_limit(command, input, None, None).await
}

/// Limit both output streams of a read-only query. Exceeding either limit
/// cancels the command rather than returning a silently truncated response.
pub(crate) async fn output_limited(
    command: &mut tokio::process::Command,
    max_bytes: usize,
) -> std::io::Result<std::process::Output> {
    output_with_limit(command, None, Some(max_bytes), None).await
}

async fn read_output(
    pipe: impl tokio::io::AsyncRead + Unpin,
    max_bytes: Option<usize>,
) -> std::io::Result<Vec<u8>> {
    use tokio::io::AsyncReadExt;
    let limit = match max_bytes {
        Some(limit) => limit.checked_add(1).ok_or_else(|| {
            std::io::Error::new(std::io::ErrorKind::InvalidInput, "Invalid Git output limit")
        })? as u64,
        None => u64::MAX,
    };
    let mut bytes = Vec::new();
    pipe.take(limit).read_to_end(&mut bytes).await?;
    if max_bytes.is_some_and(|limit| bytes.len() > limit) {
        return Err(std::io::Error::other("Git output limit exceeded"));
    }
    Ok(bytes)
}

/// Cancellation requests Git's lockfile-aware shutdown. The owning task
/// continues to drain output and reap the process under the original lock.
pub(crate) async fn output_until_cancelled(
    command: &mut tokio::process::Command,
    input: Option<&[u8]>,
    cancel: tokio::sync::oneshot::Receiver<()>,
) -> std::io::Result<std::process::Output> {
    output_with_limit(command, input, None, Some(cancel)).await
}

async fn output_with_limit(
    command: &mut tokio::process::Command,
    input: Option<&[u8]>,
    max_bytes: Option<usize>,
    mut cancel: Option<tokio::sync::oneshot::Receiver<()>>,
) -> std::io::Result<std::process::Output> {
    use std::process::Stdio;
    use tokio::io::AsyncWriteExt;

    command
        .stdin(if input.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    // The caller can drop its sender before the writer task is first polled.
    // A fast Git mutation could otherwise finish before cancellation reaches it.
    if let Some(rx) = &mut cancel
        && !matches!(
            rx.try_recv(),
            Err(tokio::sync::oneshot::error::TryRecvError::Empty)
        )
    {
        return Err(std::io::Error::new(
            std::io::ErrorKind::Interrupted,
            "Git operation cancelled before spawn",
        ));
    }
    let isolated = processes_are_isolated();
    let mut child = if isolated {
        crate::process_group::spawn(command)?
    } else {
        command.spawn()?
    };
    let pgid = child.id().filter(|_| isolated).map(|id| id as i32);
    let mut group = if ISOLATE_PROCESSES
        .try_with(|mode| matches!(mode, Isolation::SharedWriter))
        .unwrap_or(false)
    {
        crate::process_group::GroupGuard::shared_writer(pgid)
    } else {
        crate::process_group::GroupGuard::new(pgid)
    };
    let stdin = child.stdin.take();
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let write = async move {
        match (stdin, input) {
            (Some(mut stdin), Some(input)) => stdin.write_all(input).await,
            _ => Ok(()),
        }
    };
    let read = async {
        let (Some(stdout), Some(stderr)) = (stdout, stderr) else {
            return Err(std::io::Error::other("Git output pipes are missing"));
        };
        tokio::try_join!(
            read_output(stdout, max_bytes),
            read_output(stderr, max_bytes)
        )
    };
    // Cancellation also needs to wake the pipe readers if the leader
    // has already exited and a transport still holds a write end.
    use futures_util::FutureExt;
    use std::time::Duration;
    const GRACE: Duration = Duration::from_secs(2);
    let cancel = cancel.map(|rx| {
        async move {
            let _ = rx.await;
        }
        .shared()
    });
    let drain_cancel = cancel.clone();
    let drain = async {
        let Some(cancel) = drain_cancel else {
            return read.await.map(Some);
        };
        tokio::pin!(read);
        tokio::select! {
            result = &mut read => result.map(Some),
            () = cancel => tokio::time::timeout(GRACE, read).await.ok().transpose(),
        }
    };
    let wait = async {
        let Some(cancel) = cancel else {
            return wait_for_exit(&mut child, &mut group, isolated).await;
        };
        {
            let pid = child.id();
            let exit = wait_for_exit(&mut child, &mut group, isolated);
            tokio::pin!(exit);
            tokio::select! {
                biased;
                status = &mut exit => return status,
                () = cancel => {}
            }
            if let Some(pid) = pid {
                if isolated {
                    crate::process_group::terminate_group(pid as i32);
                } else if let Some(pid) = rustix::process::Pid::from_raw(pid as i32) {
                    let _ = rustix::process::kill_process(pid, rustix::process::Signal::TERM);
                }
            }
            if let Ok(status) = tokio::time::timeout(GRACE, exit).await {
                return status;
            }
        }
        group.kill();
        child.start_kill()?;
        child.wait().await
    };
    // A descendant may keep stdin open without ever reading it. Once
    // Git has exited and both outputs are drained, no further input can
    // reach Git. Preserve its diagnostics for rejected patches.
    let done = async {
        // A cancelled drain must not short-circuit the wait and release
        // the writer lock before the process has been reaped.
        let (output, status) = tokio::try_join!(drain, wait)?;
        let output = output.ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::Interrupted,
                "cancelled Git output drain",
            )
        })?;
        Ok::<_, std::io::Error>((output, status))
    };
    tokio::pin!(done);
    let (write_result, ((stdout, stderr), status)) = tokio::select! {
        biased;
        result = write => (result, done.await?),
        output = &mut done => (Err(std::io::ErrorKind::BrokenPipe.into()), output?),
    };
    if let Err(error) = write_result
        && (error.kind() != std::io::ErrorKind::BrokenPipe || status.success())
    {
        return Err(error);
    }
    Ok(std::process::Output {
        status,
        stdout,
        stderr,
    })
}

pub(crate) trait GitCommandExt {
    fn output_cancellable(
        &mut self,
    ) -> impl std::future::Future<Output = std::io::Result<std::process::Output>> + Send;
}

impl GitCommandExt for tokio::process::Command {
    fn output_cancellable(
        &mut self,
    ) -> impl std::future::Future<Output = std::io::Result<std::process::Output>> + Send {
        output(self, None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;
    use std::ffi::OsStr;
    use std::path::PathBuf;

    #[tokio::test]
    async fn cancellable_output_drains_while_writing_input() -> anyhow::Result<()> {
        let repo = tempfile::tempdir()?;
        let mut command = in_dir_async(repo.path());
        command.args([
            "-c",
            "alias.pipe-test=!head -c 262144 /dev/zero; cat >/dev/null",
            "pipe-test",
        ]);
        let input = vec![b'x'; 262144];
        let result = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            with_isolated_processes(output(&mut command, Some(&input))),
        )
        .await??;
        assert!(result.status.success());
        assert_eq!(result.stdout.len(), 262144);
        Ok(())
    }

    #[tokio::test]
    async fn early_stdin_close_preserves_failure_but_rejects_incomplete_success()
    -> anyhow::Result<()> {
        let input = vec![b'x'; 4 * 1024 * 1024];
        for isolated in [false, true] {
            for exit in [0, 42] {
                let mut command = tokio::process::Command::new("sh");
                command.kill_on_drop(true).args([
                    "-c",
                    &format!(
                        "exec 0<&-; printf stdout-marker; printf stderr-marker >&2; exit {exit}"
                    ),
                ]);
                let result = tokio::time::timeout(std::time::Duration::from_secs(10), async {
                    if isolated {
                        with_isolated_processes(output(&mut command, Some(&input))).await
                    } else {
                        output(&mut command, Some(&input)).await
                    }
                })
                .await?;
                if exit == 0 {
                    assert_eq!(result.unwrap_err().kind(), std::io::ErrorKind::BrokenPipe);
                } else {
                    let result = result?;
                    assert_eq!(result.status.code(), Some(exit));
                    assert_eq!(result.stdout, b"stdout-marker");
                    assert_eq!(result.stderr, b"stderr-marker");
                }
            }
        }
        Ok(())
    }

    #[tokio::test]
    async fn bounded_output_rejects_excess_on_either_stream() -> anyhow::Result<()> {
        for isolated in [false, true] {
            for redirect in ["", ">&2"] {
                let mut command = tokio::process::Command::new("sh");
                command.kill_on_drop(true).args([
                    "-c",
                    &format!("head -c 1048576 /dev/zero {redirect}; exec sleep 300"),
                ]);
                let result = tokio::time::timeout(std::time::Duration::from_secs(10), async {
                    if isolated {
                        with_isolated_processes(output_limited(&mut command, 4096)).await
                    } else {
                        output_limited(&mut command, 4096).await
                    }
                })
                .await?;
                assert_eq!(result.unwrap_err().to_string(), "Git output limit exceeded");
            }
        }
        let mut command = tokio::process::Command::new("sh");
        command
            .kill_on_drop(true)
            .args(["-c", "printf done; printf warn >&2"]);
        let output = output_limited(&mut command, 4).await?;
        assert!(output.status.success());
        assert_eq!(output.stdout, b"done");
        assert_eq!(output.stderr, b"warn");
        Ok(())
    }

    #[tokio::test]
    async fn process_isolation_is_scoped_to_preparation() -> anyhow::Result<()> {
        for isolated in [false, true] {
            let mut command = tokio::process::Command::new("sh");
            command.args(["-c", "ps -o pgid= -p $$"]);
            let result = if isolated {
                with_isolated_processes(output(&mut command, None)).await?
            } else {
                output(&mut command, None).await?
            };
            assert!(result.status.success());
            let group: i32 = String::from_utf8(result.stdout)?.trim().parse()?;
            assert_eq!(group != rustix::process::getpgrp().as_raw_pid(), isolated);
        }
        Ok(())
    }

    #[tokio::test]
    async fn exit_is_observed_while_descendants_hold_output_pipes() -> anyhow::Result<()> {
        for isolated in [false, true] {
            let mut command = tokio::process::Command::new("sh");
            command.kill_on_drop(true).args([
                "-c",
                "parent=$$; (while kill -0 \"$parent\" 2>/dev/null; do sleep .01; done) & printf done",
            ]);
            let result = tokio::time::timeout(std::time::Duration::from_secs(10), async {
                if isolated {
                    with_isolated_processes(output(&mut command, None)).await
                } else {
                    output(&mut command, None).await
                }
            })
            .await??;
            assert!(result.status.success());
            assert_eq!(result.stdout, b"done");
        }
        Ok(())
    }

    #[tokio::test]
    async fn inherited_stdin_does_not_block_after_exit() -> anyhow::Result<()> {
        let input = vec![b'x'; 4 * 1024 * 1024];
        for exit in [0, 42] {
            let mut command = tokio::process::Command::new("sh");
            command.args([
                "-c",
                &format!("exec 3<&0; sleep 5 <&3 >/dev/null 2>&1 & echo rejected >&2; exit {exit}"),
            ]);
            let result = tokio::time::timeout(
                std::time::Duration::from_secs(2),
                output(&mut command, Some(&input)),
            )
            .await?;
            if exit == 0 {
                assert_eq!(result.unwrap_err().kind(), std::io::ErrorKind::BrokenPipe);
            } else {
                let result = result?;
                assert_eq!(result.status.code(), Some(exit));
                assert_eq!(result.stderr, b"rejected\n");
            }
        }
        Ok(())
    }

    #[tokio::test]
    async fn normal_exit_kills_pipe_holder_and_unregisters_group() -> anyhow::Result<()> {
        let mut command = tokio::process::Command::new("sh");
        command.args(["-c", "sleep 60 & echo $$ $!; exit 0"]);
        let result = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            with_isolated_processes(output(&mut command, None)),
        )
        .await??;
        assert!(result.status.success());
        let pids = std::str::from_utf8(&result.stdout)?
            .split_whitespace()
            .map(str::parse::<i32>)
            .collect::<Result<Vec<_>, _>>()?;
        assert_eq!(pids.len(), 2);
        assert_group_stopped(pids).await
    }

    #[tokio::test]
    async fn already_cancelled_writer_does_not_spawn() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        for isolated in [false, true] {
            for send in [false, true] {
                let (cancel, cancelled) = tokio::sync::oneshot::channel();
                if send {
                    cancel.send(()).unwrap();
                } else {
                    drop(cancel);
                }
                // A spawn attempt would return NotFound instead of Interrupted.
                let mut command = tokio::process::Command::new(dir.path().join("missing"));
                let output = output_until_cancelled(&mut command, None, cancelled);
                let error = if isolated {
                    with_shared_writer_processes(output).await
                } else {
                    output.await
                }
                .unwrap_err();
                assert_eq!(error.kind(), std::io::ErrorKind::Interrupted);
            }
        }
        Ok(())
    }

    #[tokio::test]
    async fn cancelled_writer_escalates_and_stops_draining_inherited_pipes() -> anyhow::Result<()> {
        use std::time::Duration;
        for isolated in [true, false] {
            let dir = tempfile::tempdir()?;
            let mut command = tokio::process::Command::new("sh");
            command.kill_on_drop(true).current_dir(dir.path()).arg("-c");
            if isolated {
                command.arg("trap '' TERM; sleep 60 & echo $$ $! > ready; wait");
            } else {
                // This helper inherits the foreground group. Give it an
                // explicit way to exit even if the assertion fails.
                command.arg(
                    r#"(while test -d "$PWD" && ! test -e release; do sleep .05; done) &
                       echo $$ $! > ready; exit 0"#,
                );
            }
            let (cancel, cancelled) = tokio::sync::oneshot::channel();
            let run = async {
                let output = output_until_cancelled(&mut command, None, cancelled);
                if isolated {
                    with_shared_writer_processes(output).await
                } else {
                    output.await
                }
            };
            let stop = async {
                loop {
                    let pids: Vec<i32> = std::fs::read_to_string(dir.path().join("ready"))
                        .unwrap_or_default()
                        .split_whitespace()
                        .filter_map(|pid| pid.parse().ok())
                        .collect();
                    if pids.len() == 2 {
                        drop(cancel);
                        break pids;
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            };
            let (result, pids) = tokio::join!(
                tokio::time::timeout(Duration::from_secs(10), run),
                tokio::time::timeout(Duration::from_secs(10), stop)
            );
            let pids = pids?;
            if !isolated {
                std::fs::write(dir.path().join("release"), [])?;
            }
            match result? {
                Ok(out) => assert!(!out.status.success()),
                Err(error) => assert_eq!(error.kind(), std::io::ErrorKind::Interrupted),
            }
            assert_group_stopped(pids).await?;
        }
        Ok(())
    }

    #[tokio::test]
    async fn cancellation_kills_descendants_and_unregisters_the_group() -> anyhow::Result<()> {
        let directory = tempfile::tempdir()?;
        let pids_path = directory.path().join("pids");
        let mut command = tokio::process::Command::new("sh");
        command.env("PID_FILE", &pids_path).args([
            "-c",
            "sleep 300 & child=$!; printf '%s %s\\n' \"$$\" \"$child\" > \"$PID_FILE\"; wait",
        ]);
        let pids = tokio::time::timeout(std::time::Duration::from_secs(60), async {
            tokio::select! {
                result = with_isolated_processes(output(&mut command, None)) => {
                    panic!("stalled command returned: {result:?}");
                }
                pids = async {
                    loop {
                        let pids: Vec<i32> = std::fs::read_to_string(&pids_path)
                            .unwrap_or_default().split_whitespace()
                            .filter_map(|pid| pid.parse().ok()).collect();
                        if pids.len() == 2 { break pids; }
                        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                    }
                } => pids,
            }
        })
        .await?;
        assert_group_stopped(pids).await
    }

    async fn assert_group_stopped(pids: Vec<i32>) -> anyhow::Result<()> {
        assert!(!crate::process_group::live_group_ids().contains(&pids[0]));
        for pid in pids {
            tokio::time::timeout(std::time::Duration::from_secs(10), async {
                loop {
                    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat"));
                    if stat.is_err()
                        || stat.is_ok_and(|s| {
                            s.rsplit_once(") ")
                                .is_some_and(|(_, rest)| rest.starts_with('Z'))
                        })
                    {
                        break;
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                }
            })
            .await?;
        }
        Ok(())
    }

    /// The marker that must only ever appear in this module.
    const RAW_CONSTRUCTOR: &str = "Command::new(\"git\")";

    fn removed_variables<'a, I>(envs: I) -> HashSet<String>
    where
        I: Iterator<Item = (&'a OsStr, Option<&'a OsStr>)>,
    {
        envs.filter(|(_, value)| value.is_none())
            .map(|(name, _)| name.to_string_lossy().into_owned())
            .collect()
    }

    fn configured_files<'a, I>(envs: I) -> HashSet<(String, String)>
    where
        I: Iterator<Item = (&'a OsStr, Option<&'a OsStr>)>,
    {
        envs.filter_map(|(name, value)| {
            value.map(|value| {
                (
                    name.to_string_lossy().into_owned(),
                    value.to_string_lossy().into_owned(),
                )
            })
        })
        .collect()
    }

    /// The tests must read the fixtures' own configuration, not the one the
    /// developer has in ~/.gitconfig or /etc/gitconfig: a URL rewrite there
    /// changes what `git remote -v` reports back.
    #[test]
    fn test_commands_read_only_the_repository_configuration() {
        let expected: HashSet<(String, String)> = TEST_CONFIG_FILES
            .iter()
            .map(|(name, value)| (name.to_string(), value.to_string()))
            .collect();

        let blocking = configured_files(in_dir("/tmp").get_envs());
        let asynchronous = configured_files(in_dir_async("/tmp").as_std().get_envs());
        let detached = configured_files(detached_async().as_std().get_envs());
        for (label, configured) in [
            ("blocking", blocking),
            ("asynchronous", asynchronous),
            ("detached", detached),
        ] {
            assert!(
                expected.is_subset(&configured),
                "{label} command reads the caller's configuration"
            );
        }
    }

    #[test]
    fn test_blocking_command_drops_inherited_locations() {
        let command = in_dir("/tmp");
        let removed = removed_variables(command.get_envs());
        for variable in INHERITED_LOCATION_VARS {
            assert!(removed.contains(variable), "{variable} is still inherited");
        }
        assert_eq!(command.get_current_dir(), Some(Path::new("/tmp")));
    }

    #[test]
    fn test_asynchronous_command_drops_inherited_locations() {
        let command = in_dir_async("/tmp");
        let removed = removed_variables(command.as_std().get_envs());
        for variable in INHERITED_LOCATION_VARS {
            assert!(removed.contains(variable), "{variable} is still inherited");
        }
        assert_eq!(command.as_std().get_current_dir(), Some(Path::new("/tmp")));
        assert!(command.get_kill_on_drop());
    }

    #[test]
    fn test_detached_command_drops_inherited_locations() {
        let command = detached_async();
        let removed = removed_variables(command.as_std().get_envs());
        for variable in INHERITED_LOCATION_VARS {
            assert!(removed.contains(variable), "{variable} is still inherited");
        }
        assert_eq!(command.as_std().get_current_dir(), None);
        assert!(command.get_kill_on_drop());
    }

    fn resolved_git_dir(command: &mut std::process::Command) -> PathBuf {
        let output = command
            .args(["rev-parse", "--absolute-git-dir"])
            .output()
            .expect("git rev-parse");
        assert!(output.status.success(), "git rev-parse failed");
        let printed = String::from_utf8_lossy(&output.stdout).trim().to_string();
        std::fs::canonicalize(printed).expect("resolvable git directory")
    }

    /// The directory handed to the constructor, not the environment, has to
    /// decide which repository a command works on.
    #[test]
    fn test_the_handed_directory_decides_the_repository() {
        let anchor = tempfile::tempdir().expect("temporary anchor repository");
        let decoy = tempfile::tempdir().expect("temporary decoy repository");
        for repository in [anchor.path(), decoy.path()] {
            let status = in_dir(repository)
                .args(["init", "--quiet"])
                .status()
                .expect("git init");
            assert!(status.success(), "git init failed in {repository:?}");
        }
        let anchor_git_dir =
            std::fs::canonicalize(anchor.path().join(".git")).expect("anchor git directory");
        let decoy_git_dir =
            std::fs::canonicalize(decoy.path().join(".git")).expect("decoy git directory");

        // Putting the variable back reproduces what a git parent process
        // hands down, and shows that git obeys it over the directory.
        let mut hijacked = in_dir(anchor.path());
        hijacked.env("GIT_DIR", &decoy_git_dir);
        assert_eq!(resolved_git_dir(&mut hijacked), decoy_git_dir);

        // The constructor removes the variable, so the same command reaches
        // the repository it was pointed at.
        assert_eq!(resolved_git_dir(&mut in_dir(anchor.path())), anchor_git_dir);
    }

    /// Output settings in a repository's or user's config must not reach
    /// what git prints for sashiko.
    #[test]
    fn test_user_output_settings_do_not_change_what_git_prints() {
        let repository = tempfile::tempdir().expect("temporary repository");
        let git = |args: &[&str]| -> String {
            let output = in_dir(repository.path())
                .args(args)
                .output()
                .expect("git runs");
            assert!(
                output.status.success(),
                "git {args:?} failed: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            String::from_utf8(output.stdout).expect("utf8 output")
        };
        git(&["init", "--quiet"]);
        git(&["config", "user.name", "Test User"]);
        git(&["config", "user.email", "test@example.com"]);
        std::fs::write(repository.path().join("value.txt"), "changed\n").expect("write file");
        git(&["add", "value.txt"]);
        git(&[
            "-c",
            "commit.gpgsign=false",
            "commit",
            "--quiet",
            "--no-verify",
            "-m",
            "change value",
            "-m",
            "Explain why the value changes.",
            "-m",
            "Fixes: 0123456789ab (\"base\")",
        ]);
        for (key, value) in [
            ("format.pretty", "oneline"),
            ("log.date", "relative"),
            ("color.ui", "always"),
            ("log.decorate", "full"),
            ("log.abbrevCommit", "true"),
            ("diff.noprefix", "true"),
            ("log.showRoot", "false"),
        ] {
            git(&["config", key, value]);
        }
        let head = git(&["rev-parse", "HEAD"]).trim().to_string();

        let show = git(&["show", "HEAD"]);
        assert_eq!(show.lines().next(), Some(format!("commit {head}").as_str()));
        for expected in [
            "Author: Test User <test@example.com>",
            "Explain why the value changes.",
            "Fixes: 0123456789ab (\"base\")",
            "diff --git a/value.txt b/value.txt",
        ] {
            assert!(
                show.contains(expected),
                "{expected:?} missing from {show:?}"
            );
        }
        assert!(!show.contains('\u{1b}'), "escape code in {show:?}");
        assert!(!show.contains(" ago"), "relative date in {show:?}");
    }

    /// The test suite must never run with a repository forced on it, because
    /// every fixture that creates a throwaway repository would then write into
    /// whatever that variable points at. Running the suite under rebase with
    /// the exec option from a linked worktree is the way this happens.
    #[test]
    fn test_the_test_process_is_not_pointed_at_a_repository() {
        for variable in ["GIT_DIR", "GIT_WORK_TREE", "GIT_INDEX_FILE"] {
            assert!(
                std::env::var_os(variable).is_none(),
                "{variable} is set for the test process; do not run the suite \
                 from git rebase --exec, git bisect run, or a git hook"
            );
        }
    }

    fn rust_sources(directory: &Path, found: &mut Vec<PathBuf>) {
        let entries = std::fs::read_dir(directory).expect("readable source directory");
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                rust_sources(&path, found);
            } else if path.extension() == Some(OsStr::new("rs")) {
                found.push(path);
            }
        }
    }

    /// Every git spawn has to go through this module, so a new call site
    /// cannot reopen the hole that the sanitised constructors close.
    #[test]
    fn test_no_git_command_is_spawned_outside_this_module() {
        let sources = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("src");
        let mut files = Vec::new();
        rust_sources(&sources, &mut files);
        assert!(!files.is_empty(), "no sources found under {sources:?}");

        let this_module = sources.join("git_cmd.rs");
        let offenders: Vec<String> = files
            .into_iter()
            .filter(|path| *path != this_module)
            .filter(|path| {
                std::fs::read_to_string(path)
                    .expect("readable source file")
                    .contains(RAW_CONSTRUCTOR)
            })
            .map(|path| path.display().to_string())
            .collect();

        assert!(
            offenders.is_empty(),
            "{RAW_CONSTRUCTOR} must only appear in git_cmd.rs, because git \
             honours an inherited GIT_DIR over the working directory. Use \
             git_cmd::in_dir, git_cmd::in_dir_async or git_cmd::detached_async \
             instead. Offending files: {}",
            offenders.join(", ")
        );
    }
}
