# Design: Optional TLA+ (TLC) Protocol-Model Expert Stage

## 1. Motivation & Goal

Sashiko's Linux patch review pipeline (`src/workflows/linux_patch_review.rs`) runs
three mandatory stages (`goal`, `implementation`, `execution-flow`) and five
broadly gated optional specialist stages (`resources`, `locking`, `security`,
`performance`, `hardware`). Audits of historical misses show a narrow class of
concurrency and protocol defects that depend on multi-step interleavings across
two or more actors, delayed teardown, object recycling (ABA), or coupled
multi-flag state machines.

The goal of this design is to add a minimal, **default-off** `tla` expert stage
for Linux patch reviews backed by a sandboxed, stage-scoped `run_tlc` tool that
runs stock `tla2tools.jar` (TLC and PlusCal). When disabled (the default in
`Settings.toml`), the stage introduces zero prompt changes, zero extra tools,
and zero JVM invocations.

## 2. Empirical Pilot Context & Pending Ablation

### Measured Pilot Results (Controlled Blind Run, 2026-12-28)

A strictly blind 14-commit pilot ran stock `tla2tools.jar` `v1.8.0` (no
`CommunityModules`) on OpenJDK 27.0.1 using a standalone wrapper (`EXTENDS`
allowlist, no `INSTANCE`, `-Xmx512m`, 4-JVM concurrency cap, 30s process-group
timeout, max 6 attempts per case) with fresh `gemini-4-neon-2-high` workers and
a separate blind adversarial grounding pass:

- **Target `Fixed-by` recall on 10 Sashiko-missed bugs:** 4/10 exact target
  matches (`mm/pagewalk`, `mm/slab` 5-step ABA, `bpf` `rhtab`, `rcu/srcu`). Of
  the remaining 6 buggy commits, 5 produced adversarially grounded concurrency
  or FSM findings (including 1 confirmed distinct upstream `Fixes:` in
  `io_uring`, plus 4 findings not yet individually verified upstream against
  `HEAD`), and 1 (`sched/ext`) returned `NO_BUG` due to a model-vs-code gap
  (371,189 states checked under an inaccurate blocking assumption).
- **Clean controls (4 commits with zero prior `Fixes:`):** 3/3 truly clean
  controls returned `NO_BUG` (0 false positives; one self-corrected a spurious
  counterexample on attempt 4 before passing on attempts 5-6). The 4th
  (`b0b49c77bdda`, `ASoC: Intel: catpt`) exposed a real, unfixed 3-actor timed
  deadlock verified directly against mainline source at `v7.4-rc1`.
- **Measured TLC cost (65 total calls):** 0.9-9.0s total TLC time per
  `BUG_FOUND` case (10 cases, including `C13` at 2.5s; 1-6 attempts, 42-2,005
  distinct states on violating runs), 15.3-86.1s per `NO_BUG` case (4 cases,
  including `C02` at 19.2s; 86k-498k distinct states, 3 timeouts at the 30s
  cap), 4 syntax/import `tlc_error` recoveries, 0 safety rejections, and
  <=512 MiB JVM heap per slot.

### Open Confounder & Pending Ablation

In the pilot, 0/10 `BUG_FOUND` trials self-reported `TLC_ROLE: discovered` and
10/10 reported `TLC_ROLE: confirmed` (the model already suspected the bug while
reading code or formalizing the spec, and TLC reproduced the interleaving).
Because a matched **no-TLC ablation arm** (same model and formal-protocol prompt
without executing TLC) and a baseline re-run of current Sashiko (`v.0.9.11`) on
the same 14 commits have not yet been executed, the pilot cannot yet separate:

1. Newer model capability and a dedicated single-focus concurrency prompt,
2. The effect of forcing formalization during code reading, and
3. Actual TLC execution.

For that reason, this change ships strictly opt-in and default-off in
`Settings.toml` (so local CLI users without Java are unaffected), while
bundling `openjdk-17-jre-headless` and stock `tla2tools.jar` in `Dockerfile`
and enabling it selectively on `sashiko.dev` via environment variables (with
`max_concurrency = 1`) so production evaluation and the matched ablation can
proceed without changing `gcc.sashiko.dev` or `sashiko.sashiko.dev`.

## 3. Pipeline Architecture

### 3.1 Opt-In Two-Tier Gating in `coordinator_stage`

Unlike the five existing opt-out optional stages, `tla` is **strictly opt-in**:

1. **Deterministic pre-gate (`LinuxPatchReviewState::is_tla_eligible`):** The
   coordinator only sees `tla` in its roster, prompt, and validator when all of
   the following hold:
   - `[review.tla]` is enabled with an absolute `jar_path` pointing to an
     existing regular file at runtime,
   - `cheap_mode` is `false` (`tla` never runs inside the combined `--cheap`
     `analysis` stage), and
   - `exec_lines_changed` (changed `+`/`-` non-header lines in `.c`, `.h`, and
     `.rs` files, excluding `Documentation/`, `tools/testing/`, `selftests/`,
     `samples/`, `scripts/`, `dts/`, `dt-bindings/`, `configs/`, `Kconfig`,
     `defconfig`, `*-test.c`, and `*_kunit.c`, and ignoring blank lines and
     comment-only lines `//`, `/*`, `*`, `*/`) is in `1..=max_exec_lines`
     (default `800`).
   When `is_tla_eligible()` is `false`, `coordinator_stage` renders the exact
   same prompt as before and rejects `tla` in `relevant_stages` and
   `stage_efforts`.
2. **Semantic coordinator gate:** When advertised, the coordinator is instructed
   to include `tla` only when at least one of four criteria clearly applies:
   - **Locking contract or boundary change:** lock type change, code moved
     across an unlock, lock added in IRQ/threaded-IRQ/reclaim/notifier context,
     or unlock-then-relock / hand-over-hand locking.
   - **Lockless / optimistic CAS / atomic handoff / retry loop:** unlocked fast
     path, `cmpxchg` or private CAS wrapper, `__sync_*`/`__atomic_*`,
     `llist_add`, `goto retry`/`again` across concurrent mutation, or
     `busy`/`pending`/`wait`/`wake`/`complete` handoff.
   - **Multi-step lifecycle / deferred teardown / RCU / object reuse:**
     `kset_unregister`, `kref`/`refcount`, RCU/SRCU barriers or reclaim,
     `timer_delete_sync`/`cancel_work_sync`, or pooled-object recycling with
     concurrent readers or callbacks.
   - **Coupled multi-flag / FSM transitions:** two or more interacting state
     bits or enums updated across two or more callbacks or events (timers,
     start/stop, enqueue/dequeue, retry/cancel), even under a single lock.
   The prompt explicitly excludes mechanical `guard(mutex)`/`scoped_guard`
   conversions, a single lock added around one new field, missing-`READ_ONCE` or
   barrier-only diffs, and pure single-threaded logic, math, or ABI changes.

If a user explicitly passes `--stages tla` while `[review.tla]` is disabled or
unconfigured (or alongside `--cheap` or `--stages analysis`), both
`local_review::run_worker` (via `validate_manual_stages`) and
`resolve_analysis_stages_with_options` (via `WorkflowBuilder::try_dynamic_parallel`)
return an error rather than skipping `tla` and exiting cleanly with zero stages
executed. Unknown-only `--stages` or `--stages prior-feedback` with no prior
version context likewise fail rather than reporting a clean review.

### 3.2 Stage-Scoped `run_tlc` Tool & KV-Cache Preservation

Sashiko's parallel analysis stages share an identical `(tools, system)` prefix
to preserve provider prompt caching. Adding `run_tlc` to the shared `ToolBox`
would split the cache prefix for all other stages even when `tla` is skipped.

Instead, `ToolBox::with_extra_tool` creates a lightweight clone that shares the
parent's `Arc<RwLock<HashMap<...>>>` result cache and copies its `Arc`-backed
`ToolRegistry` plus an extra tool, and `StageBuilder::extra_tool` attaches
`RunTlcTool` exclusively to the `tla` stage. Sibling stages continue using the
unmodified shared `Arc<ToolBox>` (zero overhead, byte-identical tool
declarations, and no access to `run_tlc`), while `tla` still benefits from the
shared read-only Git tool cache and caps its turns at `min(max_turns, 25)`.

Deterministic TLC outcomes (`ok_no_error`, `invariant_violation`,
`action_property_violation`, `temporal_violation`, `deadlock`) are eligible for
`ToolBox` caching on normalized arguments (including `CRLF`/bare-`CR` to `LF`
normalization); errors and timeouts (`timeout`, `tlc_error`, `pcal_error`, and
`Err(...)` rejections) are never cached.

### 3.3 Differential `Mode` Check & Stage Guide (`projects/linux/prompts/tla.md`)

`tla` is registered in `ANALYSIS_STAGES` with `guides: &["tla.md"]`,
`uses_commit_log: true`, `optional: true`, and `wants_series_context: false`.
Because `tla.md` is listed in `ANALYSIS_STAGES`, `is_stage_exclusive_guide`
excludes it from non-`tla` stages automatically, and `build.rs` bundles it as
`kernel/tla.md`.

The guide directs the stage to:
- Bail out on turn 1-2 if the coordinator over-triggered.
- Keep models compact and faithful (2-3 actors, <=~10 state variables, <=~12
  actions), capturing actual locks and preconditions from the tree.
- Parameterize `Mode \in {"before", "after"}` (using `git_show` at `<COMMIT>~1`)
  to distinguish violations introduced or exposed by the patch from pre-existing
  ones.
- Audit every step of a counterexample trace against `file:line`, refining the
  model on spurious traces up to `max_calls_per_stage`.
- Never claim `"PROVEN BY TLA+"`; emit ordinary `concerns` with concrete
  code-mapped steps.
- On `ok_no_error`, emit a `dismissed_concern` listing the checked invariants,
  concrete disproving code location(s), and explicit modeling assumptions
  (including that TLC checks a sequentially consistent abstraction).

### 3.4 Adversarial Grounding in `verification` & `post-verification`

Because a flawed model can produce a spurious trace or miss a real bug (as seen
in the pilot's `sched/ext` miss), `TLA_GROUNDING_PLACEHOLDER`
(`{{tla_grounding_section}}`) injects `TLA_GROUNDING_RULES` into Linux
`verification` (both sharded and legacy) and `post-verification` prompts
**only** when `should_include_tla_grounding` holds (i.e., `tla` is active and
selected for the patch, or a concern, dismissal, or cluster carries `tla`
provenance). When `review.tla` is disabled (or not selected and no `tla` items
exist), verification and post-verification prompts stay byte-identical to
baseline. When injected, both stages treat any TLA+/TLC counterexample trace as
an **untrusted candidate interleaving**, never as proof: they must check every
step against actual `file:line` and look for omitted locks or preconditions.
Conversely, a "TLC passed" `dismissed_concern` must never override or silence a
concrete concern raised by another stage.

In addition, `extra_prompt_paths_for_items` excludes `tla.md` (and
`kernel/tla.md`) so verification and post-verification prompts are never
instructed to invoke the `tla`-scoped `run_tlc` tool or emit exploratory JSON,
while `extract_item_stages_and_prompts` keeps `tla.md` in item provenance.

### 3.5 Clean-Review Reuse (`ReviewCoverage`)

Schema migration `029_review_coverage_tla.sql` adds `reviews.tla INTEGER NOT
NULL DEFAULT 0` (additive and idempotent via double-checked `PRAGMA
user_version` and `PRAGMA table_info`). `Reviewer::review_coverage` records
`tla = true` only when the project is Linux, `cheap` is `false`, the stage
selection includes `tla` (or is a full non-combined review), `jar_path` exists
as a regular file on disk, and either `tla` was manually requested or
`diff_is_tla_eligible(diff, max_exec_lines)` holds. `ReviewCoverage::covers`
requires `self.tla == true` whenever the wanted review has `tla = true` or
explicitly requests `tla` in `stages`, preventing `skip_unchanged_clean` from
reusing pre-TLA clean reviews while keeping reuse intact for non-Linux projects,
non-TLA stage subsets, and ineligible patches.

## 4. Security, Sandboxing & Resource Budgets

Because `run_tlc` executes model-generated TLA+ specs inside a JVM, several
layers of defense apply before and during execution:

- **Stock JAR only, no auto-discovery:** `jar_path` must be an explicit
  absolute path configured under `[review.tla]`. Sashiko never auto-discovers
  `tla2tools.jar` or `java` from the working directory, and `CommunityModules`
  must not be placed on the classpath.
- **Untrusted checkout stripping:** Mirroring `strip_untrusted_docs`, whenever
  settings are loaded from inside the reviewed checkout, target repository, or
  reused worktree (without an out-of-tree `--settings` or `SASHIKO_CONFIG`),
  `Settings::strip_untrusted_tla` replaces `review.tla` strictly with values
  parsed from `SASHIKO__REVIEW__TLA__*` environment variables (failing closed
  to the disabled default when absent or invalid) and logs a warning.
- **Static validation before spawning Java:** Normalizes `CRLF` and bare `CR`
  to `LF` before validation and before writing `.tla`/`.cfg` files (so SANY/TLC
  cannot interpret bare `CR` as a line break after a `\*` comment), rejects
  invalid `module_name` (`^[A-Za-z][A-Za-z0-9_]{0,63}$`), oversized inputs
  (`tla_source` > 128 KiB, `cfg_source` > 16 KiB), NUL bytes, any non-whitespace
  preamble before the single `---- MODULE <name> ----` header, any inline or
  extra `MODULE` header outside strings/comments, missing trailing `====`,
  unterminated string literals (including inside PlusCal blocks) or nested
  `(* ... *)` comments, any `EXTENDS` outside the
  strict allowlist (`Naturals`, `Integers`, `Reals`, `Sequences`, `FiniteSets`,
  `Bags`, `Peano`, `TLC`, `ProtoReals`), any `INSTANCE` / `LOCAL INSTANCE`
  outside comments or inside PlusCal blocks, token-level disallowed directives
  anywhere in `cfg_source` (`POSTCONDITION`, `POSTCONDITIONS`, `_PERIODIC`,
  `_POSSIBLE`, `_RL_REWARD`, unknown leading-underscore keywords `_[A-Z0-9_]*`,
  module keywords, and module-scoped `<- [Mod]` overrides), and forbidden
  external, stateful, or non-deterministic modules/operators (`IOUtils`,
  `IOExec*`, `IOEnv*`, `Serialize`, `Deserialize`, `ndSerialize`,
  `JsonSerialize`, `JsonDeserialize`, `ndJsonSerialize`, `ndJsonDeserialize`,
  `FileToString`, `JavaTime`, `TLCExt`, `TLCGet`, `TLCSet`, `TLCGetOrDefault`,
  `TLCGetSet`, `TLCBuiltInOverrides`, `Print`, `PrintT`, `RandomElement`,
  `RandomSetOfSubsets`, `RandomSubset`, `Randomization`, `CommunityModules`,
  `Toolbox`, `RealTime`, `SequencesExt`, `FiniteSetsExt`, `BagsExt`, `CSV`,
  `Json`, `Folds`, `Functions`, `SVG`, `Statistics`, `VectorClocks`,
  `DyadicRationals`, `Bitwise`, `_TLCTrace*`, `_JsonTrace*`, `_CBORTrace`,
  `_DotTrace`, `_Possible`, `_TLAPlusCounterExample`, `_TLCActionTrace`,
  `_TLCTESpec`) in raw `.tla` and `.cfg` text (including PlusCal blocks). After
  optional PlusCal translation (`pcal.trans -nocfg`), the translated `.tla` file
  is read with a `MAX_TLA_SOURCE_BYTES + 1` cap and re-checked before running
  `tlc2.TLC`.
- **Subprocess isolation:** Spawns `java_binary` directly via
  `tokio::process::Command` (never `sh -c`) inside a private `tempfile::TempDir`
  containing dedicated `meta/` and `tmp/` subdirectories, with `env_clear()`
  preserving only `LANG=C.UTF-8` and (when `java_binary` is not absolute)
  `PATH`. Provider keys, `SASHIKO_*`, and `_JAVA_OPTIONS` are never inherited.
- **RAM, CPU, time, and call budgets (analytical expectations):**
  - Per-JVM heap capped via `-Xms` (<=64 MiB) / `-Xmx{max_heap_mb}m` (default
    512 MiB, range `64..=4096`), `-XX:+UseParallelGC`, and
    `-XX:ActiveProcessorCount={workers}` (default 2, range `1..=8`).
  - Wall-clock `timeout_secs` (default 30s, range `1..=120`; PlusCal capped at
    `min(15s, timeout_secs)`) enforced with `capped_output_with_timeout_and_limit`
    using a dedicated process group (`process_group(0)`), `kill_on_drop`, and
    `SIGKILL` of the entire process group on timeout or cancellation. When the
    daemon cancels, times out, budget-stops, or shuts down an in-flight
    `sashiko worker` subprocess (via `Reviewer::shutdown` cancelling
    `worker_stopping` and waiting on active workers before cancelling
    `stopping`), `run_review_tool_with_cmd_and_overrides` isolates each worker
    with `process_group(0)` on Unix, `terminate_worker_child` sends `SIGTERM`
    first (up to a 2s grace window) before escalating to `SIGKILL`, and
    `Commands::Worker` enables `exit_on_interrupt(None)` so
    `shutdown_live_groups()` and `cleanup_live_tempdirs()` (cloning
    `LIVE_TEMPDIRS` and unregistering each path only after deletion succeeds,
    offloaded via `finish_blocking` in `shutdown_providers` and included in
    `emergency_cleanup` on a second signal) run on interrupt or shutdown, while
    a local `WorkerUnwindCleanup` drop guard handles top-level worker unwinds
    without running inside the global panic hook. Scratch directory creation/removal and `jar_path` checks run off Tokio worker
    threads (`spawn_blocking` / `tokio::fs::metadata`), with bounded retry on
    removal.
  - Output capped at 1 MiB raw capture and truncated to 10,000 bytes (head plus
    tail on UTF-8 char boundaries) so both the error header and counterexample
    trace survive.
  - `max_calls_per_stage` (default 6, range `1..=20`) enforced per `tla` stage
    via `AtomicUsize` on accepted invocations.
  - `max_concurrency` (default 2, range `1..=16`) enforced per process via a
    shared `Arc<tokio::sync::Semaphore>`. In `sashiko review`, series patches
    run concurrently via `buffer_unordered(concurrency)` and share one
    semaphore. In daemon mode, the daemon spawns one `sashiko worker`
    subprocess per active patchset review, each with its own semaphore, and a
    turn can dispatch parallel tool calls concurrently, so the daemon-wide peak
    is up to `review.concurrency * max_concurrency` JVMs; a cross-process lock
    (such as `flock`) can be added in a follow-up for memory-tight hosts.

## 5. Feature Profiles & Rollout

- **`--no-default-features` compatibility:** `src/toolbox/tla.rs` uses only
  unconditional dependencies (`tokio`, `tempfile`, `regex`, `serde`,
  `serde_json`, `anyhow`, `async-trait`, and `toolbox::command`), so it builds
  identically under `--no-default-features`, `--features cache`, and
  `--all-features`.
- **Default-off config, selective production rollout:** `Settings.toml` keeps
  `enabled = false` so local CLI users without Java are unaffected. `Dockerfile`
  installs `openjdk-17-jre-headless` (`--no-install-recommends`) and stock
  `tla2tools.jar` `v1.8.0` at `/opt/sashiko/tla2tools.jar` (SHA-256 verified,
  mode `0444`). `deployment/sashiko.dev/base/app/sashiko-k8s.yaml` enables TLA+
  via `SASHIKO__REVIEW__TLA__ENABLED=true`,
  `SASHIKO__REVIEW__TLA__JAR_PATH=/opt/sashiko/tla2tools.jar`, and
  `SASHIKO__REVIEW__TLA__MAX_CONCURRENCY=1` (capping worst-case concurrent JVMs
  at 36 across `SASHIKO__REVIEW__CONCURRENCY=36` workers instead of 72).
  `gcc.sashiko.dev` and `sashiko.sashiko.dev` remain untouched. Setup
  instructions live in `docs/configuration.md`.
