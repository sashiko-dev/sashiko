# Application Security Audit Guide

Sashiko is an internet-facing service and local tool that handles embargoed
vulnerability reports, capability URLs, authentication tokens, untrusted
mailing-list/webhook inputs, and git fetches. This guide defines the concrete
application-security invariants the `security` stage must enforce on every
change (in addition to `prompt-injection.md`).

## 1. Access Control, Capability URLs, and Cross-Endpoint Redaction Parity

- **Every read path must enforce the same boundary.** A change to `src/server.rs`,
  `src/db/`, `src/worker/prompts.rs`, `src/workflows/related_preexisting.rs`,
  `src/workflows/review_map.rs`, or `src/workflows/linux_patch_review.rs` that
  persists or serializes data derived from tracked bugs must be checked across
  **all** sibling endpoints (`/api/patch`, `/api/patchset`, `/api/review`,
  `/api/review_log`, `/api/bug*`, `/api/bugs*`, `/api/prom/*`) and all query
  branches. In particular, the worker output JSON assembled in
  `src/worker/prompts.rs` is stored verbatim in `ai_interactions.output_raw`
  and returned on public review endpoints: whenever a diff adds or populates a
  field in `src/worker/prompts.rs` (or a workflow state field serialized there)
  containing tracked-bug metadata, dismissed candidates, `security_sensitivity`,
  `security_reasoning`, or `bugid` slugs, inspect `src/server.rs` with tools to
  verify that callers without `Principal::has_global_bug_visibility()` cannot
  read that field via `/api/review`, `/api/review_log`, `/api/patch`, or
  `/api/patchset` — even if the commit says "nothing mails them yet".
- **No capability slug leaks before approval.** A bug's `<project>-<uuid>`
  (`bugid`) is a read capability. Never put unapproved `bugid` slugs,
  security-classified open bugs, or `SecuritySensitive` details into candidate
  prompts, dismissed state (`related_preexisting_dismissed`), or review
  transcripts (`reviews.logs`, `ai_interactions.input_context`) that could be
  read by callers without `Principal::has_global_bug_visibility()`.
- **Complete `review_map` and log redaction.** When redacting private
  `preexisting: true` items for callers without global bug visibility, verify
  every container is scrubbed — not just top-level `concerns`/`findings`, but
  also `review_map.raw_concerns`, `review_map.raw_dismissed_concerns`,
  `review_map.deduplicated_clusters`, `review_map.verification.*`,
  `review_map.post_verification.*`, `review_map.threads`, `review_map.stages`,
  and `failed_stages`, plus any upstream `source_ids`/`cluster_ids`
  reclassified as `preexisting: true` during verification. Also verify
  `reviews.logs` (`Vec<AiMessage>` without `stage` keys) and `input` are
  withheld whenever a review references private bugs or `related-preexisting-*`
  stages.
- **Fail closed.** Missing maintainer sections, unknown principals, or
  `read_only` mode must deny access rather than fall back to permissive defaults.
  All secret/token comparisons must use `subtle::ConstantTimeEq`.

## 2. Authentication, Sign-In Links, and Token Lifecycle

- **Never put secrets or sign-in JWTs in URL query strings on pages that load
  third-party scripts or send `Referer` headers.** Sign-in links must use URL
  fragments (`#token=...`) and redeem via `POST /api/auth/verify` from an
  isolated `/auth/verify` page with zero third-party scripts,
  `Referrer-Policy: no-referrer`, `Cache-Control: no-store`,
  `X-Frame-Options: DENY`, and strict CSP.
- **Single-use redemption across leeway.** One-time sign-in tokens must be
  atomically consumed in SQLite (`consumed_sign_in_tokens`) with retention
  exceeding `jsonwebtoken::Validation`'s 60-second `exp` leeway so replays
  during the leeway window are rejected.
- **Consistent client session storage.** Changes to auth redemption pages or
  `static/index.html` must agree on the exact `localStorage` key names
  (`sashiko_session_token`, `sashiko_session_email`) and clear tokens from
  `window.location` via `history.replaceState` before network calls.
- **`LocalToken` permissions.** Local operator token files must be created with
  mode `0600` before writing bytes.

## 3. Proxy IP Trust, Rate Limiting, and DoS Resistance

- **Trusted-proxy IP extraction.** Never trust `X-Forwarded-For` or `X-Real-Ip`
  from arbitrary remote peers. Honor forwarded headers only when the direct TCP
  peer is a trusted loopback/private proxy, walking `X-Forwarded-For`
  right-to-left and skipping internal proxy hops so unauthenticated callers
  cannot spoof client IPs.
- **Separate per-IP vs global outbound quotas.** Rate limiters protecting
  expensive/outbound resources (such as email delivery) must not let ineligible
  or unauthenticated requests exhaust global outbound quotas for legitimate
  users.
- **Bounded memory and input sizes.** In-memory rate-limiter or cache maps must
  enforce hard key limits with expiry pruning/eviction, must not insert new
  entries on already-rejected requests, and must cap untrusted string inputs
  (e.g., email addresses, slugs, webhook bodies).
- **No handler panics on untrusted input.** Untrusted path or query segments
  must be validated before `axum::response::Redirect::temporary`, `HeaderValue`
  construction, or UTF-8 string slicing (percent-encoded CR/LF or control
  characters panic `Redirect::temporary`).

## 4. SSRF, Remote Repository URLs, and Git Transport Safety

- **Strict IP and host validation.** Every entry point accepting a remote
  repository URL (webhooks, `POST /api/submit` when a remote fetch will occur,
  prerequisite/series fetches) must validate hosts via `std::net::IpAddr`
  (unwrapping IPv4-mapped/compatible IPv6) plus alternate numeric/octal/hex
  IPv4 notations, blocking loopback, RFC 1918, CGNAT (`100.64.0.0/10`),
  link-local, unspecified, ULA (`fc00::/7`), IPv6 link-local (`fe80::/10`),
  metadata hosts, malformed bracketed/zone-ID hosts, and `git@` SCP-style
  bracketed IPv6 or multi-`@` host tricks.
- **Preserve legitimate local CLI paths.** When validating `POST /api/submit`,
  check `effective_repo` after `already_local` resolution so commits already
  present in the server's local repository are not rejected when `sashiko-cli
  local` sends a working-directory path.
- **Git protocol and argument safety.** Remote git fetches from untrusted URLs
  must disable `file://`, `ssh://`, and HTTP redirects
  (`protocol.file.allow=never`, `protocol.ssh.allow=never`,
  `http.followRedirects=false`), pass `--` before untrusted remote/ref args,
  and spawn git exclusively via `git_cmd::*` (never `Command::new("git")`).

## 5. Web UI (`static/`) and HTTP Security Headers

- **Baseline headers.** Router middleware must attach `X-Content-Type-Options:
  nosniff`, `X-Frame-Options: DENY`, `Referrer-Policy: no-referrer`, and
  `Content-Security-Policy` without clobbering stricter per-route headers (such
  as `/auth/verify`).
- **DOM XSS and URL schemes.** Any dynamic `href`/`src` populated from API or
  forge metadata (`mr_url`, links, emails) must validate an explicit
  `^https?://` scheme before rendering; all untrusted text inserted into HTML
  must be escaped (`escapeHtml` / `textContent`).
- **Third-party script hygiene.** Do not hardcode third-party analytics IDs in
  `static/index.html` (analytics must be opt-in and never load on `/auth/*` or
  URLs containing `token=`), and set `referrerpolicy="no-referrer"` on external
  CDN scripts without breaking synchronous script dependencies.

## What is not a finding

- DNS rebinding against `is_safe_repo_url` (explicitly documented as a
  best-effort host filter behind webhook/submit auth).
- Public review logs on ordinary non-embargoed reviews that have no linked bugs,
  no private pre-existing items, and no `related-preexisting-*` stages.
- Local-only CLI operations (`sashiko review`, `already_local` submissions)
  reading the user's own local repository when no remote fetch is performed.
