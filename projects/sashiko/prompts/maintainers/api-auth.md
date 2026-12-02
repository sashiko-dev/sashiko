+++
title = "HTTP API, Authentication, and Access Control Policy"
paths = [
    "src/access.rs",
    "src/api.rs",
    "src/auth.rs",
    "src/db/preexisting_disclosures.rs",
    "src/server.rs",
    "src/worker/prompts.rs",
    "src/workflows/linux_patch_review.rs",
    "src/workflows/related_preexisting.rs",
    "src/workflows/review_map.rs",
]
symbols = [
    "AclSettings",
    "AuthUser",
    "BugAccess",
    "LocalToken",
    "Principal",
    "SectionTitle",
    "is_authorized",
    "presents_local_token",
    "resolve_bug_read_principal",
]
+++

## Authentication and Secret Comparison

- All bearer token and secret comparisons in `src/auth.rs` and `src/server.rs`
  must use constant-time equality (`subtle::ConstantTimeEq`) on raw byte slices.
  Flag any standard `==` or early-returning prefix comparison on secret values.
- `LocalToken` files must be created with mode `0600` before writing token
  bytes.
- When the server is started in `read_only` mode (`--read-only`), all state-
  mutating HTTP endpoints must be rejected even if a caller presents a valid
  token.

## Bug Access Control and Redaction Policy

- Every HTTP handler or database query that returns bug records, counts, facets,
  or review transcripts tied to restricted bugs must enforce `Principal` and
  `BugAccess` filtering consistently across both single-item lookups and bulk
  list/stats queries.
- Access checks must fail closed: when a bug or patchset has no resolved
  maintainer sections (and is not public or explicitly granted via a capability
  UUID), section-scoped maintainer roles must not gain access by default.
- Knowing a bug's public `<project>-<uuid>` identifier in a direct URL may
  grant read access (`BugAccess::Read` via `resolve_bug_read_principal`) to
  that specific bug when policy permits, but must never elevate the caller to
  `Comment` or `Manage` or expose unrelated restricted bugs in list endpoints.
- When redacting restricted fields from API responses for unprivileged callers,
  ensure every side channel in the response payload (summaries, inline logs,
  `output_raw`, `review_map`, `related_preexisting_dismissed`, `preexisting: true`
  concerns, counts, and error messages) respects the same access boundary across
  every sibling endpoint and query parameter branch (`/api/patch`, `/api/patchset`,
  `/api/review`, `/api/review_log`).
- Never place unapproved capability `bugid` slugs or blocked `SecuritySensitive`
  pre-existing bug details into workflow prompts, dismissed state, or review
  transcripts that may be served to callers without global bug visibility.

## Sign-In Token Transport, Proxy IP, and Rate-Limiting Policy

- Never pass sign-in or bearer JWTs in URL query parameters on pages that load
  third-party scripts or send `Referer` headers; serve `/auth/verify` from an
  isolated minimal page with `Referrer-Policy: no-referrer`, `Cache-Control:
  no-store`, and strict CSP, and enforce single-use atomic consumption of
  sign-in tokens on redemption.
- Only consult `X-Forwarded-For` or `X-Real-Ip` when the direct TCP peer is a
  trusted loopback/private proxy, walking `X-Forwarded-For` right-to-left and
  skipping internal proxy hops so unauthenticated callers cannot spoof client
  IPs.
- Never charge global outbound rate-limit quotas on ineligible or
  unauthenticated requests, and enforce hard size bounds with stale-entry
  eviction on all in-memory per-IP and per-address rate-limiter maps without
  allocating new entries on rejected requests.
- Validate untrusted path parameters before constructing HTTP `Redirect` or
  `HeaderValue` responses (percent-encoded control characters panic `axum`'s
  `Redirect::temporary`), and preserve baseline security headers
  (`X-Content-Type-Options`, `X-Frame-Options`, `Referrer-Policy`,
  `Content-Security-Policy`) on router responses.
