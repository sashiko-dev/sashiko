# Avoid reporting pre-existing Linux bugs as regressions

In code with many existing bugs, a narrow fix can leave several other
failures reachable. Reporting those failures as regressions invites
unrelated changes on each revision, widening the next review again.
Keep those bugs visible for separate work without asking the patch
author to repair every path the review happened to visit.

Bundling independent fixes should not change which regressions each fix
owns. Comparing patch N only with the start of the series also includes the
effects of patches 1 through N-1. A defect introduced there is neither a
regression in N nor a bug that predates the series.

## Compare behavior at the right boundary

The worker must take the commit, diff and prior feedback from the same
patch. If its commit ID is missing, use the patch's virtual HEAD or
mark the revision unknown. If the requested patch is absent, reject
the selection instead of widening the review to the entire series.

Start with the target diff, including deleted checks. Compare the target
with its immediate parent under the same workload or sequence of external
events. Identify what the patch makes possible or worse, including changes
to callers, timing, cleanup or work done per operation. Look beyond the
diff when needed to establish causality. File overlap is neither required
nor sufficient.

| Evidence | Disposition for the target patch |
| --- | --- |
| A reachable case fails for the first time or gets worse | Report the regression even if the repair would be large. |
| A new implementation misses its own invariant and a direct alternative covers it | Flag the incomplete fix, not the inherited symptom as a regression. |
| Same failure as the parent and the series baseline | Preserve as pre-existing, including the residual part of an incomplete fix. |
| Same failure as the parent, introduced earlier in the series | Disprove attribution to this patch, citing the earlier behavior. |
| Unused helper added earlier, invalid first caller added here | Report the interaction on the caller patch. |
| Earlier fix undone here | Report the reintroduction even if the baseline also failed. |

For example, moving a timeout cleanup from stop to release is not by
itself a new failure. If the new return value also causes a caller to
skip synchronization, that is a separate change in behavior. A claim
that the patch fixes all timeout cases can be checked independently of
whether it introduces a regression.

## Keep incremental fixes reviewable

Compare each triggering case separately. A new route to old code
is not enough: show an input, configuration, event sequence or workload
for which a caller, user, device or build fares worse. A feasible error
path or interleaving is evidence; a field incident is not required.
Do not offset a new regression against improvements elsewhere.

A patch can also be incomplete without causing a regression. For
example, a new guard for an unsigned array index uses `index > count`
but still accepts `index == count`. Show why using `index >= count`
prevents the failure while preserving all valid indices. Report the
new guard's omission as an incomplete fix and say the boundary case
already failed. Do not report the same failure again as a regression.

This exception requires a concrete alternative to the changed code
that preserves the intended fix and its callers' contracts. Scope
follows the invariant being fixed, not line count or file proximity.
A separate API change, new synchronization protocol or cleanup of
independent callers is not a substitute for the patch. An easy fix
for an unrelated old bug does not qualify either. Keep inherited
failures separate from new triggers even within one verification
cluster, and apply the same test to concerns from previous revisions.

## Verify out-of-scope interactions before expanding the fix

Changing a call into another subsystem does not make every bug there
part of this series. Require evidence from both sides of the boundary:
the relevant implementations or documented contracts, a supported
configuration and reachable caller, and an event sequence that shows
what becomes newly possible or worse compared with the parent.

For example, a consumer that now frees state before a provider finishes
using it has a regression if the contract and a feasible callback
interleaving establish that access. A possible provider bug encountered
through a different route does not by itself establish new harm. Do
not assume an external implementation, invent a future caller, or
require a hardware incident where the code already proves the path.

Unresolved attribution needs further verification, not a request to
repair the other subsystem. Once a regression is established, report
it even if the repair needs coordination beyond the current series.

## Separate reporting a failure from causing one

An error-propagation change must be compared under the same underlying
failure in the parent and target. Track partial state, resource ownership,
cleanup, rollback and the caller's subsequent behavior, not just the
returned status. A helper newly returning an error for an operation that
already failed does not by itself make an unchanged caller's ignored
return a regression. Preserve inherited silent failures as such.

Do report a changed failure contract or state that causes new harm:
for example, a caller now skips required cleanup, treats a new error
pointer as valid, or continues using state that the target rolls back.
The concrete path must establish the adverse difference. Inspecting
unchanged callers to prove this does not make all their old bugs part
of the series.

A direct propagation or unwind correction can qualify as a patch-local
incomplete fix if it preserves the intended invariant and caller contract.
Changing return types across layers, adding a new recovery protocol or
repairing independent rollback bugs is not automatically required by a
narrow improvement. Such expansion needs evidence of a new regression,
not merely evidence that error handling in the subsystem is incomplete.

## Verify before reporting

Necessary synchronization can make broken code slower while fixing it.
An added lock, wait, cache sync or ownership store is a reason to examine
the path, not automatically a defect. Require either material workload
harm established by code and scale, or unnecessary work that a concrete
local alternative avoids without losing the fix. Do not require a new
lifetime or provider protocol merely to recover the cost of skipping
required work. An author's claim of necessity is not proof; check the
ordering and callers. Keep this test in analysis and both verification
passes so a justified cost does not return as a finding later.

Check baseline, parent, target and tip in primary verification, since
many findings never reach post-verification. Reuse the same rules for
candidates that do, and reuse evidence where revisions coincide.
Use `series_interaction` to escalate disputed comparisons. Rejecting
attribution needs evidence, just like disproving the failure itself.
Keep `preexisting` relative to the series baseline. Cite only the target
and its immediate parent in two-sided locations; describe other revisions
in the explanation.

Check subsequent patches for relevant changes. A staged conversion that
works at every step is not a bug. A commit that breaks the build or an
existing operation still breaks bisection even if a later patch repairs
it. Report the introducing patch and name the repair by subject, not by
the temporary commit ID assigned when applying the series.

This is Linux review guidance, not a new review mode, a series-wide pass,
or a change to the stored review format. No extra model stage or Git
checkout is needed.
