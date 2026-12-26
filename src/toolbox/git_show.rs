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

use crate::ai::truncator::Truncator;
use crate::toolbox::SashikoToolContext;
use crate::toolbox::command::capped_output;
use crate::toolbox::framework::{CachePolicy, LlmTool};
use crate::toolbox::utils::{format_numbered_slice, validate_path};
use anyhow::{Result, anyhow};
use async_trait::async_trait;
use serde_json::{Value, json};

pub struct GitShowTool;

// Resolve the revision, not the path: git show needs the original path
// and must not peel annotated tags. Use the same object for the cache key
// and the command even when a ref moves between rev-parse and show.
async fn pinned_object(context: &SashikoToolContext, object: &str) -> Result<Option<String>> {
    let (rev, path) = object.split_at(object.find(':').unwrap_or(object.len()));
    if super::pinned_revision(rev) {
        return Ok(Some(object.to_owned()));
    }
    if rev.is_empty() {
        return Ok(None);
    }
    let mut cmd = crate::git_cmd::in_dir_async(&context.worktree_path);
    cmd.args(["rev-parse", "--verify", "--end-of-options", rev]);
    let output = capped_output(&mut cmd).await?;
    let oid = String::from_utf8_lossy(&output.stdout);
    let oid = oid.trim();
    Ok((output.is_usable() && super::pinned_revision(oid)).then(|| format!("{oid}{path}")))
}

#[async_trait]
impl LlmTool<SashikoToolContext> for GitShowTool {
    fn name(&self) -> &'static str {
        "git_show"
    }

    fn cache_policy(&self) -> CachePolicy<SashikoToolContext> {
        CachePolicy::SharedIf(|ctx, args| {
            args["object"].as_str().is_some_and(|object| {
                let rev = object.split_once(':').map_or(object, |(rev, _)| rev);
                super::pinned_revision(&ctx.virtualize_ref(rev))
            })
        })
    }

    fn description(&self) -> &'static str {
        "Show commits, trees, tags or blobs."
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "object": { "type": "string", "description": "Git object specifier (e.g. 'HEAD:README.md' or 'HEAD')." },
                "suppress_diff": { "type": "boolean", "description": "If true, suppresses commit diff output." },
                "start_line": { "type": "integer", "description": "Focus start line (blobs only, optional)." },
                "end_line": { "type": "integer", "description": "Focus end line (blobs only, optional)." },
                "paths": {
                    "type": "array",
                    "description": "Path filters (commits only, optional).",
                    "items": { "type": "string" }
                }
            },
            "required": ["object"]
        })
    }

    fn normalize_args(&self, args: &Value) -> Value {
        let mut normalized = args.clone();
        if let Some(obj) = normalized.as_object_mut() {
            if !obj.contains_key("suppress_diff") {
                obj.insert("suppress_diff".to_string(), json!(false));
            }
            if !obj.contains_key("start_line") {
                obj.insert("start_line".to_string(), Value::Null);
            }
            if !obj.contains_key("end_line") {
                obj.insert("end_line".to_string(), Value::Null);
            }
            if !obj.contains_key("paths") {
                obj.insert("paths".to_string(), Value::Null);
            }
        }
        normalized
    }

    async fn call(&self, args: Value, context: &SashikoToolContext) -> Result<Value> {
        let object_raw = args["object"]
            .as_str()
            .ok_or_else(|| anyhow!("Missing object"))?;
        let object_virt = context.virtualize_ref(object_raw);
        let object = object_virt.as_str();
        let suppress_diff = args["suppress_diff"].as_bool().unwrap_or(false);
        let start_line = args["start_line"].as_u64().map(|v| v as usize);
        let end_line = args["end_line"].as_u64().map(|v| v as usize);

        if object.starts_with('-') {
            return Err(anyhow!("Invalid object name: {}", object));
        }

        if let Some((rev_part, path_part)) = object.split_once(':')
            && !rev_part.is_empty()
            && !rev_part.ends_with('{')
            && !path_part.is_empty()
        {
            if path_part.starts_with('-') {
                return Err(anyhow!("Invalid path parameter: {}", path_part));
            }
            validate_path(path_part, &context.worktree_path)?;
        }

        let mut path_args = Vec::new();
        if let Some(paths_val) = args["paths"].as_array() {
            for p in paths_val {
                if let Some(p_str) = p.as_str() {
                    if p_str.starts_with('-') {
                        return Err(anyhow!("Invalid path parameter: {}", p_str));
                    }
                    validate_path(p_str, &context.worktree_path)?;
                    path_args.push(p_str);
                }
            }
        }

        let pinned = pinned_object(context, object).await?;
        let raw_key = pinned
            .as_ref()
            .map(|oid| format!("git_show_raw:{oid}:{suppress_diff}:{path_args:?}"));

        let content = {
            let cached_raw = raw_key.as_ref().and_then(|key| {
                context
                    .cache
                    .read()
                    .unwrap_or_else(|e| e.into_inner())
                    .get(key)
                    .cloned()
            });

            if let Some(Value::String(raw_str)) = cached_raw {
                raw_str
            } else {
                let mut cmd = crate::git_cmd::in_dir_async(&context.worktree_path);
                cmd.arg("show");

                if suppress_diff {
                    cmd.arg("--no-patch");
                }

                cmd.arg(pinned.as_deref().unwrap_or(object));

                if !path_args.is_empty() {
                    cmd.arg("--");
                    cmd.args(&path_args);
                }

                let output = capped_output(&mut cmd).await?;

                if !output.is_usable() {
                    return Err(anyhow!(
                        "git show failed: {}",
                        String::from_utf8_lossy(&output.stderr).trim()
                    ));
                }

                let raw_str = String::from_utf8_lossy(&output.stdout).to_string();
                if let Some(raw_key) = raw_key {
                    let mut cache = context.cache.write().unwrap_or_else(|e| e.into_inner());
                    cache.insert(raw_key, Value::String(raw_str.clone()));
                }
                raw_str
            }
        };

        let is_file = object.contains(':') && !object.starts_with(':');
        if is_file || start_line.is_some() || end_line.is_some() {
            // Default page limit of 100 lines when start_line is specified without end_line.
            let resolved_end_line = match (start_line, end_line) {
                (Some(s), None) => Some(s.saturating_add(100)),
                (_, e) => e,
            };
            let max_tokens = if is_file { 20_000 } else { 10_000 };
            let formatted = format_numbered_slice(
                object,
                "git_show",
                &content,
                start_line,
                resolved_end_line,
                max_tokens,
            )?;
            return Ok(Value::String(formatted));
        }

        let res = Truncator::truncate_diff(&content, 10_000, "Commit");
        let mut out = res.content;
        if res.truncated {
            out.push_str(
                "\n[Truncated due to token budget. Specify paths or a start_line range to inspect further.]",
            );
        }
        Ok(Value::String(out))
    }
}
