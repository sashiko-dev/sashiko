# Design: Per-Finding `inline_review` Generation

## 1. Motivation

The Linux patch review workflow runs `report_stage` (`STAGE_REPORT_INSTRUCTION` +
`projects/linux/prompts/inline-template.md`) to distill raw Stage 1/verification
notes (`problem`, `severity_explanation`, `reasoning`, `locations`) into a
concise, maieutic LKML email reply stored in `reviews.inline_review`.

Downstream code-review integrations (such as Gerrit inline comment bots and
structured API consumers) iterate over `findings` inside the review output so
each finding can be anchored to its file and line in the diff. Because raw
finding objects only carry working notes (`problem` and
`why_this_location_matters`), those consumers lose the distilled, maieutic prose
produced by `inline-template.md` and end up posting terse or rough notes
instead.

## 2. Goals

- Generate a standalone, distilled `inline_review` comment for each finding in
  `state.findings` (`linux_patch_review`), following the tone, distillation,
  and diagram rules of `inline-template.md` without `commit`/`Author:` headers,
  `> ` quoted diff hunks, `[Severity: ...]` tags, or orphaned `[N]` footnotes.
- Preserve the existing `report_stage` LKML email (`state.review_inline`,
  `validate_inline_format`, `RecitationPolicy::FallbackToFreeForm`) untouched.
- Persist each finding's `inline_review` inside the existing serialized review
  JSON in `ai_interactions.output_raw` (no new SQLite column or schema
  migration) and expose it through `/api/patch`, `/api/review`, and
  `sashiko review --format json` (plain text omits it and `--agent` skips the
  stage).
- Keep the new stage non-fatal so a provider or validation failure never aborts
  or marks a completed review as failed.

## 3. Non-goals

- No database schema migration and no write-only `findings.inline_review`
  column. On `main`, `/api/patch` (`Database::get_patchset_details`) and
  `/api/review` (`Database::get_review_details`) return `ai_interactions.output_raw`
  directly as `output`, and no SQL reader consumes a `findings.inline_review`
  column. `src/server.rs::redact_review_output_json` removes only private
  `preexisting: true` entries and linked IDs, leaving `inline_review` intact on
  public findings.
- No changes to the monolithic LKML email output (`reviews.inline_review`) or
  email delivery composition in `src/reviewer.rs`.
- No changes to other project workflows (`gcc`, `qemu`, `zephyr`, `sashiko`,
  `e2fsprogs`, `llvm`, `binutils-gdb`, `openjdk`, `gnome`).
- No changes to `--agent` mode (`skip_report: true`), which continues to skip
  report-formatting LLM stages.

## 4. Design

### 4.1 Non-Fatal Optional Workflow Step

Add `WorkflowStep::OptionalStage` and `WorkflowBuilder::optional_stage` in
`src/workflow/graph.rs`, alongside a `non_fatal: bool` flag on `StageOutcome`
(`src/workflow/stage.rs`) and `StageRunRecord` (`src/workflow/engine.rs`,
serialized with `skip_serializing_if = "std::ops::Not::not"`).

- When an `OptionalStage` fails, `WorkflowEngine::execute` logs a warning,
  converts the error via `stage_outcome_from_error` (preserving token usage,
  history slice, and error message), marks `non_fatal = true`, emits
  `WorkflowEvent::StageFinished` with the partial token counts (so progress
  trackers clear `active_stages` instead of leaving the stage stuck), records
  the `StageRunRecord`, and continues the workflow.
- In `src/worker/prompts.rs`, `failed_stages` filters out records with
  `r.non_fatal == true` so optional-stage failures remain visible for debugging
  in `review_map.stages` (with `error` populated) without failing the review or
  polluting `failed_stages`.

### 4.2 Per-Finding Distillation Stage (`linux_patch_review.rs`)

Add a lightweight, zero-tool stage `finding_inline_reviews_stage_with_effort`
(registered as `FINDING_INLINE_REVIEWS` with name `"finding-inline-reviews"` in
`CONSOLIDATION_STAGES` right after `REPORT`) wired with `.optional_stage(...)`
and `.skip_if(|s| s.skip_report || s.findings.is_empty())`:

- **Inputs**:
  1. `STAGE_FINDING_INLINE_REVIEWS_INSTRUCTION` with `inline-template.md`
     included via `@include("inline-template.md")` /
     `.include_file("inline-template.md")`.
  2. `commit_log_and_fixes_block` (`LinuxPatchReviewState::commit_log_and_fixes_block`,
     via `COMMIT_LOG_AND_FIXES_PLACEHOLDER`).
  3. `report_draft`: `state.review_inline` when non-empty, or `"(none)"` so the
     stage can reuse distilled phrasing already written by `report_stage`.
  4. `findings`: `indexed_report_findings_json(&state.findings)`, which wraps
     `prior_attribution::report_findings_json(&state.findings)` (stripping
     non-credit or unparseable `prior_attribution` entries so Sashiko credits
     never leak) and adds a 0-based `"index"` field to each entry.
- **Prompt rules**: Distill each finding into a standalone inline code-review
  comment using `inline-template.md`'s tone (maieutic questions, undramatic
  plain text with no markdown, backticks, or line numbers), single
  trigger/consequence distillation, and minimal ASCII diagrams only when prose
  cannot say it as briefly. Explicitly forbid `commit`/`Author:`/`Date:`/`Subject:`/`Link:`
  headers, standalone commit subject or summary, `> ` or indented diff-hunk
  quotes, `diff --git ` / `@@ ` lines, `[ ... ]` / `[...]` separators,
  `[Severity: ...]` tags, `[BUG_REF...]` placeholders, and `[N]` footnote
  citations or trailing `[N] <url>` footnote lists (since standalone inline
  comments carry no shared footer). Tell the model to ignore any
  `related_preexisting` entries or `[BUG_REF...]` lines appearing in
  `report_draft` when absent from input `findings`, and never copy
  `"Consequence:"`/`"Triggering path:"`/`"Reachability:"`/`"Detailed proof:"`
  labels. Keep the plain-statement carve-out for obvious typos or missing tags.
  Pre-existing findings still open by noting the issue was not introduced by the
  patch, and printable `prior_attribution` lines integrate naturally without
  email addresses, `reference_url`, footnote markers, or distinguishing fresh
  analysis from prior-feedback (when both apply, attribution comes first).
- **Execution policy**:
  - `tools: ToolScope::None` (pure synthesis; no tool calls).
  - `max_turns: 1` (single synthesis turn per attempt; `SessionRunner`
    decrements `turns` on both `ErrorAction::RetryWithFeedback` and
    `ValidationError::FormatViolation`, so validation and recitation retries
    still execute within their own retry budgets).
  - `reasoning_effort: effort.map(crate::ai::EffortMode::lightweight_stage_effort)`
    to match other lightweight synthesis stages such as `deduplication`.
  - `recitation_policy`: inherits `StagePolicy::default()`, which is
    `RecitationPolicy::RetryWithReminder` asking the model to avoid large
    verbatim blocks and re-emit JSON. This fits structured JSON output better
    than `report_stage`'s `RecitationPolicy::FallbackToFreeForm` (which
    switches to raw text and asks for email headers). The trade-off versus
    `RecitationPolicy::Fail` is extra retry latency/tokens when a recitation
    filter fires despite the absence of diff quotes; keeping the default gives
    the model a chance to rephrase snippets into prose while `OptionalStage`
    still shields the review if retries are exhausted.
- **Output format & reducer**: Structured JSON
  `{ "comments": [ { "index": <usize>, "inline_review": "<string>" } ] }`.
  `apply_finding_inline_reviews` trims each comment and writes
  `"inline_review": Value::String(...)` onto `state.findings[index]`.

### 4.3 Validation Rules

`validate_finding_inline_reviews_output` rejects outputs with actionable error
strings for retry on:

1. Out-of-bounds indices (`index >= state.findings.len()`), duplicate indices,
   or missing indices for any finding in `0..state.findings.len()`.
2. Empty or whitespace-only `inline_review`.
3. Markdown code fences (any line whose trimmed start begins with ```` ``` ````).
4. Commit or email headers in the opening paragraph (first 5 non-empty lines
   before the first blank line, case-sensitive after `trim_start()`):
   - `Author:` when the line also contains `<` or `@`,
   - `Subject:` or `Date:`,
   - `Link:` when the trimmed value starts with `http`, or
   - `commit <7+ hex digits>` at line index 0 or when an `Author:` header is
     also present in the opening paragraph.
5. Diff or report framing lines: lines starting with `>`, trimmed lines starting
   with indented diff quotes (`> +`, `> -`, `> @@`, `> diff --git`), trimmed
   lines starting with `diff --git ` or `@@ `, trimmed `[ ... ]` or `[...]`,
   trimmed-start case-insensitive `[severity:`, or any `[BUG_REF` substring.
6. Orphaned footnote markers or definitions (`[1]`..`[99]`) that are not C
   array subscripts, Rust macro invocations, or designated initializers
   (rejecting standalone citations such as `on v2 [1],`, `(see [2])`,
   `[1][2]`, `[[1]]`, or `[1] https://...` while allowing `arr[0]`, `buf[1]`,
   `m[1][2]`, `get_arr()[1]`, `vec![1]`, `[0]`, and designated initializers such
   as `[1] = val`, `[1].foo = 1`, `[1][2] = 0`, and `[1][1024] = 0`).

### 4.4 Progress, Review Map, and Benchmark Wiring

- `src/worker/prompts.rs`: remove `"finding-inline-reviews"` from initial
  `planned_stages` when `skip_report` is true (matching `"report"` and
  `"summary"`).
- `src/workflows/review_map.rs`: attach `inline-template.md` in
  `static_stage_guides` for `"finding-inline-reviews"`, exclude it from
  `is_fresh_stage_name`, and emit `"non_fatal": true` on `review_map.stages`
  entries when `r.non_fatal` is true.
- `src/benchmark.rs`: exclude `"finding-inline-reviews"` from
  `data.planned_stages` alongside `"report"` and `"summary"`.

### 4.5 Persistence

`src/reviewer.rs` serializes `json_output["review"]` (including `findings` with
any attached `inline_review` field) verbatim into `ai_interactions.output_raw`.
No new column on `findings` and no SQL migration are needed.
