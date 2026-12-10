# Developer's Certificate of Origin (`Signed-off-by:`) Audit

Audit the commit message and `<fixes_context>` (when present) for valid
Developer's Certificate of Origin (`Signed-off-by:`) trailers:

1. **Presence & Format:** Every submitted patch requires a
   `Signed-off-by: Real Name <email>` trailer using a real human name (not a
   handle/username, placeholder, or bot identity) and a valid routable `<email>`
   address (not missing `<...>` or a placeholder/localhost/bot address).
2. **Reporting & Severity:** If `Signed-off-by:` is missing or clearly broken,
   raise a separate concern on `"commit_message"` and validate it in `findings`
   at **`High`** severity with `"preexisting": false`. Never merge
   `Signed-off-by:` concerns with `Fixes:` concerns.
