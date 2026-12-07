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

//! Claude Code sessions a later request can continue.
//!
//! The session runner sends a conversation's whole history on every turn. Fed
//! to a fresh `claude --print` as one block of text, that history never
//! matches the prompt cache, so every turn writes the whole conversation to
//! the cache again. A turn that continues a session with `--resume` sends only
//! the new messages, and Claude Code replays the rest as separate messages
//! whose prefix the cache already holds.
//!
//! A session is found by the history it holds: a request whose messages start
//! with the messages the session answered, followed by the reply it gave,
//! continues it.
//! `--fork-session` leaves the parent untouched, and the parent is kept until
//! its child is continued in turn, so a retry of the latest turn, or a second
//! branch from the same history, resumes the same parent.

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex, Weak};
use std::time::{Duration, Instant};

use sha2::{Digest, Sha256};
use tracing::warn;

use crate::ai::{AiMessage, AiRequest, AiRole};

pub(super) type PrefixKey = [u8; 32];

/// Sessions kept for continuation, oldest first out. A conversation holds two
/// at most, and nothing says when one has ended, so the last two of every
/// finished conversation stay until they expire or this pushes them out
const MAX_SESSIONS: usize = 256;

/// How long a session is kept after its last use. The provider asks Claude
/// Code for the five-minute prompt cache, and a resume after that writes the
/// whole conversation again, saving nothing over a new one, while the
/// transcripts hold the patch under review
const IDLE_LIFETIME: Duration = Duration::from_secs(5 * 60);

/// How often idle sessions are looked for between calls, so a process that
/// stops getting claude-cli requests still removes their transcripts
const EXPIRY_TICK: Duration = Duration::from_secs(60);

/// How long a transcript left by another boot goes unwritten before the
/// sweep removes it. A Claude Code config shared with another host holds that
/// host's live sessions, and nothing here can tell them from orphans, so this
/// waits well past IDLE_LIFETIME for a turn still running there
const ORPHAN_IDLE: Duration = Duration::from_secs(60 * 60);

/// Directories of sessions still alive, for removal on an exit that runs no
/// destructor
static LIVE_DIRS: LazyLock<Mutex<HashSet<PathBuf>>> = LazyLock::new(Default::default);

/// A working directory, the system prompt file for the conversation run in
/// it, the lock that says its process is alive, and the transcripts Claude
/// Code keeps for it.
///
/// Claude Code files a session under the directory it ran in, and `--resume`
/// looks it up there, so every turn of a conversation runs in the same one.
/// The working directory is empty: the system prompt and the lock sit next
/// to it, in a temporary directory that holds all three.
pub(super) struct SessionDir {
    root: PathBuf,
    system_prompt: Option<PathBuf>,
    /// Held for as long as the session lives. The kernel releases it when the
    /// process dies, however it dies, so a sweep that can take it knows the
    /// directory was left behind
    lock: Option<std::fs::File>,
}

impl SessionDir {
    /// Creates the directories and writes the system prompt, once for the
    /// whole conversation, so turns resumed in parallel never read a file
    /// another turn is still writing
    pub(super) fn new(system_prompt: Option<&str>) -> std::io::Result<Self> {
        let root = tempfile::Builder::new()
            .prefix(&dir_prefix(this_boot()))
            .tempdir()?
            .keep();
        let root = std::fs::canonicalize(&root).unwrap_or(root);
        LIVE_DIRS
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(root.clone());
        let mut dir = Self {
            root,
            system_prompt: None,
            lock: None,
        };
        // The lock only tells a sweep that this process is alive, so where
        // the filesystem has no flock the directory goes after a reboot
        // instead, and the request still runs
        match take_lock(&dir.root) {
            Ok(lock) => dir.lock = Some(lock),
            Err(e) => warn!(
                "{}Failed to lock claude-cli session directory {}: {e}",
                crate::ai::get_log_prefix(),
                dir.root.display()
            ),
        }
        std::fs::create_dir(dir.path())?;
        if let Some(text) = system_prompt {
            let path = dir.root.join("system-prompt");
            std::fs::write(&path, text)?;
            dir.system_prompt = Some(path);
        }
        Ok(dir)
    }

    pub(super) fn path(&self) -> PathBuf {
        self.root.join("cwd")
    }

    pub(super) fn system_prompt(&self) -> Option<&Path> {
        self.system_prompt.as_deref()
    }
}

/// Takes the lock of a new session directory. It gets its name only once it
/// is held, so a sweep never finds it free while this process takes it, and
/// only once the directory is among the live ones, which a sweep that finds
/// the lock checks before it opens it
fn take_lock(root: &Path) -> std::io::Result<std::fs::File> {
    let unnamed = root.join("lock.new");
    let lock = std::fs::File::create(&unnamed)?;
    lock.lock()?;
    std::fs::rename(&unnamed, root.join(LOCK_FILE))?;
    Ok(lock)
}

impl Drop for SessionDir {
    /// Removes the files in place on a thread that may block, and otherwise
    /// on a blocking thread of the runtime, as when a cancelled turn drops
    /// the last reference on a worker. The directory stays among the live
    /// ones until it is gone, so an exit meanwhile still removes it
    fn drop(&mut self) {
        let root = std::mem::take(&mut self.root);
        let lock = self.lock.take();
        off_runtime(move || {
            remove_dir_and_transcripts(&root);
            LIVE_DIRS
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&root);
            drop(lock);
        });
    }
}

/// Runs work in place on a thread that may block, and otherwise on a
/// blocking thread of the runtime, without waiting for it
fn off_runtime(work: impl FnOnce() + Send + 'static) {
    match tokio::runtime::Handle::try_current() {
        Ok(runtime) if DROPPING_FOR.with_borrow(Option::is_none) => {
            let prefix = crate::ai::get_log_prefix();
            drop(runtime.spawn_blocking(move || dropping_for(prefix, work)));
        }
        _ => work(),
    }
}

thread_local! {
    /// Set while a blocking thread drops sessions, to the log prefix of the
    /// task that handed them over. SessionDir removes its files in place
    /// there, and the warnings carry the prefix the task-local no longer
    /// gives
    static DROPPING_FOR: std::cell::RefCell<Option<String>> = const { std::cell::RefCell::new(None) };
}

fn dropping_for(prefix: String, drop_them: impl FnOnce()) {
    DROPPING_FOR.set(Some(prefix));
    drop_them();
    DROPPING_FOR.set(None);
}

/// Drops value on a blocking thread, where the session directories in it
/// remove their files before this returns
async fn drop_blocking<T: Send + 'static>(value: T) {
    run_blocking(move || drop(value)).await;
}

async fn run_blocking(work: impl FnOnce() + Send + 'static) {
    let prefix = crate::ai::get_log_prefix();
    let handed = prefix.clone();
    let dropped = tokio::task::spawn_blocking(move || dropping_for(handed, work));
    if let Err(e) = dropped.await {
        warn!("{prefix}Failed to remove claude-cli session files: {e}");
    }
}

/// Removes every session directory still alive, with its transcripts.
///
/// For an exit through std::process::exit, which drops nothing. The live
/// set stays locked until every directory is gone, so an exit on a second
/// signal meanwhile waits for them instead of finding the set empty
pub fn remove_session_files() {
    let mut dirs = LIVE_DIRS.lock().unwrap_or_else(|e| e.into_inner());
    for root in dirs.drain() {
        remove_dir_and_transcripts(&root);
    }
}

fn remove_dir_and_transcripts(root: &Path) {
    remove_files(root, projects_dir().as_deref());
}

/// Removes the transcripts before the directory, so a process that dies in
/// between leaves the directory, which a sweep finds, and not transcripts
/// only an idle one from an earlier boot would let it remove
fn remove_files(root: &Path, projects: Option<&Path>) {
    if let Some(transcripts) = transcripts_dir(projects, &root.join("cwd")) {
        remove_logged(&transcripts);
    }
    remove_logged(root);
}

/// Removes the transcript of a session taken out of the map while its
/// directory lives on. A forked session's transcript holds the whole history
/// it was forked from, so a resume never reads its parent's, and each turn
/// would otherwise leave one more copy of the conversation
fn remove_transcript(projects: Option<&Path>, session: &Session) {
    let id = &session.id;
    if id.is_empty() || !id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-') {
        return;
    }
    if let Some(transcripts) = transcripts_dir(projects, &session.dir.path()) {
        remove_logged(&transcripts.join(format!("{id}.jsonl")));
        remove_logged(&transcripts.join(id));
    }
}

/// Removes a file or a directory, warning when it stays: the transcripts in
/// it hold the patch under review
fn remove_logged(path: &Path) {
    let removed = match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.is_dir() => std::fs::remove_dir_all(path),
        Ok(_) => std::fs::remove_file(path),
        Err(e) => Err(e),
    };
    if let Err(e) = removed
        && e.kind() != std::io::ErrorKind::NotFound
    {
        warn!(
            "{}Failed to remove claude-cli session files in {}: {e}",
            dropping_prefix(),
            path.display()
        );
    }
}

fn dropping_prefix() -> String {
    DROPPING_FOR.with_borrow(|prefix| prefix.clone().unwrap_or_default())
}

/// The directory in projects that holds the transcripts of sessions run in
/// cwd, with a warning when it cannot be told, since they then stay
fn transcripts_dir(projects: Option<&Path>, cwd: &Path) -> Option<PathBuf> {
    let Some(projects) = projects else {
        warn!(
            "{}Neither CLAUDE_CONFIG_DIR nor HOME is set, so the claude-cli transcripts of {} stay",
            dropping_prefix(),
            cwd.display()
        );
        return None;
    };
    let dir = transcripts_dir_in(projects, cwd);
    if dir.is_none() {
        warn!(
            "{}The claude-cli transcripts of {} stay: the path is not UTF-8",
            dropping_prefix(),
            cwd.display()
        );
    }
    dir
}

/// The projects directory of Claude Code's config, which holds a directory of
/// transcripts for every working directory a session ran in
fn projects_dir() -> Option<PathBuf> {
    let set = |name| std::env::var_os(name).filter(|value| !value.is_empty());
    let config = match set("CLAUDE_CONFIG_DIR") {
        Some(dir) => PathBuf::from(dir),
        None => PathBuf::from(set("HOME")?).join(".claude"),
    };
    Some(config.join("projects"))
}

/// The directory in projects that holds the transcripts of sessions run in
/// cwd
fn transcripts_dir_in(projects: &Path, cwd: &Path) -> Option<PathBuf> {
    Some(projects.join(dashed(cwd)?))
}

/// The name Claude Code files a working directory's transcripts under: the
/// path with every character other than an ASCII letter or digit replaced by
/// a dash. Different paths can share one, so a name alone never proves whose
/// transcripts a directory holds
fn dashed(path: &Path) -> Option<String> {
    Some(
        path.to_str()?
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
            .collect(),
    )
}

const DIR_MARK: &str = "sashiko-claude-";
const LOCK_FILE: &str = "lock";

/// Names the boot of a process that could not read the boot id. A directory
/// it made, or a sweep it runs, never counts as from another boot
const UNKNOWN_BOOT: &str = "00000000";

/// The first eight hex digits of the kernel's boot id, the same in every
/// namespace on this kernel and new on every boot, or UNKNOWN_BOOT
fn this_boot() -> &'static str {
    static BOOT: LazyLock<String> = LazyLock::new(|| {
        std::fs::read_to_string("/proc/sys/kernel/random/boot_id")
            .ok()
            .map(|id| id.chars().filter(char::is_ascii_hexdigit).take(8).collect())
            .filter(|id: &String| id.len() == 8)
            .unwrap_or_else(|| UNKNOWN_BOOT.to_string())
    });
    &BOOT
}

/// Starts the name of every session directory with the boot it was made in
fn dir_prefix(boot: &str) -> String {
    format!("{DIR_MARK}{boot}-")
}

/// The boot named at the start of a session directory's name, written by
/// dir_prefix
fn dir_boot(name: &str) -> Option<&str> {
    let (boot, rest) = name.strip_prefix(DIR_MARK)?.split_once('-')?;
    (boot.len() == 8 && boot.chars().all(|c| c.is_ascii_hexdigit()) && !rest.is_empty())
        .then_some(boot)
}

/// Removes the session directories, and their transcripts, that sashiko
/// processes left when they died.
///
/// No handler runs on SIGKILL, or when the kernel kills the process for
/// memory, so the transcripts of the reviews it was running, untrusted patch
/// text among them, would stay in Claude Code's config indefinitely. A
/// directory is removed only when this user owns it and its owner is known
/// to be gone: its lock is free, or it has no lock and was made in an
/// earlier boot. Another review's directory, in this PID namespace or any
/// other, keeps its lock.
///
/// Runs once per process, on a thread of its own, so a provider created on
/// the runtime does not wait for the directory listings. Transcripts from an
/// earlier boot that were written to too recently, as after a reboot and a
/// prompt restart, get another sweep once they could be idle.
pub fn remove_orphaned_session_files() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        let sweep = std::thread::Builder::new().spawn(|| {
            let temp = std::env::temp_dir();
            let temp = std::fs::canonicalize(&temp).unwrap_or(temp);
            let Some(projects) = projects_dir() else {
                return;
            };
            while let Some(wait) = remove_orphans(&temp, &projects, this_boot()) {
                std::thread::sleep(wait);
            }
        });
        if let Err(e) = sweep {
            warn!("Failed to start the claude-cli session sweep: {e}");
        }
    });
}

/// Returns how long until the transcripts it left only for not being idle
/// yet could be
fn remove_orphans(temp: &Path, projects: &Path, boot: &str) -> Option<Duration> {
    for (root, name) in dir_entries(temp) {
        let Some(made) = dir_boot(&name) else {
            continue;
        };
        if !owned_by_us(&root) || in_use_here(&root) {
            continue;
        }
        match lock_state(&root) {
            // Held until the files are gone, so a second sweep leaves them
            Lock::Free(lock) => {
                remove_files(&root, Some(projects));
                drop(lock);
            }
            Lock::Missing if earlier_boot(made, boot) => remove_files(&root, Some(projects)),
            Lock::Missing | Lock::Held => {}
        }
    }
    let prefix = dashed(&temp.join(DIR_MARK))?;
    let mut retry: Option<Duration> = None;
    for (transcripts, name) in dir_entries(projects) {
        if !name.starts_with(&prefix) {
            continue;
        }
        let Some(root) = transcript_cwd(&transcripts)
            .filter(|cwd| cwd.file_name().is_some_and(|name| name == "cwd"))
            .and_then(|cwd| Some(cwd.parent()?.to_path_buf()))
            .filter(|root| root.parent() == Some(temp))
        else {
            continue;
        };
        let made = root.file_name().and_then(|n| n.to_str()).and_then(dir_boot);
        if !made.is_some_and(|made| earlier_boot(made, boot)) || root.exists() {
            continue;
        }
        match time_to_idle(&transcripts) {
            Some(Duration::ZERO) => remove_logged(&transcripts),
            Some(wait) => retry = Some(retry.map_or(wait, |soonest| soonest.min(wait))),
            None => {}
        }
    }
    retry
}

/// How long until nothing in a transcripts directory has changed for
/// ORPHAN_IDLE, zero once that holds, or None when it or an entry in it
/// cannot be read. A Claude Code config shared with another host holds that
/// host's sessions too, made under another boot id in a /tmp this one cannot
/// see, so an entry whose time is unknown may be one still being written
fn time_to_idle(transcripts: &Path) -> Option<Duration> {
    let mut newest = None;
    for entry in std::fs::read_dir(transcripts).ok()? {
        match entry.and_then(|entry| entry.metadata()?.modified()) {
            Ok(modified) => newest = newest.max(Some(modified)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => return None,
        }
    }
    Some(newest.map_or(Duration::ZERO, |newest| {
        ORPHAN_IDLE.saturating_sub(newest.elapsed().unwrap_or_default())
    }))
}

/// Whether a directory was made in a boot before this one. A process that
/// could not read the boot id knows of no earlier boot, and its directories
/// look like no other boot's
fn earlier_boot(made: &str, boot: &str) -> bool {
    made != boot && made != UNKNOWN_BOOT && boot != UNKNOWN_BOOT
}

enum Lock {
    /// No process held it, and now the sweep does
    Free(std::fs::File),
    /// Not there yet, or gone: the directory is still being made, or its
    /// process died before taking it
    Missing,
    /// Held, by another process or this one, or not a regular file, which
    /// the sweep leaves alone
    Held,
}

/// The state of a session directory's lock. Only called on a directory this
/// user owns, which tempfile makes readable by no one else, so nobody else
/// can have put a link or a FIFO in it
fn lock_state(root: &Path) -> Lock {
    let path = root.join(LOCK_FILE);
    match std::fs::symlink_metadata(&path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Lock::Missing,
        Ok(meta) if meta.is_file() => {}
        _ => return Lock::Held,
    }
    // Where flock is emulated with record locks, which belong to the
    // process, closing a second descriptor would release this process's own
    // lock. A lock that has its name belongs to a directory already among
    // the live ones, so this check cannot come too early
    if in_use_here(root) {
        return Lock::Held;
    }
    // Opened for writing, since an exclusive record lock needs it
    match std::fs::File::options().write(true).open(&path) {
        Ok(lock) if lock.try_lock().is_ok() => Lock::Free(lock),
        _ => Lock::Held,
    }
}

/// Whether this process still uses a session directory. Its lock says so
/// too, but only where flock tells two descriptors of one process apart
fn in_use_here(root: &Path) -> bool {
    LIVE_DIRS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .contains(root)
}

/// Whether this user owns a directory, the only kind a sweep may remove from
/// the shared temporary directory
fn owned_by_us(dir: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    std::fs::symlink_metadata(dir).is_ok_and(|m| m.uid() == rustix::process::geteuid().as_raw())
}

/// The working directory a transcripts directory belongs to, as Claude Code
/// recorded it in a transcript. Only the start of the file is read: the line
/// that carries it can hold the whole patch, and a cwd not found there leaves
/// the directory alone
fn transcript_cwd(transcripts: &Path) -> Option<PathBuf> {
    use std::io::{BufRead, Read};
    const READ_LIMIT: u64 = 4 << 20;
    let entries = std::fs::read_dir(transcripts).ok()?;
    entries
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "jsonl"))
        .find_map(|path| {
            let file = std::fs::File::open(path).ok()?;
            std::io::BufReader::new(file.take(READ_LIMIT))
                .lines()
                .map_while(Result::ok)
                .find_map(|line| {
                    let record: serde_json::Value = serde_json::from_str(&line).ok()?;
                    Some(PathBuf::from(record.get("cwd")?.as_str()?))
                })
        })
}

/// The directories in dir, by path and name. Unreadable entries are skipped:
/// the sweep is best effort and runs again on the next start
fn dir_entries(dir: &Path) -> Vec<(PathBuf, String)> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    entries
        .flatten()
        .filter(|entry| entry.file_type().is_ok_and(|t| t.is_dir()))
        .filter_map(|entry| Some((entry.path(), entry.file_name().into_string().ok()?)))
        .collect()
}

#[derive(Clone)]
pub(super) struct Session {
    pub(super) id: String,
    pub(super) dir: Arc<SessionDir>,
}

/// A request's place in a conversation
pub(super) struct Lineage {
    /// keys[k] identifies the request carrying the first k messages
    keys: Vec<PrefixKey>,
}

impl Lineage {
    /// Keys every prefix of the request's messages, together with what else
    /// shapes the conversation: the model, the effort, the system prompt,
    /// the tools and the response format
    pub(super) fn of(request: &AiRequest, model: &str, effort: Option<&str>) -> Self {
        let header = serde_json::to_vec(&(
            model,
            effort,
            &request.system,
            &request.tools,
            &request.response_format,
            &request.reasoning_effort,
        ))
        .unwrap_or_default();
        let mut key: PrefixKey = Sha256::digest(&header).into();
        let mut keys = Vec::with_capacity(request.messages.len() + 1);
        keys.push(key);
        for message in &request.messages {
            key = chain(key, message);
            keys.push(key);
        }
        Self { keys }
    }

    /// The key a session that gave reply to the whole request is kept under:
    /// that of a later request whose history holds both. Keying on the reply
    /// as well keeps two conversations that sent the same request apart
    pub(super) fn answered(&self, reply: &AiMessage) -> PrefixKey {
        chain(self.keys[self.keys.len() - 1], reply)
    }
}

fn chain(key: PrefixKey, message: &AiMessage) -> PrefixKey {
    let mut hasher = Sha256::new();
    hasher.update(key);
    hasher.update(serde_json::to_vec(message).unwrap_or_default());
    hasher.finalize().into()
}

/// What a request continues: the session, the key it was kept under and how
/// many of the request's messages it already holds
pub(super) struct Continuation {
    pub(super) session: Resuming,
    pub(super) parent: PrefixKey,
    pub(super) known: usize,
    /// Whether resuming this session failed before, since it last worked
    pub(super) failed_before: bool,
}

/// A turn's hold on the transcript of the session it resumes. Claude Code
/// reads the transcript while it runs, and the session can leave the map
/// meanwhile, pushed out or forgotten by another call. Its transcript then
/// stays until the last turn that resumes it lets go
pub(super) struct Resuming {
    map: Arc<Mutex<SessionMap>>,
    session: Session,
    projects: Option<PathBuf>,
}

impl std::ops::Deref for Resuming {
    type Target = Session;

    fn deref(&self) -> &Session {
        &self.session
    }
}

impl Drop for Resuming {
    fn drop(&mut self) {
        let mut map = self.map.lock().unwrap_or_else(|e| e.into_inner());
        let id = &self.session.id;
        let Some(turns) = map.resumed.get_mut(id) else {
            return;
        };
        *turns -= 1;
        if *turns > 0 {
            return;
        }
        map.resumed.remove(id);
        if map.holds(id) {
            return;
        }
        drop(map);
        let session = self.session.clone();
        let projects = self.projects.take();
        off_runtime(move || remove_transcript(projects.as_deref(), &session));
    }
}

#[derive(Default)]
pub struct Sessions {
    inner: Arc<Mutex<SessionMap>>,
    /// Expires idle sessions between calls, on the runtime of the call that
    /// started it
    expiry: Mutex<Option<tokio::task::JoinHandle<()>>>,
}

impl Drop for Sessions {
    fn drop(&mut self) {
        if let Some(task) = self.expiry.get_mut().unwrap_or_else(|e| e.into_inner()) {
            task.abort();
        }
    }
}

#[derive(Default)]
struct SessionMap {
    by_key: HashMap<PrefixKey, Kept>,
    order: VecDeque<PrefixKey>,
    /// The session each kept session continued, while that one is kept
    parents: HashMap<PrefixKey, PrefixKey>,
    /// The ids of the sessions running turns resume, with how many resume each
    resumed: HashMap<String, usize>,
}

struct Kept {
    session: Session,
    used: Instant,
    failed: bool,
}

impl SessionMap {
    fn remove(&mut self, key: PrefixKey, removed: &mut Vec<Session>) {
        if let Some(kept) = self.by_key.remove(&key) {
            removed.push(kept.session);
        }
        self.order.retain(|k| *k != key);
        self.parents.remove(&key);
    }

    fn expire(&mut self, now: Instant, removed: &mut Vec<Session>) {
        let idle: Vec<PrefixKey> = self
            .by_key
            .iter()
            .filter(|(_, kept)| now.duration_since(kept.used) > IDLE_LIFETIME)
            .map(|(key, _)| *key)
            .collect();
        for key in idle {
            self.remove(key, removed);
        }
    }

    /// The sessions among removed whose transcript nothing else needs
    fn unshared(&self, removed: &[Session]) -> Vec<Session> {
        removed
            .iter()
            .filter(|session| !self.holds(&session.id))
            .cloned()
            .collect()
    }

    /// Whether a session's transcript is still needed: a kept session shares
    /// it, or a running turn resumes it
    fn holds(&self, id: &str) -> bool {
        self.resumed.contains_key(id) || self.by_key.values().any(|kept| kept.session.id == id)
    }

    /// Moves a session to the back of the queue MAX_SESSIONS pushes out
    fn touch(&mut self, key: PrefixKey) {
        self.order.retain(|k| *k != key);
        self.order.push_back(key);
    }
}

/// Drops a turn's reference to its directory. When it is the last one, for a
/// conversation no session was kept for, the files go on a blocking thread
pub(super) async fn release_dir(dir: Arc<SessionDir>) {
    if let Ok(dir) = Arc::try_unwrap(dir) {
        drop_blocking(dir).await;
    }
}

/// Sessions taken out of the map, to drop once its lock is released
#[derive(Default)]
struct Removed {
    sessions: Vec<Session>,
    /// Those whose transcript goes with them
    unshared: Vec<Session>,
}

impl Removed {
    fn of(map: &SessionMap, sessions: Vec<Session>) -> Self {
        Self {
            unshared: map.unshared(&sessions),
            sessions,
        }
    }
}

/// Drops sessions taken out of the map, with their transcripts. The last
/// reference to a session's directory removes it and every transcript in
/// it, which goes to a blocking thread rather than holding up the runtime
async fn release(removed: Removed) {
    if removed.sessions.is_empty() {
        return;
    }
    run_blocking(move || {
        let projects = projects_dir();
        for session in &removed.unshared {
            remove_transcript(projects.as_deref(), session);
        }
        drop(removed);
    })
    .await;
}

/// Expires idle sessions every tick, until the sessions are gone. Holds them
/// only between ticks, so the task never keeps a provider alive
async fn expire_every(tick: Duration, map: Weak<Mutex<SessionMap>>) {
    loop {
        tokio::time::sleep(tick).await;
        let Some(map) = map.upgrade() else {
            return;
        };
        expire_idle(&map, Instant::now()).await;
    }
}

async fn expire_idle(map: &Mutex<SessionMap>, now: Instant) {
    let removed = {
        let mut map = map.lock().unwrap_or_else(|e| e.into_inner());
        let mut removed = Vec::new();
        map.expire(now, &mut removed);
        Removed::of(&map, removed)
    };
    release(removed).await;
}

impl Sessions {
    /// Finds the latest session this request continues. A session answered
    /// the first k messages when message k is the assistant's reply, and the
    /// request has at least one message after it
    pub(super) async fn find(
        &self,
        request: &AiRequest,
        lineage: &Lineage,
    ) -> Option<Continuation> {
        let now = Instant::now();
        let mut removed = Vec::new();
        let (found, removed) = {
            let mut map = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            map.expire(now, &mut removed);
            let messages = &request.messages;
            let found = (1..messages.len().saturating_sub(1)).rev().find_map(|k| {
                if messages[k].role != AiRole::Assistant {
                    return None;
                }
                let parent = lineage.keys[k + 1];
                let kept = map.by_key.get_mut(&parent)?;
                kept.used = now;
                Some((k, parent, kept.session.clone(), kept.failed))
            });
            let found = found.map(|(k, parent, session, failed_before)| {
                map.touch(parent);
                *map.resumed.entry(session.id.clone()).or_default() += 1;
                Continuation {
                    session: Resuming {
                        map: Arc::clone(&self.inner),
                        session,
                        projects: projects_dir(),
                    },
                    parent,
                    known: k + 1,
                    failed_before,
                }
            });
            (found, Removed::of(&map, removed))
        };
        release(removed).await;
        found
    }

    /// Keeps the session that answered a request. The session it continued
    /// stays, for a retry of the same request, and the one before that goes,
    /// so a conversation holds two sessions at most
    pub(super) async fn keep(&self, key: PrefixKey, session: Session, parent: Option<PrefixKey>) {
        self.keep_at(Instant::now(), key, session, parent).await;
    }

    async fn keep_at(
        &self,
        now: Instant,
        key: PrefixKey,
        session: Session,
        parent: Option<PrefixKey>,
    ) {
        let mut removed = Vec::new();
        let removed = {
            let mut map = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            map.expire(now, &mut removed);
            if let Some(parent) = parent {
                if let Some(grandparent) = map.parents.get(&parent).copied() {
                    map.remove(grandparent, &mut removed);
                }
                if let Some(resumed) = map.by_key.get_mut(&parent) {
                    resumed.failed = false;
                }
                map.parents.insert(key, parent);
            } else {
                map.parents.remove(&key);
            }
            let kept = Kept {
                session,
                used: now,
                failed: false,
            };
            match map.by_key.insert(key, kept) {
                Some(replaced) => {
                    removed.push(replaced.session);
                    map.touch(key);
                }
                None => map.order.push_back(key),
            }
            while map.order.len() > MAX_SESSIONS {
                if let Some(oldest) = map.order.pop_front() {
                    map.remove(oldest, &mut removed);
                }
            }
            Removed::of(&map, removed)
        };
        release(removed).await;
        self.expire_in_background();
    }

    /// Starts the task that expires idle sessions between calls, unless it
    /// runs. A runtime that shut down took the task with it, so the next
    /// call starts another
    fn expire_in_background(&self) {
        let mut expiry = self.expiry.lock().unwrap_or_else(|e| e.into_inner());
        if expiry.as_ref().is_some_and(|task| !task.is_finished()) {
            return;
        }
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            let map = Arc::downgrade(&self.inner);
            *expiry = Some(runtime.spawn(expire_every(EXPIRY_TICK, map)));
        }
    }

    /// Notes that resuming a session failed, so the next failure gives up on it
    pub(super) fn mark_failed(&self, key: PrefixKey) {
        if let Some(kept) = self
            .inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .by_key
            .get_mut(&key)
        {
            kept.failed = true;
        }
    }

    /// Forgets a session that could not be resumed, with the session it
    /// continued, which a retry would otherwise resume in its place on the
    /// same transcripts
    pub(super) async fn forget(&self, key: PrefixKey) {
        let removed = {
            let mut map = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            let mut removed = Vec::new();
            if let Some(parent) = map.parents.get(&key).copied() {
                map.remove(parent, &mut removed);
            }
            map.remove(key, &mut removed);
            Removed::of(&map, removed)
        };
        release(removed).await;
    }

    /// Removes the transcript of a session Claude Code made but no request
    /// can continue, as when its answer could not be read. A resume that
    /// failed can report the session it resumed, which stays kept for a
    /// retry, so the transcript of a session kept or being resumed stays
    pub(super) async fn discard(&self, session: Session) {
        self.discard_in(projects_dir(), session).await;
    }

    async fn discard_in(&self, projects: Option<PathBuf>, session: Session) {
        let held = self
            .inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .holds(&session.id);
        if !held {
            run_blocking(move || remove_transcript(projects.as_deref(), &session)).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn message(role: AiRole, content: &str) -> AiMessage {
        let tool_call_id = (role == AiRole::Tool).then(|| "c1".to_string());
        AiMessage {
            role,
            content: Some(content.to_string()),
            thought: None,
            thought_signature: None,
            tool_calls: None,
            tool_call_id,
        }
    }

    fn request(messages: Vec<AiMessage>) -> AiRequest {
        AiRequest {
            messages,
            ..AiRequest::default()
        }
    }

    fn session(id: &str) -> Session {
        Session {
            id: id.to_string(),
            dir: Arc::new(SessionDir::new(None).unwrap()),
        }
    }

    /// The key the session that answered request with reply is kept under
    fn answered(request: &AiRequest, reply: &str) -> PrefixKey {
        Lineage::of(request, "m", None).answered(&message(AiRole::Assistant, reply))
    }

    fn kept(sessions: &Sessions, key: PrefixKey) -> bool {
        sessions.inner.lock().unwrap().by_key.contains_key(&key)
    }

    const BOOT: &str = "1111aaaa";
    const EARLIER_BOOT: &str = "2222bbbb";

    /// A session directory under temp as SessionDir lays it out, with a
    /// transcripts directory in projects whose transcript records its cwd
    fn session_files(temp: &Path, projects: &Path, name: &str, lock: bool) -> (PathBuf, PathBuf) {
        let root = temp.join(name);
        std::fs::create_dir_all(root.join("cwd")).unwrap();
        if lock {
            std::fs::write(root.join(LOCK_FILE), "").unwrap();
        }
        (root.clone(), transcript(projects, &root.join("cwd")))
    }

    fn transcript(projects: &Path, cwd: &Path) -> PathBuf {
        let dir = transcripts_dir_in(projects, cwd).unwrap();
        std::fs::create_dir_all(&dir).unwrap();
        let record = serde_json::json!({"type": "user", "cwd": cwd});
        let file = dir.join("s.jsonl");
        std::fs::write(&file, format!("{{\"type\":\"mode\"}}\n{record}\n")).unwrap();
        let written = std::time::SystemTime::now() - ORPHAN_IDLE * 2;
        std::fs::File::options()
            .write(true)
            .open(&file)
            .unwrap()
            .set_modified(written)
            .unwrap();
        dir
    }

    #[test]
    fn the_sweep_removes_only_what_a_dead_process_left() {
        let temp = tempfile::tempdir().unwrap();
        let temp = std::fs::canonicalize(temp.path()).unwrap();
        let projects = tempfile::tempdir().unwrap();
        let projects = projects.path();
        let name = |boot: &str, rest: &str| format!("{}{rest}", dir_prefix(boot));

        let (dead, dead_transcripts) = session_files(&temp, projects, &name(BOOT, "a"), true);
        let (live, live_transcripts) = session_files(&temp, projects, &name(BOOT, "b"), true);
        let held = std::fs::File::options()
            .write(true)
            .open(live.join(LOCK_FILE))
            .unwrap();
        held.lock().unwrap();
        let (old, _) = session_files(&temp, projects, &name(EARLIER_BOOT, "c"), false);
        let (unlocked, _) = session_files(&temp, projects, &name(BOOT, "d"), false);
        std::fs::create_dir(temp.join("other-e")).unwrap();
        let (old_live, old_live_transcripts) =
            session_files(&temp, projects, &name(EARLIER_BOOT, "j"), true);
        let old_held = std::fs::File::options()
            .write(true)
            .open(old_live.join(LOCK_FILE))
            .unwrap();
        old_held.lock().unwrap();
        let (unknown, _) = session_files(&temp, projects, &name(UNKNOWN_BOOT, "k"), false);
        let (odd_lock, _) = session_files(&temp, projects, &name(BOOT, "l"), false);
        std::fs::create_dir(odd_lock.join(LOCK_FILE)).unwrap();

        let gone_root = temp.join(name(EARLIER_BOOT, "f"));
        let gone_transcripts = transcript(projects, &gone_root.join("cwd"));
        let this_boot_gone = transcript(projects, &temp.join(name(BOOT, "g")).join("cwd"));
        let other_host = transcript(projects, &temp.join(name(EARLIER_BOOT, "m")).join("cwd"));
        std::fs::File::options()
            .write(true)
            .open(other_host.join("s.jsonl"))
            .unwrap()
            .set_modified(std::time::SystemTime::now())
            .unwrap();
        let lookalike = temp.join(format!("sashiko_claude_{EARLIER_BOOT}_h"));
        let lookalike_transcripts = transcript(projects, &lookalike.join("cwd"));
        let unrecorded =
            transcripts_dir_in(projects, &temp.join(name(EARLIER_BOOT, "i")).join("cwd")).unwrap();
        std::fs::create_dir(&unrecorded).unwrap();

        let retry = remove_orphans(&temp, projects, BOOT);

        assert!(
            retry.is_some_and(|wait| wait > ORPHAN_IDLE - Duration::from_secs(60)),
            "transcripts still written to get another sweep once they could be idle"
        );
        assert!(!dead.exists());
        assert!(!dead_transcripts.exists());
        assert!(live.exists(), "a held lock means its process is alive");
        assert!(live_transcripts.exists());
        assert!(!old.exists(), "nothing from an earlier boot is alive");
        assert!(
            unlocked.exists(),
            "a directory without a lock is still being made"
        );
        assert!(temp.join("other-e").exists());
        assert!(
            old_live.exists(),
            "a held lock counts whatever boot the name gives"
        );
        assert!(
            old_live_transcripts.exists(),
            "transcripts whose directory is there are that directory's"
        );
        assert!(
            unknown.exists(),
            "a process that could not read the boot id may still be running"
        );
        assert!(odd_lock.exists(), "a lock that is no file is left alone");
        assert!(!gone_transcripts.exists());
        assert!(
            other_host.exists(),
            "transcripts still written to may be another host's live session"
        );
        assert!(
            this_boot_gone.exists(),
            "its directory may sit in another namespace's /tmp"
        );
        assert!(
            lookalike_transcripts.exists(),
            "a name that dashes the same is not ours"
        );
        assert!(unrecorded.exists());
        drop(held);
        drop(old_held);
    }

    #[test]
    fn the_sweep_leaves_this_process_its_own_sessions() {
        let temp = tempfile::tempdir().unwrap();
        let temp = std::fs::canonicalize(temp.path()).unwrap();
        let projects = tempfile::tempdir().unwrap();
        let name = format!("{}own", dir_prefix(BOOT));
        let (own, transcripts) = session_files(&temp, projects.path(), &name, true);
        let live = || LIVE_DIRS.lock().unwrap();
        live().insert(own.clone());

        remove_orphans(&temp, projects.path(), BOOT);
        live().remove(&own);
        assert!(own.exists(), "a free lock in this process is still in use");
        assert!(transcripts.exists());
    }

    #[test]
    fn a_transcript_whose_time_cannot_be_read_is_not_idle() {
        use std::os::unix::fs::PermissionsExt;
        let transcripts = tempfile::tempdir().unwrap();
        let file = transcripts.path().join("s.jsonl");
        std::fs::write(&file, "").unwrap();
        let unsearchable = std::fs::Permissions::from_mode(0o400);
        std::fs::set_permissions(transcripts.path(), unsearchable).unwrap();
        let readable = std::fs::metadata(&file).is_ok();
        let wait = time_to_idle(transcripts.path());
        let searchable = std::fs::Permissions::from_mode(0o700);
        std::fs::set_permissions(transcripts.path(), searchable).unwrap();
        // Root reads the entry anyway, leaving nothing to check
        if !readable {
            assert_eq!(wait, None);
        }
    }

    #[test]
    fn an_empty_transcripts_directory_is_idle() {
        let transcripts = tempfile::tempdir().unwrap();
        assert_eq!(time_to_idle(transcripts.path()), Some(Duration::ZERO));
    }

    #[test]
    fn a_sweep_that_cannot_read_the_boot_id_takes_only_free_locks() {
        let temp = tempfile::tempdir().unwrap();
        let temp = std::fs::canonicalize(temp.path()).unwrap();
        let projects = tempfile::tempdir().unwrap();
        let projects = projects.path();
        let name = |rest: &str| format!("{}{rest}", dir_prefix(EARLIER_BOOT));
        let (unlocked, _) = session_files(&temp, projects, &name("a"), false);
        let (free, _) = session_files(&temp, projects, &name("b"), true);

        assert!(remove_orphans(&temp, projects, UNKNOWN_BOOT).is_none());

        assert!(unlocked.exists());
        assert!(!free.exists());
    }

    #[test]
    fn a_session_directory_names_its_boot_and_holds_its_lock() {
        let dir = SessionDir::new(None).unwrap();
        let name = dir.root.file_name().unwrap().to_str().unwrap();
        assert_eq!(dir_boot(name), Some(this_boot()));
        let other = std::fs::File::options()
            .write(true)
            .open(dir.root.join(LOCK_FILE))
            .unwrap();
        assert!(
            other.try_lock().is_err(),
            "flock locks an open file description, so this one waits"
        );
        // A directory in LIVE_DIRS reads as held without its lock file
        // being opened, so the lock is asked for with it out of the set
        LIVE_DIRS.lock().unwrap().remove(&dir.root);
        let state = lock_state(&dir.root);
        LIVE_DIRS.lock().unwrap().insert(dir.root.clone());
        assert!(matches!(state, Lock::Held));
        assert!(dir.path().read_dir().unwrap().next().is_none());
    }

    #[test]
    fn a_name_without_a_boot_owns_nothing() {
        for name in [
            "sashiko-claude-1111aaaa",
            "sashiko-claude-1111aaaa-",
            "sashiko-claude-1111aaa-x",
            "sashiko-claude-1111aaxz-x",
            "other-1111aaaa-x",
            "",
        ] {
            assert_eq!(dir_boot(name), None, "{name}");
        }
    }

    #[tokio::test]
    async fn a_request_continues_the_session_that_answered_its_history() {
        let sessions = Sessions::default();
        let first = request(vec![message(AiRole::User, "review")]);
        let lineage = Lineage::of(&first, "m", None);
        assert!(sessions.find(&first, &lineage).await.is_none());
        sessions
            .keep(answered(&first, "call git_log"), session("s1"), None)
            .await;

        let second = request(vec![
            message(AiRole::User, "review"),
            message(AiRole::Assistant, "call git_log"),
            message(AiRole::Tool, "log output"),
        ]);
        let found = sessions
            .find(&second, &Lineage::of(&second, "m", None))
            .await
            .unwrap();
        assert_eq!(found.session.id, "s1");
        assert_eq!(found.known, 2);
    }

    #[tokio::test]
    async fn a_history_holding_another_reply_starts_over() {
        let sessions = Sessions::default();
        let first = request(vec![message(AiRole::User, "review")]);
        sessions
            .keep(answered(&first, "call git_log"), session("s1"), None)
            .await;

        let other = request(vec![
            message(AiRole::User, "review"),
            message(AiRole::Assistant, "call git_show"),
            message(AiRole::Tool, "show output"),
        ]);
        assert!(
            sessions
                .find(&other, &Lineage::of(&other, "m", None))
                .await
                .is_none()
        );
    }

    #[tokio::test]
    async fn a_changed_history_or_setting_starts_over() {
        let sessions = Sessions::default();
        let first = request(vec![message(AiRole::User, "review")]);
        sessions
            .keep(answered(&first, "call git_log"), session("s1"), None)
            .await;

        let edited = request(vec![
            message(AiRole::User, "review, edited"),
            message(AiRole::Assistant, "call git_log"),
            message(AiRole::Tool, "log output"),
        ]);
        assert!(
            sessions
                .find(&edited, &Lineage::of(&edited, "m", None))
                .await
                .is_none()
        );

        let same = request(vec![
            message(AiRole::User, "review"),
            message(AiRole::Assistant, "call git_log"),
            message(AiRole::Tool, "log output"),
        ]);
        assert!(
            sessions
                .find(&same, &Lineage::of(&same, "other-model", None))
                .await
                .is_none()
        );
        assert!(
            sessions
                .find(&same, &Lineage::of(&same, "m", Some("high")))
                .await
                .is_none()
        );
    }

    #[tokio::test]
    async fn a_request_ending_in_the_reply_has_nothing_to_send() {
        let sessions = Sessions::default();
        let first = request(vec![message(AiRole::User, "review")]);
        sessions
            .keep(answered(&first, "done"), session("s1"), None)
            .await;

        let echo = request(vec![
            message(AiRole::User, "review"),
            message(AiRole::Assistant, "done"),
        ]);
        assert!(
            sessions
                .find(&echo, &Lineage::of(&echo, "m", None))
                .await
                .is_none()
        );
    }

    #[tokio::test]
    async fn a_continued_session_keeps_its_parent_and_frees_its_grandparent() {
        let sessions = Sessions::default();
        let first = session("s1");
        let cwd = first.dir.path().to_path_buf();
        sessions.keep([1; 32], first.clone(), None).await;
        sessions.keep([2; 32], first.clone(), Some([1; 32])).await;
        assert!(
            kept(&sessions, [1; 32]),
            "a retry of the second turn resumes the first"
        );
        sessions.keep([3; 32], first, Some([2; 32])).await;
        assert!(!kept(&sessions, [1; 32]));
        assert!(kept(&sessions, [2; 32]));
        sessions.forget([2; 32]).await;
        sessions.forget([3; 32]).await;
        assert!(!cwd.exists());
    }

    #[tokio::test]
    async fn a_retry_of_the_latest_turn_resumes_the_same_parent() {
        let sessions = Sessions::default();
        let first = request(vec![message(AiRole::User, "review")]);
        sessions
            .keep(answered(&first, "looking"), session("s1"), None)
            .await;
        let second = request(vec![
            message(AiRole::User, "review"),
            message(AiRole::Assistant, "looking"),
            message(AiRole::User, "go on"),
        ]);
        let lineage = Lineage::of(&second, "m", None);
        let found = sessions.find(&second, &lineage).await.unwrap();
        sessions
            .keep(answered(&second, "done"), session("s2"), Some(found.parent))
            .await;

        let retried = sessions.find(&second, &lineage).await.unwrap();
        assert_eq!(retried.session.id, "s1");
    }

    #[tokio::test]
    async fn a_forgotten_session_takes_its_parent_along() {
        let sessions = Sessions::default();
        let first = request(vec![message(AiRole::User, "review")]);
        sessions
            .keep(answered(&first, "looking"), session("s1"), None)
            .await;
        let second = request(vec![
            message(AiRole::User, "review"),
            message(AiRole::Assistant, "looking"),
            message(AiRole::User, "go on"),
        ]);
        let found = sessions
            .find(&second, &Lineage::of(&second, "m", None))
            .await
            .unwrap();
        let second_key = answered(&second, "done");
        sessions
            .keep(second_key, session("s2"), Some(found.parent))
            .await;

        sessions.forget(second_key).await;
        assert!(!kept(&sessions, found.parent));
        assert!(!kept(&sessions, second_key));
        let mut third = second.clone();
        third.messages.push(message(AiRole::Assistant, "done"));
        third.messages.push(message(AiRole::User, "and then"));
        let lineage = Lineage::of(&third, "m", None);
        assert!(sessions.find(&third, &lineage).await.is_none());
    }

    #[tokio::test]
    async fn a_discarded_session_keeps_a_kept_sessions_transcript() {
        let sessions = Sessions::default();
        let projects = tempfile::tempdir().unwrap();
        let first = request(vec![message(AiRole::User, "review")]);
        let kept_session = session("s1");
        let transcripts = transcripts_dir_in(projects.path(), &kept_session.dir.path()).unwrap();
        std::fs::create_dir_all(&transcripts).unwrap();
        std::fs::write(transcripts.join("s1.jsonl"), "{}").unwrap();
        std::fs::write(transcripts.join("s2.jsonl"), "{}").unwrap();
        let dir = Arc::clone(&kept_session.dir);
        sessions
            .keep(answered(&first, "looking"), kept_session, None)
            .await;

        let reported = |id: &str| Session {
            id: id.to_string(),
            dir: Arc::clone(&dir),
        };
        let projects_path = Some(projects.path().to_path_buf());
        sessions
            .discard_in(projects_path.clone(), reported("s1"))
            .await;
        sessions.discard_in(projects_path, reported("s2")).await;
        assert!(transcripts.join("s1.jsonl").exists());
        assert!(!transcripts.join("s2.jsonl").exists());
    }

    #[tokio::test]
    async fn a_resumed_session_keeps_its_transcript_until_the_turn_ends() {
        let sessions = Sessions::default();
        let projects = tempfile::tempdir().unwrap();
        let first = request(vec![message(AiRole::User, "review")]);
        let resumed = session("s1");
        let transcripts = transcripts_dir_in(projects.path(), &resumed.dir.path()).unwrap();
        std::fs::create_dir_all(&transcripts).unwrap();
        let transcript = transcripts.join("s1.jsonl");
        std::fs::write(&transcript, "{}").unwrap();
        let key = answered(&first, "looking");
        sessions.keep(key, resumed.clone(), None).await;
        sessions.keep([9; 32], session("s9"), None).await;
        let second = request(vec![
            message(AiRole::User, "review"),
            message(AiRole::Assistant, "looking"),
            message(AiRole::User, "go on"),
        ]);
        let found = sessions
            .find(&second, &Lineage::of(&second, "m", None))
            .await
            .unwrap();
        assert_eq!(
            sessions.inner.lock().unwrap().order.back(),
            Some(&key),
            "a resumed session is the last to be pushed out"
        );

        sessions.forget(key).await;
        sessions
            .discard_in(Some(projects.path().to_path_buf()), resumed)
            .await;
        assert!(!kept(&sessions, key));
        assert!(transcript.exists(), "the running turn still reads it");

        let mut found = found;
        found.session.projects = Some(projects.path().to_path_buf());
        drop_blocking(found).await;
        assert!(!transcript.exists(), "nothing needs it once the turn ends");
    }

    #[tokio::test]
    async fn a_resume_that_works_clears_an_earlier_failure() {
        let sessions = Sessions::default();
        let first = request(vec![message(AiRole::User, "review")]);
        sessions
            .keep(answered(&first, "looking"), session("s1"), None)
            .await;
        let second = request(vec![
            message(AiRole::User, "review"),
            message(AiRole::Assistant, "looking"),
            message(AiRole::User, "go on"),
        ]);
        let lineage = Lineage::of(&second, "m", None);
        let found = sessions.find(&second, &lineage).await.unwrap();
        assert!(!found.failed_before);
        sessions.mark_failed(found.parent);
        assert!(
            sessions
                .find(&second, &lineage)
                .await
                .unwrap()
                .failed_before
        );

        sessions
            .keep(answered(&second, "done"), session("s2"), Some(found.parent))
            .await;
        assert!(
            !sessions
                .find(&second, &lineage)
                .await
                .unwrap()
                .failed_before
        );
    }

    #[tokio::test]
    async fn the_oldest_sessions_go_first() {
        let sessions = Sessions::default();
        for i in 0..=MAX_SESSIONS {
            let mut key = [0; 32];
            key[..8].copy_from_slice(&(i as u64).to_le_bytes());
            sessions.keep(key, session("s"), None).await;
        }
        let map = sessions.inner.lock().unwrap();
        assert_eq!(map.by_key.len(), MAX_SESSIONS);
        assert!(!map.by_key.contains_key(&[0; 32]));
    }

    #[tokio::test]
    async fn a_session_kept_again_without_a_parent_forgets_the_old_one() {
        let sessions = Sessions::default();
        sessions.keep([1; 32], session("s1"), None).await;
        sessions.keep([2; 32], session("s2"), Some([1; 32])).await;
        sessions.keep([2; 32], session("s3"), None).await;
        let map = sessions.inner.lock().unwrap();
        assert!(!map.parents.contains_key(&[2; 32]));
    }

    #[tokio::test]
    async fn a_session_kept_again_goes_last() {
        let sessions = Sessions::default();
        let key = |i: u64| {
            let mut key = [0; 32];
            key[..8].copy_from_slice(&i.to_le_bytes());
            key
        };
        for i in 0..MAX_SESSIONS as u64 {
            sessions.keep(key(i), session("s"), None).await;
        }
        sessions.keep(key(0), session("s"), None).await;
        sessions
            .keep(key(MAX_SESSIONS as u64), session("s"), None)
            .await;
        assert!(kept(&sessions, key(0)));
        assert!(!kept(&sessions, key(1)));
    }

    #[tokio::test]
    async fn an_idle_session_expires_with_its_files() {
        let sessions = Sessions::default();
        let idle = session("s1");
        let cwd = idle.dir.path().to_path_buf();
        let start = Instant::now();
        sessions.keep_at(start, [1; 32], idle, None).await;
        sessions
            .keep_at(start + IDLE_LIFETIME, [2; 32], session("s2"), None)
            .await;
        assert!(
            kept(&sessions, [1; 32]),
            "a session lives its whole lifetime"
        );

        let later = start + IDLE_LIFETIME + Duration::from_secs(1);
        sessions.keep_at(later, [3; 32], session("s3"), None).await;
        assert!(!kept(&sessions, [1; 32]));
        assert!(kept(&sessions, [2; 32]));
        assert!(!cwd.exists());
    }

    #[tokio::test]
    async fn an_idle_session_expires_without_another_call() {
        let sessions = Sessions::default();
        let idle = session("s1");
        let cwd = idle.dir.path().to_path_buf();
        let start = Instant::now();
        sessions.keep_at(start, [1; 32], idle, None).await;
        assert!(sessions.expiry.lock().unwrap().is_some());

        expire_idle(
            &sessions.inner,
            start + IDLE_LIFETIME + Duration::from_secs(1),
        )
        .await;
        assert!(!kept(&sessions, [1; 32]));
        assert!(!cwd.exists());
    }

    #[tokio::test(start_paused = true)]
    async fn the_expiry_task_holds_no_sessions_alive() {
        let sessions = Sessions::default();
        sessions.keep([1; 32], session("s1"), None).await;
        let map = Arc::downgrade(&sessions.inner);
        tokio::time::sleep(EXPIRY_TICK * 2).await;
        assert!(kept(&sessions, [1; 32]), "the session is not idle yet");
        drop(sessions);
        assert!(map.upgrade().is_none());
    }

    #[tokio::test]
    async fn a_dropped_session_takes_its_own_transcript_only() {
        let projects = tempfile::tempdir().unwrap();
        let projects = projects.path();
        let dir = Arc::new(SessionDir::new(None).unwrap());
        let transcripts = transcripts_dir_in(projects, &dir.path()).unwrap();
        std::fs::create_dir_all(transcripts.join("s1")).unwrap();
        for id in ["s1", "s2"] {
            std::fs::write(transcripts.join(format!("{id}.jsonl")), "{}").unwrap();
        }
        let dropped = Session {
            id: "s1".to_string(),
            dir: dir.clone(),
        };

        remove_transcript(Some(projects), &dropped);
        assert!(!transcripts.join("s1.jsonl").exists());
        assert!(!transcripts.join("s1").exists());
        assert!(transcripts.join("s2.jsonl").exists());

        for id in ["", "..", "../s2", "s2.jsonl"] {
            let odd = Session {
                id: id.to_string(),
                dir: dir.clone(),
            };
            remove_transcript(Some(projects), &odd);
        }
        assert!(transcripts.join("s2.jsonl").exists());
        assert!(transcripts.exists());
    }

    #[tokio::test]
    async fn a_transcript_a_kept_session_shares_stays() {
        let sessions = Sessions::default();
        let first = session("s1");
        sessions.keep([1; 32], first.clone(), None).await;
        let map = sessions.inner.lock().unwrap();
        assert!(map.unshared(std::slice::from_ref(&first)).is_empty());
        assert_eq!(map.unshared(&[session("s2")]).len(), 1);
    }

    #[test]
    fn an_exit_finds_every_live_session_directory() {
        let dir = SessionDir::new(Some("system")).unwrap();
        let root = dir.root.clone();
        let live = || LIVE_DIRS.lock().unwrap().contains(&root);
        assert!(live(), "remove_session_files reaches it on exit");
        drop(dir);
        assert!(!live());
        assert!(!root.exists());
    }

    #[test]
    fn removal_takes_the_transcripts_too() {
        let temp = tempfile::tempdir().unwrap();
        let projects = tempfile::tempdir().unwrap();
        let (root, transcripts) = session_files(temp.path(), projects.path(), "s", true);

        remove_files(&root, Some(projects.path()));
        assert!(!root.exists());
        assert!(!transcripts.exists());
    }

    #[test]
    fn transcripts_sit_under_the_dashed_path() {
        let dir = transcripts_dir_in(Path::new("/c/projects"), Path::new("/tmp/.tmpAb_9")).unwrap();
        assert_eq!(dir, Path::new("/c/projects/-tmp--tmpAb-9"));
    }
}
