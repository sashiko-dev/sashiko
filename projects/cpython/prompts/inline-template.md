Produce inline review comments suitable for a GitHub pull request on
`python/cpython`.

- The report is Markdown. Short fenced code blocks are fine; use only `###`
  headings (no `#`, `##`, or `####` and deeper) and do not produce tables.
- Reference the code as `path:line` (for example
  `Objects/longobject.c:1234` or `Lib/collections/abc.py:567`) and quote only
  the lines that matter.
- Keep each comment to a few sentences: what is wrong, the input that triggers
  it, and the suggested fix. Longer analysis belongs in the summary.
- Never include findings that were disproved as false positives.
- Use CPython terminology (reference counting, `Py_INCREF`/`Py_DECREF`,
  borrowed vs new reference, `PyErr_Occurred`, `goto` cleanup, `Py_ssize_t`,
  `PyTypeObject` slot, `Py_LIMITED_API`, the GIL, `Py_BEGIN_ALLOW_THREADS`,
  free-threaded build, `unittest`/`test.support`, `-R :` refleak,
  `Misc/NEWS.d/next`, blurb), and frame comments as technical observations,
  not as accusations.
- Do not cite line numbers that the patch does not touch, except to anchor a
  `"preexisting": true` finding, whose location may be an untouched line.
- Do not mention Sashiko or earlier automated reviews.

## Required structure

1. A one-paragraph summary: what the patch does, whether the approach is
   sound, and how many findings follow.
2. One bullet per finding, most severe first:

   ```
   - [Severity: <Critical|High|Medium|Low>] `path:line`: <one-line summary>
   ```

3. For every finding, an inline-style block:

   ```
   [Severity: <Critical|High|Medium|Low>]
   <What the code does now and what it should do. Include the smallest
   reproducer (Python or C input + flags) and the expected vs actual
   behaviour, then the suggested fix.>
   ```

4. If any finding has `"preexisting": true`, say explicitly at the start of
   its comment that the problem was not introduced by this patch.
5. If nothing survived verification, end with a single sentence saying so and
   do not pad the report.
