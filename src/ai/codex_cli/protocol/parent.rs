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

//! Share only the session ID Codex uses to route prompt cache lookups.
//! Only fixed instructions and tool declarations go to a persistent thread.

use super::{Client, CodexRoute, Thread};
use anyhow::{Context, Result, bail, ensure};
use rustix::fs::{CWD, Mode, OFlags, mkdirat, openat};
use rustix::io::Errno;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::fs::{self, File, TryLockError};
use std::io::{Read, Seek, Write};
use std::os::fd::AsFd;
use std::os::unix::fs::{DirBuilderExt, MetadataExt};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::Duration;
use tokio::sync::{Mutex as AsyncMutex, OwnedMutexGuard};
use tokio::task::spawn_blocking;
use tokio::time::sleep;
use uuid::Uuid;

const ID_LEN: usize = 36;
const RETRY_PUBLICATION: Duration = Duration::from_secs(300);

type LocalLocks = Mutex<HashMap<String, Weak<AsyncMutex<()>>>>;

fn local_locks() -> &'static LocalLocks {
    static LOCKS: OnceLock<LocalLocks> = OnceLock::new();
    LOCKS.get_or_init(Default::default)
}

struct KeyEntry(String);

impl Drop for KeyEntry {
    fn drop(&mut self) {
        let mut locks = local_locks().lock().unwrap_or_else(|e| e.into_inner());
        if locks
            .get(&self.0)
            .is_some_and(|weak| weak.strong_count() == 0)
        {
            locks.remove(&self.0);
        }
    }
}

struct LocalLock {
    // Drop the guard before the map entry so the Arc strong count reaches
    // zero before KeyEntry::drop checks whether the key can be pruned.
    _guard: OwnedMutexGuard<()>,
    _entry: KeyEntry,
}

async fn lock_key(key: &str) -> LocalLock {
    // Guard the map entry before awaiting so cancelled waiters prune dead
    // Weak entries after dropping their Arc.
    let entry = KeyEntry(key.to_owned());
    let lock = {
        let mut locks = local_locks().lock().unwrap_or_else(|e| e.into_inner());
        locks.get(key).and_then(Weak::upgrade).unwrap_or_else(|| {
            let lock = Arc::new(AsyncMutex::new(()));
            locks.insert(key.to_owned(), Arc::downgrade(&lock));
            lock
        })
    };
    let guard = lock.lock_owned().await;
    LocalLock {
        _guard: guard,
        _entry: entry,
    }
}

// Drop the file descriptor before releasing the in-process mutex so closing
// the file on NFS cannot release another in-process task's POSIX lock.
struct IndexLockInner {
    file: File,
    _local: LocalLock,
}

struct IndexLock {
    inner: Option<IndexLockInner>,
}

impl IndexLock {
    fn new(file: File, local: LocalLock) -> Self {
        Self {
            inner: Some(IndexLockInner {
                file,
                _local: local,
            }),
        }
    }

    fn file_mut(&mut self) -> &mut File {
        &mut self.inner.as_mut().expect("index lock already closed").file
    }

    fn close_in_place(mut self) {
        drop(self.inner.take());
    }
}

impl Drop for IndexLock {
    fn drop(&mut self) {
        // Outside a runtime the descriptor can close in place.
        if let Ok(handle) = tokio::runtime::Handle::try_current()
            && let Some(inner) = self.inner.take()
        {
            handle.spawn_blocking(move || drop(inner));
        }
    }
}

#[derive(Debug, Clone, Copy, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub(in crate::ai::codex_cli) enum CacheParent {
    Created,
    Reused,
    Isolated,
    Standalone,
}

struct Template {
    home: PathBuf,
    dir: Arc<File>,
    key: String,
    index: PathBuf,
    name: String,
    instructions: String,
    tools: Value,
}

#[cfg(not(test))]
fn cache_dir(_home: &Path) -> Result<PathBuf> {
    std::env::var_os("XDG_CACHE_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| {
            std::env::home_dir()
                .filter(|p| p.is_absolute())
                .map(|p| p.join(".cache"))
        })
        .context("no local cache directory")
}

#[cfg(test)]
fn cache_dir(home: &Path) -> Result<PathBuf> {
    Ok(home.join("cache"))
}

fn private_dir(parent: &File, name: &str) -> Result<File> {
    match mkdirat(parent, name, Mode::from_raw_mode(0o700)) {
        Ok(()) | Err(Errno::EXIST) => {}
        Err(e) => return Err(e.into()),
    }
    let dir = File::from(openat(
        parent,
        name,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )?);
    let info = dir.metadata()?;
    ensure!(
        info.mode() & 0o077 == 0 && info.uid() == rustix::process::geteuid().as_raw(),
        "Codex cache directory is not private"
    );
    Ok(dir)
}

fn private_file(dir: impl AsFd, path: &Path, writable: bool) -> Result<File> {
    let (access, mode) = if writable {
        (OFlags::RDWR | OFlags::CREATE, Mode::from_raw_mode(0o600))
    } else {
        (OFlags::RDONLY, Mode::empty())
    };
    let flags = access | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
    let file = File::from(openat(dir, path, flags, mode).map_err(std::io::Error::from)?);
    let info = file.metadata()?;
    ensure!(
        info.is_file()
            && info.uid() == rustix::process::geteuid().as_raw()
            && (!writable || (info.mode() & 0o077 == 0 && info.nlink() == 1)),
        "invalid Codex cache file"
    );
    Ok(file)
}

impl Template {
    fn new(
        home: PathBuf,
        socket: PathBuf,
        program: Option<super::CyberTier>,
        mut params: Value,
    ) -> Result<Self> {
        // Temporary working directories differ even on adjacent calls.
        params
            .as_object_mut()
            .context("invalid thread settings")?
            .remove("cwd");
        params.sort_all_objects();
        let mut hash = Sha256::new();
        hash.update(b"sashiko-codex-empty-parent-v1");
        hash.update(serde_json::to_vec(&(&home, socket, program, &params))?);
        let key: String = hash.finalize().iter().map(|b| format!("{b:02x}")).collect();
        let cache = cache_dir(&home)?;
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&cache)?;
        // The cache root may be shared. Pin each component before checking
        // it and never resolve those names again when reserving the index.
        let sashiko = private_dir(&File::open(cache)?, "sashiko")?;
        let dir = private_dir(&sashiko, "codex")?;
        Ok(Self {
            home,
            dir: Arc::new(dir),
            index: PathBuf::from(&key),
            name: format!("Sashiko cache template {}", &key[..16]),
            key,
            tools: params["dynamicTools"].take(),
            instructions: params["baseInstructions"]
                .as_str()
                .context("missing base instructions")?
                .to_owned(),
        })
    }

    // Never block a runtime worker, or occupy a blocking worker while
    // another process is waiting for the daemon to publish its parent.
    async fn reserve(&self, stale: Option<Uuid>) -> Result<Reservation> {
        // Serialize same-key reservations in-process before opening the file
        // so NFS flock(2) POSIX-lock emulation cannot double-lock or drop a
        // sibling task's lock on close().
        let mut local = lock_key(&self.key).await;
        loop {
            let dir = self.dir.clone();
            let path = self.index.clone();
            // Move the in-process guard into the blocking task so async
            // cancellation cannot release it before the descriptor closes.
            enum Attempt {
                Retry(LocalLock),
                Done(Reservation),
            }
            let result = spawn_blocking(move || {
                let mut file = private_file(&*dir, &path, true)?;
                match file.try_lock() {
                    Err(TryLockError::WouldBlock) => {
                        drop(file);
                        return Ok(Attempt::Retry(local));
                    }
                    Err(TryLockError::Error(e)) => return Err(e.into()),
                    Ok(()) => (),
                }
                let info = file.metadata()?;
                let len = info.len();
                let mut buf = [0; ID_LEN + 1];
                if (ID_LEN as u64..=buf.len() as u64).contains(&len) {
                    file.read_exact(&mut buf[..len as usize])?;
                    if let Ok(id) = Uuid::try_parse_ascii(&buf[..ID_LEN]) {
                        if buf[ID_LEN] == b'?' {
                            // A wall-clock step backwards isn't evidence of expiry.
                            let recent =
                                info.modified()?.elapsed().unwrap_or_default() < RETRY_PUBLICATION;
                            let lock = IndexLock::new(file, local);
                            return Ok(Attempt::Done(Reservation::Pending(lock, id, recent)));
                        }
                        if len == ID_LEN as u64 && stale != Some(id) {
                            drop(file);
                            drop(local);
                            return Ok(Attempt::Done(Reservation::Existing(id)));
                        }
                    }
                }
                let lock = IndexLock::new(file, local);
                Ok::<_, anyhow::Error>(Attempt::Done(Reservation::Create(lock)))
            })
            .await??;
            match result {
                Attempt::Done(reservation) => return Ok(reservation),
                Attempt::Retry(returned) => local = returned,
            }
            sleep(Duration::from_millis(20)).await;
        }
    }

    async fn inspect(
        &self,
        client: &mut Client,
        route: &CodexRoute,
        id: Uuid,
        child: Option<&str>,
    ) -> Result<bool> {
        let reply = client
            .setup_watching("thread/read", json!({"threadId":id}), route, child)
            .await?;
        let root = &reply["thread"];
        // The first client sets the daemon's process-wide originator.
        // Check it against the rollout, not our own client name.
        let Some(originator) = root["originator"].as_str().filter(|s| !s.is_empty()) else {
            return Ok(false);
        };
        if root["id"] != id.to_string()
            || root["sessionId"] != root["id"]
            || root["name"] != self.name
            || root["status"]["type"] != "notLoaded"
            || root["ephemeral"] != false
            || !root["forkedFromId"].is_null()
            || !root["parentThreadId"].is_null()
            || root["preview"] != ""
            || !root["turns"].as_array().is_some_and(Vec::is_empty)
        {
            return Ok(false);
        }
        let Some(path) = root["path"].as_str().map(PathBuf::from) else {
            return Ok(false);
        };
        if !path
            .strip_prefix(self.home.join("sessions"))
            .is_ok_and(|relative| {
                relative
                    .components()
                    .all(|c| matches!(c, std::path::Component::Normal(_)))
            })
            || !path
                .file_name()
                .and_then(|s| s.to_str())
                .is_some_and(|s| s.starts_with("rollout-") && s.ends_with(&format!("-{id}.jsonl")))
        {
            return Ok(false);
        }
        self.empty(path, id, originator.to_owned()).await
    }

    // A paginated thread can report no turns even when its rollout
    // contains injected messages. Accept only a single metadata record.
    async fn empty(&self, path: PathBuf, id: Uuid, originator: String) -> Result<bool> {
        let instructions = self.instructions.clone();
        let tools = self.tools.clone();
        spawn_blocking(move || {
            const MAX_META: u64 = 64 * 1024;
            let file = match private_file(CWD, &path, false) {
                Err(e)
                    if e.downcast_ref::<std::io::Error>()
                        .is_some_and(|e| e.kind() == std::io::ErrorKind::NotFound) =>
                {
                    return Ok(false);
                }
                other => other?,
            };
            if file.metadata()?.len() > MAX_META {
                return Ok(false);
            }
            let mut data = Vec::new();
            file.take(MAX_META + 1).read_to_end(&mut data)?;
            let Ok(record) = serde_json::from_slice::<Value>(&data) else {
                return Ok(false);
            };
            let payload = &record["payload"];
            Ok(data.len() <= MAX_META as usize
                && record["type"] == "session_meta"
                && payload["id"] == id.to_string()
                && payload["session_id"] == payload["id"]
                && payload["originator"] == originator
                && payload["forked_from_id"].is_null()
                && payload["dynamic_tools"] == tools
                && payload["base_instructions"]["text"] == instructions)
        })
        .await?
    }

    async fn create(
        &self,
        client: &mut Client,
        route: &CodexRoute,
        mut params: Value,
        mut lock: IndexLock,
    ) -> Result<Uuid> {
        params["ephemeral"] = json!(false);
        let reply = client.setup("thread/start", params.clone(), route).await?;
        let id = Uuid::parse_str(Thread::validate(&reply, &params)?)?;
        // Naming makes the session durable. Record its ID first so that
        // cancellation or a slow unload cannot orphan a new session on
        // every attempt. A trailing '?' marks an unconfirmed publication.
        let lock = spawn_blocking(move || {
            let result = (|| {
                let file = lock.file_mut();
                file.rewind()?;
                file.set_len(0)?;
                write!(file, "{id}?")
            })();
            match result {
                Ok(()) => Ok::<_, std::io::Error>(lock),
                Err(err) => {
                    lock.close_in_place();
                    Err(err)
                }
            }
        })
        .await??;
        // Give Codex a reason to persist the empty session without
        // inserting any history or sending a warm-up request.
        client
            .setup(
                "thread/name/set",
                json!({"threadId":id, "name":self.name}),
                route,
            )
            .await?;
        client
            .setup("thread/unsubscribe", json!({"threadId":id}), route)
            .await?;
        // Unsubscription schedules unload; the rollout may not be
        // available to a second connection immediately.
        for _ in 0..20 {
            if self.inspect(client, route, id, None).await? {
                Self::publish(lock).await?;
                return Ok(id);
            }
            sleep(Duration::from_millis(25)).await;
        }
        bail!("Codex did not publish an empty parent")
    }

    async fn publish(mut lock: IndexLock) -> Result<()> {
        spawn_blocking(move || {
            let result = lock.file_mut().set_len(ID_LEN as u64);
            lock.close_in_place();
            result
        })
        .await??;
        Ok(())
    }

    async fn resolve(
        &self,
        client: &mut Client,
        route: &CodexRoute,
        params: &Value,
    ) -> Result<(Uuid, CacheParent)> {
        let mut stale = None;
        loop {
            let lock = match self.reserve(stale).await? {
                Reservation::Existing(id) => {
                    if self.inspect(client, route, id, None).await? {
                        return Ok((id, CacheParent::Reused));
                    }
                    // Another process may already have replaced this ID.
                    stale = Some(id);
                    continue;
                }
                Reservation::Pending(lock, id, recent) => {
                    if self.inspect(client, route, id, None).await? {
                        Self::publish(lock).await?;
                        return Ok((id, CacheParent::Reused));
                    }
                    ensure!(!recent, "Codex parent publication is still pending");
                    lock
                }
                Reservation::Create(lock) => lock,
            };
            let id = self.create(client, route, params.clone(), lock).await?;
            return Ok((id, CacheParent::Created));
        }
    }
}

enum Reservation {
    Existing(Uuid),
    Pending(IndexLock, Uuid, bool),
    Create(IndexLock),
}

fn configure(settings: Value, params: &mut Value) -> Result<()> {
    let fields = params.as_object_mut().context("invalid thread settings")?;
    fields.remove("isolatedDynamicTools");
    fields.remove("environments");
    if fields
        .get("dynamicTools")
        .and_then(Value::as_array)
        .is_some_and(Vec::is_empty)
    {
        fields.remove("dynamicTools");
    }
    // Sashiko executes the tools it supplies. A coding agent's shell,
    // skill catalog and collaboration tools only add unrelated context.
    // A model's default agent tools can override the legacy feature
    // flag, so disable agents themselves for this thread too.
    let mut config = json!({
        "project_doc_max_bytes": 0,
        "agents.enabled": false,
        "features.apps": false,
        "features.plugins": false,
        "features.shell_tool": false,
        "features.multi_agent": false,
        "features.multi_agent_v2": false,
        "features.view_image": false,
        "features.image_generation": false,
        "features.goals": false,
        "tools.update_plan.enabled": false,
        "tools.experimental_request_user_input.enabled": false,
        "features.sleep_tool": false,
        "skills.include_instructions": false,
        "include_apps_instructions": false,
        "include_collaboration_mode_instructions": false,
        "include_environment_context": false,
        "web_search": "disabled"
    });
    let overrides = params["config"]
        .as_object_mut()
        .context("invalid Codex config")?;
    overrides.append(config.as_object_mut().expect("literal config object"));
    let servers = settings["config"]["mcp_servers"]
        .as_object()
        .context("missing or invalid Codex MCP server table")?;
    for (name, server) in servers {
        let server = server.as_object().context("invalid Codex MCP server")?;
        match server.get("enabled") {
            Some(Value::Bool(false)) => continue,
            Some(Value::Bool(true)) | None => {}
            Some(_) => bail!("invalid Codex MCP server enabled setting"),
        }
        // Codex accepts dots in server names but splits override paths
        // on them. Never inherit a catalog we cannot explicitly disable.
        ensure!(
            !name.is_empty()
                && name.bytes().all(|b| {
                    b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b':' | b'@' | b'/')
                }),
            "cannot disable an enabled Codex MCP server with a thread-local override"
        );
        params["config"][format!("mcp_servers.{name}.enabled")] = json!(false);
    }
    Ok(())
}

pub(super) async fn ordinary_params(
    client: &mut Client,
    route: &CodexRoute,
    mut params: Value,
) -> Result<Value> {
    // Settings merge by key. An empty mcp_servers table would
    // inherit every tool catalog. Only carry the server names
    // into thread-local overrides, never their configuration.
    let settings = client
        .setup(
            "config/read",
            json!({
                "includeLayers": false, "cwd": params["cwd"]
            }),
            route,
        )
        .await
        .context("cannot verify Codex MCP servers via config/read")?;
    spawn_blocking(move || {
        configure(settings, &mut params)?;
        Ok(params)
    })
    .await?
}

pub(super) async fn fork(
    client: &mut Client,
    socket: &Path,
    route: &CodexRoute,
    params: Value,
) -> Result<(Value, CacheParent)> {
    let home = client.home.clone().context("missing Codex home")?;
    let mut params = ordinary_params(client, route, params).await?;
    let socket = socket.to_owned();
    let program = route.pass_cyber_tier.then_some(route.cyber_tier);
    let (template, original) = spawn_blocking(move || {
        Template::new(home, socket, program, params.clone()).map(|template| (template, params))
    })
    .await??;
    params = original;
    let (id, usage) = template.resolve(client, route, &params).await?;
    let settings = params.as_object_mut().context("invalid fork settings")?;
    settings.remove("serviceName");
    // Forks inherit the verified parent catalog. Only thread/start
    // accepts dynamicTools.
    settings.remove("dynamicTools");
    params["threadId"] = json!(id);
    params["excludeTurns"] = json!(true);
    let reply = client.setup("thread/fork", params.clone(), route).await?;
    let child = Thread::validate(&reply, &params)?;
    ensure!(
        template.inspect(client, route, id, Some(child)).await?,
        "Codex parent changed during fork"
    );
    Ok((reply, usage))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{PermissionsExt, symlink};

    #[test]
    fn ordinary_threads_disable_mcp_without_copying_configuration() {
        let mut params = json!({"config":{"model_reasoning_effort":"high"}, "dynamicTools":[],
            "environments":[], "isolatedDynamicTools":true});
        let settings = json!({"config":{"mcp_servers":{
            "source/tree":{"command":"private-setting"},
            "off.name":{"enabled":false}
        }}});
        configure(settings, &mut params).unwrap();
        assert_eq!(params["config"]["model_reasoning_effort"], "high");
        assert_eq!(params["config"]["mcp_servers.source/tree.enabled"], false);
        assert!(!params.to_string().contains("private-setting"));
        assert!(!params.to_string().contains("off.name"));
        for key in ["dynamicTools", "environments", "isolatedDynamicTools"] {
            assert!(params.get(key).is_none());
        }
        for servers in [
            Value::Null,
            json!({"bad.name":{}}),
            json!({"bad":{"enabled":42}}),
        ] {
            assert!(configure(json!({"config":{"mcp_servers":servers}}), &mut params).is_err());
        }
    }

    #[test]
    fn parent_index_requires_a_private_single_link_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("index");
        let link = dir.path().join("link");
        let alias = dir.path().join("alias");
        let handle = File::open(dir.path()).unwrap();
        let index = || private_file(&handle, Path::new("index"), true);
        index().unwrap();
        symlink(&path, &link).unwrap();
        assert!(private_file(&handle, Path::new("link"), true).is_err());
        assert!(private_file(CWD, &link, false).is_err());
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
        assert!(index().is_err());
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        index().unwrap();
        fs::hard_link(&path, alias).unwrap();
        assert!(index().is_err());
    }

    fn template(home: &Path) -> Result<Template> {
        Template::new(
            home.to_owned(),
            home.join("codex.sock"),
            None,
            json!({"baseInstructions":"test"}),
        )
    }

    #[test]
    fn parent_index_requires_a_private_cache_directory() {
        for component in ["sashiko", "sashiko/codex"] {
            let tmp = tempfile::tempdir().unwrap();
            let home = tmp.path();
            template(home).unwrap();
            let dir = cache_dir(home).unwrap().join(component);
            fs::set_permissions(&dir, fs::Permissions::from_mode(0o755)).unwrap();
            assert!(template(home).is_err());
            fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();
            template(home).unwrap();
            let target = home.join("private");
            fs::rename(&dir, &target).unwrap();
            symlink(target, dir).unwrap();
            assert!(template(home).is_err());
        }
    }

    #[tokio::test]
    async fn parent_reserves_index_in_the_verified_directory() {
        let home = tempfile::tempdir().unwrap();
        let template = template(home.path()).unwrap();
        let dir = cache_dir(home.path()).unwrap().join("sashiko/codex");
        let original = home.path().join("original");
        fs::rename(&dir, &original).unwrap();
        fs::DirBuilder::new().mode(0o700).create(&dir).unwrap();
        template.reserve(None).await.unwrap();
        assert!(original.join(&template.index).is_file());
        assert!(!dir.join(&template.index).exists());
    }

    #[tokio::test]
    async fn parent_reserve_serializes_same_key_in_process() {
        use futures_util::FutureExt;

        let home = tempfile::tempdir().unwrap();
        let first = template(home.path()).unwrap();
        let second = template(home.path()).unwrap();
        let other = Template::new(
            home.path().to_owned(),
            home.path().join("other.sock"),
            None,
            json!({"baseInstructions":"test"}),
        )
        .unwrap();

        let Reservation::Create(mut lock) = first.reserve(None).await.unwrap() else {
            panic!("expected fresh reservation");
        };
        // A different key is unaffected by the in-process lock.
        assert!(matches!(
            other.reserve(None).await.unwrap(),
            Reservation::Create(_)
        ));
        // A same-key waiter blocks on the in-process mutex even before opening
        // the file, avoiding NFS POSIX-lock collisions within the same process.
        let mut waiter = Box::pin(second.reserve(None));
        assert!(waiter.as_mut().now_or_never().is_none());

        let id = Uuid::new_v4();
        write!(lock.file_mut(), "{id}").unwrap();
        let (closed, reserved) =
            tokio::join!(spawn_blocking(move || lock.close_in_place()), waiter);
        closed.unwrap();

        assert!(matches!(
            reserved.unwrap(),
            Reservation::Existing(seen) if seen == id
        ));
        assert!(!local_locks().lock().unwrap().contains_key(&first.key));
    }

    #[tokio::test]
    async fn cancelled_creator_releases_the_index_for_an_async_waiter() {
        use futures_util::FutureExt;

        let home = tempfile::tempdir().unwrap();
        let template = template(home.path()).unwrap();
        let creator = template.reserve(None).await.unwrap();
        let mut waiter = Box::pin(template.reserve(None));
        assert!(waiter.as_mut().now_or_never().is_none());
        drop(creator);
        let next = tokio::time::timeout(Duration::from_secs(5), waiter)
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(next, Reservation::Create(_)));
    }

    #[tokio::test]
    async fn cancelled_parent_waiter_prunes_local_lock_entry() {
        use futures_util::FutureExt;

        let key = format!("cancelled-waiter-{}", Uuid::new_v4());
        let holder = lock_key(&key).await;
        let mut waiter = Box::pin(lock_key(&key));
        assert!(waiter.as_mut().now_or_never().is_none());

        drop(holder);
        assert!(local_locks().lock().unwrap().contains_key(&key));

        drop(waiter);
        assert!(!local_locks().lock().unwrap().contains_key(&key));
    }

    #[tokio::test]
    async fn parent_publish_releases_lock_before_returning() {
        let home = tempfile::tempdir().unwrap();
        let template = template(home.path()).unwrap();
        let Reservation::Create(mut lock) = template.reserve(None).await.unwrap() else {
            panic!("expected fresh reservation");
        };
        let id = Uuid::new_v4();
        write!(lock.file_mut(), "{id}?").unwrap();
        Template::publish(lock).await.unwrap();
        assert!(!local_locks().lock().unwrap().contains_key(&template.key));
    }
}
