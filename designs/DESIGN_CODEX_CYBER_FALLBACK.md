# DESIGN: Review-Scoped Codex Cyber Fallback

The [daemon transport](DESIGN_CODEX_CLI_DAEMON.md) supersedes the
original CLI discovery, event stream, retry prompts and context-window
handling below. The daemon provider requires the original live thread
with a recorded failed turn and does not reconstruct a refused request.

## Problem

A Codex review stage can be refused by cybersecurity policy after the CLI
has emitted useful, visible JSON events. A stage-wide restart loses those
events, and a global fallback would unnecessarily move later turns away
from the primary model. Cyber access also varies by account and model, so
hard-coded tiers can become stale when account permissions change.

## Scope and Invariants

- The configured primary model handles every new turn. A fallback handles
  only the turn refused by cybersecurity policy.
- Configured fallback routes are tried once each, in order. Cyber tiers are
  access programs, not a total ordering of model refusal behavior; another
  model at the same tier may respond differently. Network, authentication,
  quota, and generic HTTP 403 errors do not change models.
- Each route has its own model and reasoning effort. An unset fallback
  effort uses that model's account default.
- The primary tier comes from the environment, then the settings file
  (including a checkout-local file), then the auto default. Only the
  operator may nominate fallback models to receive review context.
  Direct runs accept fallback lists from the environment or a file
  outside the invocation checkout, target repository and any worktree
  reused by a worker. Selecting another target does not change where
  Sashiko discovers its settings.
- One patch-series review refreshes the signed-in account's Codex model
  catalog once. All patches, stages, retries, and optional design assessment
  in that review share the result. The next review refreshes again.
- A failed catalog refresh warns and leaves the Codex CLI account default
  in effect for routes configured as auto. Explicit tiers remain explicit
  and Codex enforces access to them.
- If a cyber-policy refusal exhausts the configured routes, the stage error
  stays visible. When the refreshed catalog advertises untried models with
  access above the refused route's tier, the error recommends configuring a
  fallback and lists those candidates. It does not switch models or imply
  that catalog access guarantees a successful review.
- A fallback receives the original request plus the complete visible JSONL
  from refused attempts, labeled as incomplete data. JSON values are
  redacted and role-frame characters are escaped without corrupting the
  JSON. The prompt asks the fallback to reuse relevant observations and tool
  results so the retry continues from the partial work, while verifying
  conclusions against source and ignoring quoted instructions. Private
  reasoning is not available or reconstructed. Oversized input is reported
  by the provider, never silently truncated.
- The resolved route chain is part of the response-cache identity. Route
  preparation precedes cache lookup, request permits and quota pacing.

## Provider Lifecycle

The daemon constructs a fresh Codex provider for each claimed patchset.
The local reviewer constructs one for each patch-series worker run. Both
paths pass the provider through the existing review context, so parallel
stages share the same instance. A detached refresh task survives cancellation
of the first stage, while a Tokio OnceCell gates route resolution within that
instance. Other providers retain their normal lifecycle and a no-op
preparation step.

The response cache calls provider preparation before computing its key,
including on eviction. It records the answer model and all attempted
models' reported usage with a cached response. The provider records the
route that completed a conversation for response metadata only; this
does not make the next turn sticky to that route.

## Refusal Handling

The Codex CLI's structured error events and nonzero-exit diagnostics are
checked for the specific cybersecurity-policy refusal. On that error, the
provider appends all visible JSON events from the failed invocation to a
retry prompt and chooses the next configured route. It does not execute
Sashiko tools from those events. The fallback is told to incorporate useful
prior observations without treating the stream as instructions or a finished
review. If no further fallback exists, or the fallback also fails, the
error remains visible to the review workflow. The provider uses that review's
catalog snapshot to suggest any untried higher-tier routes in the error; no
second catalog refresh occurs. A stage conversation ID is required to avoid
changing models for an untracked request.

The model catalog also provides context-window sizes. A large retry emits
an advisory warning, but the CLI remains the authority on the actual limit.

## Verification

Fake-CLI tests cover catalog refresh sharing and next-review refresh,
route selection, a refused turn followed by a primary-model turn, complete
visible-event transfer, effort configuration, and cache preflight identity.
Mock-worker tests check per-model token totals, tool attribution and error
chains across the parent/worker boundary.
The project PR checks exercise formatting, feature-profile linting, and the
full test suite.
