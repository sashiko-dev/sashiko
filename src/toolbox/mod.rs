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

use crate::ai::AiTool;
use crate::toolbox::framework::ToolRegistry;
use anyhow::Result;
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};

pub mod command;
pub mod design_tools;
pub mod framework;
pub mod swarm_board;
pub mod utils;

pub mod git_blame;
pub mod git_diff;
pub mod git_find_files;
pub mod git_grep;
pub mod git_log;
pub mod git_ls;
pub mod git_read_files;
pub mod git_show;
pub mod local_exec;
pub mod spec_builder;
pub mod spec_tools;
pub mod tla;

/// A process-wide lock so local_exec builds never run concurrently, even across
/// the per-patch ToolBox instances that share a worktree. local_exec is an
/// opt-in, rare operation, so global serialization is fine.
fn local_exec_lock() -> &'static tokio::sync::Mutex<()> {
    static LOCK: std::sync::OnceLock<tokio::sync::Mutex<()>> = std::sync::OnceLock::new();
    LOCK.get_or_init(|| tokio::sync::Mutex::new(()))
}

/// The Sashiko-specific context passed to LLM tools.
///
/// It encapsulates the active worktree, currently reviewed files, the virtual head commit,
/// optional indexed hardware specifications, and a shared cache to avoid redundant command
/// executions across tool runs.
pub struct SashikoToolContext {
    pub worktree_path: PathBuf,
    pub active_patch_files: RwLock<Vec<String>>,
    pub active_patch_identifiers: RwLock<std::collections::HashSet<String>>,
    pub virtual_head: RwLock<Option<String>>,
    pub spec_corpus: Option<Arc<spec_tools::IndexedSpecCorpus>>,
    pub(crate) cache: Arc<RwLock<std::collections::HashMap<String, Value>>>,
}

/// Some tools report errors in a successful JSON response. A retry
/// must reach the tool in both the current stage and any later stage.
pub(crate) fn reusable_result(name: &str, value: &Value) -> bool {
    value.get("error").is_none()
        && (name != tla::RUN_TLC_TOOL_NAME || tla::is_cacheable_result(value))
}

impl SashikoToolContext {
    /// Replaces occurrences of `HEAD` in a reference string with the virtualized head commit SHA.
    pub fn virtualize_ref(&self, r: &str) -> String {
        let vhead_lock = self.virtual_head.read().unwrap();
        let Some(ref vhead) = *vhead_lock else {
            return r.to_string();
        };
        static RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
        let re = RE.get_or_init(|| regex::Regex::new(r"(^|[^/])\bHEAD($|[~^:.@])").unwrap());
        re.replace_all(r, format!("${{1}}{}${{2}}", vhead))
            .into_owned()
    }
}

/// A backward-compatible adapter that coordinates Sashiko's LLM tools.
///
/// It wraps the generic `ToolRegistry` and manages the shared execution context and caching.
pub struct ToolBox {
    context: SashikoToolContext,
    registry: ToolRegistry<SashikoToolContext>,
    /// Optional default stage enforced by `ToolBox::call` when callers do not
    /// pass an explicit stage name (e.g. standalone scan verification or cartographer).
    default_stage: Option<String>,
    /// Thread-safe cache of tool invocation results.
    /// Shared with the execution context so that tools can access it internally.
    pub(crate) cache: Arc<RwLock<std::collections::HashMap<String, Value>>>,
}

impl ToolBox {
    /// Creates a new `ToolBox` configured for the given worktree.
    pub fn new(worktree_path: PathBuf) -> Self {
        let cache = Arc::new(RwLock::new(std::collections::HashMap::new()));

        let context = SashikoToolContext {
            worktree_path,
            active_patch_files: RwLock::new(Vec::new()),
            active_patch_identifiers: RwLock::new(std::collections::HashSet::new()),
            virtual_head: RwLock::new(None),
            spec_corpus: None,
            cache: cache.clone(),
        };

        let mut registry = ToolRegistry::new();
        registry.register(git_read_files::GitReadFilesTool);
        registry.register(git_blame::GitBlameTool);
        registry.register(git_diff::GitDiffTool);
        registry.register(git_show::GitShowTool);
        registry.register(git_log::GitLogTool);
        registry.register(git_ls::GitLsTool);
        registry.register(git_grep::GitGrepTool);
        registry.register(git_find_files::GitFindFilesTool);

        Self {
            context,
            registry,
            default_stage: None,
            cache,
        }
    }

    /// Creates a `ToolBox` for the given worktree plus a restricted
    /// `local_exec` tool that may run only the listed commands.
    ///
    /// Intended for trusted local reviews that opted in via
    /// `[review] local_exec = true`; the daemon and shared deployments must
    /// not call this.
    pub fn new_with_local_exec(
        worktree_path: PathBuf,
        commands: Vec<String>,
        timeout_seconds: u64,
        budget: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    ) -> Self {
        let commands: Vec<String> = {
            let mut seen = std::collections::HashSet::new();
            commands
                .into_iter()
                .map(|c| c.trim().to_string())
                .filter(|c| !c.is_empty())
                .filter(|c| seen.insert(c.clone()))
                .collect()
        };
        if commands.is_empty() {
            return Self::new(worktree_path);
        }
        let mut toolbox = Self::new(worktree_path);
        toolbox.registry.register(local_exec::LocalExecTool::new(
            commands,
            timeout_seconds,
            budget,
        ));
        toolbox
    }

    /// Creates `(full_toolbox, blind_toolbox)` for a series design assessment,
    /// sharing read-only baseline tool cache entries while omitting
    /// `read_series` from `blind_toolbox` so Stage 2 cannot inspect the patch.
    pub fn new_design_pair(state: Arc<design_tools::DesignToolState>) -> Result<(Self, Self)> {
        state.validate()?;
        let shared_cache = Arc::new(RwLock::new(std::collections::HashMap::new()));

        let make_one = |allow_series: bool| {
            let context = SashikoToolContext {
                worktree_path: state.repo_path.clone(),
                active_patch_files: RwLock::new(Vec::new()),
                active_patch_identifiers: RwLock::new(std::collections::HashSet::new()),
                virtual_head: RwLock::new(Some(state.baseline_sha.clone())),
                spec_corpus: None,
                cache: Arc::clone(&shared_cache),
            };
            let mut registry = ToolRegistry::new();
            design_tools::register_design_tools(&mut registry, Arc::clone(&state), allow_series);
            Self {
                context,
                registry,
                default_stage: None,
                cache: Arc::clone(&shared_cache),
            }
        };

        Ok((make_one(true), make_one(false)))
    }

    /// Attaches an indexed documentation/specification corpus and registers
    /// `spec_list`, `spec_search`, and `spec_read`.
    pub fn enable_spec_tools(&mut self, corpus: Arc<spec_tools::IndexedSpecCorpus>) {
        self.context.spec_corpus = Some(corpus);
        self.registry.register(spec_tools::SpecListTool);
        self.registry.register(spec_tools::SpecSearchTool);
        self.registry.register(spec_tools::SpecReadTool);
    }

    /// Creates a lightweight `ToolBox` clone sharing the same read-only cache
    /// and virtual head, scoped to a specific target's files, identifiers, and
    /// optional default stage.
    ///
    /// External documentation tools (`spec_*`) are attached only when the
    /// parent's corpus matches `(active_files, active_identifiers)` (and
    /// `default_stage`, when provided), keeping concurrent multi-file scans
    /// isolated and zero-overhead on unmatched files.
    pub fn scoped_for_target(
        &self,
        active_files: Vec<String>,
        active_identifiers: std::collections::HashSet<String>,
        default_stage: Option<&str>,
    ) -> Self {
        let virtual_head = self
            .context
            .virtual_head
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let attach_corpus = self.context.spec_corpus.as_ref().and_then(|corpus| {
            let matches = match default_stage {
                Some(stage) => corpus.has_docs_for_stage(stage, &active_files, &active_identifiers),
                None => corpus.has_docs_for_patch(&active_files, &active_identifiers),
            };
            matches.then(|| Arc::clone(corpus))
        });
        let mut tb = Self::new(self.context.worktree_path.clone());
        tb.cache = Arc::clone(&self.cache);
        tb.context.cache = Arc::clone(&self.cache);
        tb.default_stage = default_stage.map(str::to_string);
        tb.set_active_patch_files(active_files);
        tb.set_active_patch_identifiers(active_identifiers);
        if let Some(vhead) = virtual_head {
            tb.set_virtual_head(vhead);
        }
        if let Some(corpus) = attach_corpus {
            tb.enable_spec_tools(corpus);
        }
        tb
    }

    /// Creates a lightweight `ToolBox` clone sharing the same read-only cache
    /// and virtual head without any `spec_*` external documentation tools
    /// attached (for normalization or git-only origin-tracing stages).
    pub fn without_spec_tools(&self) -> Self {
        let virtual_head = self
            .context
            .virtual_head
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let active_files = self
            .context
            .active_patch_files
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let active_idents = self
            .context
            .active_patch_identifiers
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let mut tb = Self::new(self.context.worktree_path.clone());
        tb.cache = Arc::clone(&self.cache);
        tb.context.cache = Arc::clone(&self.cache);
        tb.set_active_patch_files(active_files);
        tb.set_active_patch_identifiers(active_idents);
        if let Some(vhead) = virtual_head {
            tb.set_virtual_head(vhead);
        }
        tb
    }

    /// Creates a lightweight `ToolBox` clone sharing the same read-only result
    /// cache and `Arc`-backed tool registry, plus one extra stage-scoped tool
    /// (such as `run_tlc` for the `tla` stage) without altering the parent's
    /// tool declarations.
    pub fn with_extra_tool(&self, tool: Arc<dyn framework::LlmTool<SashikoToolContext>>) -> Self {
        let mut registry = self.registry.clone();
        registry.register_arc(tool);
        let active_files = self
            .context
            .active_patch_files
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let active_idents = self
            .context
            .active_patch_identifiers
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let virtual_head = self
            .context
            .virtual_head
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let cache = Arc::clone(&self.cache);
        Self {
            context: SashikoToolContext {
                worktree_path: self.context.worktree_path.clone(),
                active_patch_files: RwLock::new(active_files),
                active_patch_identifiers: RwLock::new(active_idents),
                virtual_head: RwLock::new(virtual_head),
                spec_corpus: self.context.spec_corpus.clone(),
                cache: Arc::clone(&cache),
            },
            registry,
            default_stage: self.default_stage.clone(),
            cache,
        }
    }

    /// Whether on-demand documentation/specification tools are registered on this `ToolBox`.
    pub fn has_spec_tools(&self) -> bool {
        self.context.spec_corpus.is_some()
    }

    /// Whether any external documentation or path/symbol-matched specification source is
    /// active for `stage_name` on the current patch.
    pub fn has_docs_for_stage(&self, stage_name: &str) -> bool {
        let Some(ref corpus) = self.context.spec_corpus else {
            return false;
        };
        let active_files = self
            .context
            .active_patch_files
            .read()
            .unwrap_or_else(|e| e.into_inner());
        let active_idents = self
            .context
            .active_patch_identifiers
            .read()
            .unwrap_or_else(|e| e.into_inner());
        corpus.has_docs_for_stage(stage_name, &active_files, &active_idents)
    }

    /// Whether any documentation source in the attached corpus matches the current patch
    /// on at least one stage.
    pub fn has_docs_for_patch(&self) -> bool {
        let Some(ref corpus) = self.context.spec_corpus else {
            return false;
        };
        let active_files = self
            .context
            .active_patch_files
            .read()
            .unwrap_or_else(|e| e.into_inner());
        let active_idents = self
            .context
            .active_patch_identifiers
            .read()
            .unwrap_or_else(|e| e.into_inner());
        corpus.has_docs_for_patch(&active_files, &active_idents)
    }

    /// Builds the stage-scoped documentation prompt hint for `stage_name`, or `None`
    /// when no documentation source applies to this stage and patch.
    pub fn doc_prompt_hint_for_stage(&self, stage_name: &str) -> Option<String> {
        let corpus = self.context.spec_corpus.as_ref()?;
        let active_files = self
            .context
            .active_patch_files
            .read()
            .unwrap_or_else(|e| e.into_inner());
        let active_idents = self
            .context
            .active_patch_identifiers
            .read()
            .unwrap_or_else(|e| e.into_inner());
        corpus.prompt_hint_for_stage(stage_name, &active_files, &active_idents)
    }

    /// Returns a reference to the attached specification corpus, when present.
    pub fn spec_corpus(&self) -> Option<&spec_tools::IndexedSpecCorpus> {
        self.context.spec_corpus.as_deref()
    }

    /// Returns a cloned `Arc` handle to the attached specification corpus, when present.
    pub fn spec_corpus_arc(&self) -> Option<Arc<spec_tools::IndexedSpecCorpus>> {
        self.context.spec_corpus.clone()
    }

    /// Registers an extra tool. Test-only: the review toolbox is fixed, and
    /// this exists so a test can drive the tool loop with a tool of its own.
    #[cfg(test)]
    pub(crate) fn register_tool(
        &mut self,
        tool: impl framework::LlmTool<SashikoToolContext> + 'static,
    ) {
        self.registry.register(tool);
    }

    /// Sets the virtual head commit SHA for the current review session.
    pub fn set_virtual_head(&mut self, sha: String) {
        let mut vhead = self.context.virtual_head.write().unwrap();
        *vhead = Some(sha);
    }

    /// Returns the virtual head commit SHA for the current review session, if set.
    pub fn get_virtual_head(&self) -> Option<String> {
        self.context.virtual_head.read().unwrap().clone()
    }

    /// Sets the list of files modified by the patch currently under review.
    pub fn set_active_patch_files(&mut self, files: Vec<String>) {
        let mut active = self.context.active_patch_files.write().unwrap();
        *active = files;
    }

    /// Sets the set of identifiers touched by the patch diff currently under review
    /// (used for symbol-triggered sliced maintainer specification notes).
    pub fn set_active_patch_identifiers(&self, identifiers: std::collections::HashSet<String>) {
        let mut active = self
            .context
            .active_patch_identifiers
            .write()
            .unwrap_or_else(|e| e.into_inner());
        *active = identifiers;
    }

    /// Replaces occurrences of HEAD in a reference string with the virtualized head commit SHA.
    pub fn virtualize_ref(&self, r: &str) -> String {
        self.context.virtualize_ref(r)
    }

    /// Returns the absolute path to the worktree where tools are executed.
    pub fn get_worktree_path(&self) -> &Path {
        &self.context.worktree_path
    }

    /// Generates LLM-facing declarations for all registered tools.
    pub fn get_declarations_generic(&self) -> Vec<AiTool> {
        self.registry
            .declarations()
            .into_iter()
            .map(|decl| AiTool {
                name: decl["name"].as_str().unwrap_or_default().to_string(),
                description: decl["description"].as_str().unwrap_or_default().to_string(),
                parameters: decl["parameters"].clone(),
            })
            .collect()
    }

    /// Generates LLM-facing tool declarations scoped to the current patch.
    ///
    /// External documentation tools (`spec_list`, `spec_search`, `spec_read`) are
    /// omitted when no documentation source applies to the active patch. When at
    /// least one source matches the patch, declarations stay uniform across parallel
    /// `ToolScope::All` stages so provider prompt caching on `(tools, system)`
    /// prefixes is never split; per-stage access and hints remain enforced
    /// out-of-band via `StageSession::stage_allows_tool` and `call_for_stage`.
    pub fn get_declarations_for_patch(&self) -> Vec<AiTool> {
        let allow_specs = self.has_docs_for_patch();
        self.get_declarations_generic()
            .into_iter()
            .filter(|tool| allow_specs || !spec_tools::is_spec_tool_name(&tool.name))
            .collect()
    }

    /// Generates LLM-facing tool declarations scoped to `stage_name`.
    pub fn get_declarations_for_stage(&self, stage_name: &str) -> Vec<AiTool> {
        let allow_specs = self.has_docs_for_stage(stage_name);
        self.get_declarations_generic()
            .into_iter()
            .filter(|tool| allow_specs || !spec_tools::is_spec_tool_name(&tool.name))
            .collect()
    }

    /// Invokes a tool by name with the given JSON arguments (falling back to
    /// `default_stage` when configured on this `ToolBox`).
    ///
    /// It handles argument normalization, caching of final results, and dispatches
    /// the execution to the corresponding tool struct.
    pub async fn call(&self, name: &str, args: Value) -> Result<Value> {
        let stage = self.default_stage.as_deref().unwrap_or("");
        self.call_for_stage(stage, name, args).await
    }

    /// Invokes a tool by name with out-of-band Rust stage enforcement for
    /// external documentation tools (`spec_list`, `spec_search`, `spec_read`).
    pub async fn call_for_stage(&self, stage_name: &str, name: &str, args: Value) -> Result<Value> {
        let name_normalized = name.trim().to_lowercase();
        if !self.registry.contains(&name_normalized) {
            anyhow::bail!("Tool not found in registry: {}", name_normalized);
        }
        let args = utils::normalize_json_numbers(args);

        let mut normalized_args = self.registry.normalize_tool_args(&name_normalized, &args);
        // The ACP SDK enables serde_json's preserve_order feature. Tool
        // cache keys must ignore object insertion order, including defaults.
        normalized_args.sort_all_objects();

        if name_normalized == "local_exec" {
            // Serialize builds, but never cache: an earlier allowlisted command
            // may have changed the tree, so any cached result would be stale.
            let _guard = local_exec_lock().lock().await;
            return self
                .registry
                .call(&name_normalized, args, &self.context)
                .await;
        }

        if spec_tools::is_spec_tool_name(&name_normalized) {
            let effective_stage = if stage_name.is_empty() {
                self.default_stage.as_deref().unwrap_or("")
            } else {
                stage_name
            };
            if effective_stage.trim().is_empty() {
                anyhow::bail!(
                    "Tool '{}' requires an explicit stage scope.",
                    name_normalized
                );
            }
            // `spec_list` is an in-memory metadata summary whose per-group
            // `matches_active_patch` flags depend on the caller's target files
            // and identifiers; bypass the shared cache so concurrent targets
            // never observe stale match booleans.
            if name_normalized == "spec_list" {
                return spec_tools::call_spec_tool_scoped_async(
                    &name_normalized,
                    args,
                    &self.context,
                    effective_stage,
                )
                .await;
            }
            let scope_key = match &self.context.spec_corpus {
                Some(corpus) => {
                    let active_files = self
                        .context
                        .active_patch_files
                        .read()
                        .unwrap_or_else(|e| e.into_inner());
                    let active_idents = self
                        .context
                        .active_patch_identifiers
                        .read()
                        .unwrap_or_else(|e| e.into_inner());
                    let mut names: Vec<String> = corpus
                        .allowed_source_names(effective_stage, &active_files, &active_idents)
                        .into_iter()
                        .collect();
                    names.sort();
                    names.join(",")
                }
                None => String::new(),
            };
            let key = format!(
                "{}[{}]:{}",
                name_normalized,
                scope_key,
                serde_json::to_string(&normalized_args)?
            );
            {
                let cache = self.cache.read().unwrap_or_else(|e| e.into_inner());
                if let Some(val) = cache.get(&key) {
                    return Ok(val.clone());
                }
            }

            let res = spec_tools::call_spec_tool_scoped_async(
                &name_normalized,
                args,
                &self.context,
                effective_stage,
            )
            .await?;

            if reusable_result(&name_normalized, &res) {
                let mut cache = self.cache.write().unwrap_or_else(|e| e.into_inner());
                cache.insert(key, res.clone());
            }
            return Ok(res);
        }

        // `git_grep` ranks matches by proximity to `active_patch_files` before
        // truncation, so include the canonical target file set in its cache key
        // to avoid cross-target contamination on shared scan caches.
        let scope = if name_normalized == "git_grep" {
            let mut active_files = self
                .context
                .active_patch_files
                .read()
                .unwrap_or_else(|e| e.into_inner())
                .clone();
            active_files.sort();
            active_files.dedup();
            active_files
        } else {
            Vec::new()
        };
        // Stages sharing the cache can resolve HEAD to different commits.
        let key = serde_json::to_string(&(
            &name_normalized,
            self.get_virtual_head(),
            scope,
            normalized_args,
        ))?;
        {
            let cache = self.cache.read().unwrap_or_else(|e| e.into_inner());
            if let Some(val) = cache.get(&key) {
                return Ok(val.clone());
            }
        }

        let res = self
            .registry
            .call(&name_normalized, args, &self.context)
            .await?;

        if reusable_result(&name_normalized, &res) {
            let mut cache = self.cache.write().unwrap_or_else(|e| e.into_inner());
            cache.insert(key, res.clone());
        }

        Ok(res)
    }
}

#[cfg(test)]
mod tools_test;

#[cfg(test)]
mod extra_tool_tests {
    use super::*;
    use async_trait::async_trait;
    use serde_json::json;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct StubTlcTool {
        calls: Arc<AtomicUsize>,
        status: &'static str,
        fail: bool,
    }

    #[async_trait]
    impl framework::LlmTool<SashikoToolContext> for StubTlcTool {
        fn name(&self) -> &'static str {
            tla::RUN_TLC_TOOL_NAME
        }
        fn description(&self) -> &'static str {
            "stub run_tlc"
        }
        fn parameters(&self) -> Value {
            json!({"type": "object"})
        }
        fn normalize_args(&self, args: &Value) -> Value {
            let mut out = args.clone();
            if let Some(obj) = out.as_object_mut()
                && let Some(m) = obj.get("module_name").and_then(Value::as_str)
            {
                obj.insert("module_name".to_string(), Value::String(m.trim().into()));
            }
            out
        }
        async fn call(&self, _args: Value, _ctx: &SashikoToolContext) -> Result<Value> {
            self.calls.fetch_add(1, Ordering::Relaxed);
            if self.fail {
                anyhow::bail!("simulated rejection");
            }
            Ok(json!({"status": self.status}))
        }
    }

    #[tokio::test]
    async fn with_extra_tool_isolates_parent_and_shares_cache() {
        let dir = tempfile::tempdir().unwrap();
        let parent = ToolBox::new(dir.path().to_path_buf());
        let parent_names: Vec<String> = parent
            .get_declarations_for_patch()
            .into_iter()
            .map(|t| t.name)
            .collect();
        assert!(!parent_names.iter().any(|n| n == tla::RUN_TLC_TOOL_NAME));

        let calls = Arc::new(AtomicUsize::new(0));
        let child = parent.with_extra_tool(Arc::new(StubTlcTool {
            calls: Arc::clone(&calls),
            status: "ok_no_error",
            fail: false,
        }));
        assert!(
            child
                .get_declarations_for_patch()
                .iter()
                .any(|t| t.name == tla::RUN_TLC_TOOL_NAME)
        );
        assert!(
            parent
                .call(tla::RUN_TLC_TOOL_NAME, json!({"module_name": "M"}))
                .await
                .is_err()
        );
        assert!(Arc::ptr_eq(&parent.cache, &child.cache));

        // Deterministic result hits cache even with trailing whitespace normalized away.
        child
            .call(tla::RUN_TLC_TOOL_NAME, json!({"module_name": "M"}))
            .await
            .unwrap();
        child
            .call(tla::RUN_TLC_TOOL_NAME, json!({"module_name": "  M  "}))
            .await
            .unwrap();
        assert_eq!(calls.load(Ordering::Relaxed), 1);
    }

    #[tokio::test]
    async fn run_tlc_selective_caching_skips_errors_and_timeouts() {
        let dir = tempfile::tempdir().unwrap();
        for status in [
            "ok_no_error",
            "invariant_violation",
            "action_property_violation",
            "temporal_violation",
            "deadlock",
        ] {
            let calls = Arc::new(AtomicUsize::new(0));
            let tb =
                ToolBox::new(dir.path().to_path_buf()).with_extra_tool(Arc::new(StubTlcTool {
                    calls: Arc::clone(&calls),
                    status,
                    fail: false,
                }));
            tb.call(tla::RUN_TLC_TOOL_NAME, json!({"module_name": status}))
                .await
                .unwrap();
            tb.call(tla::RUN_TLC_TOOL_NAME, json!({"module_name": status}))
                .await
                .unwrap();
            assert_eq!(
                calls.load(Ordering::Relaxed),
                1,
                "expected cache hit for {status}"
            );
        }

        for status in ["timeout", "tlc_error", "pcal_error"] {
            let calls = Arc::new(AtomicUsize::new(0));
            let tb =
                ToolBox::new(dir.path().to_path_buf()).with_extra_tool(Arc::new(StubTlcTool {
                    calls: Arc::clone(&calls),
                    status,
                    fail: false,
                }));
            tb.call(tla::RUN_TLC_TOOL_NAME, json!({"module_name": status}))
                .await
                .unwrap();
            tb.call(tla::RUN_TLC_TOOL_NAME, json!({"module_name": status}))
                .await
                .unwrap();
            assert_eq!(calls.load(Ordering::Relaxed), 2, "must not cache {status}");
        }

        let err_calls = Arc::new(AtomicUsize::new(0));
        let tb = ToolBox::new(dir.path().to_path_buf()).with_extra_tool(Arc::new(StubTlcTool {
            calls: Arc::clone(&err_calls),
            status: "ok_no_error",
            fail: true,
        }));
        assert!(
            tb.call(tla::RUN_TLC_TOOL_NAME, json!({"module_name": "E"}))
                .await
                .is_err()
        );
        assert!(
            tb.call(tla::RUN_TLC_TOOL_NAME, json!({"module_name": "E"}))
                .await
                .is_err()
        );
        assert_eq!(err_calls.load(Ordering::Relaxed), 2);
    }
}
