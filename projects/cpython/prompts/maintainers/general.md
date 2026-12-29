+++
title = "General"
paths = ["*"]
symbols = []
+++
# General: maintainer notes

Generic code-quality, testing, and commit-message review guidance for CPython
changes.

- CPython does NOT use `Signed-off-by` / a DCO. A contributor signs the PSF
  contributor agreement (CLA), which the `python-cla-bot` verifies on the pull
  request; reviewers do not gate on a `Signed-off-by` trailer. Never flag a
  missing `Signed-off-by`/`Reviewed-by`/`Co-authored-by` trailer: commit
  trailers are not a CPython requirement and cannot be verified from the tree.
- A user-visible change needs a NEWS entry under `Misc/NEWS.d/next/<type>/`,
  normally created with the `blurb` tool (or `blurb-it`), as a file named
  `<datetime>.gh-issue-<issue-number>.<nonce>.rst`. Exceptions that do NOT need
  one: documentation-only changes, strictly internal changes with no
  user-visible effect, changes that already have a NEWS entry, and reverts of
  changes not yet in any release. A fix or adjustment to an earlier unreleased
  change needs no new entry if the original entry stays valid.
- A change that is particularly interesting to end users (new features,
  significant improvements, backwards-incompatible changes) also needs a
  `Doc/whatsnew/` entry, reusing the NEWS wording.
- Flag a missing or stale NEWS/`Doc/whatsnew/` entry as a Low process finding
  only when the code change is user-visible and otherwise correct; it is not a
  correctness defect by itself.
- A behaviour change needs a regression test under `Lib/test/` using
  `unittest`/`test.support`. Name the specific missing case instead of asking
  generically for tests.
- Do not flag formatting, naming, comment wording, or import order: PEP 7 (C)
  and PEP 8 (Python) are enforced by the project's pre-commit/CI tooling.
- Keep one logical change per commit; call out unrelated refactoring mixed into
  a fix only when it obscures the fix or changes behaviour.
- Check that the commit title and message describe the actual change and the
  affected component; do not claim a pure refactoring when behaviour changes.
