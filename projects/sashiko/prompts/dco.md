# Developer's Certificate of Origin (`Signed-off-by:`) Audit

Audit the commit message and `<fixes_context>` (when present) for valid
real-name Developer's Certificate of Origin (`Signed-off-by:`) trailers:

1. **Presence & Real-Name Identity:** Every commit must include a
   `Signed-off-by: Full Name <email>` trailer (`git commit -s`) using a real
   human name (first and last name) — NOT a single-word handle, cryptic
   nickname, username, placeholder (such as `Your Name`), or AI/bot identity —
   and a valid routable `<email>` address (not missing `<...>` or a
   placeholder/localhost/bot address).
2. **Reporting & Severity:** If `Signed-off-by:` is missing or clearly broken,
   raise a separate concern on `"commit_message"` and validate it in `findings`
   at **`High`** severity with `"preexisting": false`. Do not merge
   `Signed-off-by:` concerns with `Fixes:` concerns.
