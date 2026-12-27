+++
title = "General"
paths = ["*"]
symbols = []
+++
# General: maintainer notes

Generic code-quality, testing, and commit-message review guidance for OpenJDK
changes.

- Do not flag formatting, naming, or include ordering: OpenJDK has repository style checks and reviewers cover them. Only raise a style issue when it hides a real bug (for example misleading indentation).
- Flag a missing JBS issue id prefix (`<id>: <summary>`) only when the commit message claims to fix a specific bug. Do not report missing, incomplete or unverifiable `Reviewed-by:` or `Tested-by:` trailers: reviewer identity and sign-off state are not visible in the repository and cannot be verified from code, so never raise them as a finding.
- A behaviour change needs a regression test in the matching `test/` tree: `test/hotspot/jtreg` for HotSpot, `test/jdk` for the libraries, `test/langtools` for the tools. Name the specific missing case instead of asking generically for tests.
- Do not flag a `jtreg` test for using `@bug` with a JBS id, `@key`, `@modules` or `@requires`, nor for being slow or large unless it changes behaviour.
- Keep one logical change per commit; call out unrelated refactoring mixed into a fix only when it obscures the fix or changes behaviour.
- Check that the commit title and message describe the actual change, including the affected component (e.g. `hotspot`, `java.base`, `javac`, `core-libs`) and the platform, and do not claim a pure refactoring when behaviour changes.
