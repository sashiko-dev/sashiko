# CPython False Positive Prevention Guide

Check these conventions before validating a finding, so that real defects are
not rationalized away and non-bugs are not reported.

## 1. Patterns that are NOT bugs

1. **Invariants established immediately before the use**: a non-null or
   type guarantee that was just checked on the same path is fine. Report it
   only if some input can reach the use without the check.
2. **NFC and pure refactors**: commits that claim no behavioural change do not
   need new tests or a NEWS entry. Only report a missing test or NEWS entry
   when behaviour changes.
3. **Formatting, naming, comment wording**: PEP 7/PEP 8 style is enforced by
   the project's tooling and reviewers. Never report these as findings.
4. **Intentionally invalid test inputs**: `Lib/test/` files may contain
   deliberately broken Python, bad encodings, or platform-specific code as
   fixtures. Do not report the invalid fixture itself as a bug. The test
   driver, assertions, skip/`@support.requires_*` guards and the behaviour the
   test claims to cover are still in scope.
5. **`Py_UNREACHABLE()` / `assert(0)` in a fully handled switch**: unless a new
   enum value or slot makes it reachable, that is a design decision, not a bug.
6. **Existing upstream behaviour**: a defect that predates the patch is not a
   regression of this patch, so do not report it as one. Do not drop it either:
   report a real pre-existing defect with `"preexisting": true` so it is
   tracked separately. Check whether the failure was already reachable at the
   baseline commit: if it was, the finding is `"preexisting": true` even when
   it lies in the same function the patch edits (for example a refcount leak
   beside a diagnostic change). Use `"preexisting": false` only when the patch
   introduces the defect, changes its reachability, inputs or behaviour, or
   leaves a symmetric twin unfixed while fixing its counterpart (an incomplete
   fix is the patch's own finding).
7. **Platform-specific code**: `PC/` (Windows) code, platform-only native
   extension modules (for example `Modules/winreg.c`), and platform-specific
   `#ifdef` branches under `Python/` and `Modules/` affect only their platform
   or operating system. A behaviour or check
   that differs from the generic path only where the platform's OS/architecture
   contract says so is not a bug; a missing counterpart in another supported
   platform is a finding.
8. **Refcount patterns that are correct by convention**: a function that
   returns a "new reference" and stores it in a variable that is later
   `Py_DECREF`-ed at a single cleanup label is correct. Do not flag a borrowed
   reference that is only used within the statement where it was obtained.
   Flag only references that are stored, returned, or used across a call that
   can decref the owner.

## 2. Real bugs you must NOT dismiss

1. **The symmetric path is left unfixed**: CPython often has a C accelerator
   and a pure-Python fallback for the same feature, or several type slots that
   must agree (`nb_add`/`nb_inplace_add`, `tp_iter`/`tp_iternext`,
   `__getitem__`/`__class_getitem__`). If a patch fixes one and misses its twin
   in the same change, that is a finding.
2. **Assertions versus release builds**: an assertion that fires from valid
   input is a real finding; never dismiss it as "just a debug assertion". It is
   not, by itself, proof that release builds silently misbehave: report the
   debug failure and check separately what the release build does, stating that
   impact explicitly.
3. **A swallowed error return**: a `NULL` or `-1` return that is ignored, a
   `PyErr_Occurred()` check placed after a call that can clear the exception,
   or a path that returns a value with an exception set is a real bug, even if
   the test suite happens to pass.
4. **A refcount imbalance on an error path**: a `goto` error path that skips a
   `Py_DECREF`, or a success path that double-decrefs, is a real bug even when
   it only leaks one object per call.
5. **Duplicated or leftover code**: a call or `Py_INCREF`/`Py_DECREF` moved
   under a guard while the original unguarded one remains, or a fix applied to
   one overload and not its sibling, is a real bug.
6. **A GIL/free-threading assumption**: code that is correct only with the GIL
   held but runs under `Py_BEGIN_ALLOW_THREADS` or in a `--disable-gil`
   (free-threaded) build without the required lock or atomic access is a real
   bug; do not accept "the GIL protects it" when the patch releases it.
7. **Tests that do not test the fix**: a new test that passes before the fix,
   or that is guarded by a `@support.requires_*`/`@unittest.skipUnless` that
   skips it in the configuration the fix targets, is a finding; state exactly
   which assertion or guard is missing.
