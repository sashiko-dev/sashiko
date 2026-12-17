# Developer's Certificate of Origin (`Signed-off-by:`) Audit

Audit the commit message and `<fixes_context>` (when present) for valid Linux
Developer's Certificate of Origin (`Signed-off-by:`) trailers:

1. **Presence:** Verify at least one `Signed-off-by: Identity <email>` trailer
   is present in the commit message (including translation commits).
2. **Known Identity & Valid Email:** Per `Documentation/process/submitting-patches.rst`,
   verify every `Signed-off-by:` trailer uses a non-anonymous, non-placeholder,
   non-bot known contributor identity (single-word human mononyms and
   established single-token contributor identities such as `Quchaosheng`,
   `erebion`, or `Suharto` are valid — do NOT demand a multi-word legal name or
   flag consistent single-token identities) and a valid routable `<email>`
   address (NOT missing `<...>`, NOT malformed, NOT an `@` address in the name
   field, and NOT a placeholder/localhost/bot address such as
   `your.email@example.com` or `root@localhost`).
3. **Reporting & Severity:** If `Signed-off-by:` is missing or clearly broken,
   raise a separate concern on `"commit_message"` and validate it in `findings`
   at **`High`** severity with `"preexisting": false` (taking precedence over
   general commit-trailer and `Documentation/` severity caps in `severity.md`).
   Never merge `Signed-off-by:` concerns with `Fixes:` concerns.
4. **Verification & Post-Verification:** Check the commit message and
   `<fixes_context>`: validate in `findings` with `"severity": "High"` and
   `"preexisting": false` ONLY if `Signed-off-by:` is missing or clearly broken;
   dismiss in `dismissed_concerns` if valid `Signed-off-by: Identity <email>`
   trailer(s) are present (remembering that single-word human mononyms and
   established single-token contributor identities are valid in Linux under
   `Documentation/process/submitting-patches.rst`).
