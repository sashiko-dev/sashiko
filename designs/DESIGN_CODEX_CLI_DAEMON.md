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
the request that Sashiko hashes. Use one cache identity for automatic
thread selection, separate from `codex exec` and previous daemon
transports, even with `--resume`.
Probe `codex app-server daemon version` when the review needs model
metadata or a thread. Resolve automatic tiers before cache lookup.
With multiple routes, also resolve defaults for routes without an
explicit effort. Only those defaults affect the response-cache key.
Otherwise defer discovery until the first uncached request. Finish shared model
discovery before acquiring request permits, pacing or active deadlines.
Coalesce concurrent probes and catalog lookups. Share failures for a
short cooldown, respecting longer rate-limit delays. Keep the error
classification for callers that require a stable cache identity.
If only recording for later use, skip recording on discovery failure
and let the live request proceed with the available settings.
If the cached socket is missing or refuses the connection, rediscover
and reconnect once before submitting a turn. Do not invalidate a newer
discovery result.

Use the running daemon's Unix socket. Only on an explicit `notRunning`
response, run `codex app-server daemon start` with no overrides. Accept
a concurrent start by another client. With `auto_start = false` in
`[ai.codex_cli]`, require an already running daemon. Local commands
using settings from the invoking, target or reused checkout require one
unless the operator enables startup through the environment. The
Sashiko daemon applies the same rule to settings in its target checkout
before creating providers. Apply the rule if a required checkout cannot
be resolved. Check both the supplied and Git-resolved paths for review
benchmarks. A possible bare repository inside a checkout cannot hide
that checkout's settings.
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
base instructions. Project prompts can contain the target diff and
prefetched source. Keep them in user input with the conversation and
send neither until the ephemeral thread passes validation.

Codex enforces a text input limit on `turn/start` defined by
`codex_protocol::user_input::MAX_USER_INPUT_TEXT_CHARS`, measured in
Unicode scalar values. The daemon does not advertise this limit during
initialization, so Sashiko mirrors the upstream constant. For longer
inputs, append leading chunks as user messages with `thread/inject_items`,
then start one turn with the remainder.

Wait for each acknowledgement. After each append, have the task that
will send the next request probe the thread after encoding that
request. Validate settings notifications against the selected
route even if they arrive after the acknowledgement. Discard the thread
on failure or uncertain settings.

Prefer the experimental `thread/start.isolatedDynamicTools` mode for
standalone conversations, including those without tools. Start a fresh
ephemeral thread with explicit base instructions, an empty developer
instruction, no environments and only the stage's dynamic tools. This
lets Codex exclude its own tools, MCP servers and ambient context
without Sashiko reading the user's configuration or tracking individual
feature flags.

Check the shape of any reported reasoning effort even when none was
requested. Use the isolated thread only if the daemon confirms
`isolatedDynamicTools: true`. Older daemons may omit unknown fields.
If that field is absent from an otherwise valid response, discard the
unused thread and start a new ephemeral thread with the same tool and
context restrictions as an ordinary fork. Check its settings before
injecting history or starting a turn. A rejected request, explicit
false or malformed acknowledgement is not a compatibility signal.

## Native stage tools

Register only the stage's declared functions through the experimental
`thread/start.dynamicTools` API. Omit the textual tool catalog and the
JSON tool-call wrapper. Assistant text is always an answer, never a
request to run a tool. Keep the stage's final output instructions.

Accept `item/tool/call` only as a server request for the acknowledged
thread and turn, with a declared name, object arguments and a fresh call
ID. Server request IDs are independent of client request IDs. Reduce
notifications as they arrive, including before acknowledgement and
while a tool runs. Keep the latest answer and cumulative usage, streaming
counters and pending calls in order, not a backlog of daemon events.
Match early state to the acknowledged turn before dispatching a call.
Continue to reject interactive requests, including approval prompts.

Yield one normal tool call to the session runner per request. Its tool
scope, repeat warnings, history, response cache and turn budget remain
authoritative. While Codex waits, release the inference permit. On the
next admitted request, check the stage UUID, settings, entire preceding
transcript and matching tool result. Reply to the original RPC and
continue the same turn. Account for cumulative usage only once across
these boundaries. Never share an outstanding call between stages.

Expire outstanding continuations after an idle timeout. On cancellation,
eviction, expiry or a changed transcript, interrupt the waiting turn.
When the tool-free final turn arrives while a tool call is waiting,
bound the handoff from the time the caller requests interruption.
Allow time for a pending error, the interrupt exchange and scheduling
between them. Reject tool requests after the completion event.
Require both the acknowledgement and the matching interrupted turn
before sending only the pending result and final prompt on that thread.
Reject reuse if the thread closes or another turn starts during the
handoff. Report a confirmed terminal error without waiting for the
interrupt reply. Keep the actor responsible for unreported usage
through cleanup even if the caller stops waiting. Settle late charges
before reporting a failure to start the next turn.
Reject further tool calls without executing them. Keep any known
charges, but require a fresh total after the last call for reuse and
leave deltas spanning models unattributed. Only a primary request may
replay the full history on a fresh thread. A fallback requires its
original live thread, including while returning a tool result. Restore
the primary route for the next logical turn.
Malformed JSON can still receive validation feedback on an idle thread
when its history, tool definitions and usage baseline match. Removing
tools on an ordinary idle follow-up requires a fresh thread.

The daemon broadcasts lifecycle events for other threads to idle
connections. Opt out of unused notifications. Like the Codex client,
keep reading the socket between requests so broadcasts do not build
up and WebSocket control frames are serviced. While a thread is parked,
one reader owns its socket. Discard known idle notifications as they
arrive without queuing them. Eviction drops the channel to the reader.
On reclaim, the same reader checks the socket before returning ownership.
The review future can be busy polling unrelated stages; it need not run
between reclaim, sending the ping and reading the pong. Use one deadline
starting at the reclaim request. Cancelling the request stops the reader.

Before sending a delta, send a local WebSocket ping and drain any
remaining lifecycle events up to the matching pong. Kernel readiness
alone cannot show that the decoder has a partial frame buffered. Bound
the handoff and probe by time, not by the number of idle messages. A close,
a settings change or non-idle status for this thread, an ambiguous event
or a failed probe prevents reuse. Check that the connection negotiated
the capabilities required for the next turn. A catalog refresh cannot
change the settings of a turn already waiting for a tool result.
Idle traffic cannot extend retention or reset the active turn's
progress timeout.

Preserve the configured routes, per-review catalog and response provenance.
Request the selected access program on each `turn/start`, not through
daemon startup flags. Codex retains control of access.
Start each new logical turn on the primary route. After a recorded cyber
refusal or a completed turn with an explicit false completion marker,
change the stage thread's model and effort with
`thread/settings/update`, then continue the request with only new input.
Require the recorded turn and the original live stage thread.
A rejected `turn/start` did not record a turn, so stop there. Never
reconstruct a refused request or copy its output into another thread.
Never switch while a dynamic tool call is outstanding
or after an uncertain turn outcome. A failed settings update leaves the
old route active and reports an error. Retire the thread immediately
when no further route is configured.
An unset fallback effort requires the target model's advertised default.
When returning to the primary model, restore the effort reported at
thread creation before consulting the catalog. Compare effective
efforts even when the model name stays the same. If the original
effort is unknown and no default is available, start the next user
turn on a fresh primary thread so the daemon applies its own default.

## Incomplete reviews in completed turns

A successful Codex turn can still report an incomplete review. Ask for a
reserved JSON object with a false completion boolean and a brief reason.
The daemon checks only whole JSON objects, including fenced answers.
Text reports can quote the marker in a patch, so the daemon must not
search prose for objects or inspect individual array entries.

Check whole replies in both text and JSON stages so cached replies and
other providers get the same validation before formatting checks or
typed deserialization. When extracting a typed result from prose, check
only the selected object. Evict a rejected reply from the cache.

Missing or malformed reasons must not turn an explicit failure into a
clean review. For legacy status and error notes, preserve populated
results for normal validation.

The exact false completion marker on an accepted, completed Codex turn
authorizes trying the next configured route on that thread. Its reason
is diagnostic; never infer a cyber tier or an unconfigured route from it.
Legacy status text, replies from other providers, and explicit failures
with no usable fallback remain terminal. Redact and bound their
diagnostics, and carry that decision through the session, worker IPC
and final worker result. The parent must record the failure without
restarting the review on a fresh thread. Apply the same rule to daemon
refusals outside a recorded turn. A best-effort batch retains all stage
results, but a terminal error takes
precedence over successful siblings and ordinary failures, even for
optional stages. If the benchmark judge finds no structured verdict,
check embedded objects for non-completion before looking for a verdict
in plain text. A failure reason can itself contain the word "missed".

Only readers with global bug visibility can see raw diagnostics from
failed reviews. A model can quote private context without identifying
its source, and patchset summaries omit transcripts and bug links.
Keep the failure status and redacted structured findings public. Show
the status when a result is withheld. A bug on another patch must not
hide a public skip reason.

## Cache reuse without shared history

Keep common tool declarations in thread settings and the system text
before each stage's question. Only the stage that produced
a tool call can continue that conversation. Independent stages run in
parallel once a common cold prefix has been warmed.

Codex uses the session ID for subscription cache affinity. Independent
isolated threads have unrelated IDs. Ephemeral forks of one persistent
root share affinity, but cannot request isolated dynamic tools. Select
between them based on observed reuse, regardless of the settings
file's location or permission to start the daemon.
Ordinary forks can include model-selected built-ins and host context
even with agent features, shell, plugins and configured MCP servers
disabled. Apply overrides per thread, never to the shared daemon.

After response-cache lookup, admit the first stage immediately. Choose
a fork only after a different stage presents the same system text,
ordered tools and route. A short or absent system prompt can still
have large tool definitions. Keep requests with neither system text
nor tools, untracked requests, transcript replays and unmatched requests
on the standalone path. Do not wait for a possible match or migrate
a live stage.
Bound the number of recent prompt hashes used to detect matches. When
the table is full, start new prompts standalone until entries expire.
Existing matches and leaders can still finish normally.

Reuse a persistent, empty template across runs for compatible daemon,
route and tool settings. Persist only the ID in a private locked index.
Never send a turn to the template. Check its identity and metadata-only
rollout before and after each fork: excluding turns from the response
does not exclude history from the model. Validate the child before
sending review text. On ordinary setup failures discard the socket and
start a standalone thread; respect rate limits and policy errors. Give
up leadership without marking the prefix warm before running a standalone
turn. Never retry a submitted turn as a setup failure.

## Cold-prefix admission

Only wait for a warm-up leader on requests selected for forks. The
local workflow's first-turn gate covers stages inside one patch.
A parallel series can start the same large static
prefix on many patches before any one request has populated Codex's
implicit prompt cache. Replace the per-patch gate with a single gate
shared by the run-scoped Codex provider in both local and daemon reviews.
Place it inside the response cache but before the dispatch
limiter, so waiting siblings do not consume model permits or pacing
slots that unrelated requests could use.

For the primary model, reasoning effort and cyber access program,
group initial turns by their exact tool definitions and full system
text. When a template places guides inline, the renderer also reports
the byte offset after the last inline include, even when no guides were
selected. Hash the actual text through that boundary to coordinate
prompts with identical instructions but different patch context.
Neither an appended file nor a directive in a diff sets a boundary.
Without a boundary use the full key alone.

Pass the stage's byte offset as optional worker IPC metadata and scope
it to the matching generation in the daemon. Keep it out of model input
and response cache keys. Do not retain prompt text or persist the gate
across review runs. Hash the tools and system text in the order Codex
receives them. Keep routes separate. A policy-triggered fallback
continues within the same admitted logical call and remains subject to
the normal dispatch limit. Release the leader as soon as the primary
finishes. A fallback does not participate in primary admission.
Only a successful primary turn or a primary refusal with consumed prompt
tokens marks the primary prefix warm. A fallback success cannot warm a
primary route it did not use. Time spent waiting for a leader is charged
as an idle quota wait, not active model execution, for patch deadlines.

Elect one leader per cold full prompt. Only those leaders compete to
warm shared instructions; siblings wait directly for their own leader.
The first leader warms both keys. Once the instructions are warm, the
other leaders can run in parallel. Keep one deadline across elections
and route changes. Follow-up turns, unrelated groups and locally cached
answers are not delayed. A successful turn warms the group. A completed
cyber refusal also warms it if Codex reports positive prompt-token usage;
otherwise a waiter becomes the next leader. Cancellation and failures
release waiters without marking a group warm. Bound waiting so a stuck
leader cannot stop the review indefinitely. Reconsider warmth after a
short TTL, because Codex controls its cache lifetime.

Record the actual wait duration alongside each Codex attempt and
compare it with the daemon's cached-input counter. A shared prefix or
a warm gate is not proof of a cache hit, and this mechanism does not
promise an optimal concurrency setting or any particular token saving.

The current Codex app-server cannot mark an explicit provider cache
breakpoint. Use its
normal caching and measure cached input on each attempt. If Codex gains
a supported breakpoint, the end of the common user input is the place
to request it, without sharing stage history or changing message roles.
Report why a follow-up sent a full transcript instead of a delta.
Group matching tool and system prefixes in debug traces using a
process-local identifier. Compare these groups with the actual cache
counters without logging the text or inferring a hit from a match.
Release each idle thread promptly when its owning connection closes.

## Completion and failure

Match responses by request ID and events by thread and turn. Take only
the final assistant answer and report the change in cumulative usage,
including cached input. Preserve the highest coherent total across
queued calls and retries. A repeated total may add missing cache or
reasoning counts but does not establish new progress or a new charge.
If the final total is missing, regresses or
shows no progress since the last call or retry, retire the thread.
Return the answer with any known unbilled usage. Treat a missing
answer, failed turn or unexpected server request as a failure, never as
review text. Redact diagnostics
and preserve the primary route's retry classification even when the
failed attempt reported usage. Account for each reported token once,
including failed calls before a retry. Charge the review's token and
output limits and the rate limiter even when no response is returned.
Never put failed-call charges into a later cached success. When a
missing or regressed total leaves a gap between models, charge the next
valid delta as unattributed and restart per-model accounting from that
total. Keep the answering model separate from the accounting bucket.
A failed fallback must not trigger
backoff and restart the request on a new thread. Keep per-stage response
provenance for up to 12 hours, without storing retry transcripts. Do not
retry a submitted turn if its acknowledgement was lost: the daemon
may already be processing it. Bound setup and idle waits; unrelated
traffic does not count as progress. Do not impose transport-level
counts or byte limits on valid notifications, tool calls or answers;
the review's token and output budgets still apply. Do not evict parked
threads, response provenance or warm-prefix groups solely because a
review reaches a fixed number of stages. On cancellation, keep the
request slot through bounded cleanup. Interrupt only our own
turn and disconnect, leaving the shared server and other threads
running. Suppress retries unless a terminal event or interrupt reply
confirms termination.
On a signal, cancel the foreground command and stop background review
and bug-analysis jobs before draining active turns. Leave unfinished
claims for restart rather than recording provider shutdown as a failure.
Track directories continuously from creation through removal, including
idle threads and work on blocking workers. Do not start more work or publish a
partial worker response. A second signal stops local process groups,
then allows a short interval for session cleanup and terminal restoration
in parallel before exiting without waiting for Codex.

## Diagnosing stalled reviews

Trace admission, daemon RPCs and active turns separately from the final
usage record. Correlate each wait with its review conversation and a
process-local wait ID. Record the start, periodic elapsed time and the
outcome, including a wait dropped by its caller. For a running turn,
report the last matching event type and its age. Ignore unrelated
traffic and use fixed labels instead of recording daemon-provided text.

Observe the original future in place. Reporting must not change queue
order, reset timeouts, restart reads or send keepalives. Do not schedule
diagnostic timers when tracing is disabled.

For a parked socket handoff, emit one payload-free summary on both
success and failure. Record the elapsed time at reader reclaim, ping
send and matching pong, the last phase, and the number of unrelated
frames. If the reader exits before reclaim, preserve the thread ID,
frame count and last frame type without exposing the frame contents.
Measure wake-to-next-poll and poll execution latency around the
existing one-second deadline. A timeout with no pong and prompt polling
points toward the peer or decoder; a late poll points toward local task
scheduling. Correlate by conversation ID and keep the original deadline
and socket traffic unchanged. Also time response-cache key creation,
candidate enumeration and cache lookup so competing local work can be
separated from socket delay without logging prompts or responses.

Compute response cache keys and serialize transcripts on bounded blocking
workers. A review may have many more outstanding stages than CPU cores.
Keep database access and provider calls outside these jobs. Preserve the
cache format and probe order, reusing the original canonical request on
a resume miss. Cancellation must not release a worker slot early.

Count visible response deltas and UTF-8 bytes across the whole turn,
including retries. Report counts on the existing wait and usage records.
For a stalled or repetitive response, allow the operator to opt in to
an additional TRACE target. Emit one escaped record per accepted agent
message delta as it is processed, without waiting for a timer, a complete
message or the end of the turn. Use the turn wait ID to separate concurrent
streams. Require a process environment switch as well as the log filter:
ordinary verbose logging must not disclose review text. Never dump raw
daemon traffic or reasoning events.

Offer a separate, explicitly enabled message trace for debugging the
visible conversation. Correlate prompts, deltas, complete assistant
messages, tool requests and results, usage, retries and terminal status
in order, including activity while the runner owns a tool. Restrict
payloads to the review's own thread and turn. Keep configuration and
private reasoning out of the trace. Treat the log as private review data.
Defer early trace records until the acknowledgement identifies the
turn. Spill large traces to an anonymous file, reserving space for
replay across concurrent turns. On storage pressure, disable that
turn's trace without rejecting the response. Serialize and emit records
on blocking workers in wire order. Cancellation must interrupt the
turn without waiting for replay to finish.

## Validation

Exercise discovery and the protocol with fake local peers, including
tool-free and tool-enabled starts, missing or false confirmation,
changed history, cancellation, policy changes,
malformed replies, and cumulative token counters. Check native calls
before acknowledgement, call/result matching, parallel requests,
rejected requests, cache replay and interruption during tool execution.
Exercise an isolated first stage followed by a matching fork and an
unmatched standalone request. Test failed fork setup, invalid templates
and children, leadership release on standalone recovery, and cache
separation across transport upgrades.
Use synthetic data for a live tool smoke test. Process reuse alone does
not establish token savings; compare actual usage on equivalent reviews
before making a performance claim.
