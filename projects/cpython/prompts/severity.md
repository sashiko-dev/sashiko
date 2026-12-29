# Severity Levels

Calibrate every validated finding to one of `Critical`, `High`, `Medium` or
`Low`, based on what it does to Python programs and to the CPython interpreter
and standard library itself.

> CPython runs untrusted or arbitrary Python code and parses
> attacker-controlled bytecode, files and network data, so reference-count and
> memory-safety bugs in the C core are memory-safety and often security bugs. A
> silent semantics change corrupts every program that depends on the old
> behaviour. Weight findings accordingly.

## Critical

**Reference-count/memory corruption, silent behaviour changes of valid Python
code, ABI breaks, or security-relevant state corruption without a diagnostic:**
- `Py_INCREF`/`Py_DECREF` imbalance, use-after-free, or a dangling borrowed
  reference reachable from valid Python code.
- A builtin, standard-library, parser or runtime change that silently alters
  the observable semantics of valid code (wrong result, wrong exception, a
  changed ordering or `repr`/`hash` contract) with no documented intent.
- Out-of-bounds access or buffer overflow reachable from valid Python code or
  from untrusted input (pickle, `marshal`, network protocols, file parsing).
- A public C API/ABI break: a changed public structure layout, a removed or
  re-signed public function, or a broken `Py_LIMITED_API`/stable-ABI contract.
- An assertion that fires on valid input when the release-build path it removes
  provably corrupts state or produces a wrong result; if the release build
  takes a safe or diagnostic-only path, rate it High.

## High

**Crashes on valid input, interpreter-state corruption, or broken builds:**
- Null dereference, stack overflow, `assert()`/`Py_FatalError`/`abort()`
  failure, or an unbounded loop reachable from valid Python code, when the
  release-build outcome is safe or diagnostic-only (rate Critical only when it
  silently corrupts state or results).
- Exception-state corruption: a swallowed `NULL`/`-1` return, a pending
  exception overwritten, or a non-error return with an exception set, when it
  surfaces as the wrong exception or a spurious `SystemError`.
- A resource leak of a system resource (file descriptor, memory, thread/lock)
  on a hot or unbounded path.
- Build breakage on a supported platform or configuration.

## Medium

**Diagnostics, crashes on already-invalid input, and correctness/quality
issues with limited reach:**
- Wrong or misleading exception message, `DeprecationWarning`/`Warning` category
  or location, or a wrong or misleading documentation update for a user-visible change.
- A crash on malformed input after an earlier error (e.g. a parser error path
  that leaves a half-built state).
- A significant performance regression in a hot path, or unbounded
  memory/CPU growth.
- A refleak found only by `./python -m test -R :` on a rarely exercised path.

## Low

Minor defects with no wrong output and no crash:
- A missing `Misc/NEWS.d/next` entry where the change is user-visible but the
  behaviour is correct (the NEWS entry itself is a process, not a defect, when
  the code is right).
- Dead code, a redundant check, or an outdated comment that does not hide a
  bug.
- Missing test coverage for behaviour that is already correct.
- Docs-only or test-only changes with a factual error but no code impact.
