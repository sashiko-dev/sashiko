+++
title = "Standard Library (Python)"
paths = ["Lib/"]
symbols = ["unittest", "asyncio"]
+++
# Standard Library (Python): maintainer notes

Review guidance for patches touching the pure-Python standard library under
`Lib/` (and the pure-Python fallbacks of accelerated modules).

- A documented contract is a contract: a public function's return value,
  raised exception type, `repr`, `hash`, iteration order, or `__eq__`
  behaviour must not change for existing callers without an intentional,
  documented design and a NEWS entry. Check `Doc/library/*.rst` for the stated
  contract.
- Symmetry with the C accelerator: many modules have both a C implementation
  and a pure-Python fallback (`_json` vs `json`, `_collections` vs `collections`, `heapq` C helpers
  vs pure-Python). A patch that fixes one
  and not the other makes the two diverge for exactly the inputs it fixes.
- New public names need the matching `Doc/` entry and, for module-level API,
  `__all__`; a missing `__all__` export or an undocumented public name is a
  process finding, not a correctness bug.
- Do not flag `Lib/test/` fixtures as bugs: test files deliberately contain
  invalid, weird or platform-specific code. The test driver, its assertions,
  skip guards (`@support.requires_*`, `@unittest.skipUnless`) and the coverage
  it claims remain in scope.
- Concurrency primitives (`asyncio`, `threading`, `concurrent.futures`,
  `subprocess`) must preserve their documented guarantees; a change that
  weakens a synchronization, cancellation, or resource-cleanup guarantee is a
  behaviour change, not a refactor.
- Character encoding, locale, time zone and number-formatting changes ripple
  through many tests; verify against the documented/Unicode behaviour, not just
  the current machine's locale. If the checkout or configured references do not
  contain the Unicode/CLDR rule for the targeted version, do not report a
  standards violation: state that the rule could not be verified.
