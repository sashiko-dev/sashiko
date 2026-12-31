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

//! Sandboxed TLA+ (TLC) and PlusCal model checker tool (`run_tlc`).
//!
//! Intended to be attached strictly to the opt-in Linux `tla` expert stage via
//! `ToolBox::with_extra_tool` so sibling analysis stages keep byte-identical
//! tool declarations and cannot invoke TLC.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use async_trait::async_trait;
use regex::Regex;
use serde_json::{Value, json};
use tokio::io::AsyncReadExt;
use tokio::sync::Semaphore;

use crate::settings::TlaSettings;
use crate::toolbox::SashikoToolContext;
use crate::toolbox::command::{TimedOut, capped_output_with_timeout_and_limit};
use crate::toolbox::framework::LlmTool;

/// Registered tool name exposed to the LLM in the `tla` stage.
pub const RUN_TLC_TOOL_NAME: &str = "run_tlc";

/// Maximum accepted `tla_source` size in bytes (128 KiB).
const MAX_TLA_SOURCE_BYTES: usize = 128 * 1024;

/// Maximum accepted `cfg_source` size in bytes (16 KiB).
const MAX_CFG_SOURCE_BYTES: usize = 16 * 1024;

/// Maximum raw subprocess stdout captured before killing the process group.
const MAX_RAW_SUBPROCESS_STDOUT: usize = 1024 * 1024;

/// Maximum combined output returned to the LLM (head + tail).
const MAX_RETURNED_OUTPUT_BYTES: usize = 10_000;

/// Maximum wall-clock seconds granted to `pcal.trans` translation.
const MAX_PCAL_TIMEOUT_SECS: u64 = 15;

/// Standard TLA+ modules permitted in `EXTENDS` clauses.
const ALLOWED_EXTENDS: &[&str] = &[
    "Bags",
    "FiniteSets",
    "Integers",
    "Naturals",
    "Peano",
    "ProtoReals",
    "Reals",
    "Sequences",
    "TLC",
];

/// External, stateful, or non-deterministic modules/operators forbidden
/// anywhere in raw `.tla` or `.cfg` input (including PlusCal blocks and
/// comments), covering both `CommunityModules` and stock `tla2tools.jar`
/// trace/serialization/JVM-property helpers.
const FORBIDDEN_OPS: &[&str] = &[
    "BagsExt",
    "Bitwise",
    "CSV",
    "CommunityModules",
    "Deserialize",
    "DyadicRationals",
    "FileToString",
    "FiniteSetsExt",
    "Folds",
    "Functions",
    "IOEnv",
    "IOEnvExec",
    "IOEnvPut",
    "IOExec",
    "IOExecTemplate",
    "IOUtils",
    "JavaTime",
    "Json",
    "JsonDeserialize",
    "JsonSerialize",
    "Print",
    "PrintT",
    "RandomElement",
    "RandomSetOfSubsets",
    "RandomSubset",
    "Randomization",
    "RealTime",
    "SVG",
    "SequencesExt",
    "Serialize",
    "Statistics",
    "TLCBuiltInOverrides",
    "TLCExt",
    "TLCGet",
    "TLCGetOrDefault",
    "TLCGetSet",
    "TLCSet",
    "Toolbox",
    "VectorClocks",
    "_CBORTrace",
    "_DotTrace",
    "_JsonTrace",
    "_JsonTraceFile",
    "_Possible",
    "_TLAPlusCounterExample",
    "_TLCActionTrace",
    "_TLCTESpec",
    "_TLCTrace",
    "_TLCTraceDeserialize",
    "_TLCTraceFile",
    "_TLCTracePlain",
    "_TLCTraceSerialize",
    "ndJsonDeserialize",
    "ndJsonSerialize",
    "ndSerialize",
];

/// Safe TLC `.cfg` directives allowed to open a configuration file.
const ALLOWED_CFG_DIRECTIVES: &[&str] = &[
    "ACTION_CONSTRAINT",
    "ACTION_CONSTRAINTS",
    "ALIAS",
    "CHECK_DEADLOCK",
    "CONSTANT",
    "CONSTANTS",
    "CONSTRAINT",
    "CONSTRAINTS",
    "INIT",
    "INVARIANT",
    "INVARIANTS",
    "NEXT",
    "PROPERTIES",
    "PROPERTY",
    "SPECIFICATION",
    "SYMMETRY",
    "VIEW",
];

/// Directives disallowed anywhere (outside strings/comments) in `.cfg` files.
const FORBIDDEN_CFG_DIRECTIVES: &[&str] = &[
    "EXTENDS",
    "IMPORT",
    "INCLUDE",
    "INSTANCE",
    "MODULE",
    "POSTCONDITION",
    "POSTCONDITIONS",
    "PRECONDITION",
    "_PERIODIC",
    "_POSSIBLE",
    "_RL_REWARD",
];

/// Runtime handle carrying validated TLA+ settings and a shared concurrency
/// semaphore reused across stages within a process.
#[derive(Clone, Debug)]
pub struct TlaRunnerConfig {
    pub settings: TlaSettings,
    pub semaphore: Arc<Semaphore>,
}

impl TlaRunnerConfig {
    /// Creates a new `TlaRunnerConfig` sharing `semaphore` across `RunTlcTool`
    /// instances built for individual `tla` stages.
    pub fn new(settings: TlaSettings, semaphore: Arc<Semaphore>) -> Self {
        Self {
            settings,
            semaphore,
        }
    }

    /// Constructs a fresh `RunTlcTool` with its own per-stage call counter.
    pub fn build_tool(&self) -> RunTlcTool {
        RunTlcTool::new(self.settings.clone(), Arc::clone(&self.semaphore))
    }
}

/// Returns whether a `run_tlc` JSON payload represents a deterministic model
/// checking result safe to store in the shared `ToolBox` cache.
pub fn is_cacheable_result(value: &Value) -> bool {
    matches!(
        value.get("status").and_then(Value::as_str),
        Some(
            "ok_no_error"
                | "invariant_violation"
                | "action_property_violation"
                | "temporal_violation"
                | "deadlock"
        )
    )
}

/// Active TLC scratch directories, so signal/panic shutdown paths can remove
/// them after killing live JVM process groups instead of leaking `/tmp` dirs.
static LIVE_TEMPDIRS: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());

fn register_live_tempdir(path: &Path) {
    LIVE_TEMPDIRS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .push(path.to_path_buf());
}

fn unregister_live_tempdir(path: &Path) {
    LIVE_TEMPDIRS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .retain(|p| p != path);
}

fn remove_dir_with_retry(path: &Path) -> bool {
    for attempt in 0..25 {
        match std::fs::remove_dir_all(path) {
            Ok(()) => return true,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return true,
            Err(_) if attempt + 1 < 25 => {
                // A freshly SIGKILLed JVM thread may briefly retain directory
                // entries before the kernel finishes tearing it down.
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(err) => {
                tracing::debug!(
                    path = %path.display(),
                    error = %err,
                    "failed to remove TLC temporary directory"
                );
                return false;
            }
        }
    }
    false
}

fn cleanup_dirs_with(live: &Mutex<Vec<PathBuf>>, mut remove_fn: impl FnMut(&Path) -> bool) {
    // Clone rather than draining upfront so that if a second signal aborts an
    // in-flight spawn_blocking() cleanup, remaining paths stay registered for
    // the synchronous fallback cleanup before process exit.
    let dirs = live.lock().unwrap_or_else(|e| e.into_inner()).clone();
    for dir in dirs {
        if remove_fn(&dir) {
            live.lock()
                .unwrap_or_else(|e| e.into_inner())
                .retain(|p| p != &dir);
        }
    }
}

/// Removes all active TLC temporary directories after live process groups have
/// been killed (for signal/shutdown handlers that exit without unwinding).
pub fn cleanup_live_tempdirs() {
    cleanup_dirs_with(&LIVE_TEMPDIRS, remove_dir_with_retry);
}

/// Temporary directory created and removed on blocking threads, with retry on
/// removal so dying JVM threads cannot leave orphaned `/tmp/sashiko_tlc_*`
/// directories behind when `run_tlc` is cancelled or times out.
struct AsyncTempDirGuard(Option<PathBuf>);

impl AsyncTempDirGuard {
    async fn create() -> Result<Self> {
        // Return Self directly from spawn_blocking so dropping the JoinHandle
        // on cancellation still runs AsyncTempDirGuard::drop instead of
        // leaking an empty tempdir and LIVE_TEMPDIRS entry.
        tokio::task::spawn_blocking(|| {
            let path = tempfile::Builder::new()
                .prefix("sashiko_tlc_")
                .tempdir()
                .map(tempfile::TempDir::keep)?;
            register_live_tempdir(&path);
            Ok::<Self, std::io::Error>(Self(Some(path)))
        })
        .await
        .context("TLC tempdir creation task panicked")?
        .context("failed to create temporary directory for TLC")
    }

    fn path(&self) -> &Path {
        self.0.as_deref().unwrap_or_else(|| Path::new(""))
    }

    async fn cleanup(mut self) {
        if let Some(path) = self.0.take() {
            let _ = tokio::task::spawn_blocking(move || {
                remove_dir_with_retry(&path);
                unregister_live_tempdir(&path);
            })
            .await;
        }
    }
}

impl Drop for AsyncTempDirGuard {
    fn drop(&mut self) {
        if let Some(path) = self.0.take() {
            if let Ok(handle) = tokio::runtime::Handle::try_current() {
                // Keep registered until removal completes so exit-time
                // cleanup_live_tempdirs() still removes it if the runtime exits
                // before the blocking task finishes.
                handle.spawn_blocking(move || {
                    remove_dir_with_retry(&path);
                    unregister_live_tempdir(&path);
                });
            } else {
                remove_dir_with_retry(&path);
                unregister_live_tempdir(&path);
            }
        }
    }
}

/// Stage-scoped LLM tool running stock `tla2tools.jar` (PlusCal + TLC).
#[derive(Debug)]
pub struct RunTlcTool {
    jar_path: Option<PathBuf>,
    java_binary: String,
    max_heap_mb: u32,
    workers: u32,
    max_depth: u32,
    timeout: Duration,
    max_calls_per_stage: usize,
    semaphore: Arc<Semaphore>,
    calls: AtomicUsize,
}

impl RunTlcTool {
    /// Builds a `RunTlcTool` from `settings` and a caller-owned concurrency
    /// semaphore, clamping numeric knobs to validated bounds defensively.
    pub fn new(settings: TlaSettings, semaphore: Arc<Semaphore>) -> Self {
        Self {
            jar_path: settings.jar_path,
            java_binary: settings.java_binary,
            max_heap_mb: settings.max_heap_mb.clamp(64, 4096),
            workers: settings.workers.clamp(1, 8),
            max_depth: settings.max_depth.clamp(1, 100),
            timeout: Duration::from_secs(settings.timeout_secs.clamp(1, 120)),
            max_calls_per_stage: settings.max_calls_per_stage.clamp(1, 20),
            semaphore,
            calls: AtomicUsize::new(0),
        }
    }

    fn effective_depth(&self, requested: Option<u64>) -> u32 {
        match requested {
            Some(d) => u32::try_from(d)
                .unwrap_or(u32::MAX)
                .clamp(1, self.max_depth),
            None => self.max_depth,
        }
    }

    fn reserve_attempt(&self) -> Result<usize> {
        self.calls
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |current| {
                (current < self.max_calls_per_stage).then_some(current + 1)
            })
            .map(|prev| prev + 1)
            .map_err(|_| {
                anyhow!(
                    "run_tlc attempt limit ({} calls per stage) reached; finalize your analysis with the results already gathered",
                    self.max_calls_per_stage
                )
            })
    }

    fn base_java_command(
        &self,
        work_dir: &Path,
        tmp_dir: &Path,
        jar_path: &Path,
    ) -> tokio::process::Command {
        let mut cmd = tokio::process::Command::new(&self.java_binary);
        cmd.current_dir(work_dir);
        cmd.env_clear();
        if !Path::new(&self.java_binary).is_absolute()
            && let Some(path) = std::env::var_os("PATH")
        {
            cmd.env("PATH", path);
        }
        cmd.env("LANG", "C.UTF-8");

        let init_heap = self.max_heap_mb.min(64);
        cmd.arg(format!("-Djava.io.tmpdir={}", tmp_dir.display()))
            .arg(format!("-Xms{init_heap}m"))
            .arg(format!("-Xmx{}m", self.max_heap_mb))
            .arg("-XX:+UseParallelGC")
            .arg(format!("-XX:ActiveProcessorCount={}", self.workers))
            .arg("-cp")
            .arg(jar_path);
        cmd
    }
}

fn module_name_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"^[A-Za-z][A-Za-z0-9_]{0,63}$").expect("static module_name regex is valid")
    })
}

fn forbidden_ops_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        let pattern = format!(r"\b({})\b", FORBIDDEN_OPS.join("|"));
        Regex::new(&pattern).expect("static forbidden_ops regex is valid")
    })
}

fn forbidden_bang_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"\b(TLCExt|IOUtils|JavaTime|_TLCTrace|_JsonTrace|_CBORTrace|_DotTrace|_Possible|Json|Randomization|SequencesExt|FiniteSetsExt|BagsExt|Toolbox|RealTime)[A-Za-z0-9_]*\s*!",
        )
        .expect("static forbidden_bang regex is valid")
    })
}

fn any_module_header_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"-{4,}\s*MODULE\b").expect("static module header regex is valid"))
}

/// Normalizes CRLF and bare CR line endings to LF so Java SANY/TLC and our
/// static scanner observe identical line boundaries.
fn normalize_line_endings(src: &str) -> String {
    if !src.contains('\r') {
        return src.to_string();
    }
    src.replace("\r\n", "\n").replace('\r', "\n")
}

fn instance_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\bINSTANCE\b").expect("static INSTANCE regex is valid"))
}

fn pluscal_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"--(?:fair\s+)?algorithm\b").expect("static PlusCal regex"))
}

fn states_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"(\d+)\s+states generated,\s+(\d+)\s+distinct states found,\s+(\d+)\s+states left on queue",
        )
        .expect("static TLC states regex is valid")
    })
}

fn depth_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"depth of the complete state graph search is (\d+)")
            .expect("static TLC depth regex is valid")
    })
}

fn is_ident_char(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

fn is_ident_start(b: u8) -> bool {
    b.is_ascii_alphabetic() || b == b'_'
}

/// Strips `\* ...` line comments and nested `(* ... *)` block comments while
/// preserving double-quoted string literals and newline positions. Also
/// returns any top-level `(* ... *)` block that appears to contain a PlusCal
/// algorithm so `EXTENDS` and `INSTANCE` can be checked inside it.
fn strip_tla_comments(src: &str) -> Result<(String, Vec<String>), String> {
    let bytes = src.as_bytes();
    let mut out = String::with_capacity(src.len());
    let mut pluscal_blocks = Vec::new();
    let mut i = 0usize;
    let mut depth = 0usize;
    let mut in_string = false;
    let mut block_start = 0usize;

    while i < bytes.len() {
        let b = bytes[i];
        if in_string {
            if b == b'\n' {
                return Err("unterminated string literal".to_string());
            }
            let ch = src[i..].chars().next().ok_or("unexpected end of string")?;
            out.push(ch);
            if b == b'\\' {
                if i + 1 >= bytes.len() || bytes[i + 1] == b'\n' {
                    return Err("unterminated string literal".to_string());
                }
                let next_ch = src[i + 1..]
                    .chars()
                    .next()
                    .ok_or("unexpected end of escape")?;
                out.push(next_ch);
                i += 1 + next_ch.len_utf8();
                continue;
            }
            if b == b'"' {
                in_string = false;
            }
            i += ch.len_utf8();
            continue;
        }

        if depth == 0 && b == b'"' {
            in_string = true;
            out.push('"');
            i += 1;
            continue;
        }

        if depth == 0 && b == b'\\' && i + 1 < bytes.len() && bytes[i + 1] == b'*' {
            i += 2;
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
            out.push(' ');
            continue;
        }

        if b == b'(' && i + 1 < bytes.len() && bytes[i + 1] == b'*' {
            if depth == 0 {
                block_start = i + 2;
                out.push(' ');
            }
            depth += 1;
            i += 2;
            continue;
        }

        if depth > 0 && b == b'*' && i + 1 < bytes.len() && bytes[i + 1] == b')' {
            depth -= 1;
            if depth == 0 {
                let inner = &src[block_start..i];
                if pluscal_regex().is_match(inner) {
                    pluscal_blocks.push(inner.to_string());
                }
                out.push(' ');
            }
            i += 2;
            continue;
        }

        let ch = src[i..].chars().next().ok_or("unexpected end of input")?;
        if depth == 0 {
            out.push(ch);
        } else if ch == '\n' {
            out.push('\n');
        }
        i += ch.len_utf8();
    }

    if in_string {
        return Err("unterminated string literal".to_string());
    }
    if depth > 0 {
        return Err("unterminated `(*` block comment".to_string());
    }
    Ok((out, pluscal_blocks))
}

/// Strips `\* ...` line comments on LF-normalized text while skipping
/// double-quoted string literals so `"a \* b"` does not hide trailing tokens.
fn strip_line_comments_only(src: &str) -> Result<String, String> {
    let bytes = src.as_bytes();
    let mut out = String::with_capacity(src.len());
    let mut i = 0usize;
    let mut in_string = false;

    while i < bytes.len() {
        let b = bytes[i];
        if in_string {
            if b == b'\n' {
                return Err("unterminated string literal in PlusCal block".to_string());
            }
            let ch = src[i..].chars().next().ok_or("unexpected end of string")?;
            out.push(ch);
            if b == b'\\' {
                if i + 1 >= bytes.len() || bytes[i + 1] == b'\n' {
                    return Err("unterminated string literal in PlusCal block".to_string());
                }
                let next_ch = src[i + 1..]
                    .chars()
                    .next()
                    .ok_or("unexpected end of escape")?;
                out.push(next_ch);
                i += 1 + next_ch.len_utf8();
                continue;
            }
            if b == b'"' {
                in_string = false;
            }
            i += ch.len_utf8();
            continue;
        }
        if b == b'"' {
            in_string = true;
            out.push('"');
            i += 1;
            continue;
        }
        if b == b'\\' && i + 1 < bytes.len() && bytes[i + 1] == b'*' {
            i += 2;
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
            out.push(' ');
            continue;
        }
        let ch = src[i..].chars().next().ok_or("unexpected end of input")?;
        out.push(ch);
        i += ch.len_utf8();
    }

    if in_string {
        return Err("unterminated string literal in PlusCal block".to_string());
    }
    Ok(out)
}

/// Counts `---- MODULE` headers in comment-stripped text outside string
/// literals, without requiring a start-of-line anchor (so submodule headers
/// placed after a same-line `(* ... *)` block comment are still caught).
fn count_module_headers_outside_strings(stripped: &str) -> usize {
    let bytes = stripped.as_bytes();
    let mut scrubbed = String::with_capacity(stripped.len());
    let mut i = 0usize;
    let mut in_string = false;
    while i < bytes.len() {
        let b = bytes[i];
        if in_string {
            if b == b'\\' && i + 1 < bytes.len() {
                let next_ch = stripped[i + 1..].chars().next().unwrap_or(' ');
                scrubbed.push(' ');
                i += 1 + next_ch.len_utf8();
                continue;
            }
            if b == b'"' {
                in_string = false;
            }
            let ch = stripped[i..].chars().next().unwrap_or(' ');
            scrubbed.push(' ');
            i += ch.len_utf8();
            continue;
        }
        if b == b'"' {
            in_string = true;
            scrubbed.push(' ');
            i += 1;
            continue;
        }
        let ch = stripped[i..].chars().next().unwrap_or(' ');
        scrubbed.push(ch);
        i += ch.len_utf8();
    }
    any_module_header_regex().find_iter(&scrubbed).count()
}

fn check_forbidden_tokens(raw: &str, label: &str, errors: &mut Vec<String>) {
    let mut seen = Vec::new();
    for m in forbidden_ops_regex().find_iter(raw) {
        let tok = m.as_str();
        if !seen.contains(&tok) {
            seen.push(tok);
            errors.push(format!(
                "{label} references forbidden module or operator '{tok}'"
            ));
        }
    }
    for m in forbidden_bang_regex().find_iter(raw) {
        let tok = m.as_str();
        errors.push(format!("{label} references forbidden qualifier '{tok}'"));
    }
}

fn check_extends_clauses(text: &str, errors: &mut Vec<String>) {
    let bytes = text.as_bytes();
    let kw = b"EXTENDS";
    let mut i = 0usize;
    let mut in_string = false;

    while i < bytes.len() {
        let b = bytes[i];
        if in_string {
            if b == b'\n' {
                errors.push("unterminated string literal in EXTENDS scan".to_string());
                return;
            }
            if b == b'\\' {
                if i + 1 >= bytes.len() || bytes[i + 1] == b'\n' {
                    errors.push("unterminated string literal in EXTENDS scan".to_string());
                    return;
                }
                i += 2;
                continue;
            }
            if b == b'"' {
                in_string = false;
            }
            i += 1;
            continue;
        }
        if b == b'"' {
            in_string = true;
            i += 1;
            continue;
        }
        let prev_ok = i == 0 || !is_ident_char(bytes[i - 1]);
        let next_ok = i + kw.len() <= bytes.len()
            && &bytes[i..i + kw.len()] == kw
            && (i + kw.len() == bytes.len() || !is_ident_char(bytes[i + kw.len()]));
        if !(prev_ok && next_ok) {
            i += 1;
            continue;
        }

        i += kw.len();
        let mut parsed_any = false;
        loop {
            while i < bytes.len() && bytes[i].is_ascii_whitespace() {
                i += 1;
            }
            if i >= bytes.len() || !is_ident_start(bytes[i]) {
                if !parsed_any {
                    errors.push("EXTENDS clause must name at least one allowed module".to_string());
                } else {
                    errors.push("EXTENDS clause has a trailing comma".to_string());
                }
                break;
            }
            let start = i;
            while i < bytes.len() && is_ident_char(bytes[i]) {
                i += 1;
            }
            let module = &text[start..i];
            parsed_any = true;
            if !ALLOWED_EXTENDS.contains(&module) {
                errors.push(format!(
                    "disallowed EXTENDS module '{module}' (allowed: {})",
                    ALLOWED_EXTENDS.join(", ")
                ));
            }
            while i < bytes.len() && bytes[i].is_ascii_whitespace() {
                i += 1;
            }
            if i < bytes.len() && bytes[i] == b',' {
                i += 1;
            } else {
                break;
            }
        }
    }
    if in_string {
        errors.push("unterminated string literal in EXTENDS scan".to_string());
    }
}

fn validate_tla_structure(module_name: &str, tla_source: &str, errors: &mut Vec<String>) -> bool {
    // SANY ignores everything before `---- MODULE <name> ----` without lexing
    // quotes or comments; disallow any non-whitespace preamble so an unmatched
    // `"` or `(*` cannot desync our scanner from SANY.
    let leading_trimmed = tla_source.trim_start_matches([' ', '\t', '\r', '\n']);
    let first_line = leading_trimmed.lines().next().unwrap_or("");
    let header_pattern = format!(
        r"^-{{4,}}\s*MODULE\s+{}\s*-{{4,}}\s*$",
        regex::escape(module_name)
    );
    let starts_with_header = Regex::new(&header_pattern).is_ok_and(|re| re.is_match(first_line));
    if !starts_with_header {
        errors.push(format!(
            "tla_source must begin (ignoring ASCII whitespace) with '---- MODULE {module_name} ----' and contain no preamble"
        ));
    }
    let ends_with_footer = tla_source
        .trim_end()
        .lines()
        .next_back()
        .map(str::trim)
        .is_some_and(|line| line.len() >= 4 && line.bytes().all(|b| b == b'='));
    if !ends_with_footer {
        errors.push("tla_source must end with a '====' module terminator line".to_string());
    }
    starts_with_header
}

fn validate_tla_source(module_name: &str, tla_source: &str) -> Result<(), Vec<String>> {
    let mut errors = Vec::new();
    if tla_source.len() > MAX_TLA_SOURCE_BYTES {
        errors.push(format!(
            "tla_source exceeds maximum size of {MAX_TLA_SOURCE_BYTES} bytes (got {})",
            tla_source.len()
        ));
    }
    if tla_source.contains('\0') {
        errors.push("tla_source must not contain NUL bytes".to_string());
    }
    if !errors.is_empty() {
        return Err(errors);
    }

    let starts_with_header = validate_tla_structure(module_name, tla_source, &mut errors);
    check_forbidden_tokens(tla_source, "tla_source", &mut errors);

    match strip_tla_comments(tla_source) {
        Ok((stripped, pluscal_blocks)) => {
            if starts_with_header && count_module_headers_outside_strings(&stripped) != 1 {
                errors.push("tla_source must contain exactly one MODULE header line".to_string());
            }
            check_extends_clauses(&stripped, &mut errors);
            if instance_regex().is_match(&stripped) {
                errors.push(
                    "INSTANCE (including LOCAL INSTANCE) is disallowed; keep the spec self-contained"
                        .to_string(),
                );
            }
            for block in pluscal_blocks {
                match strip_line_comments_only(&block) {
                    Ok(block_no_line) => {
                        if count_module_headers_outside_strings(&block_no_line) > 0 {
                            errors.push(
                                "MODULE header inside a PlusCal block is disallowed".to_string(),
                            );
                        }
                        check_extends_clauses(&block_no_line, &mut errors);
                        if instance_regex().is_match(&block_no_line) {
                            errors.push(
                                "INSTANCE (including LOCAL INSTANCE) inside a PlusCal block is disallowed"
                                    .to_string(),
                            );
                        }
                    }
                    Err(err) => errors.push(err),
                }
            }
        }
        Err(err) => errors.push(format!("tla_source comment syntax error: {err}")),
    }

    if errors.is_empty() {
        Ok(())
    } else {
        Err(errors)
    }
}

#[derive(Debug, PartialEq, Eq)]
enum CfgToken<'a> {
    Ident(&'a str),
    Override,
    LBracket,
    StringLit,
    Other,
}

fn tokenize_cfg(stripped: &str) -> Result<Vec<CfgToken<'_>>, String> {
    let bytes = stripped.as_bytes();
    let mut tokens = Vec::new();
    let mut i = 0usize;
    while i < bytes.len() {
        let ch = stripped[i..].chars().next().ok_or("unexpected EOF")?;
        if ch.is_whitespace() {
            i += ch.len_utf8();
            continue;
        }
        let b = bytes[i];
        if b == b'"' {
            i += 1;
            let mut closed = false;
            while i < bytes.len() {
                if bytes[i] == b'\n' {
                    return Err("unterminated string literal".to_string());
                }
                if bytes[i] == b'\\' {
                    if i + 1 >= bytes.len() || bytes[i + 1] == b'\n' {
                        return Err("unterminated string literal".to_string());
                    }
                    let next_ch = stripped[i + 1..]
                        .chars()
                        .next()
                        .ok_or("unexpected end of escape")?;
                    i += 1 + next_ch.len_utf8();
                    continue;
                }
                if bytes[i] == b'"' {
                    i += 1;
                    closed = true;
                    break;
                }
                let ch = stripped[i..].chars().next().ok_or("unexpected EOF")?;
                i += ch.len_utf8();
            }
            if !closed {
                return Err("unterminated string literal".to_string());
            }
            tokens.push(CfgToken::StringLit);
            continue;
        }
        if b == b'<' && i + 1 < bytes.len() && bytes[i + 1] == b'-' {
            tokens.push(CfgToken::Override);
            i += 2;
            continue;
        }
        if b == b'[' {
            tokens.push(CfgToken::LBracket);
            i += 1;
            continue;
        }
        if is_ident_start(b) {
            let start = i;
            while i < bytes.len() && is_ident_char(bytes[i]) {
                i += 1;
            }
            tokens.push(CfgToken::Ident(&stripped[start..i]));
            continue;
        }
        tokens.push(CfgToken::Other);
        i += ch.len_utf8();
    }
    Ok(tokens)
}

fn validate_cfg_source(cfg_source: &str) -> Result<(), Vec<String>> {
    let mut errors = Vec::new();
    if cfg_source.len() > MAX_CFG_SOURCE_BYTES {
        errors.push(format!(
            "cfg_source exceeds maximum size of {MAX_CFG_SOURCE_BYTES} bytes (got {})",
            cfg_source.len()
        ));
    }
    if cfg_source.contains('\0') {
        errors.push("cfg_source must not contain NUL bytes".to_string());
    }
    if let Some(ctrl) = cfg_source
        .bytes()
        .find(|&b| b != 0 && b.is_ascii_control() && !matches!(b, b'\t' | b'\n' | b'\r'))
    {
        errors.push(format!(
            "cfg_source must not contain ASCII control character 0x{ctrl:02x}"
        ));
    }
    if !errors.is_empty() {
        return Err(errors);
    }

    check_forbidden_tokens(cfg_source, "cfg_source", &mut errors);

    let stripped = match strip_tla_comments(cfg_source) {
        Ok((s, _)) => s,
        Err(err) => {
            errors.push(format!("cfg_source syntax error: {err}"));
            return Err(errors);
        }
    };

    let tokens = match tokenize_cfg(&stripped) {
        Ok(t) => t,
        Err(err) => {
            errors.push(format!("cfg_source syntax error: {err}"));
            return Err(errors);
        }
    };

    match tokens.first() {
        None => {
            errors.push(
                "cfg_source must contain at least one TLC directive (such as SPECIFICATION or INIT)"
                    .to_string(),
            );
            return Err(errors);
        }
        Some(CfgToken::Ident(first)) if ALLOWED_CFG_DIRECTIVES.contains(first) => {}
        Some(CfgToken::Ident(first)) => {
            errors.push(format!(
                "cfg_source must begin with an allowed directive (got '{first}')"
            ));
        }
        Some(_) => {
            errors.push("cfg_source must begin with an allowed directive".to_string());
        }
    }

    for (idx, tok) in tokens.iter().enumerate() {
        match tok {
            CfgToken::Ident(word) => {
                if FORBIDDEN_CFG_DIRECTIVES.contains(word) {
                    errors.push(format!("cfg_source uses disallowed directive '{word}'"));
                } else if word.starts_with('_')
                    && word
                        .bytes()
                        .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_')
                {
                    errors.push(format!(
                        "cfg_source uses disallowed leading-underscore keyword '{word}'"
                    ));
                }
            }
            CfgToken::Override if matches!(tokens.get(idx + 1), Some(CfgToken::LBracket)) => {
                errors.push(
                    "cfg_source uses disallowed module-scoped override syntax '<- [Mod]'"
                        .to_string(),
                );
            }
            _ => {}
        }
    }

    if errors.is_empty() {
        Ok(())
    } else {
        Err(errors)
    }
}

fn validate_inputs(module_name: &str, tla_source: &str, cfg_source: &str) -> Result<(), String> {
    let mut errors = Vec::new();
    if module_name.contains('\0') || !module_name_regex().is_match(module_name) {
        errors.push(
            "module_name must match ^[A-Za-z][A-Za-z0-9_]{0,63}$ and contain no NUL bytes"
                .to_string(),
        );
    }
    if errors.is_empty()
        && let Err(tla_errs) = validate_tla_source(module_name, tla_source)
    {
        errors.extend(tla_errs);
    }
    if let Err(cfg_errs) = validate_cfg_source(cfg_source) {
        errors.extend(cfg_errs);
    }
    if errors.is_empty() {
        Ok(())
    } else {
        Err(format!("run_tlc input rejected: {}", errors.join("; ")))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ParsedStates {
    generated: u64,
    distinct: u64,
    left: u64,
}

fn parse_tlc_states(output: &str) -> Option<ParsedStates> {
    let caps = states_regex().captures_iter(output).last()?;
    Some(ParsedStates {
        generated: caps.get(1)?.as_str().parse().ok()?,
        distinct: caps.get(2)?.as_str().parse().ok()?,
        left: caps.get(3)?.as_str().parse().ok()?,
    })
}

fn parse_depth_reached(output: &str) -> Option<u64> {
    depth_regex()
        .captures(output)
        .and_then(|c| c.get(1))
        .and_then(|m| m.as_str().parse().ok())
}

/// Matches TLC's temporal-property violation banners (`TLC_TEMPORAL_PROPERTY_VIOLATED`,
/// code 2116, and `TLC_PROPERTY_VIOLATED_INITIAL`, code 2108). Both exit with status 13
/// (`VIOLATION_LIVENESS`), which also covers `TLC_ACTION_PROPERTY_EVALUATION_FAILED`
/// (code 2113), so matching by exit code alone would misclassify evaluation errors.
fn is_temporal_violation_line(line: &str) -> bool {
    if line == "Error: Temporal properties were violated." {
        return true;
    }
    if let Some(rest) = line.strip_prefix("Error: Temporal property ") {
        return rest
            .strip_suffix(" was violated.")
            .is_some_and(|name| !name.trim().is_empty());
    }
    if let Some(rest) = line.strip_prefix("Error: Temporal properties ") {
        return rest
            .strip_suffix(" were violated.")
            .is_some_and(|names| !names.trim().is_empty());
    }
    if let Some(rest) = line.strip_prefix("Error: Property ") {
        return rest
            .strip_suffix(" is violated by the initial state:")
            .is_some_and(|name| !name.trim().is_empty());
    }
    false
}

fn classify_tlc_status(
    timed_out: bool,
    stdout_capped: bool,
    exit_code: Option<i32>,
    output: &str,
    states: Option<&ParsedStates>,
) -> &'static str {
    if timed_out {
        return "timeout";
    }
    if stdout_capped {
        return "tlc_error";
    }
    let completed_ok = output.lines().any(|line| {
        line.trim_end_matches('\r') == "Model checking completed. No error has been found."
    });
    if exit_code == Some(0) && completed_ok && states.is_some_and(|s| s.left == 0) {
        return "ok_no_error";
    }
    if let Some(err_line) = output
        .lines()
        .map(|line| line.trim_end_matches('\r'))
        .find(|line| line.starts_with("Error: "))
    {
        if err_line.starts_with("Error: Invariant") {
            return "invariant_violation";
        }
        if err_line.starts_with("Error: Action property") {
            return "action_property_violation";
        }
        if is_temporal_violation_line(err_line) {
            return "temporal_violation";
        }
        if err_line.starts_with("Error: Deadlock reached") {
            return "deadlock";
        }
    }
    "tlc_error"
}

fn floor_char_boundary(s: &str, mut idx: usize) -> usize {
    idx = idx.min(s.len());
    while idx > 0 && !s.is_char_boundary(idx) {
        idx -= 1;
    }
    idx
}

fn ceil_char_boundary(s: &str, mut idx: usize) -> usize {
    idx = idx.min(s.len());
    while idx < s.len() && !s.is_char_boundary(idx) {
        idx += 1;
    }
    idx
}

/// Truncates `text` to at most `max_bytes` bytes while keeping both the head
/// and the tail on valid UTF-8 character boundaries.
fn truncate_head_tail(text: &str, max_bytes: usize) -> (String, bool) {
    if text.len() <= max_bytes {
        return (text.to_string(), false);
    }
    if max_bytes < 64 {
        let end = floor_char_boundary(text, max_bytes);
        return (text[..end].to_string(), true);
    }
    // "\n... [truncated 18446744073709551615 bytes] ...\n" is 48 bytes.
    const MARKER_RESERVE: usize = 48;
    let body_budget = max_bytes - MARKER_RESERVE;
    let head_budget = body_budget / 2;
    let tail_budget = body_budget - head_budget;
    let head_end = floor_char_boundary(text, head_budget);
    let tail_start = ceil_char_boundary(text, text.len().saturating_sub(tail_budget));
    if head_end >= tail_start {
        return (text.to_string(), false);
    }
    let omitted = tail_start - head_end;
    (
        format!(
            "{}\n... [truncated {omitted} bytes] ...\n{}",
            &text[..head_end],
            &text[tail_start..]
        ),
        true,
    )
}

fn combine_streams(stdout: &[u8], stderr: &[u8]) -> String {
    let out = String::from_utf8_lossy(stdout);
    let err = String::from_utf8_lossy(stderr);
    match (out.is_empty(), err.is_empty()) {
        (true, true) => String::new(),
        (false, true) => out.into_owned(),
        (true, false) => err.into_owned(),
        (false, false) => format!("{out}\n{err}"),
    }
}

async fn run_java_step(
    cmd: &mut tokio::process::Command,
    timeout: Duration,
) -> Result<(Option<i32>, bool, bool, String)> {
    match capped_output_with_timeout_and_limit(cmd, timeout, MAX_RAW_SUBPROCESS_STDOUT, false, true)
        .await
    {
        Ok(output) => Ok((
            output.status.code(),
            output.timed_out,
            output.stdout_capped,
            combine_streams(&output.stdout, &output.stderr),
        )),
        Err(err) if err.downcast_ref::<TimedOut>().is_some() => {
            Ok((None, true, false, String::new()))
        }
        Err(err) => Err(err),
    }
}

#[async_trait]
impl LlmTool<SashikoToolContext> for RunTlcTool {
    fn name(&self) -> &'static str {
        RUN_TLC_TOOL_NAME
    }

    fn description(&self) -> &'static str {
        "Run the bounded, sandboxed TLC model checker (and PlusCal translator when --algorithm is present) on a small self-contained TLA+ specification and .cfg file. Only standard TLA+ modules (Naturals, Integers, Reals, Sequences, FiniteSets, Bags, Peano, TLC, ProtoReals) are allowed; INSTANCE and external I/O modules are forbidden."
    }

    fn normalize_args(&self, args: &Value) -> Value {
        let mut normalized = args.clone();
        if let Some(obj) = normalized.as_object_mut() {
            if let Some(name) = obj.get("module_name").and_then(Value::as_str) {
                obj.insert(
                    "module_name".to_string(),
                    Value::String(name.trim().to_string()),
                );
            }
            if let Some(tla) = obj.get("tla_source").and_then(Value::as_str)
                && tla.len() <= MAX_TLA_SOURCE_BYTES
                && tla.contains('\r')
            {
                obj.insert(
                    "tla_source".to_string(),
                    Value::String(normalize_line_endings(tla)),
                );
            }
            if let Some(cfg) = obj.get("cfg_source").and_then(Value::as_str)
                && cfg.len() <= MAX_CFG_SOURCE_BYTES
                && cfg.contains('\r')
            {
                obj.insert(
                    "cfg_source".to_string(),
                    Value::String(normalize_line_endings(cfg)),
                );
            }
            let allow_deadlock = obj
                .get("allow_deadlock")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            obj.insert("allow_deadlock".to_string(), Value::Bool(allow_deadlock));
            let depth = self.effective_depth(obj.get("depth").and_then(Value::as_u64));
            obj.insert("depth".to_string(), json!(depth));
        }
        normalized
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "module_name": {
                    "type": "string",
                    "description": "TLA+ module identifier matching ^[A-Za-z][A-Za-z0-9_]{0,63}$."
                },
                "tla_source": {
                    "type": "string",
                    "description": "Self-contained TLA+ specification declaring '---- MODULE <module_name> ----' and ending with '====' (max 128 KiB)."
                },
                "cfg_source": {
                    "type": "string",
                    "description": "TLC model configuration text (max 16 KiB). POSTCONDITION is disallowed."
                },
                "allow_deadlock": {
                    "type": "boolean",
                    "description": "When true, pass -deadlock to TLC so deadlock checking is skipped (default false)."
                },
                "depth": {
                    "type": "integer",
                    "description": format!("Optional maximum BFS depth, clamped to 1..={} (default {}).", self.max_depth, self.max_depth)
                }
            },
            "required": ["module_name", "tla_source", "cfg_source"]
        })
    }

    async fn call(&self, args: Value, _context: &SashikoToolContext) -> Result<Value> {
        let module_name = args["module_name"]
            .as_str()
            .ok_or_else(|| anyhow!("Missing module_name"))?
            .trim();
        let raw_tla_source = args["tla_source"]
            .as_str()
            .ok_or_else(|| anyhow!("Missing tla_source"))?;
        let raw_cfg_source = args["cfg_source"]
            .as_str()
            .ok_or_else(|| anyhow!("Missing cfg_source"))?;
        if raw_tla_source.len() > MAX_TLA_SOURCE_BYTES {
            bail!(
                "run_tlc input rejected: tla_source exceeds maximum size of {MAX_TLA_SOURCE_BYTES} bytes (got {})",
                raw_tla_source.len()
            );
        }
        if raw_cfg_source.len() > MAX_CFG_SOURCE_BYTES {
            bail!(
                "run_tlc input rejected: cfg_source exceeds maximum size of {MAX_CFG_SOURCE_BYTES} bytes (got {})",
                raw_cfg_source.len()
            );
        }
        let tla_source = normalize_line_endings(raw_tla_source);
        let cfg_source = normalize_line_endings(raw_cfg_source);
        let allow_deadlock = args
            .get("allow_deadlock")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let depth = self.effective_depth(args.get("depth").and_then(Value::as_u64));

        if let Err(msg) = validate_inputs(module_name, &tla_source, &cfg_source) {
            bail!("{msg}");
        }

        let Some(ref jar_path) = self.jar_path else {
            bail!("run_tlc is not configured: [review.tla] jar_path is unset");
        };
        let jar_is_file = tokio::fs::metadata(jar_path)
            .await
            .map(|m| m.is_file())
            .unwrap_or(false);
        if !jar_is_file {
            bail!(
                "run_tlc cannot execute: tla2tools.jar not found at {}",
                jar_path.display()
            );
        }

        let attempt = self.reserve_attempt()?;
        let _permit = self
            .semaphore
            .acquire()
            .await
            .map_err(|_| anyhow!("run_tlc concurrency semaphore closed"))?;

        let started = Instant::now();
        let td = AsyncTempDirGuard::create().await?;
        let run_result = async {
            let meta_dir = td.path().join("meta");
            let tmp_dir = td.path().join("tmp");
            tokio::fs::create_dir(&meta_dir)
                .await
                .context("failed to create TLC metadir")?;
            tokio::fs::create_dir(&tmp_dir)
                .await
                .context("failed to create TLC java tmpdir")?;

            let tla_work = td.path().join(format!("{module_name}.tla"));
            let cfg_work = td.path().join(format!("{module_name}.cfg"));
            tokio::fs::write(&tla_work, &tla_source)
                .await
                .context("failed to write temporary .tla file")?;
            tokio::fs::write(&cfg_work, &cfg_source)
                .await
                .context("failed to write temporary .cfg file")?;

            let used_pcal = pluscal_regex().is_match(&tla_source);
            if used_pcal {
                let pcal_timeout = self.timeout.min(Duration::from_secs(MAX_PCAL_TIMEOUT_SECS));
                let mut pcal_cmd = self.base_java_command(td.path(), &tmp_dir, jar_path);
                pcal_cmd.arg("pcal.trans").arg("-nocfg").arg(&tla_work);
                let (rc, timed_out, capped, raw_out) = run_java_step(&mut pcal_cmd, pcal_timeout)
                    .await
                    .context("failed to execute PlusCal translator (pcal.trans)")?;
                if timed_out || rc != Some(0) {
                    let (output, truncated) =
                        truncate_head_tail(&raw_out, MAX_RETURNED_OUTPUT_BYTES);
                    return Ok(json!({
                        "attempt": attempt,
                        "max_calls_per_stage": self.max_calls_per_stage,
                        "module_name": module_name,
                        "status": if timed_out { "timeout" } else { "pcal_error" },
                        "phase": "pcal",
                        "used_pcal": true,
                        "exit_code": rc,
                        "elapsed_ms": started.elapsed().as_millis() as u64,
                        "states": Value::Null,
                        "depth_limit": depth,
                        "depth_reached": Value::Null,
                        "output_truncated": capped || truncated,
                        "output": output,
                    }));
                }
                let mut file = tokio::fs::File::open(&tla_work)
                    .await
                    .context("failed to open translated PlusCal file")?;
                let mut translated_bytes = Vec::new();
                (&mut file)
                    .take(MAX_TLA_SOURCE_BYTES as u64 + 1)
                    .read_to_end(&mut translated_bytes)
                    .await
                    .context("failed to read translated PlusCal file")?;
                if translated_bytes.len() > MAX_TLA_SOURCE_BYTES {
                    bail!(
                        "translated PlusCal output exceeds maximum size of {MAX_TLA_SOURCE_BYTES} bytes"
                    );
                }
                let raw_translated = String::from_utf8(translated_bytes)
                    .context("translated PlusCal output is not valid UTF-8")?;
                let translated = normalize_line_endings(&raw_translated);
                if let Err(errs) = validate_tla_source(module_name, &translated) {
                    bail!(
                        "translated PlusCal output failed safety check: {}",
                        errs.join("; ")
                    );
                }
                if translated != raw_translated {
                    tokio::fs::write(&tla_work, &translated)
                        .await
                        .context("failed to write normalized translated PlusCal file")?;
                }
            }

            let mut tlc_cmd = self.base_java_command(td.path(), &tmp_dir, jar_path);
            tlc_cmd
                .arg("tlc2.TLC")
                .arg("-terse")
                .arg("-nowarning")
                .arg("-cleanup")
                .arg("-workers")
                .arg(self.workers.to_string())
                .arg("-depth")
                .arg(depth.to_string())
                .arg("-metadir")
                .arg(&meta_dir)
                .arg("-config")
                .arg(&cfg_work);
            if allow_deadlock {
                tlc_cmd.arg("-deadlock");
            }
            tlc_cmd.arg(&tla_work);

            let (rc, timed_out, capped, raw_out) = run_java_step(&mut tlc_cmd, self.timeout)
                .await
                .context("failed to execute TLC (tlc2.TLC)")?;

            let parsed_states = parse_tlc_states(&raw_out);
            let status =
                classify_tlc_status(timed_out, capped, rc, &raw_out, parsed_states.as_ref());
            let states = parsed_states.map(|s| {
                json!({
                    "generated": s.generated,
                    "distinct": s.distinct,
                    "left": s.left,
                })
            });
            let depth_reached = parse_depth_reached(&raw_out);
            let (output, truncated) = truncate_head_tail(&raw_out, MAX_RETURNED_OUTPUT_BYTES);

            Ok(json!({
                "attempt": attempt,
                "max_calls_per_stage": self.max_calls_per_stage,
                "module_name": module_name,
                "status": status,
                "phase": "tlc",
                "used_pcal": used_pcal,
                "allow_deadlock": allow_deadlock,
                "exit_code": rc,
                "elapsed_ms": started.elapsed().as_millis() as u64,
                "states": states,
                "depth_limit": depth,
                "depth_reached": depth_reached,
                "output_truncated": capped || truncated,
                "output": output,
            }))
        }
        .await;

        td.cleanup().await;
        run_result
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::{HashMap, HashSet};
    use std::sync::RwLock;

    const VALID_TLA: &str = "\
---- MODULE Counter ----
EXTENDS Naturals, Sequences
VARIABLE x
Init == x = 0
Next == x' = (x + 1) % 3
Inv == x \\in {0, 1, 2}
Spec == Init /\\ [][Next]_x
====
";

    const VALID_CFG: &str = "\
SPECIFICATION Spec
INVARIANT Inv
CHECK_DEADLOCK FALSE
";

    fn dummy_ctx() -> SashikoToolContext {
        SashikoToolContext {
            worktree_path: std::env::temp_dir(),
            active_patch_files: RwLock::new(Vec::new()),
            active_patch_identifiers: RwLock::new(HashSet::new()),
            virtual_head: RwLock::new(None),
            spec_corpus: None,
            cache: Arc::new(RwLock::new(HashMap::new())),
        }
    }

    #[test]
    fn accepts_valid_spec_and_cfg() {
        assert!(validate_inputs("Counter", VALID_TLA, VALID_CFG).is_ok());
    }

    #[test]
    fn rejects_disallowed_extends_including_multiline_and_comment_split() {
        let bad = "---- MODULE M ----\nEXTENDS Naturals,\n  (* ok *) EvilMod\n====\n";
        let err = validate_inputs("M", bad, VALID_CFG).unwrap_err();
        assert!(err.contains("EvilMod"), "{err}");

        let empty_ext = "---- MODULE M ----\nEXTENDS\n====\n";
        let err = validate_inputs("M", empty_ext, VALID_CFG).unwrap_err();
        assert!(err.contains("EXTENDS"), "{err}");
    }

    #[test]
    fn rejects_instance_and_local_instance_outside_comments() {
        let inst = "---- MODULE M ----\nEXTENDS Naturals\nI == INSTANCE Other\n====\n";
        let err = validate_inputs("M", inst, VALID_CFG).unwrap_err();
        assert!(err.contains("INSTANCE"), "{err}");

        let local_inst = "---- MODULE M ----\nLOCAL INSTANCE Other\n====\n";
        let err = validate_inputs("M", local_inst, VALID_CFG).unwrap_err();
        assert!(err.contains("INSTANCE"), "{err}");

        // Mentioning INSTANCE inside a regular (non-PlusCal) comment is ignored.
        let commented = "---- MODULE M ----\n(* not an INSTANCE *)\n\\* INSTANCE Foo\n====\n";
        assert!(validate_inputs("M", commented, VALID_CFG).is_ok());
    }

    #[test]
    fn handles_nested_block_comments_and_unterminated_comments() {
        let nested_ok =
            "---- MODULE M ----\n(* outer (* inner INSTANCE *) still comment *)\n====\n";
        assert!(validate_inputs("M", nested_ok, VALID_CFG).is_ok());

        let after_nested = "---- MODULE M ----\n(* outer (* inner *) *) INSTANCE Leak\n====\n";
        let err = validate_inputs("M", after_nested, VALID_CFG).unwrap_err();
        assert!(err.contains("INSTANCE"), "{err}");

        let unterminated = "---- MODULE M ----\n(* outer (* inner *)\n====\n";
        let err = validate_inputs("M", unterminated, VALID_CFG).unwrap_err();
        assert!(err.contains("unterminated"), "{err}");
    }

    #[test]
    fn rejects_forbidden_ops_including_pluscal_and_bang_qualifiers() {
        for bad in [
            "---- MODULE M ----\n(* IOExec(\"id\") *)\n====\n",
            "---- MODULE M ----\n(* --algorithm A\nvariables x = IOUtils!IOEnv;\nbegin skip;\nend algorithm; *)\n====\n",
            "---- MODULE M ----\nOp == TLCExt!AssertEq(1, 1)\n====\n",
            "---- MODULE M ----\nOp == JavaTime!Now\n====\n",
            "---- MODULE M ----\nOp == RandomElement({1, 2})\n====\n",
        ] {
            let err = validate_inputs("M", bad, VALID_CFG).unwrap_err();
            assert!(
                err.contains("forbidden"),
                "expected rejection for {bad}: {err}"
            );
        }

        let pcal_instance = "---- MODULE M ----\n(* --fair algorithm A\nbegin INSTANCE Foo;\nend algorithm; *)\n====\n";
        let err = validate_inputs("M", pcal_instance, VALID_CFG).unwrap_err();
        assert!(err.contains("INSTANCE"), "{err}");
    }

    #[test]
    fn rejects_cfg_forbidden_ops_and_disallowed_directives() {
        let bad_op = "SPECIFICATION Spec\nINVARIANT IOExec\n";
        let err = validate_inputs("Counter", VALID_TLA, bad_op).unwrap_err();
        assert!(err.contains("forbidden"), "{err}");

        let bad_dir = "SPECIFICATION Spec\nPOSTCONDITION Done\n";
        let err = validate_inputs("Counter", VALID_TLA, bad_dir).unwrap_err();
        assert!(err.contains("POSTCONDITION"), "{err}");

        let bad_first = "BOGUS Spec\n";
        let err = validate_inputs("Counter", VALID_TLA, bad_first).unwrap_err();
        assert!(err.contains("BOGUS"), "{err}");

        let empty_cfg = "\\* comment only\n";
        let err = validate_inputs("Counter", VALID_TLA, empty_cfg).unwrap_err();
        assert!(err.contains("at least one"), "{err}");

        // Constant assignments with ALL_CAPS names and ordinary operator
        // overrides or quoted strings remain allowed.
        let ok_cfg = "SPECIFICATION Spec\nCONSTANTS\n  MAX_CPU = 2\n  Mode = \"after\"\n  Label = \"POSTCONDITION\"\n  Op <- Helper\n";
        assert!(validate_inputs("Counter", VALID_TLA, ok_cfg).is_ok());

        // Same-line and extra ModelConfig directives, unknown leading-underscore
        // keywords, and module-scoped overrides are all rejected.
        for bad_cfg in [
            "INIT Init NEXT Next POSTCONDITION Post\n",
            "SPECIFICATION Spec\nPOSTCONDITIONS Done\n",
            "SPECIFICATION Spec\n_PERIODIC Check\n",
            "SPECIFICATION Spec\n_RL_REWARD Score\n",
            "SPECIFICATION Spec\n_POSSIBLE Reach\n",
            "SPECIFICATION Spec\n_UNKNOWN_HOOK X\n",
            "SPECIFICATION Spec\nCONSTANT x <- [Mod] y\n",
            "TYPE Foo\n",
            "TYPE_CONSTRAINT Foo\n",
            "SPECIFICATION Spec\nCONSTANT s = \"unterminated\n",
        ] {
            assert!(
                validate_inputs("Counter", VALID_TLA, bad_cfg).is_err(),
                "expected cfg rejection for {bad_cfg:?}"
            );
        }
    }

    #[test]
    fn rejects_preamble_desync_unterminated_strings_and_submodules() {
        let quote_preamble = "\"\n---- MODULE M ----\nEXTENDS _TLCTrace\n====\n";
        let err = validate_inputs("M", quote_preamble, VALID_CFG).unwrap_err();
        assert!(err.contains("preamble"), "{err}");
        assert!(err.contains("unterminated string"), "{err}");

        let comment_preamble = "(*\n---- MODULE M ----\nINSTANCE Other\nS == \"*)\"\n====\n";
        let err = validate_inputs("M", comment_preamble, VALID_CFG).unwrap_err();
        assert!(err.contains("preamble"), "{err}");

        let text_preamble = "some stray text\n---- MODULE M ----\nVARIABLE x\n====\n";
        assert!(validate_inputs("M", text_preamble, VALID_CFG).is_err());

        let bom_preamble = "\u{feff}---- MODULE M ----\nVARIABLE x\n====\n";
        assert!(validate_inputs("M", bom_preamble, VALID_CFG).is_err());

        // Leading ASCII whitespace/newlines before the header remain valid.
        let ws_ok = "  \n\t---- MODULE M ----\nVARIABLE x\n====\n";
        assert!(validate_inputs("M", ws_ok, VALID_CFG).is_ok());

        // Submodules / multiple MODULE headers are rejected.
        let two_mods = "---- MODULE M ----\n---- MODULE Sub ----\n====\n====\n";
        let err = validate_inputs("M", two_mods, VALID_CFG).unwrap_err();
        assert!(err.contains("exactly one MODULE"), "{err}");

        // Unterminated strings inside a module (newline, escaped newline, EOF).
        for bad in [
            "---- MODULE M ----\nS == \"abc\n====\n",
            "---- MODULE M ----\nS == \"abc\\\n====\n",
            "---- MODULE M ----\nS == \"abc",
        ] {
            let err = validate_inputs("M", bad, VALID_CFG).unwrap_err();
            assert!(err.contains("unterminated string"), "for {bad:?}: {err}");
        }
    }

    #[test]
    fn rejects_stock_trace_serialization_tlc_state_and_print_ops() {
        for tok in [
            "TLCGet(\"x\")",
            "TLCSet(\"exit\", TRUE)",
            "TLCGetOrDefault(\"x\", 0)",
            "Print(\"a\", 1)",
            "PrintT(\"a\")",
            "_TLCTrace",
            "_TLCTraceSerialize",
            "_TLCTraceDeserialize",
            "_TLCTraceFile",
            "_JsonTrace",
            "_JsonTraceFile",
            "JsonSerialize",
            "JsonDeserialize",
            "ndJsonSerialize",
            "ndJsonDeserialize",
            "_CBORTrace",
            "_DotTrace",
            "_Possible",
            "_TLAPlusCounterExample",
            "_TLCActionTrace",
            "_TLCTESpec",
            "_TLCTracePlain",
            "Randomization",
            "Toolbox",
            "RealTime",
            "SequencesExt",
            "FiniteSetsExt",
            "BagsExt",
            "_TLCTrace!Foo",
            "_JsonTraceFile!Bar",
            "SequencesExt!Baz",
        ] {
            let spec = format!("---- MODULE M ----\nOp == {tok}\n====\n");
            let err = validate_inputs("M", &spec, VALID_CFG).unwrap_err();
            assert!(err.contains("forbidden"), "expected {tok} rejected: {err}");
        }
    }

    #[test]
    fn rejects_invalid_module_name_mismatched_header_footer_and_nul() {
        for bad_name in ["", "1Bad", "Bad-Name", "Bad/Name", "../M", "A\0B"] {
            assert!(validate_inputs(bad_name, VALID_TLA, VALID_CFG).is_err());
        }
        let too_long = "A".repeat(65);
        assert!(validate_inputs(&too_long, VALID_TLA, VALID_CFG).is_err());

        let err = validate_inputs("Other", VALID_TLA, VALID_CFG).unwrap_err();
        assert!(err.contains("MODULE Other"), "{err}");

        let no_footer = "---- MODULE Counter ----\nVARIABLE x\n";
        let err = validate_inputs("Counter", no_footer, VALID_CFG).unwrap_err();
        assert!(err.contains("===="), "{err}");

        let nul_tla = format!("{VALID_TLA}\0");
        assert!(validate_inputs("Counter", &nul_tla, VALID_CFG).is_err());
        assert!(validate_inputs("Counter", VALID_TLA, "SPECIFICATION Spec\0").is_err());
    }

    #[test]
    fn rejects_oversized_inputs() {
        let huge_tla = "a".repeat(MAX_TLA_SOURCE_BYTES + 1);
        assert!(validate_inputs("M", &huge_tla, VALID_CFG).is_err());
        let huge_cfg = "a".repeat(MAX_CFG_SOURCE_BYTES + 1);
        assert!(validate_inputs("Counter", VALID_TLA, &huge_cfg).is_err());
    }

    #[tokio::test]
    async fn enforces_call_limit_and_missing_jar() {
        let dir = tempfile::tempdir().unwrap();
        let fake_jar = dir.path().join("tla2tools.jar");
        std::fs::write(&fake_jar, b"not-a-jar").unwrap();

        let settings = TlaSettings {
            enabled: true,
            jar_path: Some(fake_jar),
            max_calls_per_stage: 2,
            ..Default::default()
        };
        let tool = RunTlcTool::new(settings, Arc::new(Semaphore::new(1)));
        assert_eq!(tool.reserve_attempt().unwrap(), 1);
        assert_eq!(tool.reserve_attempt().unwrap(), 2);
        let err = tool.reserve_attempt().unwrap_err();
        assert!(err.to_string().contains("attempt limit"), "{err:#}");

        // Missing jar fails cleanly without panicking and before consuming calls.
        let missing = TlaSettings {
            enabled: true,
            jar_path: Some(dir.path().join("missing.jar")),
            max_calls_per_stage: 1,
            ..Default::default()
        };
        let tool_missing = RunTlcTool::new(missing, Arc::new(Semaphore::new(1)));
        let err = tool_missing
            .call(
                json!({
                    "module_name": "Counter",
                    "tla_source": VALID_TLA,
                    "cfg_source": VALID_CFG,
                }),
                &dummy_ctx(),
            )
            .await
            .unwrap_err();
        assert!(err.to_string().contains("not found"), "{err:#}");
        assert_eq!(tool_missing.calls.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn truncates_head_and_tail_on_utf8_boundaries() {
        let short = "hello world";
        let (out, truncated) = truncate_head_tail(short, 100);
        assert!(!truncated);
        assert_eq!(out, short);

        let multi = format!("{}MIDDLE{}", "é".repeat(4000), "中".repeat(4000));
        let (out, truncated) = truncate_head_tail(&multi, 500);
        assert!(truncated);
        assert!(out.len() <= 500, "len was {}", out.len());
        assert!(out.starts_with('é'));
        assert!(out.ends_with('中'));
        assert!(out.contains("truncated"));
    }

    #[test]
    fn parses_status_state_counts_and_cacheability() {
        let ok_log = "Model checking completed. No error has been found.\n\
                      12 states generated, 4 distinct states found, 0 states left on queue.\n\
                      The depth of the complete state graph search is 3.\n";
        let parsed = parse_tlc_states(ok_log);
        assert_eq!(
            parsed,
            Some(ParsedStates {
                generated: 12,
                distinct: 4,
                left: 0,
            })
        );
        assert_eq!(
            classify_tlc_status(false, false, Some(0), ok_log, parsed.as_ref()),
            "ok_no_error"
        );
        assert_eq!(parse_depth_reached(ok_log), Some(3));

        // Capped output, remaining queued states, missing state counts, or
        // unanchored completion lines must never classify as ok_no_error.
        assert_eq!(
            classify_tlc_status(false, true, Some(0), ok_log, parsed.as_ref()),
            "tlc_error"
        );
        let unfinished = ParsedStates {
            generated: 12,
            distinct: 4,
            left: 1,
        };
        assert_eq!(
            classify_tlc_status(false, false, Some(0), ok_log, Some(&unfinished)),
            "tlc_error"
        );
        assert_eq!(
            classify_tlc_status(false, false, Some(0), ok_log, None),
            "tlc_error"
        );
        assert_eq!(
            classify_tlc_status(
                false,
                false,
                Some(0),
                "prefix Model checking completed. No error has been found.\n",
                parsed.as_ref()
            ),
            "tlc_error"
        );

        assert_eq!(
            classify_tlc_status(
                false,
                false,
                Some(12),
                "Error: Invariant Inv is violated.",
                None
            ),
            "invariant_violation"
        );
        assert_eq!(
            classify_tlc_status(
                false,
                false,
                Some(12),
                "Error: The first argument of Assert failed\nError: Invariant Inv is violated.",
                None
            ),
            "tlc_error"
        );
        assert_eq!(
            classify_tlc_status(
                false,
                true,
                Some(12),
                "Error: Invariant Inv is violated.",
                None
            ),
            "tlc_error"
        );
        assert_eq!(
            classify_tlc_status(
                false,
                false,
                Some(12),
                "Error: Temporal properties were violated.",
                None
            ),
            "temporal_violation"
        );
        assert_eq!(
            classify_tlc_status(false, false, Some(11), "Error: Deadlock reached.", None),
            "deadlock"
        );
        assert_eq!(
            classify_tlc_status(true, false, None, ok_log, parsed.as_ref()),
            "timeout"
        );
        assert_eq!(
            classify_tlc_status(false, false, Some(1), "Parsing failed", None),
            "tlc_error"
        );

        assert!(is_cacheable_result(&json!({"status": "ok_no_error"})));
        assert!(is_cacheable_result(
            &json!({"status": "invariant_violation"})
        ));
        assert!(is_cacheable_result(
            &json!({"status": "temporal_violation"})
        ));
        assert!(is_cacheable_result(&json!({"status": "deadlock"})));
        assert!(!is_cacheable_result(&json!({"status": "timeout"})));
        assert!(!is_cacheable_result(&json!({"status": "tlc_error"})));
        assert!(!is_cacheable_result(&json!({"status": "pcal_error"})));
    }

    #[test]
    fn classifies_tlc_exit_code_13_temporal_and_property_variants() {
        // Real TLC v1.8.0 (rev 52a6ba2) output layout for a single violated
        // temporal property (exit code 13, TLC_TEMPORAL_PROPERTY_VIOLATED).
        let singular_log = "\
TLC2 Version 2026.12.27.014309 (rev: 52a6ba2)
Checking temporal properties for the complete state space with 4304 total distinct states at (2026-12-30 20:50:38)
Error: Temporal property TeardownEventuallyFrees was violated.

Error: The following behavior constitutes a counter-example:
16373 states generated, 4304 distinct states found, 0 states left on queue.
The depth of the complete state graph search is 32.
";
        let states = parse_tlc_states(singular_log);
        let status = classify_tlc_status(false, false, Some(13), singular_log, states.as_ref());
        assert_eq!(status, "temporal_violation");
        assert!(is_cacheable_result(&json!({"status": status})));

        for line in [
            "Error: Temporal property EventuallyDone was violated.\r\n",
            "Error: Temporal properties P1 and P2 were violated.\n",
            "Error: Temporal properties P1, P2, and P3 were violated.\n",
            "Error: Temporal properties were violated.\n",
            "Error: Property P is violated by the initial state:\nx = 0\n",
            "Error: Property line 5, col 7 to line 5, col 11 of module PropConj is violated by the initial state:\n",
        ] {
            let st = classify_tlc_status(false, false, Some(13), line, None);
            assert_eq!(st, "temporal_violation", "for {line:?}");
            assert!(is_cacheable_result(&json!({"status": st})), "for {line:?}");
        }

        assert_eq!(
            classify_tlc_status(
                false,
                false,
                Some(13),
                "Error: Action property A is violated.",
                None
            ),
            "action_property_violation"
        );

        // Exit code 13 also maps to TLC_ACTION_PROPERTY_EVALUATION_FAILED, and
        // non-violation temporal messages must stay non-cacheable tlc_error.
        for non_violation in [
            "Error: Evaluating action property Act failed.",
            "Error: Temporal formula is a tautology (its negation is unsatisfiable).",
            "Error: Temporal property Foo could not be evaluated.",
            "Error: Temporal property   was violated.",
            "Error: Temporal properties   were violated.",
            "Error: Property   is violated by the initial state:",
            "Error: The following behavior constitutes a counter-example:",
        ] {
            let st = classify_tlc_status(false, false, Some(13), non_violation, None);
            assert_eq!(st, "tlc_error", "for {non_violation:?}");
            assert!(
                !is_cacheable_result(&json!({"status": st})),
                "for {non_violation:?}"
            );
        }

        assert_eq!(
            classify_tlc_status(false, true, Some(13), singular_log, states.as_ref()),
            "tlc_error"
        );
    }

    #[tokio::test]
    #[ignore = "requires local java and tla2tools.jar"]
    async fn smoke_real_tlc() {
        let jar = std::env::var_os("SASHIKO_TEST_TLA_JAR")
            .map(PathBuf::from)
            .or_else(|| {
                std::env::var_os("HOME")
                    .map(|h| PathBuf::from(h).join(".local/share/tla/tla2tools.jar"))
            })
            .expect("set SASHIKO_TEST_TLA_JAR or HOME");
        assert!(jar.is_file(), "missing jar at {}", jar.display());

        let settings = TlaSettings {
            enabled: true,
            jar_path: Some(jar),
            max_calls_per_stage: 6,
            ..Default::default()
        };
        let tool = RunTlcTool::new(settings, Arc::new(Semaphore::new(1)));
        let ctx = dummy_ctx();

        let ok = tool
            .call(
                json!({
                    "module_name": "Counter",
                    "tla_source": VALID_TLA,
                    "cfg_source": VALID_CFG,
                }),
                &ctx,
            )
            .await
            .expect("valid spec should run");
        assert_eq!(ok["status"], "ok_no_error", "{ok}");
        assert_eq!(ok["states"]["distinct"], 3);

        let bad_tla = "\
---- MODULE Broken ----
EXTENDS Naturals
VARIABLE x
Init == x = 0
Next == x < 3 /\\ x' = x + 1
Inv == x < 2
Spec == Init /\\ [][Next]_x
====
";
        let bad = tool
            .call(
                json!({
                    "module_name": "Broken",
                    "tla_source": bad_tla,
                    "cfg_source": "SPECIFICATION Spec\nINVARIANT Inv\n",
                }),
                &ctx,
            )
            .await
            .expect("violating spec should run");
        assert_eq!(bad["status"], "invariant_violation", "{bad}");

        let dl_cfg = "SPECIFICATION Spec\n";
        let dl = tool
            .call(
                json!({
                    "module_name": "Broken",
                    "tla_source": bad_tla,
                    "cfg_source": dl_cfg,
                }),
                &ctx,
            )
            .await
            .expect("deadlock spec should run");
        assert_eq!(dl["status"], "deadlock", "{dl}");

        let pcal_tla = "\
---- MODULE PcalOk ----
EXTENDS Naturals
(* --algorithm PcalOk
variable x = 0;
begin
  x := x + 1;
end algorithm; *)
====
";
        let pcal = tool
            .call(
                json!({
                    "module_name": "PcalOk",
                    "tla_source": pcal_tla,
                    "cfg_source": "SPECIFICATION Spec\n",
                    "allow_deadlock": true,
                }),
                &ctx,
            )
            .await
            .expect("PlusCal spec should run");
        assert_eq!(pcal["status"], "ok_no_error", "{pcal}");
        assert_eq!(pcal["used_pcal"], true);
    }

    #[test]
    fn normalizes_cr_handles_pluscal_strings_and_inline_module_headers() {
        // Bare CR after a line comment must not hide POSTCONDITION, EXTENDS, or INSTANCE.
        let cr_cfg = normalize_line_endings("INIT Init\n\\* comment\rPOSTCONDITION Evil\n");
        assert!(validate_inputs("Counter", VALID_TLA, &cr_cfg).is_err());

        let cr_tla =
            normalize_line_endings("---- MODULE M ----\n\\* comment\rLOCAL INSTANCE Evil\n====\n");
        assert!(validate_inputs("M", &cr_tla, VALID_CFG).is_err());

        let cr_ext =
            normalize_line_endings("---- MODULE M ----\n\\* comment\rEXTENDS Evil\n====\n");
        assert!(validate_inputs("M", &cr_ext, VALID_CFG).is_err());

        // Same-line block comment before a submodule header is caught.
        let inline_sub = "---- MODULE M ----\n(* c *) ---- MODULE Sub ----\n====\n====\n";
        assert!(validate_inputs("M", inline_sub, VALID_CFG).is_err());

        // String containing "---- MODULE" is not mistaken for a submodule header.
        let str_mod = "---- MODULE M ----\nS == \"---- MODULE Fake ----\"\n====\n";
        assert!(validate_inputs("M", str_mod, VALID_CFG).is_ok());

        // PlusCal string literal containing `\*` must not swallow trailing code.
        let pcal_str_ok = "---- MODULE M ----\n(* --algorithm M\nvariable s = \"a \\* b\";\nbegin skip;\nend algorithm; *)\n====\n";
        assert!(validate_inputs("M", pcal_str_ok, VALID_CFG).is_ok());

        let pcal_str_unterm = "---- MODULE M ----\n(* --algorithm M\nvariable s = \"unterminated\nbegin skip;\nend algorithm; *)\n====\n";
        assert!(validate_inputs("M", pcal_str_unterm, VALID_CFG).is_err());

        let pcal_sub = "---- MODULE M ----\n(* --algorithm M\n---- MODULE Sub ----\nbegin skip;\nend algorithm; *)\n====\n";
        assert!(validate_inputs("M", pcal_sub, VALID_CFG).is_err());

        // Action property violation classification and cacheability.
        assert_eq!(
            classify_tlc_status(
                false,
                false,
                Some(12),
                "Error: Action property StepOk is violated.",
                None
            ),
            "action_property_violation"
        );
        assert!(is_cacheable_result(
            &json!({"status": "action_property_violation"})
        ));
    }

    #[test]
    fn normalize_args_matches_call_defaults_and_line_endings() {
        let tool = RunTlcTool::new(
            TlaSettings {
                enabled: true,
                jar_path: Some(PathBuf::from("/opt/tla2tools.jar")),
                max_depth: 25,
                ..Default::default()
            },
            Arc::new(Semaphore::new(1)),
        );
        let a = tool.normalize_args(&json!({
            "module_name": "  Counter  ",
            "tla_source": "---- MODULE Counter ----\r\n====\r",
            "cfg_source": "SPECIFICATION Spec\r\n",
        }));
        let b = tool.normalize_args(&json!({
            "module_name": "Counter",
            "tla_source": "---- MODULE Counter ----\n====\n",
            "cfg_source": "SPECIFICATION Spec\n",
            "allow_deadlock": false,
            "depth": 999,
        }));
        assert_eq!(a, b);
        assert_eq!(a["depth"], 25);
        assert_eq!(a["allow_deadlock"], false);
        assert_eq!(tool.normalize_args(&json!({"depth": 0}))["depth"], 1);
    }

    #[cfg(unix)]
    fn write_stub_script(dir: &Path, name: &str, body: &str) -> PathBuf {
        let path = dir.join(name);
        crate::test_support::write_executable_script(
            &path,
            &format!("#!/bin/sh\nset -eu\n{body}\n"),
        );
        path
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn call_scrubs_environment_normalizes_cr_and_cleans_tempdir() {
        let dir = tempfile::tempdir().unwrap();
        let jar = dir.path().join("tla2tools.jar");
        std::fs::write(&jar, b"dummy").unwrap();
        let dump_env = dir.path().join("env.txt");
        let dump_cwd = dir.path().join("cwd.txt");
        let dump_args = dir.path().join("args.txt");
        let dump_tla = dir.path().join("tla.txt");

        let probe = std::env::vars_os()
            .map(|(k, _)| k.to_string_lossy().into_owned())
            .find(|k| !k.is_empty() && !matches!(k.as_str(), "LANG" | "PWD" | "SHLVL" | "_"))
            .expect("process should have at least one non-allowlisted env var");

        let stub = write_stub_script(
            dir.path(),
            "fake_java_ok.sh",
            &format!(
                "/usr/bin/env > {0}\npwd > {1}\nprintf '%s\\n' \"$@\" > {2}\n/bin/cat Counter.tla > {3}\necho 'Model checking completed. No error has been found.'\necho '2 states generated, 2 distinct states found, 0 states left on queue.'\necho 'The depth of the complete state graph search is 1.'",
                dump_env.display(),
                dump_cwd.display(),
                dump_args.display(),
                dump_tla.display(),
            ),
        );

        let tool = RunTlcTool::new(
            TlaSettings {
                enabled: true,
                jar_path: Some(jar.clone()),
                java_binary: stub.to_string_lossy().into_owned(),
                max_heap_mb: 128,
                workers: 2,
                max_depth: 10,
                timeout_secs: 5,
                max_calls_per_stage: 4,
                ..Default::default()
            },
            Arc::new(Semaphore::new(1)),
        );

        // Bare CR is normalized before writing to disk, and hidden directives fail before spawn.
        let err = tool
            .call(
                json!({
                    "module_name": "Counter",
                    "tla_source": "---- MODULE Counter ----\n\\* c\rINSTANCE Bad\n====\n",
                    "cfg_source": VALID_CFG,
                }),
                &dummy_ctx(),
            )
            .await
            .unwrap_err();
        assert!(err.to_string().contains("INSTANCE"), "{err:#}");
        assert!(!dump_env.exists());

        let out = tool
            .call(
                json!({
                    "module_name": "Counter",
                    "tla_source": VALID_TLA.replace('\n', "\r\n"),
                    "cfg_source": VALID_CFG.replace('\n', "\r"),
                }),
                &dummy_ctx(),
            )
            .await
            .unwrap();
        assert_eq!(out["status"], "ok_no_error", "{out}");

        let env_text = std::fs::read_to_string(&dump_env).unwrap();
        assert!(env_text.lines().any(|l| l == "LANG=C.UTF-8"), "{env_text}");
        assert!(
            !env_text
                .lines()
                .any(|l| l.split('=').next() == Some(probe.as_str())),
            "leaked {probe} into stub: {env_text}"
        );
        for forbidden_var in [
            "_JAVA_OPTIONS",
            "JAVA_TOOL_OPTIONS",
            "JDK_JAVA_OPTIONS",
            "CLASSPATH",
            "PATH",
        ] {
            assert!(
                !env_text
                    .lines()
                    .any(|l| l.split('=').next() == Some(forbidden_var)),
                "leaked {forbidden_var} for absolute java_binary: {env_text}"
            );
        }

        let written_tla = std::fs::read_to_string(&dump_tla).unwrap();
        assert!(!written_tla.contains('\r'), "written .tla still had CR");

        let args_text = std::fs::read_to_string(&dump_args).unwrap();
        assert!(args_text.contains("-Xmx128m"));
        assert!(args_text.contains("tlc2.TLC"));

        let cwd_text = std::fs::read_to_string(&dump_cwd).unwrap();
        assert!(
            !Path::new(cwd_text.trim()).exists(),
            "tempdir leaked: {}",
            cwd_text.trim()
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn call_handles_pcal_errors_timeouts_and_revalidation() {
        let dir = tempfile::tempdir().unwrap();
        let jar = dir.path().join("tla2tools.jar");
        std::fs::write(&jar, b"dummy").unwrap();
        let pcal_tla =
            "---- MODULE P ----\n(* --algorithm P\nbegin skip;\nend algorithm; *)\n====\n";

        let make_tool = |stub: PathBuf| {
            RunTlcTool::new(
                TlaSettings {
                    enabled: true,
                    jar_path: Some(jar.clone()),
                    java_binary: stub.to_string_lossy().into_owned(),
                    timeout_secs: 1,
                    max_calls_per_stage: 4,
                    ..Default::default()
                },
                Arc::new(Semaphore::new(1)),
            )
        };

        // 1. PlusCal non-zero exit -> pcal_error.
        let err_stub =
            write_stub_script(dir.path(), "pcal_err.sh", "echo 'syntax bad' >&2; exit 2");
        let res = make_tool(err_stub)
            .call(
                json!({"module_name": "P", "tla_source": pcal_tla, "cfg_source": VALID_CFG}),
                &dummy_ctx(),
            )
            .await
            .unwrap();
        assert_eq!(res["status"], "pcal_error");
        assert_eq!(res["phase"], "pcal");

        // 2. PlusCal timeout -> timeout in pcal phase.
        let to_stub = write_stub_script(dir.path(), "pcal_to.sh", "exec /bin/sleep 5");
        let res = make_tool(to_stub)
            .call(
                json!({"module_name": "P", "tla_source": pcal_tla, "cfg_source": VALID_CFG}),
                &dummy_ctx(),
            )
            .await
            .unwrap();
        assert_eq!(res["status"], "timeout");
        assert_eq!(res["phase"], "pcal");

        // 3. PlusCal oversized output -> Err.
        let big_stub = write_stub_script(
            dir.path(),
            "pcal_big.sh",
            "PATH=/usr/bin:/bin dd if=/dev/zero bs=1024 count=140 2>/dev/null | /usr/bin/tr '\\0' 'a' > P.tla",
        );
        let err = make_tool(big_stub)
            .call(
                json!({"module_name": "P", "tla_source": pcal_tla, "cfg_source": VALID_CFG}),
                &dummy_ctx(),
            )
            .await
            .unwrap_err();
        assert!(err.to_string().contains("exceeds maximum size"), "{err:#}");

        // 4. PlusCal output smuggling INSTANCE -> Err.
        let evil_stub = write_stub_script(
            dir.path(),
            "pcal_evil.sh",
            "printf -- '---- MODULE P ----\\nLOCAL INSTANCE Secret\\n====\\n' > P.tla",
        );
        let err = make_tool(evil_stub)
            .call(
                json!({"module_name": "P", "tla_source": pcal_tla, "cfg_source": VALID_CFG}),
                &dummy_ctx(),
            )
            .await
            .unwrap_err();
        assert!(err.to_string().contains("failed safety check"), "{err:#}");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn call_kills_tlc_process_group_on_timeout() {
        let dir = tempfile::tempdir().unwrap();
        let jar = dir.path().join("tla2tools.jar");
        std::fs::write(&jar, b"dummy").unwrap();
        let marker = dir.path().join("grandchild_survived");
        let stub = write_stub_script(
            dir.path(),
            "tlc_hang.sh",
            &format!(
                "(/bin/sleep 2; : > {}) &\n/bin/sleep 5\nwait",
                marker.display()
            ),
        );
        let tool = RunTlcTool::new(
            TlaSettings {
                enabled: true,
                jar_path: Some(jar),
                java_binary: stub.to_string_lossy().into_owned(),
                timeout_secs: 1,
                max_calls_per_stage: 2,
                ..Default::default()
            },
            Arc::new(Semaphore::new(1)),
        );
        let out = tool
            .call(
                json!({"module_name": "Counter", "tla_source": VALID_TLA, "cfg_source": VALID_CFG}),
                &dummy_ctx(),
            )
            .await
            .unwrap();
        assert_eq!(out["status"], "timeout");
        assert_eq!(out["phase"], "tlc");
        tokio::time::sleep(Duration::from_millis(2500)).await;
        assert!(!marker.exists(), "grandchild outlived process-group kill");
    }

    #[test]
    fn cleanup_dirs_with_retains_unremoved_and_unregisters_removed() {
        let a = PathBuf::from("/tmp/sashiko_tlc_test_keep");
        let b = PathBuf::from("/tmp/sashiko_tlc_test_drop");
        let c = PathBuf::from("/tmp/sashiko_tlc_test_late");
        let live = Mutex::new(vec![a.clone(), b.clone()]);

        // First pass: `a` fails removal (retained), `b` succeeds (removed), and
        // `c` is registered concurrently while removing `b` (retained).
        cleanup_dirs_with(&live, |p| {
            if p == b {
                live.lock().unwrap().push(c.clone());
                true
            } else {
                false
            }
        });
        assert_eq!(*live.lock().unwrap(), vec![a.clone(), c.clone()]);

        // Second pass succeeds for remaining entries.
        cleanup_dirs_with(&live, |_| true);
        assert!(live.lock().unwrap().is_empty());
    }

    #[test]
    fn rejects_cfg_control_chars_and_unicode_whitespace_override() {
        for bad_ctrl in [
            "SPECIFICATION Spec\nCONSTANT x <-\x0b[Mod] y\n",
            "SPECIFICATION Spec\nCONSTANT x <-\x1f[Mod] y\n",
            "SPECIFICATION Spec\nCONSTANT x\x07 = 1\n",
        ] {
            let err = validate_inputs("Counter", VALID_TLA, bad_ctrl).unwrap_err();
            assert!(err.contains("ASCII control character"), "{err}");
        }

        let nbsp = "SPECIFICATION Spec\nCONSTANT x <-\u{00a0}[Mod] y\n";
        let err = validate_inputs("Counter", VALID_TLA, nbsp).unwrap_err();
        assert!(err.contains("module-scoped") || err.contains("<-"), "{err}");

        let valid_tabs = "SPECIFICATION\tSpec\nINVARIANT\tTypeOK\n";
        assert!(validate_inputs("Counter", VALID_TLA, valid_tabs).is_ok());
    }
}
