# External Documentation & Hardware Specification Retrieval: Design

## 1. Problem

Reviewing device drivers, architecture code, protocol stacks, or security-sensitive
changes often depends on documents that do not live in the source tree under review:
vendor hardware datasheets, register maps, errata sheets, protocol specifications, or
an organization's custom threat model.

Two failure modes occur without access to these documents:
- The model accepts a subtle register-bit, descriptor-layout, or protocol defect
  because nothing in the source tree contradicts it.
- Stuffing whole multi-thousand-page PDFs or large specification guides directly into
  the system prompt bloats context, inflates token cost, and degrades attention.

At the same time, Sashiko must remain **self-contained** (no external MCP server or
remote service required), **opt-in**, and **stage-configurable** so different stages
(such as `hardware` for datasheets and `security` for a custom threat model) see only
the documents intended for them.

## 2. Requirements

1. **Self-contained, offline operation:** Indexing and lookup run in-process inside
   Sashiko's `ToolBox`, working identically across all providers (API, CLI agents,
   local `sashiko review`, `sashiko scan`, `sashiko benchmark`, and daemon workers).
2. **Flexible input formats:**
   - Local directory of plain-text/Markdown/reStructuredText files (`.md`, `.markdown`,
     `.txt`, `.rst`, `.adoc`) loaded directly in Rust with zero external preprocessing.
   - Single text/Markdown file (e.g., a custom threat model).
   - Pre-built JSON corpus produced by `sashiko docs build` for large PDF
     datasheets (`pdftotext -enc UTF-8 -layout`) with offline
     `register/macro -> driver file/symbol` bridges (`git grep -p`).
3. **Per-stage configurability (`[[review.docs]]`):** Each configured documentation
   source declares `name` (ASCII alphanumeric/`_`/`-`, reserving `builtin_notes` for
   shipped sliced notes), `path`, `stages` (default `["all"]` so it works across every
   Sashiko project out of the box, or scoped to specific stages such as `["hardware"]`
   or `["security"]`), optional `prompt_hint`, and optional `paths` filters.
4. **Zero-noise opt-in and prompt-cache preservation:**
   - When no documentation source applies to the active patch, `spec_*` tools are
     omitted from tool declarations, refused if hallucinated, and no prompt text is
     injected.
   - When at least one documentation source applies to the active patch, `ToolScope::All`
     stages receive uniform tool declarations so provider prompt caching on
     `(tools, system)` prefixes (Anthropic Claude, AWS Bedrock, Gemini) is never split
     across parallel stages, while `StageSession::stage_allows_tool` and
     `ToolBox::call_for_stage` enforce per-stage access control out-of-band and
     non-matching stages receive no `<external_documentation_tools>` hint.
   - Stage-specific documentation hints are appended to the stage's user prompt rather
     than the shared system prompt so parallel stages retain an identical system-prompt
     prefix for provider prompt caching.
   - Shipped maintainer notes that opt into `max_sections` / `max_chars` slicing bounds
     activate `spec_*` tools (across investigative tool-bearing stages) only when the
     active patch matches a note's `paths` or `symbols`; compact notes without slicing
     bounds stay inline in `<maintainer_notes>` with zero `spec_*` overhead.
   - Wildcard `stages = ["all"]` / `"*"` excludes non-investigative formatting and
     routing stages (`report`, `summary`, `deduplication`, `planning`, `coordinator`,
     `pre-screen`, `triage`, `related-preexisting-selection`, and `prior-attribution` /
     `prior-attribution-*`) so they never receive spurious
     `<external_documentation_tools>` hints.
5. **Bounded outputs and prompt-injection safety:**
   - Directory walks reject symlinks, hidden files, and paths escaping the configured
     root, and cap file depth, count, and total size.
   - Dotted-leader PDF table-of-contents lines (`4.8 Register Map ..... 119`) are
     stripped during ingestion so searches return actual definitions rather than TOC
     pointers.
   - `spec_list` (12 KiB cap) and `spec_read` (24 KiB cap) enforce strict UTF-8 byte
     budgets with explicit truncation markers (`... [Output truncated. ...] ...`) and
     label excerpts strictly as reference data (not instructions).
   - Seeded excerpts in `<external_docs>` neutralize prompt-template directives and
     XML container tags (`<external_doc`, `</external_doc>`, `</external_docs>`,
     `</maintainer_notes>`, `</global_review_guidelines>`), strip attribute quotes and
     newlines, and frame external excerpts strictly as reference data separate from
     repo-shipped `<maintainer_notes>`.

## 3. Configuration

### TOML (`Settings.toml` / `~/.config/sashiko.toml`)

```toml
[[review.docs]]
name = "hw_specs"
path = "/srv/specs/datasheets"
stages = ["hardware"]
prompt_hint = "Vendor hardware datasheets and errata for driver register checks."
paths = ["drivers/"]

[[review.docs]]
name = "threat_model"
path = "/srv/security/threat-model.md"
stages = ["security"]
prompt_hint = "Organization threat model and trust boundaries."
```

> **Note:** Public or unauthenticated daemons must only configure public, redistributable
> documents in `[[review.docs]]`; keep NDA datasheets and internal threat models restricted
> to private/authenticated deployments or local CLI runs (see Section 5).

### Environment Variables & CLI

- Indexed environment variables are supported for containerized deployments:
  `SASHIKO__REVIEW__DOCS__0__NAME`, `SASHIKO__REVIEW__DOCS__0__PATH`,
  `SASHIKO__REVIEW__DOCS__0__STAGES` (comma-separated; defaults to `["all"]`),
  `SASHIKO__REVIEW__DOCS__0__PROMPT_HINT`, `SASHIKO__REVIEW__DOCS__0__PATHS`.
- CLI override: `sashiko review --docs /path/to/specs HEAD` (repeatable; defaults to
  `stages = ["all"]`, avoids the reserved `builtin_notes` name, and is forwarded to
  child workers in `sashiko benchmark --docs ...`).

## 4. Architecture: Hybrid Seed + Pull

### Offline & Load-Time Indexing (`src/toolbox/spec_tools.rs`, `src/toolbox/spec_builder.rs`)

- `run_worker_in_worktree` loads all configured `[[review.docs]]` sources and sliced
  maintainer notes **once per run** inside `tokio::task::spawn_blocking`, sharing an
  immutable `Arc<IndexedSpecCorpus>` across patches in a series.
- Each chunk stores `chunk_id` (namespaced per source and deduplicated so multiple JSON
  corpora never collide), `doc_source`, `subsystem`, `source_file`, `section_title`,
  `page_range`, `paths`, optional `symbols`, extracted register/hex `anchors`, optional
  `bridged_files` / `bridged_symbols`, token count, and verbatim `body`.
- Drop-in Markdown files (`.md`/`.markdown`) support optional `+++ ... +++` or
  `--- ... ---` TOML front-matter (`title`, `paths`) and inline
  `<!-- bridge: file=... sym=... -->` annotations. Malformed front-matter blocks are
  preserved intact rather than dropped, and plain `.txt`/`.rst`/`.adoc` files are never
  parsed as TOML front-matter.

### Upfront Seeding (`src/worker/prompts.rs`)

- Maintainer-note selection and seeding run off Tokio worker threads via
  `tokio::task::spawn_blocking`.
- Large maintainer spec notes with `max_sections` / `max_chars` front-matter are
  sliced to only the top patch-relevant sections via `slice_note_with_headings`,
  recording already-seeded `chunk_id`s neutrally (without emitting `spec_*` tool
  instructions into global `<maintainer_notes>` where non-matching stages such as
  `planning` or `coordinator` cannot call `spec_*` tools).
- Up to 2 external chunks (strictly `<= 500` tokens total, including the first chunk)
  from `stages = ["all"]` sources whose source-level and chunk-level `paths` or
  `bridged_files` match the patch are seeded into a dedicated `<external_docs>`
  section (separate from repo-shipped `<maintainer_notes>`) with explicit
  reference-data framing and XML neutralization. Sources scoped exclusively to
  specific stages (such as `hardware` or `security`) are never seeded globally; they
  remain strictly tool-scoped to their configured stages.

### Stage-Scoped On-Demand Tools (`spec_list`, `spec_search`, `spec_read`)

| Tool | Purpose | Budget / Guarantees |
| :--- | :--- | :--- |
| `spec_list` | Lists available documentation groups for the active stage with chunk/token counts and `matches_active_patch`. | 12 KiB cap + truncation notice; `normalize_args`. |
| `spec_search` | Searches allowed sources via `mode = "hybrid"` (RRF over BM25 + subword cosine + exact register/hex anchors + phrase boost) or `mode = "literal"` (case-insensitive exact substring match). | Top `1..=10` results (default 5); `normalize_args`. |
| `spec_read` | Reads verbatim sections by `chunk_id` (max 6 IDs) with optional `include_neighbors` for multi-chunk tables. | 24 KiB cumulative body cap + inline truncation marker + reference-data notice + `not_found` reporting; `normalize_args`. |

Stage enforcement happens out-of-band in Rust inside `StageSession` (`src/workflow/stage.rs`)
and `ToolBox::call_for_stage` (`src/toolbox/mod.rs`), executing lookups inside
`tokio::task::spawn_blocking` with stage- and target-scoped cache keys (and bypassing the
shared cache for target-dependent `spec_list` responses) so cached results never leak
between stages or concurrent scan targets. Wildcard `stages = ["all"]` / `"*"` excludes
non-investigative stages such as `report`. `analysis` (`--cheap`), `verification` /
`verification-*`, and `post-verification` / `post-verification-*` stages inherit read
access to configured sources so findings raised by any specialist stage can always be
independently verified.

## 5. Trust Model

- External documentation paths come strictly from operator configuration (`Settings.toml`,
  `SASHIKO_*` env vars, or `--docs`), never from patch diffs or LLM output.
- **Config provenance (repo-local `Settings.toml`):** `Settings::resolve_path()`
  auto-loads `./Settings.toml` from the current directory, so a settings file located
  inside (or symlinked into) the reviewed or targeted repository checkout is treated as
  untrusted on `sashiko review`, `sashiko scan`, `sashiko benchmark`, and non-daemon
  `sashiko worker` / `sashiko-cli local` runs (failing closed when the checkout root
  cannot be resolved or a fallback config path is relative). Daemon processes and
  daemon-spawned workers also reject any settings file located inside
  `git.repository_path`. File-sourced `[[review.docs]]` entries from an untrusted
  settings file are stripped before layering `SASHIKO__REVIEW__DOCS__*` environment
  variables or `--docs` CLI flags. Operators configure `[[review.docs]]` for local runs
  via an out-of-tree config (`~/.config/sashiko.toml`,
  `--settings <abs-path-outside-checkout>`, or `SASHIKO_CONFIG`),
  `SASHIKO__REVIEW__DOCS__*` environment variables, or `--docs`.
- Directory ingestion rejects symlinks, hidden files, and any canonical path escaping
  the configured root.
- Tool arguments (`query`, `filter`, `chunk_ids`) are treated as untrusted model inputs:
  they only perform read-only lookups against the in-memory index and can never open
  arbitrary files or construct shell commands.
- Returned `spec_read` excerpts carry an explicit `reference_note` framing them as
  reference data rather than executable instructions.
- **Transcript exposure and public-daemon deployment boundary:** `Worker::run()`
  (`src/worker/prompts.rs`) expands seeded `<external_docs>` verbatim via
  `PromptTemplate::render_for_log()`, and `SessionRunner::run()` (`src/ai/session.rs`)
  records verbatim `spec_list`, `spec_search`, and `spec_read` tool outputs (up to 24 KiB
  per call) in `reviews.logs`; rendered reports (`reviews.inline_review`,
  `reviews.summary`, and `ai_interactions.output_raw`) may also quote retrieved excerpts.
  Both `get_review()` and `get_review_log()` (`src/server.rs`) serve `reviews.logs`
  without authentication for non-embargoed reviews (`redact_review_private_preexisting()`
  only withholds logs for private pre-existing bugs), so an untrusted external patch
  could steer `spec_search`/`spec_read` to pull configured chunks into public logs or
  replies. Accordingly, **public or unauthenticated daemon deployments must only
  configure public, redistributable documents in `[[review.docs]]`**. NDA/proprietary
  datasheets and internal threat models must only be loaded on private, authenticated
  daemon instances or local CLI runs (`sashiko review --docs`, `sashiko scan --docs`).

## 6. Testing

- `src/settings.rs`: TOML `[[review.docs]]`, comma-separated stages/paths, indexed map
  deserialization (`SASHIKO__REVIEW__DOCS__0__*`), `--docs` CLI override deduplication,
  duplicate/invalid-name rejection, and `Settings.toml` / `Settings.example.toml`
  `uncomment_examples` parity.
- `src/toolbox/spec_tools.rs`: Hybrid RRF register-twin disambiguation, literal grep
  mode, code-bridge upfront seeding, directory ingestion (`.txt` form-feed pages,
  `.md` front-matter + bridges, dotted-leader TOC stripping, hidden-file and symlink
  escape rejection), stage isolation (`hardware` vs. `security` vs. `locking`), and
  24 KiB `spec_read` truncation marker enforcement.
- `src/workflow/stage.rs`: `StageSession` declaration filtering, stage-specific user
  prompt hint injection, and refusal of disallowed `spec_*` tool calls.
