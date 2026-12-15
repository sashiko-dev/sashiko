+++
title = "DejaGnu Testsuite"
paths = ["*/testsuite/"]
symbols = []
+++
# DejaGnu Testsuite: maintainer notes

What GCC maintainers check in a new or changed test. Don't review the test's code, which is meant to be odd or invalid. Review its directives, because a test that cannot fail does not catch the regression it was added for.

- A test added for a fix fails on a compiler without the fix. Check that each `dg-error`, `dg-warning` and `dg-bogus` sits on the line the compiler reports, which can be the expression or declaration rather than the call that triggered it. A `dg-bogus` on the wrong line passes without the fix, and only the generic "test for excess errors" check catches the regression.
- When the compiler reports a diagnostic on another line, the directive names that line: `{ target *-*-* } .-1` for the line above, or an absolute line number.
- Tests in `c-c++-common/` run as C and as C++. A diagnostic that only one front end emits needs `{ target c }` or `{ target c++ }`. The two front ends can report different columns and wording, so the pattern should match a word both use.
- A test whose result depends on type sizes needs a target selector such as `{ target lp64 }`, `{ target { lp64 || llp64 } }` or `int32plus`. Without one it fails on ILP32 and 16-bit targets.
- A C++ test that needs a language level says so. A test with no `{ target c++11 }` or `{ target c++20 }` in `dg-do`, no `-std=` in `dg-options` or `dg-additional-options` and no `dg-require-effective-target c++11` runs in each standard of the default list, C++98 included, where the same code can mean something else. For example, a user-defined literal suffix lexes as a separate identifier. Prefer the `dg-do` selector to `-std=`, which pins the test to one standard so it no longer runs in the later ones.
- A test for a PR names the PR and its component in a comment before the test code: `// PR c++/NNNNNN`, `// PR libstdc++/NNNNNN`.
- The patch does not edit ChangeLog files. The ChangeLog block in the commit message lists the new test as `New test.` under its directory's ChangeLog: `gcc/testsuite/ChangeLog` for `gcc/testsuite/`, `libstdc++-v3/ChangeLog` for `libstdc++-v3/testsuite/`.
