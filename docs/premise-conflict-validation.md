# Premise-conflict validation

This records six controlled Linux patch re-reviews on 2026-12-16. The cases
cover historically disputed author premises and their dependent candidates.
The exact public patch messages and baselines are listed below. No expected
outcomes or author replies are injected into the model input.

## Method

Review the exact public patch emails at their original baselines. Apply the
complete series first, then review only the selected part. Both sides use the
same resulting Linux tree, GPT-6.1-Sol through the existing TraeX CLI,
high effort, the cheap review profile, 100 interactions per stage, a
160,000-token input limit, a 200,000-token configured context window, and a
7,200-second review timeout. Do not supply expected outcomes or reference-document labels
to the model. Use each revision's Linux prompts and workflow.

The baseline is c8cd6209930d95eaa43af39ddee6232549a92033. The tested after
revision is 260c343a6137402a1801ba1f356506f95e1ead7c. It
contains the independent API redaction repair and the premise-conflict feature
with its validator repairs. Both temporary review builds add the same TraeX
transport from the existing local Sashiko integration; this transport is not
part of the delivered patch. Use a fresh data directory for every run and
response_cache = false, so recording supports inspection without replaying
answers. Six pairs run independently; before and after within a pair run
sequentially.

These are single-run targeted regressions, not a representative benchmark.
They do not establish global recall, public-email false-positive rate,
false_premise precision, or monetary cost. Token counts measure model usage;
no provider price is assumed. Unit tests exercise cross-shard routing and
validation independently of the cheap review profile.

## Inputs

| Case | Part | Baseline | Target message |
| --- | --- | --- | --- |
| schema | 6/10 | 6628e7d4c6b25c8d18f1345e3a20d21829aae7e4 | [20261106091922.7560-7-darwi@linutronix.de](https://lore.kernel.org/all/20261106091922.7560-7-darwi@linutronix.de/) |
| deadline | 10/29 | 006991aa89974378ee579416dba87adc22cd60fd | [20261108185406.1549770-11-mathieu.desnoyers@efficios.com](https://lore.kernel.org/all/20261108185406.1549770-11-mathieu.desnoyers@efficios.com/) |
| cpuset | 21/29 | 006991aa89974378ee579416dba87adc22cd60fd | [20261108185406.1549770-22-mathieu.desnoyers@efficios.com](https://lore.kernel.org/all/20261108185406.1549770-22-mathieu.desnoyers@efficios.com/) |
| agilex | 2/2 | d35a725a7c96504f7deece4dfaa83bee6a98fe0e | [c0bc9280fa492b03753d6eea686fe387e4373df5.1796106489.git.jjc@jclark.com](https://lore.kernel.org/all/c0bc9280fa492b03753d6eea686fe387e4373df5.1796106489.git.jjc@jclark.com/) |
| vcap | 1/9 | a16891a6c2f7d76bc491eacfe35e9e6408d7e4b5 | [20261207-sparx5-l3-fib-tracking-v1-1-bb83dbbff918@microchip.com](https://lore.kernel.org/all/20261207-sparx5-l3-fib-tracking-v1-1-bb83dbbff918@microchip.com/) |
| memcg | 1/1 | 075b74841bd0065a3bda3440873c747938e69b68 | [20260810-memcg-nodeinfo-null-guard-v1-1-77a73204d63a@oss.qualcomm.com](https://lore.kernel.org/all/20260810-memcg-nodeinfo-null-guard-v1-1-77a73204d63a@oss.qualcomm.com/) |

## Regression coverage

The API tests cover top-level post-verification dismissals without mirrored
review-map entries, propagation of both private IDs and source IDs, invalid
patch-summary provenance, non-JSON output, and absent top-level findings.

The workflow tests cover absent and drifted premise echoes, aggregation of
violations across items and references, connected equivalent claims with code
proof for every input, incomplete or unrelated equivalence claims, removal of
validation-only evidence, and preservation of both original contexts in the
review map. Privacy and independent-finding safeguards remain enforced.

## Usage accounting

Keep every original attempt and recovery. Recoveries replay accepted response
prefixes and request only the unfinished turns. Verify that cached input
tokens and the replayed assistant messages match the previous attempt before
counting that prefix. Add fresh input after subtracting cached input, and
count replayed output only once across the cumulative trace. Do not add the
original attempt's usage to the complete recovered trace a second time.

Provider-error requests return no usage, so reported token totals cover only
requests for which the CLI supplied counts. They are not invoice amounts.

## Results

Original attempts are preserved even when the provider failed. Five of the
12 initial runs stopped with TraeX service error 3003: cpuset before, and
Agilex, VCAP, Deadline and cpuset after. These are incomplete reviews, not
clean outcomes. A first cpuset recovery also failed with the same error.
Recoveries replay accepted turns and request only the unfinished work.

The delivered tree additionally fixes prior-feedback premise validation
aggregation found by the Sashiko self-review. None of these six inputs has
prior-version feedback, so that repair does not change their executed path;
it has its own regression and local self-review. The final tree also clears rendered API reports when private premise text is
removed from a review-map-only payload. These worker inputs do not execute
the HTTP API path. The additional API repair has a failing-before regression,
passing protection tests, and its own local self-review.

All 12 sides eventually completed with no failed stages. The original
provider abort rate was 5/12 (one before, four after); the first cpuset recovery
also failed. The successful recovered results are reported separately from
those failures. All seven feedback entries in successful traces (three
before, four after) concern JSON parsing. No semantic validation retry
exhaustion was observed in these completed traces.

| Case | Findings before | Findings after | Input tokens before / after | Output tokens before / after | Format/validation feedback before / after |
| --- | ---: | ---: | ---: | ---: | ---: |
| agilex | 1 | 1 | 3,921,859 / 4,600,151 | 72,082 / 77,414 | 0 / 0 |
| vcap | 0 | 1 | 3,114,653 / 13,147,077 | 57,552 / 187,795 | 3 / 1 |
| schema | 1 | 2 | 571,376 / 892,237 | 9,096 / 17,278 | 0 / 0 |
| deadline | 2 | 3 | 2,013,551 / 6,409,872 | 49,587 / 114,337 | 0 / 0 |
| cpuset | 3 | 4 | 3,742,340 / 11,583,967 | 85,628 / 161,561 | 0 / 3 |
| memcg | 2 | 3 | 1,558,123 / 2,588,054 | 23,785 / 37,686 | 0 / 0 |

Total findings increase from 9 to 14. Two after findings have kind
false_premise, both High: Deadline and memcg. These are output classifications,
not an independently established precision score.

Cumulative reported input tokens increase from 14,921,902 to 39,221,358
(+162.8%); output tokens increase from 297,730 to 596,071 (+100.2%). Replay
prefixes were verified for all 12 sides before accounting. For the two fully
uninterrupted pairs (schema and memcg), input also increases from 2,129,499 to
3,480,291 and output from 32,881 to 54,964. The observed increase therefore is
not solely an artifact of recovery accounting. Failed requests without usage
counts remain outside these reported totals.

### Case observations

- Agilex: both sides report one Medium FPGA-interface gate omission. The
  historically disputed gate claim persists; this run shows no improvement.
- VCAP: the MOVE-source-residue claim does not survive either side. The after
  output adds only a Low missing-Fixes finding for an existing alignment bug.
- Schema: both sides retain the stale schema documentation path. Neither
  reports the historical mypy or unused-Schema.as_dict claim. The after output
  adds an ordinary speculative claim about external JSON schema consumers.
- Deadline: the after output retains two Medium scheduling claims with more
  specific triggers and adds one High false_premise finding for the promise
  that the next enqueue starts a new period. The reasoning is source-only;
  no executed reproducer or ground-truth precision score is claimed.
- cpuset: both sides report equal-mask bandwidth transfer and two repeated
  domain-update performance themes. The after output adds another equal-mask
  race/lifecycle variant; the two equal-mask findings partly overlap.
- memcg: both sides retain the independent High pgdat-initialization bug. The
  Low contradictory-rationale report becomes one High false_premise finding
  with code evidence for the possible-node allocation invariant. The after
  output also adds a Low inaccurate-Fixes finding. This demonstrates the new
  classification and independent-bug preservation on this case.

## Check results and limits

The final source passed formatting and all three Clippy feature profiles.
The complete serial workspace run passed 2,323 tests, with two existing
ignored tests and the same seven previously confirmed host/platform filters.
The unmodified process-group timeout test passed in this run; no new skip was
added. The unfiltered make check-pr test run still encountered existing
macOS process-test failures. The serial results do not imply those host tests
passed.

Local Sashiko reviews use the existing reviewer with GPT-6.1-Sol/high.
The independent API repair and the prior-feedback aggregation repair have
clean reviews. The map-only privacy repair also has a clean local review after
correcting its temporary repair commit trailer. This validation note receives its own
local review before the final feature is assembled.

Finding counts above are raw review outputs, not ground-truth bug counts.
The cpuset equal-mask reports partly overlap but cite different race and
lifecycle triggers. Existing deduplication preserves distinct triggers, and
there is no additional deduplication after post-verification. Treat this as
an observed reporting limitation, not evidence of better recall.

A single stochastic run per case cannot isolate every change in model output.
The cheap profile also does not measure production-wide parallel specialist
behavior. These six historically disputed examples cannot establish global
precision, recall, public-email false-positive rate, false_premise precision,
or model invoices. Increased reported usage is measured; uniform improvement
is not demonstrated.
