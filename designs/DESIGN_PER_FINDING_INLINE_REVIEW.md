# Design: Per-Finding `inline_review` Generation and Persistence

## 1. Motivation

The Linux patch review workflow runs `report_stage` (`STAGE_REPORT_INSTRUCTION` +
`projects/linux/prompts/inline-template.md`) to distill raw Stage 1/verification
notes (`problem`, `severity_explanation`, `reasoning`, `locations`) into a
concise, maieutic LKML email reply stored in `reviews.inline_review`.

Downstream code-review integrations (such as Gerrit inline comment bots and
structured API consumers) iterate over `review.findings` so each finding can be
anchored to its file and line in the diff. Because `findings` rows only carry
raw `problem` and `why_this_location_matters` notes, those consumers lose the
distilled, maieutic prose produced by `inline-template.md` and end up posting
terse or rough working notes instead.

## 2. Goals

- Generate a standalone, distilled `inline_review` comment for each finding in
  `state.findings` (`linux_patch_review`), following the tone, distillation,
  and diagram rules of `inline-template.md` without `commit`/`Author:` headers
  or `> ` quoted diff hunks.
- Preserve the existing `report_stage` LKML email (`state.review_inline`,
  `validate_inline_format`, `RecitationPolicy::FallbackToFreeForm`) untouched.
- Persist `findings.inline_review` in SQLite (`026_finding_inline_review.sql`)
  and expose it on every finding returned by the HTTP API and `sashiko review`.

## 3. Non-goals

- No changes to the monolithic LKML email output (`reviews.inline_review`) or
  email delivery (`src/reviewer.rs` email composition).
- No changes to other project workflows (`gcc`, `qemu`, `zephyr`, `sashiko`) in
  this change; the schema field is nullable (`Option<String>`) for backward
  compatibility.
- No changes to `--agent` mode (`skip_report: true`), which continues to skip
  report-formatting LLM stages.

## 4. Design

### 4.1 Database & API Plumbing

1. **Migration `src/migrations/026_finding_inline_review.sql`**:
   - `ALTER TABLE findings ADD COLUMN inline_review TEXT;`
   - Applied in `Database::init` (`PRAGMA user_version = 26`) guarded by a
     `PRAGMA table_info(findings)` column check matching existing migrations.
2. **`Finding` struct & `src/db.rs`**:
   - Add `pub inline_review: Option<String>` to `Finding`.
   - Include `inline_review` in `create_finding_with_provenance` (`INSERT INTO
     findings`) and in the review-details `SELECT ... FROM findings` query,
     serializing `"inline_review": inline_review` on each finding JSON object.
3. **`src/reviewer.rs`**:
   - Read `f.get("inline_review").and_then(|v| v.as_str()).map(|s| s.to_string())`
     when persisting findings from `review_content["findings"]`.

### 4.2 Per-Finding Distillation Stage (`linux_patch_review.rs`)

Add a lightweight, zero-tool stage `finding_inline_reviews_stage` (registered as
`FINDING_INLINE_REVIEWS` in `CONSOLIDATION_STAGES` right after `REPORT`) that
runs when `!s.skip_report && !s.findings.is_empty()`:

- **Input**: `report_findings_json(&s.findings)` (giving each finding's index/id,
  `severity`, `problem`, `severity_explanation`, `locations`, `preexisting`, and
  any printable `prior_attribution`).
- **Prompt**: Distill each finding into a standalone inline code-review comment
  using `inline-template.md`'s governing rule, tone (maieutic questions,
  conversational/undramatic, plain text without markdown/backticks or line
  numbers), single trigger/consequence distillation, and ASCII concurrency
  diagrams where helpful—omitting `commit`/`Author:`/`Subject:` headers,
  `> ` diff hunk quotes, `[ ... ]` separators, and `[Severity: ...]` tags
  (since consumers already have structured `severity`).
- **Output format**: Structured JSON
  `{ "comments": [ { "index": <usize>, "inline_review": "<string>" } ] }`
  validated so every finding index `0..s.findings.len()` is present with a
  non-empty `inline_review` (and no markdown code fences ```` ``` ````).
- **Reducer**: Attaches `inline_review` onto each `state.findings[index]`
  object as `"inline_review": Value::String(...)`.

Because this stage uses `ToolScope::None`, emits small structured JSON, and does
not quote diff hunks, it avoids triggering diff-recitation filters and keeps
latency low while leaving `report_stage` completely isolated.
