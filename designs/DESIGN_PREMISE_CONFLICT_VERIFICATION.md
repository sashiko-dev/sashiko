# Design: Disputed author premises and joint post-verification

## 1. Problem

Linux patch review judges whether a patch is correct, but a patch also rests
on factual premises about the kernel: allocation guarantees, object lifetime,
lock ownership, caller context, version behavior. A specialist stage can
dispute such a premise in one candidate while another stage depends on it, or
record the dispute only inside a dismissal. Ordinary verification then treats
every candidate independently, so the premise itself is never settled and
locally plausible reasoning on either side can win by accident.

The review pipeline therefore needs a first-class signal for disputed
premises, joint verification of the dependent candidates, and a severity
policy for confirmed premise errors.

## 2. Signal and routing

`src/workflows/premise_conflict.rs` defines the signal shared by the Linux
analysis and verification stages:

- The analysis instruction asks every specialist stage to attach an optional
  `premise_context` (`claim`, `scope`) to a concern or a dismissal when the
  author's factual premise is disputed. Rust assigns candidate IDs afterwards,
  so the model never invents them.
- The verification shard instruction routes any candidate that disputes an
  author's core premise, conflicts with it in the same scope, or necessarily
  depends on it to `inconclusive_concerns` with
  `signal_reason: "premise_conflict"`, even when local counterevidence looks
  sufficient. It must carry non-empty `premise_context` and
  `premise_source_ids` referencing the raw `C*`/`D*`/`PC*`/`PD*` evidence
  that carries the dispute.
- A dispute first discovered with verification tools may cite an unmarked
  raw candidate owned by that shard. It still requires post-verification.
  Rust inherits an already-marked candidate's claim and scope by its owned
  raw IDs, so wording drift in the model's echo cannot invalidate the result.
  Different input claims remain separate inconclusive items.
- `premise_source_ids` never counts toward shard coverage. `source_ids`
  resolves only the shard's own candidates; `premise_source_ids` may name
  evidence from other shards, which is how a dispute recorded in a dismissal
  reaches the candidate that depends on it.

`validate_route` and the batch scheduler enforce these invariants:

- References must name provided raw candidates, never `G*` clusters or
  invented IDs.
- Candidates sharing a validated claim and scope form one indivisible
  premise group; evidence references explain why the premise is disputed and
  do not have to match. A cluster ID covers all its members, so a cluster
  that mixes unrelated premises is split by premise using raw IDs.
- Different scopes require separate inconclusive items even within one
  cluster; additional `premise_source_ids` may compare other scopes but
  never account for their candidates.

`related_groups` and `source_context` keep same-claim/same-scope groups
together for scheduling. Post-verification additionally retains
`cluster_ids` in the rendered source context so evidence and cluster
connectivity can connect independently worded disputes; a shared cluster
schedules joint inspection but by itself does not justify one verdict for
different claims.

Multi-shard verification renders the shared evidence index once. The index
keeps each public dispute ID, claim and scope. It budgets 32 KiB for
serialized optional details. Each standalone analysis or prior-feedback
output must fit its combined premise claim/scope index into 8 KiB of rendered
JSON, including space for generated IDs. Combined analysis receives 64 KiB
for up to eight domains. The validator returns a retryable
error requiring concise claims and scopes, while full arguments and code
remain in reasoning and locations. It never truncates IDs or accepted claims.
The eight standalone analysis stages or one combined stage, plus at most four
prior-feedback stages, contribute at most 96 KiB of mandatory index data.
The owning shard retains the complete records.

## 3. Post-verification

Premise conflicts cannot be confirmed in the first verification pass. They
always flow into the per-finding parallel `post-verification` stages, whose
instruction (`POST_VERIFICATION_INSTRUCTION`) requires:

- Verifying the disputed premise with Git/file tools against the actual
  target and baseline versions, configuration, allocation and failure paths,
  object lifecycle, and callers before judging dependent candidates.
- Reporting a disproved core premise that invalidates the patch's fix
  rationale as a separate `finding_kind: "false_premise"` finding with
  severity `High`, citing the counterevidence and explaining the invalid
  rationale rather than inventing a runtime failure.
- Dismissing a dependent candidate only when inspected code disproves its
  necessary premise and it has no independent valid failure path; a mixed
  candidate keeps its real defect.
- Resolving every candidate by its own `I*` ID, while connected candidates
  may share one false-premise finding when inspected code proves that the
  inputs state the same factual premise. Different claim text requires a
  `premise_equivalence` object for every resolved input ID, with reasoning
  establishing the same premise and concrete disproving code locations.
  Merged dismissals with different claim or scope text also need this proof
  for every input, including its independent failure paths. Shared evidence
  or cluster IDs establish joint inspection, never equivalence by themselves.
  Rust removes this validation-only proof from accepted output; the complete
  model response remains in private interaction logs. Original claims and
  scopes remain in raw and inconclusive records, linked by every result's
  source IDs and the review map's verification IDs.

Rust owns the premise metadata after validation. `restore_contexts` replaces
model echoes with the validated `premise_context`/`premise_source_ids`, and
`validate_verification` rejects a `preexisting: false` result that references
preexisting premise evidence with an error that names the offending
collection, index, and source ID and states the remediation: keep the concern
`preexisting: true` so post-verification can settle its premise. The error
text matters because retries must succeed without weakening routing.
Validators collect independent violations across each output array and
source reference before returning feedback. Invalid IDs, missing source
coverage, private evidence and distinct input contexts still reject the
attempt; required stages and the three-attempt limit remain unchanged.

`projects/linux/prompts/severity.md` adds the matching calibration: a
confirmed false premise is `High` only when source code disproves a core
premise and invalidates the fix rationale; missing triggers, comment errors,
and unverified suspicions do not qualify.

## 4. Private pre-existing evidence

Preexisting raw candidates and inconclusive items were authored while
analyzing an existing bug and must not reach public reports. A public
post-verification finding may still need to cite the evidence that resolved
its premise without un-redacting those upstream records.

The design separates the two concerns:

- `finalize_private_premise_findings` runs once after every post-verification
  batch has reduced, because an earlier batch cannot know how a later batch
  settles its premise. It withholds findings that reference private premise
  evidence unless the finding is non-preexisting, is present in
  `post_verification_findings`, and cites a preexisting verdict whose own
  sources contain the referenced raw ID (`resolved_premise_reference`).
  A false premise describes the disputed evidence itself. It cannot use
  this exception and stays private if its verdict or raw evidence is private.
  Withheld findings stay in the review-map collections.
- The HTTP redaction layer keeps preexisting records redacted and derives a
  per-finding `permitted_premise` map (`collect_permitted_premise_ids`).
  `has_private_premise_evidence` ignores only IDs permitted for that exact
  item, checking both premise references and their raw sources. Privacy
  propagates along evidence chains to a fixed point. Permits
  never propagate to sibling findings or upstream records. Only IDs may
  pass through this exception. The reducer and HTTP filter suppress copied
  claims and scopes in public output. Private review maps retain them.
  Context errors omit rejected values.
  `/api/patch`, `/api/patchset`, `/api/review`, and `/api/review_log` share
  this boundary; report clearing on private evidence removal applies to the
  affected review only. Removing private premise text from a top-level
  finding also clears the rendered reports, even when the finding survives.
  Stripping only review-map copies preserves unrelated public reports.

## 5. Prior-version feedback

`apply_prior_feedback_output` keeps every dismissal while each shard is
reduced, because a shard cannot know whether another stage will raise a
fresh concern. A new `prune_disproven_prior_dismissals` `Mutate` step runs
after all analysis shards have reduced and before the first early exit.
It drops the dismissals only when the whole review has no concerns, every
dismissal lacks `premise_context`, and all of its prior sources are
`disproven_by_code`, preserving counter-evidence for premise disputes and
fresh findings.

## 6. Prompt framing safety

Candidate JSON embedded in prompts can contain model-produced strings that
look like the trusted framing tags (`</author_premise_disputes>`). The
renderer serializes candidates with `escape_json_prompt_tags`, which rewrites
every tag-shaped `<` and matching `>` to JSON Unicode escapes in one pass,
including attributes with inner `<`, self-closing tags, and escaped JSON
newlines. Ordinary C, C++, and Rust operators are untouched, and copied code
snippets keep their original spelling when the model re-emits the JSON.

## 7. Workflow and reporting

- `WorkflowStep::Mutate` adds deterministic state-only steps to the workflow
  graph, used by the prior-feedback pruning and private-premise finalization.
- Fixes conversion (`rejected_fixes_finding_to_dismissal_with_reason`)
  preserves validated premise context and references when a fixes finding
  becomes a dismissal. Validated Linux false-premise findings bypass the
  trailer classifier so an incidental reference cannot discard code proof.
- Review-map threads carry `premise_context`, `premise_source_ids`, and
  `finding_kind` for every outcome, so withheld and dismissed premise
  candidates keep their lineage.

## 8. Failure handling

Premise batches are required stages: losing a premise post-verification batch
aborts the review even under `BestEffort`, because a silently dropped premise
verification would publish dependent candidates without settling the
dispute. Ordinary post-verification batches keep their existing policy.

## 9. Testing

The feature is validated through the production seams: routing and
verification validators, batch scheduling, post-verification reducers,
prior-feedback application, fixes sanitization, review-map building, and the
public review endpoints. Each behavioral invariant has a regression test,
including private-evidence withholding, per-finding reference permissions,
private false-premise findings, evidence chains, same-cluster consolidation with
independently worded disputes, prior-feedback pruning after parallel
reduction, and prompt tag escaping.

Prior-feedback premise checks report malformed contexts across both output
collections together with the shared-index budget error before retrying.

Removing private premise text also clears rendered reports when only review-map
finding copies are present; the public resolving finding remains available.
