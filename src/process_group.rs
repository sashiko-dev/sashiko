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
    // Guard `pgid > 1` so `kill_process_group` (`kill(-pgid, SIGKILL)`) can
    // never target the caller's group (`0`), all user processes (`1`), or a
    // negated PID.
    if pgid > 1
        && let Some(pid) = rustix::process::Pid::from_raw(pgid)
    {
        let _ = rustix::process::kill_process_group(pid, rustix::process::Signal::KILL);
    }
}

struct LiveGroups {
    pgids: Vec<i32>,
    shutting_down: bool,
}

impl LiveGroups {
    fn kill_all(&mut self) {
        // A concurrent emergency exit must not see an empty list before
        // normal shutdown has finished issuing the signals.
        for pgid in self.pgids.drain(..) {
            kill_group(pgid);
        }
    }
}

fn live_groups() -> std::sync::MutexGuard<'static, LiveGroups> {
    static GROUPS: Mutex<LiveGroups> = Mutex::new(LiveGroups {
        pgids: Vec::new(),
        shutting_down: false,
    });
    GROUPS.lock().unwrap_or_else(|e| e.into_inner())
}

#[cfg(test)]
pub(crate) fn live_group_ids() -> Vec<i32> {
    live_groups().pgids.clone()
}

/// Track a process group, or kill it if shutdown already began.
pub fn register_live_group(pgid: i32) {
    if pgid > 1 {
        let mut groups = live_groups();
        if groups.shutting_down {
            kill_group(pgid);
        } else {
            groups.pgids.push(pgid);
        }
    }
}

/// Remove a process group once its leader has been reaped.
pub fn unregister_live_group(pgid: i32) {
    live_groups().pgids.retain(|g| *g != pgid);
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
pub(crate) struct GroupGuard(Option<i32>);

impl GroupGuard {
    pub(crate) fn new(pgid: Option<i32>) -> Self {
        if let Some(pgid) = pgid {
            register_live_group(pgid);
        }
        Self(pgid)
    }

    pub(crate) fn disarm(&mut self) -> Option<i32> {
        let pgid = self.0.take()?;
        unregister_live_group(pgid);
        Some(pgid)
    }

    pub(crate) fn kill(&mut self) {
        if let Some(pgid) = self.0.take() {
            // An emergency exit must either signal this group itself or
            // wait for our signal. Do not expose a gap between the two.
            let mut groups = live_groups();
            if groups.pgids.contains(&pgid) {
                kill_group(pgid);
                groups.pgids.retain(|g| *g != pgid);
            }
        }
    }
}

impl Drop for GroupGuard {
    fn drop(&mut self) {
        self.kill();
    }
}
