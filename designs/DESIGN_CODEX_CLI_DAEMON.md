# Share the local Codex daemon between review stages

In shared-server mode, the interactive Codex CLI uses a local app-server
daemon as its backend. Sashiko connects to that same daemon and uses the
operator's existing Codex login. Each review stage has its own conversation.

Previously, Sashiko launched `codex exec` and sent the entire transcript
after every tool call. Keeping a stage's thread open lets Sashiko send
just the new messages without starting another process.

## Daemon discovery

Keep `provider = "codex-cli"` and require the local Codex app-server
daemon. The new base instructions and tool format are not part of
the request that Sashiko hashes. Version the cache key so an upgrade
cannot replay answers from `codex exec`, even with `--resume`.
Probe `codex app-server daemon version` when the review needs model
metadata or a thread. Automatic tiers affect the response-cache key,
so resolve them before cache lookup. With every tier explicitly set,
defer discovery until the first uncached request.
Coalesce concurrent probes. Share a failure only for a short cooldown
so a long-lived provider can recover. If connecting to a cached socket
fails because it is missing or refused, rediscover and reconnect once,
before submitting a turn. Do not invalidate a newer discovery result.

Use the running daemon's Unix socket. Only on an explicit `notRunning`
response, run `codex app-server daemon start` with no overrides. Accept
a concurrent start by another client. With `auto_start = false` in
`[ai.codex_cli]`, require an already running daemon. Local commands
using settings from the invoking, target or reused checkout require one
unless the operator enables startup through the environment. Apply the
same rule if a required checkout cannot be resolved. Check both the
supplied and Git-resolved paths for review benchmarks. A possible bare
repository inside a checkout cannot hide that checkout's settings.
Report an error if daemon support is unavailable. Codex owns startup
settings, login and service lifetime. Do not restart or stop the service.

## Model discovery

Ask that same daemon for `model/list` on a short-lived connection.
Include hidden models, follow opaque cursors and bound the whole lookup.
The review owns discovery, initialization and the catalog request.
Cancelling the first waiting stage leaves the lookup running for the
remaining stages. Drop the connection if the review ends.
Codex manages the freshness of its own catalog.

Use each model's `availableAccessPrograms.cyber` for automatic tier
selection. If the catalog is incomplete or a model has no recognized
programs, leave automatic selection to Codex. Explicit settings still
apply. Codex knows the effective context limit; send the full input
and surface its errors instead of estimating the limit from another
process's catalog.

## Stage ownership

Use [app-server v2](https://developers.openai.com/codex/app-server/)
JSON-RPC over the local daemon's WebSocket transport. Check the Unix
peer's user ID before sending data. Give each active conversation its
own connection and ephemeral thread. This keeps concurrent stages
independent without a shared reader, request router or global turn lock.
Run discovery and startup commands in empty temporary
directories. Keep an empty temporary working directory alive for the
lifetime of each thread, including follow-ups and interruption. Create,
resolve and remove directories on blocking workers. Retire idle
connections outside the queue lock. Neither the checkout nor the server
runtime directory belongs in Codex's context.
Set the read-only sandbox, noninteractive approvals, model and optional
effort on the thread.

Give each thread a short review role in place of the coding agent's
base instructions. Include the fixed tool reply format once, only for
tool-enabled requests. Keep project prompts, patches and tool output in
the conversation. Ask Codex to omit unrelated context such as skills
and environment details and disable native shell, search, image, app,
plugin and delegation tools on this thread. Sashiko runs its own tools.
Before starting a thread, ask the daemon for the effective configuration
in that empty directory. Use only MCP server names to disable their
tool catalogs on this thread. Do not log, cache or forward the
configuration. A stale name can prevent thread creation. Recheck it
for each new thread, never on follow-ups or cache hits. Override every
name that Codex can address as a single path component.

Keep Sashiko's existing prompt framing, tool execution and reply parser.
After a tool request or malformed JSON, briefly retain the connection by stage
UUID. Reuse it only for a strict extension of the exact request and
assistant reply, with unchanged settings. Send only the new messages on
those turns, including validation feedback. A history edit, skipped
turn, repaired tool ID, changed tool set, missing token baseline or
expired connection starts a fresh thread with the full prompt. Check
for a pending close or end of stream before reusing a socket. Bound
pending continuations by count and time. Do not retain valid verdicts.

Preserve the configured routes, per-review catalog and response provenance.
Request the selected access program on each `turn/start`, not through
daemon startup flags. Codex retains control of access.
Start each turn on the primary route. Never reuse a primary thread on
another route or continue a fallback thread on the next call. Account
for usage separately on each attempt.

## Cache reuse without shared history

Keep the common tool definitions and system text first, before each
stage's question. They remain user input. Only the stage that produced
a tool call can continue that conversation. Independent stages can
start in parallel, even when their prefixes are identical. Never seed
a persistent parent, delete a thread, or generate an extra model turn
to warm a cache.

A common routing key is not a cache write boundary. The current Codex
app-server cannot mark an explicit provider cache breakpoint. Use its
normal caching and measure cached input on each attempt. If Codex gains
a supported breakpoint, the end of the common user input is the place
to request it, without sharing stage history or changing message roles.
Report why a follow-up sent a full transcript instead of a delta.
Release each idle thread promptly when its owning connection closes.

## Completion and failure

Match responses by request ID and events by thread and turn. Take only
the final assistant answer and report the change in cumulative usage,
including cached input. Treat a missing answer, failed turn or unexpected
server request as a failure, never as review text. Redact diagnostics
and preserve rate-limit and transient error classification. Do not
retry a submitted turn if its acknowledgement was lost: the daemon
may already be processing it. Bound setup and idle waits; unrelated
traffic does not count as progress. Bound accumulated answer text as
well as individual messages. On cancellation, keep the request
slot through bounded cleanup. Interrupt only our own turn and disconnect,
leaving the shared server and other threads running. Suppress retries
unless a terminal event or interrupt reply confirms termination.
On a signal, cancel the foreground command and stop background review
and bug-analysis jobs before draining active turns. Leave unfinished
claims for restart rather than recording provider shutdown as a failure.
Include in-flight directory creation in the drain even if the task
waiting for it was cancelled. Do not start more work or publish a
partial worker response. A second signal stops local process groups,
then allows a short interval for session cleanup and terminal restoration
in parallel before exiting without waiting for Codex.

## Validation

Exercise discovery and the protocol with fake local peers, including
concurrent conversations, changed history, cancellation, policy changes,
malformed replies, and cumulative token counters. For a live smoke test
use a small, public code fragment and no tools. Process reuse alone does
not establish token savings; compare actual usage on equivalent reviews
before making a performance claim.
