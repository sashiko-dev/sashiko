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

//! Shared cancellation and shutdown ownership of child process groups.

use rustix::process::Signal;
use std::sync::Mutex;
use tokio::process::{Child, Command};

/// Spawn a child in its own group. Git hooks/transports and CLI wrappers can
/// launch descendants, which must be terminated along with their parent.
/// The caller must retain a GroupGuard until it has reaped the child.
pub fn spawn(cmd: &mut Command) -> std::io::Result<Child> {
    cmd.process_group(0).kill_on_drop(true).spawn()
}

/// Signal the whole group, having spawned its leader with `process_group(0)`
/// so that the group holds the child and its descendants and nothing else.
pub(crate) fn kill_group(pgid: i32) {
    signal_group(pgid, Signal::KILL);
}

pub(crate) fn terminate_group(pgid: i32) {
    signal_group(pgid, Signal::TERM);
}

fn signal_group(pgid: i32, signal: Signal) {
    // Guard `pgid > 1` so `kill_process_group` (`kill(-pgid, signal)`) can
    // never target the caller's group (`0`), all user processes (`1`), or a
    // negated PID.
    if pgid > 1
        && let Some(pid) = rustix::process::Pid::from_raw(pgid)
    {
        let _ = rustix::process::kill_process_group(pid, signal);
    }
}

struct LiveGroups {
    // Git writers need SIGTERM at shutdown so Git can remove its lockfiles.
    entries: Vec<(i32, Signal)>,
    shutting_down: bool,
}

impl LiveGroups {
    fn kill_all(&mut self) {
        // A concurrent emergency exit must not see an empty list before
        // normal shutdown has finished issuing the signals.
        for (pgid, signal) in self.entries.drain(..) {
            signal_group(pgid, signal);
        }
    }
}

fn live_groups() -> std::sync::MutexGuard<'static, LiveGroups> {
    static GROUPS: Mutex<LiveGroups> = Mutex::new(LiveGroups {
        entries: Vec::new(),
        shutting_down: false,
    });
    GROUPS.lock().unwrap_or_else(|e| e.into_inner())
}

#[cfg(test)]
pub(crate) fn live_group_ids() -> Vec<i32> {
    live_groups()
        .entries
        .iter()
        .map(|&(pgid, _)| pgid)
        .collect()
}

#[cfg(test)]
pub(crate) fn is_shared_writer(pgid: i32) -> bool {
    live_groups().entries.contains(&(pgid, Signal::TERM))
}

/// Track a process group, or kill it if shutdown already began.
pub fn register_live_group(pgid: i32) {
    register_group(pgid, Signal::KILL);
}

fn register_group(pgid: i32, signal: Signal) {
    if pgid > 1 {
        let mut groups = live_groups();
        if groups.shutting_down {
            signal_group(pgid, signal);
        } else {
            groups.entries.push((pgid, signal));
        }
    }
}

/// Remove a process group once its leader has been reaped.
pub fn unregister_live_group(pgid: i32) {
    live_groups().entries.retain(|&(g, _)| g != pgid);
}

/// Kill the currently registered groups without preventing new work.
pub fn kill_live_groups() {
    live_groups().kill_all();
}

/// Stop all registered groups and immediately kill any later registrations.
///
/// Use only on process exit. Other workers can start children during
/// terminal and session cleanup, and exit skips their guards' destructors.
pub fn shutdown_live_groups() {
    let mut groups = live_groups();
    groups.shutting_down = true;
    groups.kill_all();
}

/// Kills the group on drop unless the child was reaped first.
///
/// The group must not be signalled once its leader has been reaped, because
/// the pid is then free for reuse, so `disarm` follows the wait and `kill`
/// precedes it.
pub(crate) struct GroupGuard {
    pgid: Option<i32>,
    shutdown_signal: Signal,
}

impl GroupGuard {
    pub(crate) fn new(pgid: Option<i32>) -> Self {
        Self::register(pgid, Signal::KILL)
    }

    pub(crate) fn shared_writer(pgid: Option<i32>) -> Self {
        Self::register(pgid, Signal::TERM)
    }

    fn register(pgid: Option<i32>, shutdown_signal: Signal) -> Self {
        if let Some(pgid) = pgid {
            register_group(pgid, shutdown_signal);
        }
        Self {
            pgid,
            shutdown_signal,
        }
    }

    pub(crate) fn disarm(&mut self) -> Option<i32> {
        let pgid = self.pgid.take()?;
        unregister_live_group(pgid);
        Some(pgid)
    }

    pub(crate) fn kill(&mut self) {
        if let Some(pgid) = self.pgid.take() {
            // An emergency exit must either signal this group itself or
            // wait for our signal. Do not expose a gap between the two.
            let mut groups = live_groups();
            // A sweep or late registration only sends SIGTERM to a writer.
            // Its unreaped leader still reserves the group ID, and a hook
            // may ignore SIGTERM and keep the writer's pipes open.
            if self.shutdown_signal == Signal::TERM
                || groups.entries.iter().any(|&(g, _)| g == pgid)
            {
                kill_group(pgid);
                groups.entries.retain(|&(g, _)| g != pgid);
            }
        }
    }
}

impl Drop for GroupGuard {
    fn drop(&mut self) {
        self.kill();
    }
}
