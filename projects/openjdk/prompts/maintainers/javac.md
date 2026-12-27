+++
title = "javac and Langtools"
paths = ["src/jdk.compiler/", "src/jdk.javadoc/", "src/jdk.jshell/", "src/jdk.jdeps/", "test/langtools/"]
symbols = ["DiagnosticPosition", "JCTree", "JavacTask"]
+++
# javac and Langtools: maintainer notes

Review guidance for patches touching `javac`, `javadoc`, `jshell` and the
other tools under `src/jdk.*/`.

- A diagnostic must be emitted through the existing diagnostic machinery
  (`DiagnosticPosition`, `Log`, `Errors`) with a stable key and position.
  Report a confirmed diagnostic regression — a new hard-coded English
  message that bypasses the key machinery, or a new key whose golden `.out`
  files were not updated — as a finding; intentional diagnostic changes that
  update the fixtures are fine.
- Wording, position and `-Xlint` gating of a diagnostic are user-visible:
  check that existing `-Xlint`/`-Werror` classes and `--release`/source-version
  gates still match, and that tests under `test/langtools/tools/javac` expect
  the new message.
- `javac` must not crash on invalid source: an exception or assertion reached
  through a syntax or type error is a finding, and the diagnostic should be
  reported at the right position without cascading noise.
- Annotation processing, `--add-exports`/`--add-reads`, and module declaration
  changes must keep the module graph valid for all release versions the patch
  claims to support.
- Tests for `javac` diagnostics use `@compile` with `-XDrawDiagnostics` and
  compare with golden `.out` files; a behaviour change needs both the code
  and the matching test update, and a test-only change must say which
  expected output moved and why.
