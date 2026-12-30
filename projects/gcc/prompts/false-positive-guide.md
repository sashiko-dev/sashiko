# GCC False Positive Prevention Guide

Before validating a finding, check these GCC-specific invariants and conventions to avoid false positives while ensuring real defects are never rationalized away.

## 1. Patterns That Are NOT Bugs in GCC

1. **`gcc_checking_assert` vs. `gcc_assert` for Proven Pass Invariants**:
   - Do not flag a `gcc_assert` or `gcc_checking_assert` as an ICE bug if the exact condition was already established by a dominating check in the same function or is a structural invariant guaranteed by the immediately preceding builder call (e.g., `TREE_CODE (t) == SSA_NAME` immediately after `make_ssa_name`).
   - *However*, if the assertion is reachable with an unguarded `error_mark_node`, `POLY_INT_CST`, different-precision `wide_int`, `UNKNOWN` rtx comparison code, or `NULL` basic block (`gimple_bb (stmt)` in a standalone/testing helper), it IS a real ICE bug.
2. **`GGNEW` / `ggc_alloc` vs. Heap Allocation**:
   - Objects allocated via `ggc_alloc`, `ggc_cleared_alloc`, `build_decl`, `build_int_cst`, `make_node`, `gen_rtx_*`, etc., are managed by GCC's garbage collector (`ggc`). Do NOT report them as C/C++ heap memory leaks for lacking `free()` or `delete`.
   - Conversely, objects allocated with `XNEW`, `XCNEW`, `XNEWVEC`, `xmalloc`, `BITMAP_ALLOC (NULL)`, or `vec::create` (non-`auto_vec` heap vectors) ARE manually managed and DO leak if not freed with `free()`, `BITMAP_FREE`, or `.release()`.
3. **`auto_vec<T>` and `auto_bitmap` Automatic Cleanup**:
   - `auto_vec<T, N>` and `auto_bitmap` are RAII wrappers that free their storage in their C++ destructor when leaving scope. Do NOT flag `auto_vec` or `auto_bitmap` for missing `.release()` or `BITMAP_FREE`.
   - Plain `vec<T>` (`va_heap`, default `vNULL`) is a POD handle without a destructor and DOES require `.release()`.
4. **DejaGnu Testsuite Files (`gcc/testsuite/*`, `libstdc++-v3/testsuite/*`)**:
   - Ignore intentional compiler-input defects in `testsuite/` files (deliberately invalid code, undefined behavior, uninitialized variables, infinite loops, or syntax errors written to exercise diagnostics or compiler behaviour). Those files are compiler test inputs.
   - Do NOT apply this suppression to an accidental test-body defect introduced or touched by the patch that makes the test fail to exercise its claimed behaviour or pass without the fix: report test-quality and portability gaps as findings, as described in review-core item 4 and the testsuite maintainer notes.

5. **Verify the premise of an "incomplete fix" claim**:
   - Before reporting that a fix is narrower than another analysis (IPA function summary, VRP, jump threading) and leaves the original failure reachable, name the exact condition that analysis uses and show that it keeps the reported failure reachable for the claimed shape. For example, an IPA function-summary claim can mean the predicate is proven false and the call edge is redirected so the callee is removed while the failing IR survives; different IPA consumers act differently, so name the specific condition rather than assuming one mechanism.
   - If you cannot establish that, it is not a finding. A partial fix is a finding only when the original failure is demonstrably still reachable.

6. **Inferred traversal direction of a helper is not a real divergence**:
   - Before reporting that two functions compute the same set differently (loop body, reachable blocks, value ranges) and therefore a verifier or analysis will see a mismatch, read both implementations: the traversal direction (`preds` vs `succs`, or a `reverse` flag on a DFS-enumerate helper) and the inclusion predicate (for example `dominated_by_p`). Do not infer a forward/successor walk from a function's name.
   - Also check whether the counter that would mismatch is recomputed from scratch before the verifier runs, and that no earlier consumer reads it first. A counter rewritten before verification (and not read in between) cannot produce the claimed verifier diagnostic.
7. **Sibling-path claims need a consuming hook**:
   - Before reporting that another `#if`/`#else` arm, target, or object format (ELF vs COFF, split vs non-split, LTO vs non-LTO) has "the same bug", prove that the arm actually consumes the flag or feature in question. Find the target hook or named-section implementation that translates it into assembly (for example whether `SECTION_EXCLUDE` is emitted as `'e'`, `#exclude`, or dropped entirely).
   - If that path legitimately does not support the feature and ignores the flag, it is not the same bug: do not report the sibling path as a bug. If an already-raised candidate must be resolved, cite the ignoring hook as concrete evidence that disproves it, according to the current stage's own output contract; do not assume any particular set of output fields from this general guide.
   - If the sibling arm is supposed to support the feature -- an incomplete symmetric fix, or a hook that drops or ignores the flag and thereby defeats the patch's stated goal -- the ignoring hook is itself the defect: do not omit or dismiss it; report it as a bug like any other. A symmetric-looking branch is not evidence by itself.

## 2. Invalid Dismissals (Real Bugs You Must NOT Dismiss)

1. **Never Dismiss `wide_int` Precision Mismatches**:
   - `wi::to_wide (t1)` and `wi::to_wide (t2)` have the precision of `TREE_TYPE (t1)` and `TREE_TYPE (t2)`. Passing two `wide_int` values of potentially different precisions to `wi::eq_p`, `wi::lt_p`, `wi::le_p`, `wi::leu_p`, `+`, `-`, `&`, `|` triggers `gcc_checking_assert (precision == ...)` in `wide-int.h`. Unless both trees are proven in code to have identical `TYPE_PRECISION` (or `wi::to_widest` / `wi::to_offset` is used), this is a real `ice-on-valid-code` bug.
2. **Never Dismiss Missing Overflow / Wrapping Checks in Algebraic Folding**:
   - Reassociating or simplifying arithmetic and comparison expressions is unsound if an intermediate subexpression can wrap around or introduce undefined overflow on paths where it did not previously occur. Never assume "constants are usually small" or "wrapping is rare".
3. **Never Dismiss Missing `reset_flow_sensitive_info` When Changing an `SSA_NAME`'s Value or Moving Statements**:
   - If a pass moves a statement out of a conditional basic block or rewrites an existing `SSA_NAME` definition in place so that the `SSA_NAME` can hold a wider or different set of values, any pre-existing value range (`SSA_NAME_RANGE_INFO`) or pointer info (`SSA_NAME_PTR_INFO`) on that `SSA_NAME` becomes stale and will cause downstream passes to miscompile uses of it.
4. **Never Dismiss Checked Tree / Type / RTX Macro Precondition Violations**:
   - Calling `DECL_*` macros on a node that can be a `TYPE_P` or `EXPR_P`, calling `TYPE_PRECISION` on a `VECTOR_TYPE`, calling `SSA_NAME_DEF_STMT` without `TREE_CODE (t) == SSA_NAME`, or failing to guard against `UNKNOWN` / `NULL_RTX` returns from RTL helpers causes an immediate checking ICE.
5. **Never Dismiss Missing `error_mark_node` / `error_operand_p` or `complain & tf_error` Guards**:
   - In C/C++ frontends, template substitution (`tsubst*`), constexpr evaluation (`cxx_eval_*`), and parser functions regularly encounter `error_mark_node` or run under SFINAE (`!(complain & tf_error)`). Never assume inputs are always valid or non-dependent.
6. **Never Dismiss Duplicate Calls, Forgotten Removals, or Incomplete Symmetric Fixes**:
   - When a patch moves a function call or state update to a new location or places it under a guard and leaves the original unguarded call behind, or when a patch fixes a bug in one function/operator/mode and misses the identical bug in a symmetric sibling function/overload in the same file, it is a real bug.
   - Never dismiss a leftover duplicate call by arguing that the second execution overwrites the first or that GGC garbage-collects orphaned nodes.
7. **Never Dismiss Uninitialized Optional Substructures or Self-Polluted Dataflow Sets**:
   - Verify optional declaration/type substructures (`DECL_LANG_SPECIFIC`, `SSA_NAME_RANGE_INFO`) are allocated or checked before dereferencing.
   - When a pass queries a function-wide property set to justify hoisting or sinking an operation out of a conditional block, verify that operations inside the conditional block itself did not populate that set.
8. **Never Dismiss Silent Feature Bypass When a Patch Defeats Its Own Stated Goal**:
   - If a commit's purpose is to enable an optimization, section placement, or vectorization, and a mode/type/flag check in the callee causes the new path to silently bail out or do the wrong thing on the target inputs, do NOT dismiss it as a "safe fallback".

9. **Never Dismiss an Incomplete Guard as "Sufficient"**:
   - A new `continue`/`return`/bailout that tests predecessor counts, dominance, or a single-block shape does NOT cover reachability of a whole dominated region. Do not accept "the block has no predecessors" as proof that blocks inside the orphaned region cannot be processed later: joins and loop backedges keep them connected.
   - If the patch releases SSA names (`release_defs`, `release_ssa_name`, `mark_virtual_operands_for_renaming`) and the affected region is not removed in the same step, verify that no surviving path, PHI argument, debug statement, or later loop iteration can still reference those names.
   - When a previously reported ICE/use-after-free finding is downgraded in a later revision because a guard was added, re-derive whether the exact trigger path is now impossible; a guard that only narrows the trigger (e.g. from all nested switches to multi-block ones) is not a fix.

## 3. Testsuite Codegen Checks and Alias Reasoning

Testsuite findings are about whether a test still checks what it claims to
check. You have only read-only git tools, so read the test files (and the code
they exercise) with them; do not assume the result of a build you cannot run.

1. **Scope to tests the patch touches, or that you can prove affected**: A
   sibling test with a similar shape is not a finding. To report a test the
   patch does not modify, show from the diff a code path the patch changes that
   the test's generated code would exercise, or that the test's existing
   directive (for example `scan-assembler*`, `check-function-bodies`, or
   `scan-*-dump*`) can no longer match after the diff. If you cannot establish it, it is not a finding.
2. **Name the base object before an alias/TBAA claim** (this applies to any
   alias/TBAA finding, not only testsuite ones): For every relevant
   access, identify the base object. Only if the bases can be the same storage
   (for example two pointer parameters, or a local whose address escapes into
   the other access) is there a possible alias to report; if the bases are
   provably distinct, generic alias/points-to analysis already disambiguates
   them and TBAA does not apply.
3. **Counts are predictions, not observations**: A codegen finding (for
   example `scan-assembler-times`, `check-function-bodies`, or `scan-*-dump*`)
   must name the directive and its expected
   value as written in the test file, and derive the predicted mismatch from
   the changed codegen path in the diff. State that it is a prediction; do not
   fabricate an observed count.
4. **Do not turn "the test still passes" into a bug**: If the test's
   directive and expected count are unchanged and still consistent with the
   patch, a finding must explain which directive is nevertheless wrong and why.
   A test whose contract still matches the patch is not an incomplete fix.

## 4. Scope and Evidence: Non-Findings and Non-Blocking Classes

1. **Unsubstantiated candidates are not findings (class D)**: Apply the class D label of the scope-and-evidence classification only after the tool checks in Core Principle 2 have been attempted, and only while a candidate is being discovered and verified. A candidate with no concrete input or testcase and no traced path from the changed code to the misbehavior is class D: it is removed from the report and the blocking set, but its ID still follows the stage's own accounting (report it as a `concern` during discovery, route it to `inconclusive_concerns` with `"signal_reason": "speculative_concern"` during verification, and — if post-verification still cannot ground or disprove it — dismiss it with `"unsubstantiated": true` carrying forward the target location). Never apply class D to skip investigation you have not done, never use it to omit an already-validated finding, and never dismiss a concretely triggered bug as "too speculative".
2. **Pre-existing defects never block (class C)**: A defect present before the patch that the patch neither introduces nor makes worse or newly reachable is class C; this includes a weakness that lines moved or rewritten by the patch inherit unchanged (test: if the same trigger misbehaves the same way on the PARENT side of the moved or rewritten lines with unchanged reachability, inputs, and behavior, it is class C). Set `preexisting: true` and calibrate a severity for it; report it with an explicit note that the patch did not introduce it, and never mark it a patch regression or a blocking finding. An incomplete symmetric fix that misses a sibling function is class A, not class C.
