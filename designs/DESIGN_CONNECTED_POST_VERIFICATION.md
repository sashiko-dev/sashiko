# Design: Connected Verification and Shared Post-Verification

## 1. Problem

Sashiko's patch-review pipeline evaluates candidate issues in three stages after
specialist analysis:

1. **`deduplication`** partitions raw concerns (`C*`, `PC*`) and dismissals
   (`D*`, `PD*`) into clusters (`G1`, `G2`, ...) using a strict same-root-cause
   and same-function/lifecycle boundary.
2. **`verification`** splits clusters across parallel shards
   (`batch_clusters_for_verification`), resolving uncontested clusters in-place
   and escalating contested or complex clusters to `inconclusive_concerns`
   (`I1`, `I2`, ...).
3. **`post-verification`** schedules `inconclusive_concerns` purely by
   `estimated_severity` (`batch_inconclusive_concerns_by_severity`), giving
   each candidate an isolated stage when total count is within
   `MAX_POST_VERIFICATION_STAGES`.

This catches direct contradictions on the **same bug** (`C1` and `D2` placed in
the same cluster `G1`), but breaks down when **distinct** issues in different
functions or lifecycle phases are logically coupled by a shared factual
premise, kernel invariant, or caller precondition. For example:

- `D1` (in `mem_cgroup_alloc()`, `G1`) proves `memcg->nodeinfo[nid]` is
  allocated unconditionally for all possible nodes and can never be `NULL`.
- `C1` (in `mem_cgroup_charge_statistics()`, `G2`) reports an accounting leak
  assuming `nodeinfo[nid]` can be `NULL`.
- `C2` (in `mem_cgroup_move_account()`, `G3`) reports a missing `NULL` check
  assuming `nodeinfo[nid]` can be `NULL`.

Because `G1`, `G2`, and `G3` are in different functions with different
symptoms, `deduplication` places them in separate clusters. Sharding can then
separate them across verification shards (letting Shard 2 confirm `C1` as an
"uncontested" single-owner cluster without seeing `D1`), and even if both `C1`
and `C2` escalate to `post-verification`, they run in separate stages that
cannot settle the shared invariant once.

The same gap applies when a prior-version feedback dismissal (`PD*`) refutes
the premise of a fresh specialist concern (`C*`).

## 2. Design Goals

- **Establish connections where global or code context exists:** let
  `deduplication` (which sees all `C*`/`D*`/`PC*`/`PD*` together) and
  `verification` (which inspects the codebase with Git tools) record
  lightweight links between coupled clusters.
- **Keep connected issues together:** never split a connected component of
  clusters across verification shards, and schedule each connected component of
  `inconclusive_concerns` into one **shared `post-verification` stage**.
- **Surface linked dismissal counter-evidence:** when a shared
  `post-verification` batch references a linked dismissal cluster (`D*`/`PD*`)
  that was not itself escalated to `inconclusive_concerns`, include that
  dismissal as read-only context (safely wrapped for untrusted prior comments).
- **Zero overhead on unrelated patches:** when no links are emitted, cluster
  sharding, snippet-first Turn 1 verification bailout, and `post-verification`
  prompts and batching remain identical to existing behavior.
- **No forced escalation and no brittle `required()` aborts:** uncontested
  clusters remain resolvable in-place, and `post-verification` retains
  `ParallelPolicy::BestEffort`.

## 3. Architecture

### 3.1 `deduplication`: Optional `related_clusters` Edges

Extend `DeduplicationClusterSpec` with an optional field:

```rust
#[serde(default)]
pub related_clusters: Vec<String>,
```

- **Prompt (`STAGE_DEDUPLICATION_INSTRUCTION`):** keep exact root-cause &
  lifecycle boundaries for `source_ids` unchanged, and instruct the model to
  populate optional `related_clusters` **only** when distinct clusters share a
  disputed factual premise, codebase invariant, caller precondition, or
  contradictory dismissal (`D*`/`PD*`). Independent clusters omit the field.
- **Validation & Reduction ID resolution (`build_dedup_cluster_id_map`):**
  resolve each cluster's effective ID (trimmed declared `id` if non-empty,
  falling back to positional `G{idx + 1}` only when empty) to canonical
  `G1..GN` using a shared single-pass helper invoked by both
  `validate_deduplication_output()` and `apply_deduplication_stage_output()`.
  Only effective IDs are mapped `effective -> G{idx + 1}` (unclaimed positional
  `G1..GN` entries are never added as fallback aliases, so skipped or 0-based
  declared IDs cannot alias an unrelated cluster).
  `validate_deduplication_output()` requires every cluster's effective ID to be
  globally unique across declared and positional-fallback IDs, rejects duplicate
  effective IDs, empty strings, unknown cluster IDs, and self-references with
  specific, actionable error messages, and reports effective IDs in
  `valid_cluster_label`.
- **Reduction (`apply_deduplication_stage_output`):** canonicalize and
  **symmetrize** `related_clusters` into an undirected graph across `G1..GN`
  using the same single-pass map (deduplicated, sorted). Omit `"related_clusters"`
  on materialized cluster JSON when empty so unconnected clusters remain
  unchanged.

### 3.2 Connected-Component Verification Sharding

Extract pure graph and component-packing helpers into
`src/workflows/connected_verification.rs`:

- `batch_clusters_for_verification(clusters)` builds connected components over
  clusters using `id` and `related_clusters` (Union-Find).
- Each component is ordered deterministically by its minimum
  `(first_cluster_file, original_index)`.
- When `clusters.len() <= MAX_VERIFICATION_SHARD_SIZE`, all clusters stay in a
  single shard (unchanged, also covering the `<= 4`-item deduplication fast
  path).
- Otherwise, whole connected components are packed into balanced shards (capped
  at `MAX_VERIFICATION_STAGES`) without splitting any component across shards.
  When no `related_clusters` exist, every cluster is a singleton component and
  shard partitioning matches existing behavior.

### 3.3 `verification`: Link Propagation and Discovery

- **Automatic propagation:** `expand_verification_shard_output()` unions the
  `related_clusters` from every cluster referenced in an
  `inconclusive_concern`'s `source_ids` (plus any explicit
  `related_clusters` emitted by the verification shard), removes the item's own
  `cluster_ids`, and stores the sorted, deduplicated result in
  `related_cluster_ids` (omitted when empty).
- **Discovery in verification:** `inconclusive_concerns[]` accepts an optional
  `"related_clusters": ["G..."]` field so verification shards can link clusters
  whose shared premise or counter-evidence is discovered while inspecting code
  with tools (including when `deduplication` was skipped on small reviews).
- **Validation:** `validate_verification_shard_output_with_direct_dismissal()`
  validates optional `inconclusive_concerns[].related_clusters` as an array of
  non-empty valid `G*` IDs in `valid_related_cluster_ids`, defined as the union
  of the shard's cluster IDs and their `related_clusters` (and shared with
  `expand_verification_shard_output()` to defensively filter item-emitted links).
- **Prompt guidance:** add concise wording in `verification_shards.rs` so
  linked clusters with a conflicting dismissal or shared disputed invariant are
  checked against that premise (disproved in-place if trivially refuted, or
  escalated together with `related_clusters` to shared `post-verification`).

### 3.4 Shared `post-verification` per Connected Component

- **Batching (`batch_inconclusive_concerns_by_severity`):**
  1. Compute connected components over `inconclusive_concerns` via Union-Find
     using each item's `cluster_ids` ∪ `related_cluster_ids` (and any shared
     `source_ids`). Two inconclusive concerns that both reference the same
     linked dismissal cluster `G1` (`I1 <-> G1 <-> I2`) automatically merge
     into one component.
  2. Order components by their highest member `estimated_severity` descending,
     breaking ties by earliest original index (and preserve original order
     within each component).
  3. If `components.len() <= MAX_POST_VERIFICATION_STAGES`, each component gets
     its own parallel `post-verification` stage. Unconnected items still get
     dedicated 1-item stages.
  4. If `components.len() > MAX_POST_VERIFICATION_STAGES`, the highest-severity
     components receive dedicated stages and the remaining lowest-severity
     components are packed whole into the tail stages without splitting any
     component.
- **Linked dismissal context (`render_related_dismissed_context_block`, wired
  into all sharded workflows' `post_verification_stage_with_effort` — Linux,
  Sashiko, GCC, LLVM, binutils-gdb, and e2fsprogs):**
  - Collect `related_cluster_ids` across the batch excluding `cluster_ids`
    already present in the batch.
  - Look up matching dismissal clusters in `effective_clusters(state)` (only
    clusters containing `dismissed_concerns` so unrelated concerns are not
    copied in).
  - Render those cluster-shaped objects through
    `render_clusters_with_untrusted_prior_context()` (not the flat-item
    renderer, because `D*`/`PD*` items are nested inside
    `dismissed_concerns[]` and must have `prior_discussion_context` and
    `authority_evidence` extracted, sanitized, and fenced inside
    `<untrusted_prior_discussions>`) into an optional
    `related_dismissed_context_block` prompt block (empty string when none).
  - Only when `batch.len() > 1` or linked dismissal clusters are non-empty,
    add a concise project-neutral directive telling `post-verification` to
    settle any shared factual premise or invariant first so verdicts across the
    batch are mutually consistent.

## 4. Verification Plan

1. **Unit tests:** cover `deduplication` `related_clusters` validation and
   symmetrization, component-preserving verification shard batching,
   verification `related_clusters` validation and propagation, bipartite
   connected-component `post-verification` batching (including indirect link via
   a shared dismissal cluster and `> MAX_POST_VERIFICATION_STAGES` tail
   packing), untrusted-context rendering of linked dismissals, and
   zero-regression parity when no links are present.
2. **Static & test gates:** `make check-pr RANGE=origin/main..HEAD` and local
   Stage 1 `sashiko --project sashiko review --agent origin/main..HEAD`.
3. **Empirical benchmark validation:** run `projects/linux/benchmarks/benchmark_small.json`
   (99 entries) on `gemini-4-neon` (`--effort high`) comparing `origin/main`
   baseline vs. this branch on detection rate, miss breakdown, extra findings,
   token usage, cache hit rate, and latency.
