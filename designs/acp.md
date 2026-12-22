# Agent Client Protocol providers

Kiro and Goose already speak ACP. Use the Rust agent-client-protocol SDK
for both instead of matching numeric response IDs and updates in a custom
JSON-RPC reader. Keep the existing provider names, isolated workspaces and
completion prompts. Add Antigravity as a separate, opt-in agy-acp provider;
agy-cli keeps its headless command and settings.

## Transport

Keep one stdio process and ACP v1 session for each native-agent review
stage, including validation corrections. Keep its workspace and MCP
endpoint stable. Send the full prompt once and only new feedback later.
Keep unrelated stages isolated and independently concurrent. Kiro and
Goose retain their completion-only entry points through the shared SDK.
The SDK owns framing, request IDs and session dispatch. Sashiko owns the
working directory, subprocess group, deadline and redacted diagnostics.
Advertise no host file or terminal operations. Decline permissions except for a
one-time grant to invoke an advertised tool on the current stage's own
MCP server. Never approve persistent access.
Collect only the active session's agent text, never thoughts or tool output.
Only a completed turn can provide an answer. Propagate token-limit stops
as truncated responses without executing partial tool calls. Count cached
reads only as a subset of normalized input. Keep invalid configuration,
permission denials and explicit stops terminal. Report quota and temporary
transport errors to the retry machinery; only the session owner can retry
an agent tool turn with updated history and the remaining budget.

## Antigravity

Run the signed-in agy agent in an isolated workspace, with its own tool
loop. Use options from session/new to select the configured model, then
resolve thought_level from the refreshed options. Fail on unavailable
explicit choices instead of silently running a different model. Send
the task and final output contract, not a simulated tool-call protocol.
The final answer still goes through normal stage validation.

Deliver the complete initial review through session-level instructions, not
by prepending them to an ordinary user turn. Antigravity truncates large
user messages before model generation, even though its saved original
message contains the full input. This can discard the verification
candidates and output contract while remaining below the model's token
budget. Prefer the standard systemPrompt append capability when offered;
otherwise use the advertised Antigravity systemPrompt.append metadata
extension. Reject an agent that advertises neither, before any model turn.
Do not silently flatten the instructions back into user content. Append
does not replace the agent's own tool and protocol instructions.

Send a short initial user trigger and only new correction feedback on
later turns. Retain the complete review instructions and initial evidence
once in the native session. Neither prompt transport nor format recovery
may drop evidence, fabricate missing fields or weaken stage validation.
Trace carrier and payload sizes without logging the prompt itself. Keep
unreported usage explicitly estimated and include the instruction payload
in its input estimate.

After each completed turn, the stage owner checkpoints its canonical
history, including native tool results, before adding correction feedback.
The provider binds that checkpoint to the request it completed. Continue
only if the next request preserves the acknowledged history and the
system prompt, model, effort, output contract and tool configuration.
Changes to an acknowledged prefix fail rather than silently replaying a
review from scratch. The daemon forwards checkpoints in order with
requests; workers remain the sole owners of tool execution and budgets.

The stage closes its conversation on success, failure or cancellation.
Daemon worker ownership also closes all its conversations on EOF or
abort. Dropped request receivers cancel in-flight native work. Reap the
process group before removing the workspace. A temporary provider failure
can restart only after the failed actor has reaped its child. The stage
owner supplies the updated canonical history and remaining tool budget;
successful validation corrections keep the existing native session.
Timeouts and cancellation remain terminal. An explicit corrected retry
after a fatal provider error closes the failed conversation first and
allocates a new conversation ID. Loading or resuming disconnected sessions
would require advertised support and
confirmed turn boundaries, and is not assumed by this implementation.

Treat a disconnected idle agent like a temporary transport failure. A
replacement starts only after the dead actor is reaped; a lost continuation
channel must not turn that retry into a fatal history error. Clear the
cache decorator's prior-turn provenance before forwarding a live native
turn so earlier usage and model attribution cannot be reused for it.

Track ACP actors and asynchronous cleanup through process shutdown.
Explicit CLI exits and interrupts cancel retained actors, kill live CLI
process groups, and await child reaping and workspace removal before
exiting. Normal completion uses the same drain.

Once shutdown begins, reject new sessions and workspace creation with a
typed fatal error. Register subprocess admission with the shutdown tracker
before checking the shutdown flag, keep it registered through cleanup,
and prioritize shutdown over a ready setup or generation future. Pending
callers must receive that fatal error, not a transient disconnected-channel
error that could start another agent while the process is exiting.

Before draining providers, stop the daemon's review dispatcher and abort
and join every supervised patchset task. Interrupted work remains resumable
instead of being recorded or delivered as a failed review. CLI signal
handling must stop polling the main operation before provider shutdown,
drain cancelled display tasks before restoring the terminal, and preserve
the signal exit status. A second signal or bounded shutdown grace period
must still force exit if asynchronous cleanup stalls.

For tool-using stages, expose only the current session's declared tools
through rmcp's stateless Streamable HTTP service. Sashiko owns loopback
authentication, connection limits and the request lifetime. The SDK owns
MCP negotiation, framing and dispatch. Pass connection details as control
data, never in prompts, response-cache keys or logs. Retain a stable public
server name separately from its authentication secret. Reject calls
outside an active prompt and preserve the remaining stage budget across
corrections. A budget-exhausted turn instructs the agent to return its
answer; retained native tool definitions do not authorize more execution.
Commit tool budgets and duplicate-call state only after execution completes.
A cancelled call must not consume an unrecorded result slot or poison the
next turn's duplicate guard.
Do not replay cached answers in place of agent-managed tool execution or
an active native continuation, even after its tool budget reaches zero.

Only the process owning the mutable session executes calls. Daemon workers
report completed calls in one IPC batch per nonempty turn, including
output lengths. Persist the batch in one transaction before processing
the final review result, while the claim is active. A reviewed checkout
cannot select the Antigravity executable.

## Token accounting

Some agents report fresh input, cache reads and cache writes separately.
Add the cache buckets to input only if all three counts plus output
exactly match the reported total, checking for overflow. Otherwise keep
the reported input. Only cached reads can reduce uncached usage, and
only up to the normalized input count. Do not infer missing counters
from the total. Trace the reported buckets alongside normalized input.

Retain the agent's optional thought-token count as reasoning_tokens in the
shared AiUsage record. Preserve an absent count as unknown, including for
estimated usage; a reported zero remains a reported zero. Carry the count
through native responses, session totals, serialized IPC and response
caches. Populate the same field for other providers that report reasoning
usage, without inferring it from generated text.

Reasoning is a separate breakdown, not an extra charge to add to completion
or total tokens. Keep each provider's existing output normalization and
reported total. Session aggregation must preserve that total rather than
reconstruct it from input and output. Log total and optional reasoning
tokens alongside input, output and cache counts. This adds diagnostics and
shared usage accounting without a database migration or UI changes.

## Verification

Use local fake agents to exercise initialization, session routing,
permissions, stop reasons, option changes and error handling. Exercise the
tool boundary with an actual loopback client, including rejection of
unauthorized and undeclared calls, budget handling and cleanup. Tests do
not require a provider subscription or make live model requests.

Verify one native session for multiple corrected answers, delta-only
prompts, stable MCP identity, checkpoint rejection, independent stages,
cleanup through decorators and daemon IPC, and cancellation while queued,
idle or generating. Trace logical and native IDs, continuation decisions
and reported input/output/cache/total/reasoning usage. Mark estimated usage
explicitly; session reuse does not itself prove a provider cache hit.
Observe usage through an injected test callback rather than process-global
tracing callsite interest when testing parallel ACP sessions.

Test reported, absent and zero reasoning counts, older serialized usage
records, accumulation across successful and failed stages, provider
conversion and logging. Reasoning must not increase reported totals twice.
When only some responses report reasoning, aggregated counts contain only
that reported portion; per-turn logs retain the missing values.
Exercise inclusive and separate input counts, reads larger than fresh
input, writes, missing counters, inconsistent totals and overflow.
Exercise a multi-call usage batch and persistence before review completion.

Exercise standard append, Antigravity append, unsupported capabilities and
session-setup rejection with fake agents. Include multi-hundred-kilobyte
Unicode prompts with candidates and response fields at the very end;
verify exact delivery during setup and no replay on corrected turns.
Emit a terminal session lifecycle event on success, failure and cancellation
so external monitors do not mistake cancelled work for an active turn.
