# Defensive framing for Linux source-code review

## Goal

The current wording appears to contribute to frequent false positives in
models' cyber-safety checks, causing them to block defensive source-code
review as though it were offensive security work.

Describe Linux patch review and codebase scanning as defensive source-code
review that helps maintainers identify and fix defects. Replace the patch
security stage's red-team role and the scan workflow's researcher and
deep-scan framing with direct descriptions of the engineering task.

## Scope

Change only the role sentences in the Linux patch-review security prompt,
scan security prompt and shared scan system prompt. Keep their remaining
instructions, defect categories, Linux threat-model boundaries, actor and
privilege requirements, non-dismissal rules and output contracts intact.
Keep stage names, selection, tools and severity rules unchanged.

Codebase scanning still checks every listed function for existing defects;
the wording does not restrict it to patch regressions. Other project
profiles and provider refusal handling are outside this change.

## Validation

Keep the existing rendering tests unchanged and run the repository's
formatting, lint and test checks. Verify that the production diff contains
only the three role-sentence replacements and that all other prompt
instructions are unchanged from the base revision.
