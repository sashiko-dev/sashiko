# LLVM False Positive Prevention Guide

Check these conventions before validating a finding, so that real defects are
not rationalized away and non-bugs are not reported.

## 1. Patterns that are NOT bugs

1. **Invariants established immediately before the use**: an `assert()` or a
   `cast<>` that is guaranteed by the preceding construction (a `dyn_cast`
   that just succeeded, a `getType()` that was produced by the matching
   builder call) is fine. Report it only if some input can reach the
   assertion or the wrong cast from valid source.
2. **NFC and pure refactors**: commits that claim NFC do not need new tests
   and do not need release notes. Only report a missing test when behaviour
   changes.
3. **Release notes**: clang asks for a release note for user-visible changes
   (new diagnostic, accepted/rejected code, new flag). Do not ask for one for
   internal refactoring, test-only changes or fixes of a crash that produced
   no output change.
4. **Formatting, naming, include order**: enforced by CI and local style.
   Never report these as findings.
5. **Test inputs**: `clang/test/**`, `llvm/test/**` files intentionally
   contain invalid, weird or undefined constructs. Never report a defect
   inside them; use them as documentation of the intended behaviour — except
   hand-edited CodeGen CHECK lines; see the LLVM/Clang Test Trees maintainer
   notes.
6. **`llvm_unreachable` in a fully handled switch**: unless a new enum
   value or a new node kind makes it reachable, that is a design decision,
   not a bug.
7. **Language extensions and target-specific behaviour**: clang implements C
   and C++ plus documented extensions (C23, `-ffixed-point`, `_BitInt`,
   HLSL, OpenCL, CUDA). Behaviour that differs from the ISO text only where
   the extension says so is not a bug.
8. **Existing upstream behaviour**: a defect that predates the patch is not a
   regression of this patch, so do not report it as one. Do not drop it
   either: report a real pre-existing defect with `"preexisting": true` so it
   is tracked separately from the patch's own regressions. Reserve
   `"preexisting": true` for a defect whose reachability, inputs, and behaviour
   the patch does not affect. A defect in code or a branch the patch modifies,
   or in an unmodified caller or callee that the patch makes reachable, is this
   patch's finding and must use `"preexisting": false`; an incomplete
   symmetric fix is also `"preexisting": false`.
9. **`errorNYI()`/`error()` and null returns**: clang's CIRGen and CodeGen use
   `cgm.errorNYI()` (or `error()`) for paths that are deliberately not
   implemented. Verify in the tree under review how those helpers behave: they
   normally emit an error diagnostic and return, and returning a null
   `mlir::Value` or `nullptr` afterwards is the common error-recovery pattern.
   Do not report the null return by itself. Report it only when a caller in the
   target tree consumes the null result without a guard and the resulting
   failure (crash, verifier error, or wrong code) can be demonstrated on that
   path.
10. **Integer-source double rounding that cannot manifest in f16**: a
    narrowing chain `int -> f32 -> f16/bf16` double-rounds only if the
    `int -> f32` step is inexact for values that still produce a *finite*
    result. Judge finiteness per path — the direct result-format conversion
    and the via-f32 conversion separately — and per step's rounding mode.
    For f16 (max finite 65504 < 2^24) the exemption holds for *every*
    integer width whenever every step uses the same IEEE-754 rounding mode:
    `int -> f32` is exact for `|x| <= 2^24`, and above 2^24 the two paths
    still agree — a clamping mode clamps both to ±65504 and a non-clamping
    mode overflows both to ±inf. A finite *direct* f16 result therefore
    does not prove the f32 step was exact, and the exemption is not limited
    to sources that fit f32 exactly. The chain diverges only when the
    intermediate `int -> f32` step overflows to infinity while the f16
    conversion clamps to 65504: `2^128` is such a mixed-mode chain — the
    direct `int -> f16` lowering uses round-toward-zero and clamps to 65504,
    but the intermediate `int -> f32` step uses round-to-nearest-even and
    overflows to infinity. bf16's max finite value exceeds 2^24, so it
    lacks this immunity: `2^128 - 2^119 - 1` converts to bf16 directly as
    `0x7f7f` (finite) but via f32 as infinity (`0x7f80`). Report the chain
    only when an inexact intermediate can affect a finite result on that
    path. This exemption covers integer sources only; an `fp -> fp`
    narrowing chain can double-round at any width, so review those per
    review-core.md item 8.

## 2. Real bugs you must NOT dismiss

1. **The symmetric path is left unfixed**: clang usually has more than one
   implementation of the same conversion (Sema vs CodeGen, classic CodeGen vs
   CIR, constant evaluator vs runtime, C vs C++ frontend). If a patch fixes
   one and misses its twin in the same change, that is a finding. A symmetric
   path is a finding only when the defect actually manifests on that path; if
   the twin path has a representability or range constraint that makes the
   defect unobservable (as with f16's 65504 < 2^24), it is not a bug.
2. **Assertions versus release builds**: an assertion that fires from valid
   code means release builds silently misbehave. Never dismiss it as "just a
   debug assertion".
3. **`isBooleanType()` is not the whole story**: an enumeration with a fixed
   `bool` underlying type converts like `bool` (C23 6.7.3.3p16) but is not
   `isBooleanType()`. Any check that gates on `isBooleanType()` and drives a
   conversion, a normalization or a fast path has to handle such enums too.
4. **Missing normalization after an operation**: a value of bool-like
   representation must be renormalized after arithmetic. Fast paths
   (`atomicrmw`, direct adds) that skip the conversion back through the bool
   representation produce non-canonical objects that later reads or
   `memcpy`/union access can observe.
5. **Sanitizers firing on defined code**: a UBSan/ASan check that fires on a
   conversion the standard defines (for example converting any scalar to
   `_Bool`) is itself the bug.
6. **Diagnostics on one language mode only**: a fix that works in C but not
   in C++, or under `-fms-compatibility`, is incomplete unless the patch says
   why.
7. **Duplicated or leftover code**: a call or state update moved under a
   guard while the original unguarded call remains, or a fix applied to one
   operator/overload and not its sibling, is a real bug.
