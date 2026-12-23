+++
title = "Core Libraries"
paths = ["src/java.base/", "src/java.logging/", "src/java.xml/", "src/java.net.http/", "src/java.security.jgss/", "src/java.security.sasl/", "src/java.naming/", "src/java.management/"]
symbols = ["VarHandle", "MethodHandle", "Unsafe"]
+++
# Core Libraries: maintainer notes

Review guidance for patches touching the JDK class libraries under
`src/java.*/share/classes/` and their native code.

- API compatibility is a contract: a public method's return value, thrown
  exception (including `NullPointerException` vs. another exception), and
  documented behaviour must not change for existing callers. A new public API
  needs the right `@since` tag; do not require release notes, which are
  tracked in JBS outside the `openjdk/jdk` tree.
- The patch must not weaken an active security boundary: check module
  encapsulation (`@modules`, `opens`/`exports`), `--enable-native-access`
  gates, and caller-sensitive checks on the modified path. Do not flag
  removal of legacy `SecurityManager` or `AccessController.doPrivileged`
  calls: JEP 486 permanently disabled SecurityManager in JDK 24 and the
  master tree is removing that legacy code.
- Character encoding, time zone, locale and number formatting changes ripple
  through many tests; verify against the Unicode/CLDR rules and the
  documented default, not just the current test machine's locale. If neither
  the checkout nor the configured references contain the Unicode/CLDR rule
  for the targeted version, do not report a standards violation: state that
  the rule could not be verified instead.
- `VarHandle` and `MethodHandle` access modes carry memory-ordering
  semantics (`getAcquire`/`setRelease`/`compareAndSet`, etc.); a change that
  drops or weakens an ordering guarantee is a concurrency bug.
- Changes to `jdk.internal.misc.Unsafe`, `sun.misc.Unsafe` or hidden-class
  support are visible to many frameworks; check that no existing access mode
  or reflective access breaks.
- Check the `src/java.base/<os>/` native implementations for every supported
  OS when a `share/` change relies on a native helper; a missing platform
  implementation is a build break.
- Tests for the library modules covered by this note belong under
  `test/jdk/` with the matching `@modules` and `@run main` headers; a test
  that passes without the fix is not a test.
