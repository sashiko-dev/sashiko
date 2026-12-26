# OpenJDK False Positive Prevention Guide

Check these conventions before validating a finding, so that real defects are
not rationalized away and non-bugs are not reported.

## 1. Patterns that are NOT bugs

1. **Invariants established immediately before the use**: an `assert()` or a
   checked cast that is guaranteed by the preceding construction is fine.
   Report it only if some input can reach the assertion or the wrong cast.
2. **NFC and pure refactors**: commits that claim NFC do not need new tests.
   Only report a missing test when behaviour changes.
3. **Formatting, naming, include order**: enforced by project style and
   reviewers. Never report these as findings.
4. **Intentionally invalid test inputs**: `test/**` files may contain
   deliberately broken sources, class files or compiler options that test a
   rejection or diagnostic. Do not report the invalid fixture itself as a
   bug. The test driver, assertions, directives and the behaviour the test
   claims to cover are still in scope: a test that no longer exercises its
   stated case (for example because a required option was removed or the
   assertion was weakened) is a finding.
5. **`ShouldNotReachHere()` in a fully handled switch**: unless a new enum or
   kind makes it reachable, that is a design decision, not a bug.
6. **Existing upstream behaviour**: a defect that predates the patch is not a
   regression of this patch, so do not report it as one. Do not drop it
   either: report a real pre-existing defect with `"preexisting": true` so it
   is tracked separately from the patch's own regressions. Check whether the
   failure was already reachable at the baseline commit: if it was, the
   finding is `"preexisting": true` even when it lies in the same function or
   branch the patch edits (for example a leak that also exists when only a
   diagnostic nearby changes). Use `"preexisting": false` only when the patch
   introduces the defect, changes its reachability, inputs or behaviour, or
   leaves a symmetric twin unfixed while fixing its counterpart (an
   incomplete fix is the patch's own finding).
7. **Platform-specific code**: changes under `src/hotspot/os/`, `cpu/` or
   `os_cpu/` affect only that platform. A behaviour or check that differs
   from the generic path only where the platform's ISA or OS contract says so
   is not a bug; a missing counterpart in another supported platform is a
   finding.
8. **Preview or experimental features**: code behind `@enablePreview` or an
   experimental flag may change behaviour only when the feature is enabled.
   Do not report differences that the feature flag or build option excludes.

## 2. Real bugs you must NOT dismiss

1. **The symmetric path is left unfixed**: HotSpot implements the same
   operation in the interpreter, C1, C2, and platform-specific stubs, and the
   JDK duplicates checks across modules. If a patch fixes one and misses its
   twin in the same change, that is a finding.
2. **Assertions versus release builds**: an assertion that fires from valid
   input is a real finding; never dismiss it as "just a debug assertion".
   It is not, by itself, proof that release builds silently misbehave:
   report the debug failure and check separately what the release build
   does, stating that impact explicitly.
3. **Missing memory barrier or ordering**: an access that is correct on
   x86-TSO can still be broken on weakly ordered targets. Do not accept "x86
   works" as proof that a missing acquire/release is harmless.
4. **Missing GC barrier or root**: a store to an `oop` field, an array
   element, or a global root without the required barrier or handle scope is
   a real bug, even if the collector in the default configuration happens
   not to move the object.
5. **Duplicated or leftover code**: a call or state update moved under a
   guard while the original unguarded call remains, or a fix applied to one
   overload and not its sibling, is a real bug.
6. **Diagnostics on one language mode only**: a fix that works for one
   `--release`/`--enable-preview` or source version but not another is
   incomplete unless the patch says why.
7. **Tests that do not test the fix**: a new `jtreg` test that passes before
   the fix or that ignores a required `@run`/`@compile` option is a finding;
   state exactly which assertion or option is missing.
