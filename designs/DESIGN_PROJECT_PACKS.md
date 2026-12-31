# Design: Project Packs, Overlays, and Shared Patch-Review Convergence

## 1. Overview & Problem Statement

Sashiko currently supports eight projects (`linux`, `sashiko`, `gcc`, `qemu`,
`zephyr`, `e2fsprogs`, `llvm`, and `binutils-gdb`) behind a closed `ProjectId`
enum referenced across 32 files in `src/` and eight patch-review workflow
modules under `src/workflows/*_patch_review.rs`.

Those eight workflow files total **20,599 lines**:

| Module | Lines | Notable workflow differences |
|---|---:|---|
| `linux_patch_review.rs` | 8,344 | `coordinator` + `SwarmBoard`, `related_preexisting`, `kernel_threat_model`, `lkml_inline` |
| `sashiko_patch_review.rs` | 2,110 | Unconditional `summary` stage (`skip_if` instead of `early_exit_if`), `plain_bullets` |
| `zephyr_patch_review.rs` | 1,785 | No `deduplication`, no `verification_shards`, no `prior_feedback`, no `prior_attribution`, `plain_bullets` |
| `qemu_patch_review.rs` | 1,764 | No `deduplication`, no `verification_shards`, no `prior_feedback`, `plain_bullets` |
| `binutils_gdb_patch_review.rs` | 1,721 | `deduplication` + `verification_shards` + `prior_feedback` + `prior_attribution`, `lkml_inline` |
| `llvm_patch_review.rs` | 1,683 | `deduplication` + `verification_shards` + `prior_feedback` + `prior_attribution`, `markdown_pr` |
| `gcc_patch_review.rs` | 1,673 | `deduplication` + `verification_shards` + `prior_feedback` + `prior_attribution`, `lkml_inline` |
| `e2fsprogs_patch_review.rs` | 1,519 | `deduplication` + `verification_shards` + `prior_feedback` + `prior_attribution`, `lkml_inline` |

The seven non-Linux modules account for **12,255 lines** (~60% of the total),
even though the original "fork per project" decision in
`designs/DESIGN_MULTI_PROJECT_REVIEW.md` has already eroded underneath:

- **Shared state and engine:** All seven non-Linux workflows already alias
  `LinuxPatchReviewState` and reuse `AnalysisStage`, `ConsolidationStage`,
  `build_combined_analysis_stage`, `deduplication_stage_with_effort`,
  `verification_shards`, `prior_feedback`, and `prior_attribution` from
  `src/workflows/linux_patch_review.rs`.
- **Already data-driven subsystems:** Maintainer notes (`maintainers/*.md` in
  `src/notes/maintainer_notes.rs`) already use TOML `+++` frontmatter (`title`,
  `paths`, `symbols`). Code notes (`notes/profile.toml` in
  `src/notes/profile.rs` and `src/notes/select.rs`) are already driven by
  declarative profiles and manifests.
- **Accidental drift from forking:** `qemu` and `zephyr` never picked up
  `deduplication`, `verification_shards`, or `prior_feedback` (and `zephyr`
  also lacks `prior_attribution`); only `linux` gained `coordinator` +
  `SwarmBoard`; `validate_concerns_output` is implemented seven separate times
  (Zephyr imports QEMU's copy).

This structure blocks two practical adoption scenarios without maintaining an
external fork of Sashiko:

1. **Private overlays on an existing built-in project:** An operator running an
   internal Linux fork (or an internal QEMU/LLVM/etc. fork) wants private
   maintainer notes, generated code notes for proprietary drivers, internal
   review rules, or extra exploratory stages that cannot be published upstream,
   while still running stock upstream `sashiko` binaries and receiving upstream
   improvements.
2. **Standalone non-public or custom projects:** A team wants to review an
   internal C/C++/Rust/Go/service codebase with custom exploratory stages,
   prompts, code notes, and benchmarks using stock upstream `sashiko`, with zero
   Rust edits.

This document specifies a **Built-in Engine + Project Pack / Overlay** design
that solves both scenarios without turning Linux-specific Rust heuristics into
a DSL or bytecode.

---

## 2. Goals & Non-Goals

### 2.1 Goals

- Support external **project packs** — both standalone custom projects and
  **overlays** extending a built-in base (`extends = "<builtin>"`) — selected
  via `--project-dir <path>`, `SASHIKO_PROJECT_DIR`, or `[project].pack`.
- Converge the seven non-Linux patch-review workflows onto a single
  parameterized `PatchReviewWorkflow` built from the exact same pack format
  (still compiled into the binary for zero-config UX, continuously exercising
  the pack interface in CI).
- Preserve all Linux-specific Rust subsystems intact (`MAINTAINERS` parsing,
  `baseline.rs` maintainer-tree heuristics, `kernel_threat_model`,
  `related_preexisting`, `linux_bug`, `linux_scan`, `coordinator` +
  `SwarmBoard`) so packs with `extends = "linux"` inherit them automatically.
- Support **additive overlays** (`.append.md` prompt hooks, additive
  `maintainers/*.md`, layered code-notes sets, merged `bugs_access.toml` and
  `mailing_lists.toml`, stage add/disable/override) so internal forks never need
  to fork upstream prompt files.
- Keep the **protocol skeleton** (JSON output contracts, `source_ids`, `side`,
  `PC*`/`PD*` prior-feedback IDs, `authority_evidence`, Category 1a/1b/2 rules,
  validators, and reducers) owned by Sashiko core so upstream engine upgrades
  do not silently break external packs.
- Enforce strict separation between portable **Project Pack** definitions and
  operator-owned **Instance Settings** (`Settings.toml` / environment).

### 2.2 Non-Goals

- Translating Linux-specific Rust heuristics (`baseline.rs` rules for `tip.git`,
  `akpm/mm`, `gregkh/staging`, `infradead.org/nvme`, `iwl-net`/`iwl-next`,
  `objtool`, `stable/linux-*.y`; `maintainers.rs`; `linux_bug.rs`;
  `linux_scan.rs`) into a DSL, bytecode, or external scripts.
- Arbitrary programmable workflow DAGs, custom per-stage JSON schemas, or
  custom reducers/validators defined in TOML.
- Executable parser hooks, baseline hooks, or build/test commands inside a
  project pack.
- Multi-tenancy (one process and one database continue to serve one project).
- Multi-repo superproject workspaces (such as Zephyr `west.yml` or Android
  `repo`) and new forge clients (Gerrit, Bitbucket, Azure DevOps) — those
  remain separate core features.

---

## 3. Architecture: Built-in Engine + Pack / Overlay

Instead of making every project-specific behavior data-driven, a project is
modeled by two distinct concepts:

- **`slug` (`ProjectSlug`):** Any validated lowercase identifier matching
  `[a-z0-9][a-z0-9-]{0,63}`. Used for CLI display, database stamping
  (`meta.project`), public bug IDs (`<slug>-<uuid>`), and audit tool names
  (`sashiko:<slug_underscore>_patch_review`, `sashiko:<slug_underscore>_bug`).
- **`base` (`Option<BuiltInProject>`):** Optional reference to a compiled-in
  project (`Linux`, `Sashiko`, `Gcc`, `Qemu`, `Zephyr`, `E2fsprogs`, `Llvm`,
  `BinutilsGdb`). Built-in projects set `base = Some(self)`. External overlays
  set `extends = "<builtin>"`. Standalone custom projects leave `extends`
  unset (`base = None`).

```mermaid
flowchart TD
    Base["Built-in Base Pack (optional, e.g. linux)"] --> Merge["ProjectPack Resolver"]
    Ext["External Pack / Overlay (--project-dir / project.pack)"] --> Merge
    Merge --> Spec["Merged ProjectSpec + ProtocolSpec"]
    Merge --> Prompts["PromptLayer (replace + .append.md + additive notes)"]
    Merge --> Notes["Layered Code Notes (base set + overlay set)"]
    Spec --> Workflow["Shared PatchReviewWorkflow"]
    Prompts --> Workflow
    Notes --> Workflow
    Base --> RustCaps["Built-in Rust Capabilities (gated by base)"]
    RustCaps --> Workflow
    Op["Operator Settings.toml / env (secrets, AI, DB, ACLs, local_exec)"] --> Runtime["Sashiko Daemon / Local Review"]
    Workflow --> Runtime
```

### 3.1 Pack Directory Layout

#### Standalone custom project (`extends` omitted)

```text
acme-service-pack/
  project.toml                   # metadata, upstream, trailers, maintainers, release_tags
  protocol.toml                  # planner, stages, toggles, report_format
  mailing_lists.toml             # optional: tracked lists & baseline rules
  bugs_access.toml               # optional: subsystem access/embargo grants
  prompts/
    system.md                    # persona + project framing (wrapped by core skeleton)
    review-core.md
    severity.md
    false-positive-guide.md
    report-template.md           # or inline-template.md / github-summary-template.md
    stages/
      goal.md
      implementation.md
      execution-flow.md
      api-compat.md              # any project-defined exploratory stages
      verification-domain.md     # domain overlay injected into core verification skeleton
      post-verification-domain.md
      report-domain.md
      schema-examples.md         # optional JSON examples for concern schema
    guides/                      # optional stage-exclusive guides
    maintainers/                 # *.md with +++ paths/symbols frontmatter
    notes/
      profile.toml               # units, languages, agenda, history
      agenda/
      <set>/manifest.json + units/*.md
  benchmarks/                    # *.json suites for measuring pack quality
```

#### Private overlay on an internal Linux fork (`extends = "linux"`)

Only what is private lives in the overlay directory (which can live in its own
private repository):

```text
acme-linux-overlay/
  project.toml                   # id = "acme-linux", extends = "linux"
  protocol.toml                  # optional: add/override/disable stages, toggle flags
  bugs_access.toml               # optional: additive grants / overrides
  mailing_lists.toml             # optional: internal lists / overrides
  prompts/
    review-core.append.md        # appended to upstream kernel/review-core.md
    false-positive-guide.append.md
    stages/
      security.append.md         # extra internal security checks on top of upstream
      internal-abi.md            # brand-new private exploratory stage
    maintainers/
      acme-net-driver.md         # loaded alongside all upstream Linux notes
      networking.append.md       # extra bullets appended to upstream networking.md
    notes/
      acme-drivers/              # generated code notes for ONLY internal drivers
        manifest.json
        units/*.md
  benchmarks/
    internal_bugs.json           # private regression suite
```

### 3.2 `project.toml` Schema

All structs use `#[serde(deny_unknown_fields)]` so typos fail loudly at load
time. For overlays (`extends` set), every field except `schema_version` and
`id` is optional and inherits from the base pack when omitted.

```toml
schema_version = 1
id = "acme-service"              # ProjectSlug: [a-z0-9][a-z0-9-]{0,63}
extends = "linux"                # Optional: built-in project name
display_name = "Acme Service"
mainline_branch = "main"         # Default single mainline branch
mainline_branches = ["main"]     # Optional ordered list (subsumes e2fsprogs_branch_order)
trusted_bots = ["ci-bot@acme.internal"]
ignore_files = [".gitignore", "vendor/"]
threat_model_path = "SECURITY.md" # Optional in-tree doc loaded from mainline ref

[upstream]
url = "https://github.com/acme/service.git"
seed = { mirror = "https://mirror.acme.internal/service.git" } # or { bundle = "..." } or omitted
url_hints = ["acme/service"]

[maintainers]
format = "none"                  # "none" | "linux" | "zephyr_yaml" | "codeowners" | "toml"
path = "MAINTAINERS"             # In-tree path read from trusted mainline ref

[trailers]
require_signed_off_by = false
allow_single_word_name = false
check_fixes_sha = true
allow_bug_id_prefix = true       # Accept "Fixes: <slug>-<uuid>"
synthesized_root_commit = ""     # Optional root SHA (Linux: 1da177e4c3f41524e886b7f1b8a0c1fc7321cac2)

[[release_tags]]
regex = "^v(\\d+\\.\\d+\\.0)$"
label = "v$1"

[bug_pipeline]                   # Optional overrides for generic bug triage / markdown
role = "You are a senior maintainer of Acme Service..."
audience = "Name the RPC handler or worker path triggering the defect."
examples = "..."
```

### 3.3 `protocol.toml` Schema

The protocol follows Sashiko's established review pipeline shape:

```text
planner/coordinator
  -> parallel exploratory stages (or --cheap combined single pass)
  -> [deduplication]
  -> verification (sharded when >10 clusters)
  -> parallel post-verification (batched by severity)
  -> [related_preexisting]       (Linux base only today)
  -> [prior_attribution]         (when prior_feedback enabled)
  -> report
  -> [summary]                   (unconditional via skip_if instead of early_exit_if)
```

```toml
schema_version = 1
planner = "simple"               # "simple" | "coordinator"
swarm_board = false              # Enable SwarmBoard when planner = "coordinator"
deduplication = true
prior_feedback = true
related_preexisting = false      # Linux base only until bug DB links are generalized
summary_stage = false            # When true, uses skip_if so summary runs even with 0 findings
series_context = "follow_up"     # "follow_up" | "preceding_and_follow_up"
report_format = "plain_bullets"  # "lkml_inline" | "plain_bullets" | "markdown_pr"
report_template = "report-template.md"

# Overlay-only controls:
disable_stages = []              # Inherited stage names to drop

[[stages]]
name = "goal"
short = "Goal Analysis"
optional = false
uses_commit_log = true
wants_series_context = true
guides = []                      # Optional files under prompts/guides/
prompt = "stages/goal.md"
planner_description = "High-level intent, design alignment, and commit message quality"

[[stages]]
name = "api-compat"
short = "API Compat"
optional = true
uses_commit_log = true
wants_series_context = true
guides = []
prompt = "stages/api-compat.md"
planner_description = "Wire protocol, RPC schema, and public API backward compatibility"

# Overlay-only: alter metadata of an inherited stage without repeating its prompt.
[[stage_overrides]]
name = "security"
optional = false
```

### 3.4 Protocol Skeleton vs. Domain Overlay

Inspecting the existing workflows shows that `STAGE_VERIFICATION_INSTRUCTION`,
`STAGE_POST_VERIFICATION_INSTRUCTION`, and `STAGE_JSON_SCHEMA_EXAMPLE` mix two
different concerns:

1. **Core protocol invariants (owned by Sashiko Rust code):**
   - Exact JSON output schemas (`concerns`, `dismissed_concerns`,
     `inconclusive_concerns`, `findings`).
   - Lineage and routing fields (`source_ids`, `side: "PARENT" | "REVISION"`,
     `preexisting`, `PC*` / `PD*` prior-feedback IDs, `authority_evidence`,
     `ContributorAuthority` rules).
   - Symmetrical proof bar, Category 1a / 1b / 2 classification invariants, and
     `SwarmBoard` neutrality rules.
   - Structural validators and reducers.
2. **Domain overlays (owned by the pack):**
   - System prompt persona and threat framing (`prompts/system.md`).
   - Per-stage exploratory instructions (`prompts/stages/<name>.md`).
   - Domain-specific verification/post-verification rules, title prefix
     conventions (e.g., `libext2fs:`, `virtio:`), and noise-discard rules
     (`prompts/stages/verification-domain.md`,
     `prompts/stages/post-verification-domain.md`).
   - Report domain instructions (`prompts/stages/report-domain.md`), report
     template, and JSON schema examples (`prompts/stages/schema-examples.md`).

Keeping the protocol skeleton in Rust guarantees that when Sashiko evolves
verification contracts (such as adding `authority_evidence` or `source_ids`),
existing external packs automatically inherit the updated invariants instead of
silently failing validation or losing safety guarantees.

`schema_version` in both TOML files provides an explicit compatibility gate so
future breaking pack changes fail fast with an actionable error.

---

## 4. Overlay & Merge Semantics (`extends = "<builtin>"`)

When an external pack specifies `extends = "<builtin>"`, Sashiko loads the
compiled-in base pack first and layers the overlay on top using deterministic,
documented rules.

### 4.1 Prompts (`PromptLayer`)

Replace single-`base_dir` lookup in `src/workflow/prompt.rs` with an ordered
`PromptLayer` chain `[base, overlay]`:

- **Exact path replacement:** If `overlay/prompts/<relpath>` exists, it
  replaces `base/prompts/<relpath>`.
- **Additive append (`<stem>.append.md`):** If
  `overlay/prompts/<dir>/<stem>.append.md` exists, its contents are appended
  (separated by a blank line) after `base/prompts/<dir>/<stem>.md` (or after
  the replacement if both exist). This covers `review-core.append.md`,
  `false-positive-guide.append.md`, `severity.append.md`,
  `stages/security.append.md`, and `maintainers/networking.append.md`.
- **Additive directories:** Files under `prompts/maintainers/*.md` and
  `prompts/guides/*.md` are unioned by relative filename (with replacement and
  `.append.md` rules applied per file). A private driver note such as
  `maintainers/acme-net-driver.md` is loaded alongside every upstream Linux
  maintainer note whose trigger matches.
- **Safety:** Every relative path in `@include(...)`, stage `guides`, and
  `prompt` fields passes through `sanitize_guide_name()` / strict normal-path
  checks (Section 6.2). Directives inside included or variable-substituted
  content remain ignored (preserving `Segment::Template` vs
  `Segment::Included`).

### 4.2 Stages

1. Start with the ordered `[[stages]]` list from `base/protocol.toml`.
2. Remove any stage listed in `overlay.disable_stages`.
3. Apply `[[stage_overrides]]` to matching inherited stages (updating
   `short`, `optional`, `uses_commit_log`, `wants_series_context`, `guides`,
   `prompt`, or `planner_description`).
4. For each `[[stages]]` entry in `overlay/protocol.toml`:
   - If `name` matches an existing stage, replace that stage's definition.
   - Otherwise append it to the stage list.
5. Prompt resolution for each stage applies `PromptLayer` (so adding
   `prompts/stages/<name>.append.md` extends an inherited stage even without
   listing it in `protocol.toml`).

Validation fails if a stage name is duplicated, invalid, or if `disable_stages`
or `stage_overrides` references a stage that does not exist in the base.

### 4.3 Code Notes — Layered Sets (`src/notes/select.rs`)

Today `src/notes/select.rs::choose_set()` selects a **single** notes set
(`notes/<set>/manifest.json`) whose revision is the newest ancestor of the
patch's baseline. For an internal Linux fork that generates notes only for its
proprietary drivers, single-set selection would shadow and drop all upstream
Linux notes (`6.18`, `7.3`).

To fix this cleanly:

- Keep `load_sets()` and `choose_set()` unchanged per layer.
- Select up to one active set from each layer independently:
  - `base_set = choose_set(repo, load_sets(base_dir), baseline)`
  - `overlay_set = choose_set(repo, load_sets(overlay_dir), baseline)`
- Merge the selected sets at review time:
  - Union units by slug; if both layers define the same slug, the overlay unit
    wins.
  - Union symbol-to-unit indices when ranking `UsedSymbols` matches so internal
    notes referencing upstream helpers (and vice versa) rank properly.
- Record both set names in `<code_notes>` metadata and `review_map` lineage so
  provenance stays explicit.

### 4.4 `bugs_access.toml` and `mailing_lists.toml`

- **`bugs_access.toml`:** Load base grants (if any), then append overlay grants.
  Section-level `replace_paths` / `replace_emails` semantics in
  `src/bugs_access.rs` already express overrides cleanly.
- **`mailing_lists.toml`:** Deep-merge `[defaults]` and per-list tables by
  normalized list address; overlay keys override base keys, while unlisted
  upstream lists remain inherited unless explicitly muted (`mute_all = true` or
  `track = false`).

### 4.5 Runtime Fingerprinting & Cache Invalidation

Today `prompt_bundle_revision()` in `src/prompt_bundle.rs` hashes only
`CORE_BUNDLE_FINGERPRINT` and linked `NOTES_BUNDLES` crates. Editing a prompt
in an external pack or overlay would not invalidate cached prompt installs,
`ai.response_cache`, or `skip_unchanged_clean`.

For any loaded `ProjectPack`, compute a deterministic composite revision:

```text
effective_revision = hash(base_bundle_revision_or_none, pack_files_fingerprint)
```

where `pack_files_fingerprint` hashes every file under the external pack
directory (sorted relative path + bytes, skipping `.git` and `*.facts.json`,
matching `src/prompt_fingerprint.rs`). Use `effective_revision` for:

- Cache directory naming (`$XDG_DATA_HOME/sashiko/prompts/<effective-rev>/`)
  when materialized,
- `ai.response_cache` keys,
- `skip_unchanged_clean` reuse checks,
- Benchmark and review provenance metadata.

---

## 5. Core Subsystem Convergence Details

### 5.1 Workflow Engine Lifetime Lift (`src/workflow/`)

`src/workflow/{graph.rs, stage.rs, events.rs, engine.rs}` currently require
`&'static str` for stage names, workflow names, and early-exit reasons. Runtime
packs load stage names from `protocol.toml`, so those fields move to
`Cow<'static, str>` (keeping zero-allocation static strings for built-in stages
and owned strings for external stages).

### 5.2 Unified `PatchReviewWorkflow`

Parameterize a single `build_patch_review_workflow(spec: &ResolvedProtocol)`
over the seven axes that actually differ across the current eight workflows:

1. **Exploratory stages** (`Vec<ResolvedAnalysisStage>`).
2. **Planner mode** (`Simple` JSON planner vs. `Coordinator` + `SwarmBoard`).
3. **Pipeline toggles** (`deduplication`, `prior_feedback`,
   `related_preexisting`, `summary_stage`).
4. **Report format preset** (`lkml_inline`, `plain_bullets`, `markdown_pr`),
   each with its shared validator and feedback formatter (deduplicating the
   existing `validate_inline_format`, `validate_qemu_report_format`, and
   `validate_github_summary_format`).
5. **Pre-LLM context hooks** (`fixes_check` trailer policy, `threat_model_path`,
   `series_context` mode).
6. **Prompt overlays** (loaded via `PromptLayer`).
7. **Project metadata** (`slug`, `display_name`, `mainline_branches`,
   `upstream`, `trusted_bots`, `release_tags`, `ignore_files`).

`validate_concerns_output` lives once in shared code instead of seven copies.
Migrating `qemu` and `zephyr` onto this shared builder also closes their
existing feature drift (`deduplication`, `verification_shards`,
`prior_feedback`, `prior_attribution`).

### 5.3 Dynamic Attribution in `src/db.rs`

`src/db.rs` currently contains hardcoded 8-branch SQL `CASE WHEN` statements
(around lines 5787-5800 and bug claim queries) inferring
`sashiko:<project>_patch_review` and `sashiko:<project>_bug` from `bugid`,
`slug`, `mr_url`, and `meta.project`. Any unknown project silently falls back
to `'sashiko:linux_patch_review'` or `'sashiko:linux_bug'`.

Fix:

- Always persist explicit `audit_tool` on insert/link using the active
  `ProjectSlug` (`sashiko:<slug_underscore>_patch_review` /
  `sashiko:<slug_underscore>_bug`).
- In SQL fallback expressions where legacy rows lack an explicit tool name,
  derive the name from `(SELECT value FROM meta WHERE key = 'project')` via
  `'sashiko:' || REPLACE(value, '-', '_') || '_patch_review'` (and `_bug`),
  defaulting to `linux` only when `meta.project` is absent.
- Relax `Database::ensure_project_stamp` (`src/db.rs:3834`) to take
  `&ProjectSlug`.

### 5.4 Runtime `severity.md` (`src/prompt_bundle.rs`)

`severity_guide(project)` currently returns `&'static str` by scanning
`PROMPT_BUNDLE_FILES`. Replace it with a runtime lookup on `ProjectPack`
returning `Cow<'static, str>` (or `String`), falling back to the compiled-in
bytes for unmodified built-in packs.

### 5.5 `MAINTAINERS` & Baseline Resolution (`src/maintainers.rs`, `src/baseline.rs`)

- **Unify the two parsers:** `BaselineRegistry::parse_maintainers` in
  `src/baseline.rs` duplicates a subset of `MaintainersIndex` in
  `src/maintainers.rs`. Reuse `MaintainersIndex` so both subsystem attribution
  and baseline lookup share one parser.
- **Parameterize top-of-trunk loading:** Replace hardcoded
  `TOP_OF_TRUNK_REFS` (`src/maintainers.rs:1218-1223`) with the project's
  configured mainline remote, branch, and `maintainers.path`.
- **Keep Linux heuristics in Rust:** The specialized heuristics in
  `src/baseline.rs` (`akpm/mm`, `gregkh/staging`, `infradead.org/nvme`,
  `tip.git` `/core`+`/urgent`, `iwl-net`/`iwl-next`, `objtool`, `linux-next`,
  `stable/linux-*.y`) remain in Rust and run whenever
  `spec.base == Some(BuiltInProject::Linux)`.
- **Standalone baseline path:** Projects with `base != Some(Linux)` use the
  already-generic mechanisms: `base-commit:` trailers, `mailing_lists.toml`
  `[[list.baselines]]` (`url`, `branches`, `branch_patterns`, `paths`,
  `subject_prefixes`), `[[git.custom_remotes]]`, and `mainline_branches`
  (which subsumes `e2fsprogs_branch_order`).
- **Additional `maintainers.format` parsers (P5):** The internal
  `MaintainerSection` model is already project-agnostic, so `zephyr_yaml`
  (`MAINTAINERS.yml`), `codeowners` (`.github/CODEOWNERS`), and `toml`
  (declarative subsystem map) can plug in cleanly later as built-in Rust
  parsers without any external script execution. Note that `CODEOWNERS` names
  handles/teams rather than email addresses or `T:` trees, so it covers
  subsystem tagging and code-notes units rather than email sign-in eligibility.

### 5.6 Remaining `ProjectId` Call Sites

| Module | Change |
|---|---|
| `src/worker/fixes_check.rs` | Drive `Signed-off-by`, mononym policy, `Fixes:` SHA verification, `<slug>-<uuid>` bug IDs, and optional `synthesized_root_commit` from `[trailers]`. |
| `src/threat_model.rs` | Parameterize `THREAT_MODEL_PATH` from `project.threat_model_path` (keeping `Documentation/process/threat-model.rst` for Linux). |
| `src/server.rs:932-980` | Replace `match ProjectId` in `release_tag_display_label` with compiled `[release_tags]` regex/label rules from `project.toml`. |
| `src/workflows/linux_bug.rs` | Retain all built-in base arms; add a generic fallback driven by `display_name`, `slug`, and optional `[bug_pipeline]` overrides. |
| `src/bug_markdown.rs` | Retain Linux/Sashiko trailer conventions via `base`; add a clean generic fallback using `display_name`, `slug`, and `[trailers]`. |
| `src/notes/cli.rs:196-202` | Keep `C`, `Cpp`, `Rust` defaults; allow non-hardcoded language names in agenda derivation (P5) so Go/Python/TypeScript repos can generate code notes. |
| `src/scan.rs` | Remains enabled for `base == Some(BuiltInProject::Linux)` (including internal Linux overlays). Generalizing `sashiko scan` to standalone projects is deferred. |

---

## 6. CLI, Configuration & Security Boundaries

### 6.1 Selection & Validation

Project selection precedence (first match wins):

1. `--project-dir <path>` (CLI) -> loads external pack (and its `extends` base, if any)
2. `SASHIKO_PROJECT_DIR=<path>` (env)
3. `[project].pack = "<path>"` in the resolved `Settings.toml`
4. `--project <name>` (CLI) / `SASHIKO_PROJECT=<name>` (env) / `[project].kind` (config) -> built-in pack
5. Default: built-in `linux`

Existing consistency guards remain intact:

- If `[project].kind` is set and disagrees with the resolved pack's `id` (and
  `extends`), fail startup naming both values.
- `meta.project` DB stamp refuses to open a database created for a different
  `slug`.

Add a new offline linting subcommand:

```text
sashiko project validate <dir>
```

It validates `project.toml` and `protocol.toml` strictly, verifies `extends`
exists, checks every referenced file/guide path for safety and existence,
parses all `maintainers/*.md` frontmatter and `notes/profile.toml`, verifies
`mailing_lists.toml` / `bugs_access.toml` merge cleanly, and prints the
resolved stage table, report format, and active code-notes sets.

### 6.2 Security Boundaries

1. **Operator settings vs. project pack:** Secrets (`smtp.password`,
   `forge.api_token`, `forge.webhook_secret`, `server.jwt_secret`),
   infrastructure (`database.url`, `server.host`/`port`, `server.acl`,
   `git.repository_path`, `review.worktree_dir`), AI provider routing
   (`[ai]`, `codex_cli.fallbacks`), delivery modes (`smtp.dry_run`,
   `forge.post_mode`), and `review.local_exec*` live **exclusively** in
   operator `Settings.toml` / environment variables — never in a project pack.
   Existing `strip_untrusted_local_exec` and `strip_untrusted_codex_fallbacks`
   protections in `src/settings.rs` remain unchanged.
2. **Path traversal protection:** Every path referenced in `project.toml`,
   `protocol.toml`, `@include(...)`, or `guides` must consist strictly of
   `Component::Normal` segments, reject `..`, backslashes, and NUL bytes, and
   canonicalize inside the owning pack root (rejecting symlinks that escape
   the pack directory).
3. **Untrusted PR isolation:** In daemon or CI modes, packs and overlays are
   loaded only from operator-configured trusted paths (and in-tree files such
   as `MAINTAINERS` or `threat_model_path` are read from the trusted mainline
   ref, never from a reviewed PR head). A reviewed patch cannot modify prompts,
   disable stages, or grant itself `bugs_access` / `MAINTAINERS` permissions.
4. **Remote URL validation:** Any `upstream.url`, `seed`, or
   `mailing_lists.toml` baseline URL declared by a pack must pass the existing
   scheme allowlist (`https://` or `git://` only) and SSRF host blocklist.
5. **No code execution:** Packs contain only declarative TOML, markdown, JSON
   manifests/benchmarks — never executable hooks, shell scripts, or build
   commands.

---

## 7. Phased Implementation Plan

Each phase ships independently and leaves existing deployments unchanged.

| Phase | Scope | Verification |
|---|---|---|
| **P1** | Lift `&'static str` stage/workflow/event names to `Cow<'static, str>` in `src/workflow/`. Implement shared `PatchReviewWorkflow` and `validate_concerns_output` / report validators. Migrate the 7 non-Linux `*_patch_review.rs` modules onto it (fixing drift in QEMU/Zephyr). | `make check-pr`; unit tests asserting stage tables, validators, and graph shapes for all 8 projects. |
| **P2** | Express the 7 non-Linux projects as `projects/<name>/project.toml`, `protocol.toml`, and `prompts/stages/*.md` (still bundled via `build.rs`). Keep `linux_patch_review.rs` unchanged until validated against Linux benchmarks. | `make check-pr`; `sashiko project validate` over all first-party packs; bundle integrity tests. |
| **P3** | Replace closed `ProjectId` with `ProjectSlug` + `Option<BuiltInProject>`. Fix hardcoded SQL `CASE` blocks in `src/db.rs`. Move `severity_guide()` to runtime lookup. Add pack fingerprinting to prompt cache, `ai.response_cache`, and `skip_unchanged_clean`. Parameterize `fixes_check`, `threat_model`, `server.rs` release tags, `linux_bug.rs`, and `bug_markdown.rs` with generic fallbacks. Unify `BaselineRegistry::parse_maintainers` onto `MaintainersIndex`. | `make check-pr`; DB tests verifying dynamic `audit_tool` attribution for an arbitrary slug; cache invalidation test. |
| **P4** | Implement external pack & overlay loading (`--project-dir`, `SASHIKO_PROJECT_DIR`, `[project].pack`), `extends` resolution, `PromptLayer` (replace + `.append.md` + additive dirs), layered code-notes sets in `src/notes/select.rs`, merged `bugs_access.toml` / `mailing_lists.toml`, `sashiko project validate`, and `docs/project-packs.md`. | `make check-pr`; integration tests covering both a standalone custom pack and an `extends = "linux"` overlay with `.append.md` and overlay code notes. |
| **P5** | Follow-ups as needed: `maintainers.format` parsers (`zephyr_yaml`, `codeowners`, `toml`), arbitrary language strings in `notes/profile.toml` / `src/notes/cli.rs`, optional `review_unit = "pr_squash"` mode for forge PRs. | Per-feature unit and integration tests. |

---

## 8. Open Questions

1. **Migrating Linux itself:** Should Linux move onto `projects/linux/protocol.toml`
   in P2 once the shared builder is proven on the other seven projects, or stay
   as a thin Rust wrapper calling shared stage builders until a benchmark run
   confirms zero regression?
2. **Git-URL packs:** In P4, should `project.pack` accept only local directory
   paths (leaving operators to clone/pin the pack repo), or should Sashiko also
   support `sashiko project sync` for git-hosted packs?
3. **In-repo `.sashiko/` auto-discovery for local CLI:** Should local
   `sashiko review` automatically detect `.sashiko/` inside the current git
   checkout (while daemons require explicit operator configuration), or should
   selection always be explicit via `--project-dir` / `Settings.toml`?
4. **`sashiko scan` for standalone projects:** Is keeping `sashiko scan` scoped
   to `base == Some(BuiltInProject::Linux)` acceptable for P1-P4, or should
   parameterizing `linux_scan.rs` be scheduled right after P4?
