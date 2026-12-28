# Severity Levels

Calibrate every validated GCC finding to one of four severity levels (`Critical`, `High`, `Medium`, `Low`) based on its impact on compiled programs and the compiler itself.

> Note on GCC's Security Model (`SECURITY.txt`): GCC runs on trusted source code by design. Compiler crashes (ICEs) or resource exhaustion on malformed source code are stability/quality bugs (`High` or `Medium`), whereas silently miscompiling valid code (`wrong-code`) or corrupting target runtime libraries (`libstdc++`, `libgcc`, `libgomp`, etc.) can introduce severe vulnerabilities into compiled user binaries (`Critical`).

> Note on Scope and Evidence (patch review only): Calibrate a severity for every validated finding, including pre-existing (`preexisting: true`) ones. Only non-pre-existing findings (`preexisting: false`) may block; a pre-existing finding is never a patch regression at any severity. A candidate with neither a concrete input/testcase nor a traced path from the changed code is a class D unsubstantiated candidate, not a finding: route it to `inconclusive_concerns` during verification, and only if post-verification still cannot ground or disprove it, dismiss it with `"unsubstantiated": true`.

## Critical

Bugs that cause **silent miscompilation (`wrong-code`)**, **ABI breakage**, or **memory corruption in target runtime libraries**:
- **`wrong-code` in Optimization or Code Generation**: Any GIMPLE, SSA, `match.pd`, `fold-const.cc`, vectorizer, IPA, RTL, or target backend (`gcc/config/*`) bug that changes the observable behavior of a valid program:
  - Unsound algebraic/bitwise rewrites (ignoring `TYPE_OVERFLOW_WRAPS` vs. `TYPE_OVERFLOW_UNDEFINED`, signed `INT_MIN` overflow, unsigned wrap-around, or negative/oversized shift counts).
  - Violating IEEE-754 floating-point semantics (`HONOR_NANS`, `HONOR_INFINITIES`, `HONOR_SIGNED_ZEROS`, `flag_trapping_math`, `flag_rounding_math`).
  - Stale SSA value-range or nonzero-bits metadata (`reset_flow_sensitive_info` omitted when rewriting an `SSA_NAME` to an expression with a different range/value), missing `update_stmt`, or broken virtual memory SSA (`unlink_stmt_vdef`).
  - Incorrect `poly_int` scalable vector reasoning (using `maybe_eq` where `known_eq` is required, or vice versa).
  - Target backend / RTL miscompilations: missing condition-code (`CC_REG`) or scratch register clobbers in `define_insn`/`define_split`, missing earlyclobber (`=&`), wrong `SUBREG` big-endian byte/lane offsets, or ABI/calling-convention mismatches.
- **Target Runtime Library Bugs (`libstdc++`, `libgcc`, `libgomp`, `libatomic`, `libgfortran`)**: Memory corruption, use-after-free, data races, buffer overflows, or wrong results in runtime code linked into user binaries.

- **`PROP_*` advertised but work can be skipped, with a miscompiling consumer**: A pass that advertises a `PROP_*` (`PROP_gimple_lbitint`, `PROP_gimple_lomp`, `PROP_ssa`, ...) in `properties_provided` but whose added bail-out/early exit can skip the work that establishes it, with a nameable consumer (a later loop in the same pass, a later pass gate/execute, RTL expansion) that silently miscompiles.

## High

Bugs that **crash the compiler on valid code (`ice-on-valid-code`)**, **reject valid programs (`rejects-valid`)**, **corrupt compiler host memory**, or **break `-fcompare-debug` / bootstrap**:
- **`ice-on-valid-code`**: Any deterministic `gcc_assert`, `gcc_unreachable`, `internal_error`, `TREE_CHECK` / `RTX_CHECK` failure, null pointer dereference (`NULL_TREE`, `NULL_RTX`, `gimple_bb(stmt) == NULL`), `wide_int` precision mismatch assertion (`wi::lt_p` / `wi::leu_p` on operands of different bit precision), `poly_int::to_constant()` assertion on scalable vectors, or IR verification failure (`verify_gimple`, `verify_ssa`, `verify_rtl_sharing`, `verify_flow_info`) reachable from valid source code.
- **`rejects-valid`**: Frontend or SFINAE bugs that cause GCC to reject valid C, C++, Fortran, or Ada code—including emitting an unguarded `error()` or `permerror()` in `gcc/cp/` when `!(complain & tf_error)` during SFINAE substitution or tentative parsing.
- **`-fcompare-debug` Failures**: Allowing `is_gimple_debug(stmt)` or `DEBUG_INSN_P(insn)` to alter code generation, pass decisions, or UIDs.
- **Compiler Memory Corruption & Host UB**:
  - GGC (`GTY(())`) / Precompiled Header (PCH) use-after-free or corruption.
  - Holding a pointer or reference into a `vec<>`, `auto_vec<>`, `hash_table<>`, or `hash_map<>` across an operation (`safe_push`, `put`, recursive call) that can reallocate the container.
  - Host undefined behavior in compiler code (signed integer overflow, shift by `>= width` or `1 << bit` instead of `HOST_WIDE_INT_1U << bit`, uninitialized variable read) that breaks bootstrap or `--enable-checking`.

- **`PROP_*` advertised but work can be skipped**: A pass that advertises a `PROP_*` (`PROP_gimple_lbitint`, `PROP_gimple_lomp`, `PROP_ssa`, ...) in `properties_provided` but whose added bail-out/early exit can skip the work that establishes it, with a nameable consumer (a later loop in the same pass, a later pass gate/execute, RTL expansion) that aborts (an ICE).

## Medium

Bugs that **crash on invalid code (`ice-on-invalid-code`)**, **accept invalid code (`accepts-invalid`)**, **hang/explode compile time (`compile-time-hog`)**, **leak host memory**, **break non-default target builds**, or **unintentionally lose a reachable optimization (dedup / constant fold / addressing-mode simplification) for a semantically sound shape without miscompiling**:
- **`ice-on-invalid-code`**: Missing `error_mark_node` or `error_operand_p(t)` checks in language frontends or middle-end lowering that cause a `TREE_CHECK` failure, null dereference, or assertion crash after a prior user syntax/type error.
- **`accepts-invalid` / Bogus Warnings**: Failing to diagnose ill-formed code or emitting false-positive warnings on valid constructs.
- **`compile-time-hog`**: Non-terminating `match.pd` / RTL `combine` oscillation or unbounded quadratic/exponential walks without a visited `bitmap`/`hash_set` or `--param` limit.
- **Host Memory / Resource Leaks**: Missing `BITMAP_FREE`, `vec::release()`, `free()`, or `fclose()` on early return or error paths.
- **Cross-Target / Configuration Build Breakage**: Unused variables/functions or missing declarations under `#ifdef TARGET_*` that fail `-Werror` bootstrap on other targets.

- **Unbounded per-element full-CFG work**: A bail-out/early exit that makes a per-element full-CFG walk (`O(K * (V + E))` for `K` switches over a `V`-node/`E`-edge CFG) reachable from plausible generated code, with no `--param` limit or fixed structural bound capping it. A common-case flag or predicate short-circuit (e.g. `cfun->has_nonlocal_label`) does not bound the walk: once the flag is set the full `O(K * (V + E))` case is reachable.
- **Lost dedup / constant fold from a narrowed canonicalization**: A patch that narrows, restricts, or splits a canonicalization and unintentionally drops a semantically sound IR shape it used to cover, costing duplicate IV candidates, a missed addressing-mode simplification, or a code-size regression — with no wrong-code. A shape intentionally gated out for soundness (`TYPE_OVERFLOW_UNDEFINED`, `!HONOR_NANS`, `-fstrict-enums` restrictions, undefined-behaviour-dependent folds) is a correctness fix and NOT a finding. Escalate to **Critical** only if the dropped canonicalization re-exposes a wrong-code root cause it was added to prevent (e.g. signed re-association overflow); give the concrete trigger, not a "potential" claim.

## Low

Minor defects with no crash, miscompilation, or build failure:
- Inaccurate `location_t` diagnostic source locations.
- GCC internal diagnostic format string violations (e.g., using raw `'...'` or backticks instead of `%qs`, `%<...%>`, `%qE`, `%qD`, `%qT`).
- Redundant dead code or minor logic inconsistencies that do not alter external behavior.
