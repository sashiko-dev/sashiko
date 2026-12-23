# Severity Levels

Calibrate every validated finding to one of `Critical`, `High`, `Medium` or
`Low`, based on what it does to Java programs and the OpenJDK JVM or JDK itself.

> The JVM runs untrusted bytecode and parses attacker-controlled class files
> and network data, so memory-safety bugs in HotSpot and security flaws in the
> core libraries are security issues. A JIT miscompilation silently corrupts
> every program the JIT compiles. Weight findings accordingly.

## Critical

**Silent miscompilation or wrong behaviour of valid Java programs**, memory
corruption, or security-relevant state corruption without any diagnostic:
- C1 or C2 miscompilation: wrong result, wrong deoptimization state, missing
  or incorrect GC barrier or safepoint, a bad intrinsic or type/range
  assumption.
- A core library returning a wrong result, violating its documented contract,
  or corrupting shared state.
- Out-of-bounds access, use-after-free, or memory corruption reachable from a
  valid or malicious Java program or class file.
- A HotSpot assertion that fires on valid input only when the release-build
  path it removes is proven to corrupt state, miscompile, or produce a wrong
  result; if the release build takes a safe or diagnostic-only path, rate it
  High.

## High

**Crashes on valid input**, security-relevant failures, or broken build and
test infrastructure:
- HotSpot `assert` / `guarantee` / `fatal` failure, null dereference, stack
  overflow, or infinite loop reachable from a valid Java program, class file
  or JVM configuration, when the release-build outcome is safe or
  diagnostic-only (rate Critical only when it silently corrupts state or
  results).
- `javac` accepting invalid code or rejecting valid code, or a wrong or
  missing diagnostic.
- Build breakage on a supported platform or configuration.

## Medium

**Diagnostics, crashes on already-invalid input, and performance issues**:
- Wrong diagnostic wording or position, missing `@since` or documentation.
- Crash on malformed input after an earlier error.
- Significant performance regression in a hot path, or an unbounded
  compile-time or run-time blowup.
- Host-side resource leaks.

## Low

Minor defects with no wrong output and no crash:
- Imprecise diagnostic wording or log message.
- Dead code or redundant checks that do not hide a bug.
- Missing test coverage for behaviour that is already correct.
