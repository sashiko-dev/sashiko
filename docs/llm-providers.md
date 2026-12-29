# LLM Provider Configuration

Sashiko supports multiple LLM providers. This guide covers setup for each
one. Gemini is the default and simplest to configure; the others are
alternatives you can swap in depending on your infrastructure and
preferences.

For all providers, configuration lives in `Settings.toml` at the project
root. Per-provider example files are available in
[docs/examples/](examples/). Each one is a complete configuration for
`sashiko review`, so copying it over `Settings.toml` works as shown
below. A daemon needs more than that (`[database]`, `[git]`,
`[review] worktree_dir`, ...): start from the repository's
`Settings.toml` and replace its `[ai]` tables with the example's.
Every key is described in the
[Configuration Reference](configuration.md).

## Gemini (default)

The quickest way to get started.

```bash
cp docs/examples/Settings.example.toml Settings.toml
export LLM_API_KEY="your-gemini-api-key"
```

The example file sets `provider = "gemini"` and
`model = "gemini-4-neon"`. Adjust the model name as needed.

You can also set any config value via environment variables using the
`SASHIKO` prefix with `__` (double underscore) as the separator:

```bash
export SASHIKO__AI__PROVIDER=gemini
export SASHIKO__AI__MODEL=gemini-4-neon
```

## Claude (API)

Uses Anthropic's Claude API directly.

**Get an API key:** https://console.anthropic.com/

**Set credentials:**

```bash
export ANTHROPIC_API_KEY="sk-ant-..."
# Or use the generic fallback:
export LLM_API_KEY="sk-ant-..."
```

**Apply the example config:**

```bash
cp docs/examples/Settings.claude.toml Settings.toml
```

**What you get:**

- Automatic prompt caching (5-minute TTL) to reduce costs on repeated context
- Full tool/function calling support for git operations
- Automatic retry on rate limits and API overload
- 200K context window (use `max_input_tokens = 40000` for cost-conscious
  defaults)
- Adaptive thinking and effort via the `thinking` and `effort` settings
  in `[ai.claude]`

**Gateways:** to reach Claude through an Anthropic-compatible gateway,
point `base_url` at its Messages endpoint. Set `client_cert` when the
gateway authenticates callers with mutual TLS rather than an API key,
and pass any headers it requires in `ANTHROPIC_CUSTOM_HEADERS`, one
`Name: value` per line:

```toml
[ai.claude]
base_url = "https://gateway.example.com/v1/messages"
client_cert = "/path/to/cert-and-key.pem"
```

Set `stream = true` to let the endpoint send events during generation.
This can help when a proxy or gateway closes idle requests, sometimes
with an HTTP 524. Sashiko assembles the full message before handing it
to a review stage. If the stream ends before `message_stop`, a retry
starts the request again.

```toml
[ai.claude]
stream = true
```

## Claude Code CLI

Uses a local [Claude Code](https://claude.com/claude-code) installation as
the completion backend. This uses your Claude Code subscription -- no
per-token charge, no API key.

**Prerequisites:** Install Claude Code 2.1.325 or later and sign in.
Verify with `claude --version`. Sashiko asks for the version before its
first call and stops with an error naming both versions when the installed
one is older. Update with `claude update`.

**Apply the example config:**

```bash
cp docs/examples/Settings.claude-cli.toml Settings.toml
```

**Model selection:**

`model` accepts any identifier the CLI supports via `--model` -- aliases
like `opus` or `sonnet`, or full names like `claude-opus-4-7`,
`claude-sonnet-4-6`.

Context window sizes:

- `claude-opus-4-7`: 1M tokens by default.
- `claude-sonnet-4-6` and `claude-opus-4-6`: 1M capable, but the CLI
  defaults to 200K. Append `[1m]` (e.g. `claude-sonnet-4-6[1m]`) to
  opt into the 1M variant.
- `claude-haiku-4-5`: 200K only, no 1M variant.
- Pre-thinking models (Claude 3.x) are rejected with HTTP 404.

**What you get:**

- No API key needed -- uses Claude Code's subscription auth.
- Spawns `claude --print --output-format json` per request. Built-in tools
  and user/project customizations (MCP servers, skills, hooks, instruction
  files and automatic memory) are disabled explicitly. This invocation was
  validated with Claude Code 2.1.170.
- A conversation runs in a temporary working directory of its own. Its later
  turns resume the Claude Code session with `--resume --fork-session` and send
  only the new messages, so the prompt cache holds the earlier turns.
- Sashiko sets `FORCE_PROMPT_CACHING_5M=1` for these calls. With a
  subscription login Claude Code writes the prompt cache for an hour, which
  costs twice the input rate, and the five-minute cache costs 1.25 times.
  The next turn of a conversation comes well within five minutes.
- Claude Code writes the transcripts of these sessions, patch text included,
  under `~/.claude/projects` (or `$CLAUDE_CONFIG_DIR/projects`). A session's
  transcript goes once no later turn can resume it. Sashiko removes the rest
  with the working directory when a session has gone unused for five
  minutes, the prompt cache's lifetime, checked on every claude-cli call and
  every minute, or when more than 256 sessions are kept. It also removes
  them all when it exits, when the daemon gets SIGINT or SIGTERM, and when the
  `review`, `scan` or `bugs evaluate-security` command gets SIGINT, SIGTERM
  or SIGHUP. What a process killed by any other signal left behind is
  removed the next time a Sashiko process starts and creates a claude-cli
  provider, while its temporary directory is still there. Transcripts whose
  temporary directory is gone, as when `/tmp` was cleared or belonged to a
  container since recreated, are removed only after a reboot, once nothing
  has written to them for an hour.
- Requests that offer Sashiko tools also pass `--json-schema`, so the model
  replies with a `tool_calls` or `content` object through Claude Code's
  StructuredOutput tool instead of free text. This needs a Claude Code version
  with `--json-schema`; it was validated with 2.1.308.
- Claude Code is run with `--exclude-dynamic-system-prompt-sections`, which
  moves the working directory, environment and date out of its system
  prompt. Conversations in different directories then share that prompt in
  the cache. The flag was validated with 2.1.323.
- Sashiko's system prompt goes in a file next to the working directory,
  passed with `--append-system-prompt-file`, so conversations that share it
  share its place in the cache too. The flag was validated with 2.1.325,
  which sets the minimum version above.
- Earlier claude-cli response-cache entries are not reused with this restricted
  completion profile; responses are regenerated on the next request.
- User/project settings are not loaded. CLI subscription credentials and
  inherited environment variables still supply authentication and provider
  routing. If authentication or routing depended on settings-based environment
  variables or an API key helper, supply the equivalent credentials and routing
  through the invoking environment instead.
- Managed policy remains authoritative: mandatory hooks and instructions may
  still apply, and managed MCP configurations can cause strict MCP mode to
  reject startup.
- Prompt caching handled automatically by Claude Code.
- `[review] effort` (or `--effort`) is honored: the stage effort is passed
  per call as `--effort`. Low and medium stages get that level whatever
  `[ai.claude_cli] effort` says; high stages get the configured effort
  when it is `xhigh` or `max` and `high` otherwise. With `[review] effort`
  unset every stage keeps `[ai.claude_cli] effort`, as before.
  A configuration that already sets `[review] effort` (ignored on
  claude-cli before) can now run some stages at a different effort.
- `effort` controls the model's thinking budget. Opus 4.7 uses adaptive
  thinking; Sonnet 4.6 and Haiku 4.5 use extended thinking. If you need
  to pick the mode explicitly or disable thinking, use `provider = "claude"`
  (API) instead.
- `[ai.claude]` settings (`prompt_caching`, `thinking`, etc.) apply only
  to the API provider above -- they are ignored on this path.

**Note:** Each review may spawn many CLI processes. Lower
`review.concurrency` if you hit subscription rate limits.

## Antigravity CLI

Uses a local [Google Antigravity CLI](https://antigravity.google/docs) (`agy`)
installation as the completion backend. This uses your Antigravity OAuth
subscription or enterprise login -- no standalone API key required.

**Prerequisites:**

- `agy` CLI installed and on `$PATH` (`agy --version`)
- Authenticated session (run `agy` once interactively to sign in)

**Apply the example config:**

```bash
cp docs/examples/Settings.agy-cli.toml Settings.toml
```

**Model and effort selection:**

- Use a base model family identifier such as `gemini-4-neon`,
  `gemini-4-carbon`, or `gemini-3.8-flash` so Sashiko can pass dynamic
  per-stage `--effort` (`low`, `medium`, `high`), or pin a fixed effort
  globally via `[ai.agy_cli] effort`.
- Effort-suffixed aliases from `agy models` (such as `gemini-4-carbon-high`)
  also work; Sashiko omits `--effort` automatically when the model name
  already carries an effort suffix unless `[ai.agy_cli] effort` is set
  explicitly.

**What you get:**

- Stateless NDJSON transport (`--input-format stream-json --output-format
  stream-json` over `stdin`/`stdout`), avoiding `ARG_MAX` limits on large
  kernel diffs.
- Native tools disabled: each call runs inside a fresh temporary directory
  with an isolated zero-tool agent (`tools: []`), a deny-all `PreToolUse`
  hook, `--disable-slash-commands`, and `--sandbox`, keeping Sashiko's
  `ToolBox` as the sole tool layer.
- Disk hygiene: per-call CLI logs are written inside the temporary directory,
  and temporary saved conversations are cleaned automatically via
  `agy conversations clean` unless `cleanup_conversations = false`.
- Exact prompt, completion, and cached token accounting from `agy`'s
  `result.usage` payload.

**Note:** Each review spawns many `agy` processes. Lower `review.concurrency`
(for example, `concurrency = 2`) if you hit subscription rate limits.

## Antigravity ACP

Use [Antigravity's ACP server](https://antigravity.google/docs/cli/acp/)
when you want the agent to call Sashiko tools directly. Sign in with
`agy` as the account running Sashiko, check that `agy acp --help` works,
then use [Settings.agy-acp.toml](examples/Settings.agy-acp.toml).
This provider is independent of the headless `agy-cli` provider.

- Set `[ai] model` to an ACP option ID or a unique display name. Sashiko
  selects the model first, then looks up `[ai.agy_acp] effort` in the
  updated `thought_level` choices. A fixed effort takes precedence over
  per-stage effort. With neither set, the agent keeps its default.
  Unsupported selections fail the request.
- The agent must advertise session-level system prompt append support,
  either the standard ACP capability or Antigravity's metadata extension.
  Sashiko sends the full initial task and response contract during session
  setup, with a short user message to start the turn. This avoids the
  truncation applied to large user messages. An unsupported agent fails
  before generation instead of silently losing review context. Append
  preserves the agent's built-in tool and protocol instructions.
- Each review stage retains one `agy acp` process, native session and
  temporary workspace, with sandboxing enabled and default customizations
  disabled. Validation corrections send only new feedback; earlier
  context and tool results remain in the agent's conversation. The
  deadline in `[ai] api_timeout_secs` applies to each turn, including
  initial setup and tool execution. Stage completion, cancellation and
  worker exit release the process before deleting its workspace. The
  CLI log is temporary; Antigravity can still save session history in
  its own data directory.
- Allow enough time for a complete agent turn. A turn that reaches its
  deadline or reports an exhausted quota pool is not retried by the
  session. Pool exhaustion also puts other callers into shared backoff.
  Temporary provider failures retain their error class for normal backoff.
  A retry starts a replacement only after the failed agent has exited,
  carrying forward recorded tool results and the remaining stage budget.
  Temporary rate limits still use normal retries. The daemon can retry
  a failed patch from the beginning. Setting `[review] max_retries = 0`
  also disables retries for fetching git commits, ranges and pull requests,
  updating Patchwork and delivering forge reviews. A single transient failure
  can then prevent ingestion or delivery.
- For stages with tools, the agent must advertise HTTP MCP support.
  Sashiko keeps an authenticated loopback server for this stage,
  in the worker for daemon reviews. Only declared stage tools are served.
  Sashiko grants a one-time ACP permission only for a matching tool
  on that server. It does not grant permission for native commands or
  filesystem operations. The agent's own settings still apply.
- For diagnostics, set `RUST_LOG=warn,sashiko=info,sashiko::ai::acp_events=trace`.
  Filter for `acp_event` and the conversation UUID to follow session setup,
  native session IDs, continuation decisions, permission decisions, tool timings
  and retries. These events omit prompts,
  tool arguments, credentials and reply text.
- The stage reserves its last turn for a final answer. Each MCP call
  spends one of the remaining tool slots, including across retries.
  Calls and results appear in the stage history. Tool-backed requests
  skip response caching because replaying only the answer would skip
  those calls.
- ACP-reported input, output and cached usage are recorded when supplied.
  If the agent omits usage, native review usage is unknown: a count of
  the transmitted feedback would omit retained context and internal
  tool turns. Diagnostic `acp_usage` events label estimates explicitly.
  Session reuse is not a guarantee of a provider cache hit. Leave room
  for agent overhead when setting `max_input_tokens`.

## GitHub Copilot CLI

Uses a local
[GitHub Copilot CLI](https://docs.github.com/en/copilot/github-copilot-in-the-cli)
installation as the completion backend. This uses your GitHub Copilot
subscription -- no per-token charge, no API key.

**Prerequisites:**

- `copilot` CLI installed and on `$PATH`
- Authenticated session (run `copilot` once interactively to log in)

**Apply the example config:**

```bash
cp docs/examples/Settings.copilot-cli.toml Settings.toml
```

**What you get:**

- `model` follows GitHub Copilot's catalog (e.g. `claude-sonnet-4.5`,
  `gpt-5.5`); pick a model your subscription has access to.
- Sashiko invokes `copilot` with `--disable-builtin-mcps`,
  `--no-custom-instructions`, and `--allow-all-tools` so it acts as a
  pure text-completion-with-tools backend.
- The prompt is sent via stdin (not `-p`) to avoid Linux's
  `MAX_ARG_STRLEN` cap (~128 KB per argv element).
- `max_interactions` controls tool-call rounds before aborting.

**Note:** Each review may spawn many `copilot` processes. Lower
`review.concurrency` if you hit subscription rate limits.

## AWS Bedrock

Uses AWS Bedrock via the Converse API, or the OpenAI Responses API on the
`bedrock-mantle` endpoint for OpenAI models (see below). Works with any
Bedrock-hosted model (Claude, GPT, Llama, Mistral, etc.). Requires building
with `--features bedrock`.

**Prerequisites:** Enable model access in the
[AWS Bedrock console](https://console.aws.amazon.com/bedrock/) for your
desired model and region.

**Set AWS credentials** using any standard method:

```bash
# Option 1: Environment variables
export AWS_ACCESS_KEY_ID="..."
export AWS_SECRET_ACCESS_KEY="..."
export AWS_REGION="us-east-1"

# Option 2: AWS CLI profile (~/.aws/credentials)
aws configure
```

**Apply the example config:**

```bash
cp docs/examples/Settings.claude-bedrock.toml Settings.toml
```

**What you get:**

- Converse API -- works with any Bedrock-hosted model
- No API key needed -- uses standard AWS IAM authentication
- Cross-region inference profiles (e.g. `us.anthropic.claude-*`)
- Full tool/function calling support

**Non-Claude models:** `prompt_caching` and `thinking` under
`[ai.bedrock]` are Anthropic-specific on the Converse API; set
`prompt_caching = false` and leave `thinking` unset. Application inference
profile ARNs carry no model name and always get the Anthropic fields.

### OpenAI models (bedrock-mantle)

OpenAI foundation model IDs (starting with `openai.`, such as
`openai.gpt-5.6-sol`) are sent to the OpenAI Responses API on the
`bedrock-mantle` endpoint (`https://bedrock-mantle.<region>.api.aws/v1`)
instead of the Converse API. Mantle does not accept inference profile IDs
(`global.openai.*`, `us.openai.*`) or ARNs, so those stay on the Converse
API; the model ID is always sent as configured.

```bash
cp docs/examples/Settings.gpt-bedrock.toml Settings.toml
```

- **Authentication:** Mantle takes Amazon Bedrock API keys. Sashiko derives a
  short-term key (valid up to 12 hours, and no longer than the AWS
  credentials it is signed with) from the standard AWS credential chain and
  renews it before it expires, so no extra secret is needed. Set
  `AWS_BEARER_TOKEN_BEDROCK` to use a long-term key instead. IAM needs
  `bedrock-mantle:CreateInference`.
- **Region:** `[ai.bedrock] region`, else the AWS default chain
  (`AWS_REGION`, profile). Mantle is available in a subset of Bedrock
  regions.
- **Endpoint:** some models are served under `/openai/v1` rather than `/v1`
  (the request then fails with ``model `<id>` isn't supported on this
  route``). Set `mantle_base_url = "https://bedrock-mantle.<region>.api.aws/openai/v1"`
  for those, as listed on the model card's Programmatic Access table.
- **Reasoning:** `effort` is sent as `reasoning.effort`. `temperature` is
  never sent, since OpenAI reasoning models reject it, and `thinking` is
  ignored. Requests are stateless (`store: false`); encrypted reasoning is
  returned with each response and replayed on the next tool-call turn.
- **Output limit:** `max_tokens` becomes `max_output_tokens`, which includes
  hidden reasoning tokens. Raise it well above the default `8192` for high
  effort levels, or answers come back truncated.
- **Prompt caching:** with `prompt_caching = true` (the default) requests
  carry `prompt_cache_options` in `implicit` mode, plus explicit breakpoints
  on the system prompt and the last user message. Implicit mode lets Bedrock
  add an automatic breakpoint on the latest message, which covers the
  growing tool-call history; Bedrock allows four cache writes per request
  and Sashiko places at most two. `prompt_cache_ttl` (e.g. `"30m"`) sets the
  TTL. Cache writes are billed above the input rate and reads below it;
  `RUST_LOG=sashiko::ai::bedrock_mantle=info` logs `cache_read` and
  `cache_write` per response. Set `prompt_caching = false` for a model that
  rejects `prompt_cache_options`.

Set `openai_api = "converse"` under `[ai.bedrock]` to keep OpenAI
foundation models on the Converse API, where inference profile IDs always
run. There, `effort` is sent as `reasoning.effort` in
`additionalModelRequestFields`, and a model that rejects `temperature` with
an explicit unsupported-temperature `ValidationException` is retried
without it, which is then omitted on later requests to the same model.

## Google Cloud Vertex AI

Uses Claude and Gemini models via Google Cloud infrastructure. Requires
building with `--features vertex`.

**Prerequisites:** Enable the Vertex AI API and model access in the
[Vertex AI Model Garden](https://cloud.google.com/model-garden).

**Authenticate:**

```bash
gcloud auth application-default login
```

**Set project and region:**

```bash
export ANTHROPIC_VERTEX_PROJECT_ID="my-gcp-project"  # Or GOOGLE_CLOUD_PROJECT
export CLOUD_ML_REGION="us-east5"                    # Or GOOGLE_CLOUD_LOCATION
```

`[ai.vertex]` in `Settings.toml` outranks all four.

**Apply the example config:**

```bash
cp docs/examples/Settings.claude-vertex.toml Settings.toml   # Claude
cp docs/examples/Settings.gemini-vertex.toml Settings.toml   # Gemini
```

**What you get:**

- No API key needed -- uses Google Cloud Application Default Credentials
- Global, multi-region, and regional endpoint support
- 1M context window for Claude Opus 4.7/4.6 and Sonnet 4.6 on Vertex, and
  for Gemini
- Full tool/function calling support

**Model selection:**

`model` selects the wire format: a `claude-` name goes to Anthropic's
`rawPredict` endpoint, a `gemini-` name to Google's `generateContent`.
Anything else is rejected at startup.

`prompt_caching` under `[ai.vertex]` applies to the Claude path only.
`max_tokens`, `thinking`, and `effort` under `[ai.vertex]` apply to both
Claude and Gemini models (falling back to `[ai.gemini]` for Gemini models when
unset).
For Claude, `thinking` takes `"adaptive"` (or `"disabled"` where the model
allows it) and `effort` takes `"low"`, `"medium"`, `"high"`, `"xhigh"` or
`"max"`. For Gemini, both take a thinking level (`"LOW"`, `"MEDIUM"`,
`"HIGH"`), and `effort` wins when both are set.

## Kiro CLI

Uses the local `kiro-cli` as a completion backend.

**Prerequisites:** Install `kiro-cli` and authenticate with
`KIRO_API_KEY` or a browser login.

**Apply the example config:**

```bash
cp docs/examples/Settings.kiro-cli.toml Settings.toml
```

**What you get:**

- Runs `kiro-cli acp` as a stateless completion backend
- Kiro native tools are disabled by default; Sashiko's own tool protocol
  is used instead
- An isolated temporary agent with a deny-all hook prevents accidental
  tool execution

## goose

Uses [goose](https://goose-docs.ai/) as the completion backend.
goose speaks the Agent Client Protocol on stdio, and it fronts any backend
goose itself supports, which makes this the shortest path to a fully local
review: goose in front of a vLLM or Ollama server.

Like Sashiko, goose is a Linux Foundation project -- it sits under the
[Agentic AI Foundation (AAIF)](https://aaif.io/).

**Prerequisites:** Install `goose` and make sure the backend it points at is
reachable.

**Apply the example config:**

```bash
cp docs/examples/Settings.goose-cli.toml Settings.toml
```

**What you get:**

- Runs `goose acp` as a stateless completion backend
- Each request gets a throwaway `XDG_CONFIG_HOME` whose `config.yaml` pins
  goose to chat mode, so goose never runs a tool of its own and Sashiko's
  tool protocol stays the only tool layer
- The throwaway config also keeps the user's own goose configuration and
  extensions out of a review
- `XDG_DATA_HOME` and `XDG_STATE_HOME` are redirected alongside it, so the
  session database and the logs goose writes per request are discarded with
  the request instead of accumulating in the user's home directory, and
  concurrent reviews never share one session database
- Token usage comes from goose's `session/prompt` accounting when available,
  with an estimate for agents that omit it

**Pointing goose at a local model:**

```toml
[ai]
provider = "goose"
model = "qwen3-8b-ov"

[ai.goose_cli]
goose_provider = "openai"
context_window_size = 32768

[ai.goose_cli.env]
OPENAI_HOST = "http://localhost:8000"
OPENAI_BASE_PATH = "v1/chat/completions"
OPENAI_API_KEY = "dummy"
```

`goose_provider` accepts any goose provider id (`openai`, `ollama`,
`anthropic`, `google`, ...). The `[ai.goose_cli.env]` table is passed to the
goose child process; goose inherits Sashiko's environment, so exported
variables work too and the table overrides them. Keep real API keys in
the environment rather than in the settings file.

The table cannot override the variables that make goose a completion
backend. `GOOSE_MODE`, the three XDG directories and the model and provider
taken from `[ai]` are pinned after it, so a stray entry cannot hand goose
back its own tools, its own session history or the user's own
configuration.

goose prepends its own system prompt and platform tool schemas to every
request, which costs roughly 5k tokens before Sashiko's prompt is even
counted. Set `max_input_tokens` well below `context_window_size` so a review
prompt plus that overhead still fits.

## Codex CLI

Uses the local [Codex CLI](https://github.com/openai/codex) app-server
daemon with your existing Codex login. A subscription login does not
require an API key in Sashiko.

**Prerequisites:** Install a version of the `codex` CLI that supports
`codex app-server daemon version` and `codex app-server daemon start`,
and authenticate with Codex.

**Apply the example config:**

```bash
cp docs/examples/Settings.codex-cli.toml Settings.toml
```

**What you get:**

Sashiko runs `codex app-server daemon version` to find the local Unix
socket. Sashiko looks up the model catalog before checking the response
cache if any access tier is automatic or if multiple routes are configured
and any route omits its reasoning effort. Otherwise a cache hit needs no
daemon.
If Codex reports a stopped daemon, Sashiko runs
`codex app-server daemon start` without flags. Codex manages its own
installation and startup settings. The daemon stays up after the review.
Concurrent requests share discovery. After a failure, the next request
can probe again after two seconds. If the socket disappears or refuses
a connection, Sashiko repeats discovery once before submitting a turn.
The probe and start commands each have a 1 MiB output limit.

Across a local patch-series review, initial turns on the primary Codex
model first warm the shared instructions (the same tools and the first
8 KiB of system text). One turn per distinct full system prompt can
then run in parallel to warm the patch or scan chunk for its other
stages. Each successful primary first turn refreshes both groups, even
when they were already warm. After four minutes without a refresh, the
gate treats a group as cold again. Waiting turns do not occupy dispatch
slots; other prefixes and follow-up turns remain
parallel. This reduces simultaneous cold-cache requests but does not
guarantee a cache hit. Debug usage records include `warm_wait_ms`,
`warm_group`, and the daemon's
cached-input count for checking the effect. A fallback does not mark the
primary model's prefix warm unless that primary turn consumed prompt tokens.

Set `auto_start = false` under `[ai.codex_cli]` to require an already
running daemon. When settings come from the invoking checkout, target
repository or reused worktree, or Git cannot resolve a required
repository root, local commands such as `review`, `scan` and `notes`
require one unless you set `SASHIKO__AI__CODEX_CLI__AUTO_START=true`
in the environment. The Sashiko daemon applies the same rule to
settings inside `git.repository_path` or when it cannot resolve that
repository's root.
An unsupported CLI or failed startup returns an error. If a submitted
turn loses its acknowledgement or Sashiko cannot confirm cancellation,
the provider reports the failure without retrying because Codex may
still be processing the request. This does not disable retries of a
whole review by the Sashiko service.

Sashiko runs the daemon discovery and startup commands in empty temporary
directories. Each stage gets a separate ephemeral, read-only Codex
thread in an empty working directory. Sashiko
sets a short review role in place of Codex's usual base instructions
(including any `model_instructions_file`). It asks Codex to omit the
checkout's `AGENTS.md`, skill list and environment details, and to
disable native tools such as the shell, subagents, apps, plugins and
web search.
These settings apply only to the review thread. Sashiko requests
`never` for approvals and accepts a managed `on-request` policy.
It rejects interactive requests in either case.

For stages with tools, the daemon must support the experimental
`thread/start.dynamicTools` API. Sashiko registers the stage's functions
once per thread. Codex requests a function with `item/tool/call`.
Sashiko's session runner executes it and returns the result on the
same turn. Each call counts against the stage's normal turn budget.
Assistant text is always an answer, never a tool request.

At the turn limit, a primary request can send just the pending tool
result and the final question. Sashiko interrupts the waiting turn and
requires both acknowledgement and a matching interruption event before
reusing the thread. A terminal rejection during this handoff is reported
without replay. Further tool calls are rejected without running them.
If the history or tool definitions otherwise change, the result ID does
not match, or the continuation expires, the next primary request includes
the full prompt. A retry after malformed JSON can reuse an idle thread
only with a fresh token total after the last tool call.
Even with `--resume`, earlier text-protocol responses are not reused.

Sashiko sends the review prompt as user input after checking the thread
settings. Inputs up to 1,048,576 Unicode characters use a single
`turn/start`. For longer inputs, `thread/inject_items` appends leading
chunks without starting model turns. If an append fails or the settings
become uncertain, Sashiko discards the thread without submitting the
remainder.

Independent stages fork separate ephemeral threads from an empty,
named Codex session. Reusing the same parent across runs gives matching
prompts the same cache routing key. Codex controls cache hits and
eviction. Sashiko never sends a model turn to the parent.

The parent persists in Codex with fixed instructions, tool definitions
and no review history. Sashiko stores its ID and publication status
in the user's private
`$XDG_CACHE_HOME/sashiko/codex` directory (default
`~/.cache/sashiko/codex`), keyed by daemon, Codex home, model and
thread settings. Sashiko replaces a missing or modified parent and
leaves existing Codex sessions alone. If sharing is unavailable,
Sashiko warns and starts an independent ephemeral thread. If a new
parent is not yet available, later requests recheck it for five
minutes before attempting to create a replacement.

Sashiko asks Codex to omit its built-in tools from review threads. An empty
MCP server table would inherit the operator's tool catalogs, so Sashiko
uses `config/read` in the thread's empty working directory before
`thread/start` or `thread/fork`. Only the server names are used for thread-local
overrides. This leaves the daemon's settings and other clients alone.
Sashiko stops before creating a thread if Codex cannot return a valid
MCP server table or if an enabled server cannot be disabled by name.
For example, Codex splits overrides on dots, so a server with a dotted
name must already be disabled. Sashiko rejects interactive tool requests.

**Reasoning effort:**

```toml
[ai.codex_cli]
effort = "xhigh"    # "none", "minimal", "low", "medium", "high", "xhigh", "max"
```

Sashiko sets `model_reasoning_effort` on the thread.
The setting applies only to a reasoning model such as
`gpt-6.1-sol`. It outranks `~/.codex/config.toml`, but not an
enterprise-managed requirements layer, which substitutes its own value
whatever the origin. A run whose effort that layer substitutes fails
rather than record a review at an effort other than the one configured.
Leave the setting unset to accept the account default.

**Codex fallback:**

```toml
[ai.codex_cli]
effort = "medium"

[[ai.codex_cli.fallbacks]]
model = "gpt-6-sol"
effort = "high"
```

Sashiko shares one successful `model/list` lookup per patch-series review,
including hidden models and subsequent pages. A failed lookup can be
retried by a later request. If the cache key requires the catalog, the
lookup must succeed before Sashiko can read or write the response cache.
Codex manages catalog freshness. The lookup does not start a model turn.
Each route defaults to `auto`, which selects the highest advertised tier
for that model. Sashiko honors an explicit primary tier even in a settings
file from the repository under review. For direct runs, configure fallback
lists in the environment or in a file outside the invocation checkout,
target repository and any reused worktree.

Only a recorded failed turn or a completed turn with an explicit
`sashiko_completed: false` response on the original live thread is
eligible for fallback. A refusal at `turn/start`, loss of the socket or
a missing or mismatched continuation stops the request. Sashiko never
replays a fallback on a fresh thread, including when returning a tool result.
Sashiko sends the selected access program on each turn and restores the
primary model before the next logical turn. If the primary effort was
unset, Sashiko restores the effort reported when the thread opened.
A fallback with no explicit effort requires a default in the model
catalog. With `auto`, a missing tier leaves the account default in effect,
as does a failed lookup when running without the response cache.
Private reasoning is not available in the event stream. See
[the configuration reference](configuration.md#aicodex_cli) for route
settings and limits.

**Model metadata override:**

```toml
[ai.codex_cli]
[[ai.codex_cli.model_overrides]]
model = "gpt-6.3-astra"
context_window = 500000
```

The Codex daemon's `model/list` may not yet advertise a newly released
model, and it currently omits the context window. A `model_overrides` entry may pin
the window Sashiko advertises for the model through `ProviderCapabilities`
and may pin a per-model `cyber_access_program` that applies only when the
route's own tier is `auto`: an explicit top-level tier or fallback route
tier (including its environment override) wins over the per-model tier.
Each entry must set at least one of `context_window` or a non-`auto`
`cyber_access_program`. The window is optional advertised metadata for the
primary model; the daemon enforces the real limit, so only the cyber tier
changes what the daemon requests.
Set `SASHIKO__AI__CODEX_CLI__MODEL_OVERRIDES` to a JSON array to replace
the whole list from the environment, and `[]` to clear it.

**Tracing usage and estimating cost:**

Set `RUST_LOG=warn,sashiko::ai::usage=debug` and capture stderr in
`review.log`. The normal agent JSON stays on stdout. The `codex_usage`
lines contain one JSON object per provider attempt, including failed or
cancelled attempts. Match `conversation` with the `stage_context` lines
to group calls by workflow stage. The usage records include the model,
effort, transport, outcome, elapsed time and numeric patch context when
available, without logging prompts, answers or tool arguments. Group
by `input_kind` (initial, tool_result or follow_up) and `continued` to
spot expensive replays. `replay_reason` explains why a follow-up
used the full prompt, for example `history_changed` or `not_retained`.
Between turns, Sashiko keeps reading the daemon socket, answering
WebSocket pings and discarding unrelated lifecycle notifications.
It sends no periodic heartbeat. Before reusing an idle thread, it checks
the socket with a local WebSocket ping. This does not start a model turn. Socket
checks distinguish a close, an error, a timeout, a backlog and an
unexpected event.
For a new conversation, `cache_parent` reports `created`, `reused` or
`standalone`. A reused parent does not guarantee cached tokens.

To diagnose a stall, set
`RUST_LOG=warn,sashiko::ai::usage=debug,sashiko::ai::wait=debug`.
Join `ai_wait` records to `stage_context` by `conversation`. Shared model
discovery has no conversation. Each process-local `wait_id` starts with
`start`, reports `waiting` every 15 seconds and ends with `ok`, `error`
or `dropped` (for example, on cancellation or an outer timeout).

Look at `operation` to tell a `cold_prefix` wait from a `concurrency`
slot, dispatch `pacing`, quota `cooldown`, retry `backoff`, connection
setup or a specific daemon RPC.
Match `warm_group` to `codex_warm_leader` to find the stage warming
that prefix. A `turn/start` with `last_event` set to `sent` is waiting
for an acknowledgement. After that, `turn` reports the last matching
event type and `event_age_ms`, or nulls if no matching event has arrived.
Unknown event types appear as `other`. These records contain no review
text and send no traffic to the daemon.

With the same wait debug filter, each parked Codex socket handoff emits
one `socket_handoff` record. Its `reclaimed_ms`, `ping_sent_ms`, and
`pong_received_ms` are measured from handoff start; `phase` and
`phase_age_ms` show where a failure stopped. `other_frames` and
`last_frame` describe unrelated frames without their payloads. `polls`,
`wakes`, `max_wake_to_poll_us`, and `max_poll_us` separate a silent or
incomplete peer response from slow local task polling. A large
`max_wake_to_poll_us` can include time spent in a long poll, so check
`max_poll_us` too. The existing one-second deadline is unchanged.

Set `sashiko::ai::cache=debug` to get payload-free `cache_lookup` and
`cache_candidates` records. They separate key creation, primary SQL
lookup, candidate enumeration, and candidate SQL probes by conversation
ID. These timings can identify competing local work during a socket
handoff; they do not prove it caused a particular timeout.

For an active Codex turn, compare `delta_count` and `delta_bytes` across
`ai_wait` records to see whether the response is growing. These count
visible agent-message updates and UTF-8 bytes, including output discarded
on a daemon retry. The final `codex_usage` record includes the same
counters and the turn's `wait_id`. These are not token counts.

To inspect the actual text, set **both** `SASHIKO_CODEX_TRACE_STREAM=1`
and the `sashiko::ai::codex_stream=trace` log filter for that process:

```sh
(
    umask 077
    SASHIKO_CODEX_TRACE_STREAM=1 \
    RUST_LOG=warn,sashiko::ai::wait=debug,sashiko::ai::usage=debug,sashiko::ai::codex_stream=trace \
        sashiko review --agent HEAD >review.json 2>progress.log
)
```

Use fresh files in a private directory. The trace can grow quickly and
may contain source code, tool arguments or other sensitive text. Keep it
out of shared logs. Use `tail -F progress.log` during the review.
Sashiko emits one JSON-escaped `codex_stream` line to stderr as soon as
it processes each matching `item/agentMessage/delta`, without waiting
for the next status interval or the end of the turn. Updates received
before the start acknowledgement wait for the turn ID. Group by
`wait_id`, then `retry` and `message_index` (both zero-based). This is
not a transcript: it excludes reasoning events, raw RPC data and answers
delivered only as completed items.

For a full visible conversation, use the independent message trace:

```sh
(
    umask 077
    SASHIKO_CODEX_TRACE_MESSAGES=1 \
    RUST_LOG=warn,sashiko::ai::codex_messages=trace,sashiko::ai::wait=debug,sashiko::ai::usage=debug \
        sashiko review --agent HEAD >review.json 2>progress.log
)
```

Each `codex_message` record is one JSON line. Group by `thread` and
`request_id`, then follow `seq` from the submitted prompt through the
acknowledgement, agent text (both deltas and completed messages), tool
arguments and results, usage, retries, errors and terminal status.
Match tool requests to results by `rpc_id`. Outgoing records describe
what the client attempts to send, not proof of receipt. The reader logs
messages while tools run. It releases early records only after matching
the acknowledged turn; large pre-acknowledgement traces use an anonymous
temporary file. If temporary space runs low, Sashiko warns and disables
tracing for that turn. Cancellation can interrupt replay. Neither trace
includes private reasoning or raw daemon configuration. Keep the files
private: this option records full prompts, source and tool output.
Combining both options logs deltas twice.

For full prompts, `prefix_bytes` counts the system text before the first
message. The `prefix_group` identifier covers both the tool declarations
and that system text. Group by model and `prefix_group` to compare
`cached_input` within one process. The group ID is randomized across processes.
Both fields are null on a delta or when there is no prefix. Matching
prefixes do not imply that Codex wrote or reused a cache entry.

The `last_call_input`, `last_call_cached_input` and
`last_call_cache_write_input` fields describe only the last model call
reported by Codex. Do not add them to the attempt totals. The daemon
does not identify which text matched or where a cache entry ended.

`prompt_bytes` counts the text sent to Codex on that call. A continued
tool call counts only the result text. Model input can still
include that history. Compare `uncached_input` as well as `input` and
`cached_input`. Sashiko response-cache hits never start a model turn, so do not
appear in these records. Reasoning tokens are part of output; do not add
them again. Missing or inconsistent counts are null. Failed or cancelled
calls can have partial usage. The trace is not a billing statement.

For a single model, set the shell variables `INPUT`, `CACHED` and
`OUTPUT` to your prices per million tokens. This example assumes cache
writes cost the normal input rate. Use `cache_write_input` to adjust it
if your rates differ. `reported_cost` covers only attempts with known
counts. Check `missing` before using the estimate. Subscription quota
and actual charges cannot be inferred from token counts.

```sh
jq -Rn --argjson input "$INPUT" --argjson cached "$CACHED" --argjson output "$OUTPUT" '
  [inputs | capture("codex_usage (?<row>\\{.*\\})$") | .row | fromjson]
  | if length == 0 then error("no Codex usage records")
    elif (map(.model) | unique | length) != 1 then error("use one model per estimate")
    else map(. + {estimate: (if .cached_input == null then null else
      ((.uncached_input * $input + .cached_input * $cached + .output * $output) / 1000000)
      end)})
    | {model: .[0].model, attempts: length,
       missing: (map(select(.estimate == null)) | length),
       reported_cost: (map(.estimate) | add)}
    end' review.log
```

## Devin CLI

Sashiko can use a local [Devin for Terminal](https://cli.devin.ai/) install as
a completion backend. This path uses your Devin subscription, so there is no
per-token API charge and no API key to configure.

**Prerequisites:**

- `devin` CLI installed and on `$PATH`
- Authenticated session (run `devin auth login` once)

**Apply the example config:**

```bash
cp docs/examples/Settings.devin-cli.toml Settings.toml
```

**Notes:**

- `model` accepts any identifier `devin --model` accepts (e.g. `opus`,
  `swe`, `gpt`, `codex`). Leave it empty in `[ai]` to use the Devin default.
- Sashiko invokes `devin --print --prompt-file <tmp>`
  per request. The prompt is written to a temp file which is passed to `devin`.
- Each review may spawn many `devin` processes. Lower `review.concurrency`
  if you hit subscription rate limits.

## Ollama

[Ollama](https://ollama.com/) allows running LLMs locally.

**Prerequisites:** Install Ollama and pull your desired model (e.g., `ollama pull deepseek-v3`).

**Apply the example config:**

```bash
cp docs/examples/Settings.ollama.toml Settings.toml
```

**What you get:**

- Private, local execution of LLMs
- No API key or subscription required
- `context_window_size` maps to Ollama's `num_ctx`

## vLLM

[vLLM](https://docs.vllm.ai/) serves local models behind an
OpenAI-compatible API.

**Prerequisites:** Start a vLLM server, e.g.:

```bash
vllm serve Qwen/Qwen3-8B --max-model-len 32768 --host 0.0.0.0 --port 8000
```

**Apply the example config:**

```bash
cp docs/examples/Settings.vllm.toml Settings.toml
```

**What you get:**

- Private, local execution of LLMs
- Reasoning model support: `<think>` blocks and `reasoning_content` are
  separated from the answer automatically, and thinking can be toggled via
  the `enable_thinking` setting
- Leaving `max_tokens` unset lets vLLM generate up to the remaining context,
  which is useful for servers running with a small `--max-model-len`
- Optional `guided_json` setting to enforce JSON responses through guided
  decoding on backends that support it
- Optional `enable_tools` setting to forward tool definitions; requires a
  server started with `--enable-auto-tool-choice` and `--tool-call-parser`
- If the server was started with `--api-key`, export it as `VLLM_API_KEY`
  (or `LLM_API_KEY`)

Set `context_window_size` to match the server's `--max-model-len`.

## OpenAI-Compatible Providers

Sashiko includes an OpenAI-compatible provider for endpoints that
implement the OpenAI chat completions API.

**Apply the example config:**

```bash
cp docs/examples/Settings.openai-compat.toml Settings.toml
```

Adjust `base_url` to point to your provider's endpoint.

`base_url` may be either:

- a shorthand such as `http://localhost:8080/v1` (the `/chat/completions`
  suffix is appended automatically), or
- the full chat completions URL, e.g.
  `https://api.z.ai/api/coding/paas/v4/chat/completions`. Use this form for
  providers whose path is not a recognised shorthand.

**z.ai / Zhipu (glm-*) example:**

z.ai exposes two OpenAI-compatible gateways with **separate billing**: a
direct API (`…/api/paas/v4/…`, billed to the API resource package) and a
coding-plan gateway (`…/api/coding/paas/v4/…`, billed to the coding-plan
subscription). To review against the coding-plan quota, point `base_url` at
the full coding endpoint and set `LLM_API_KEY` (or `OPENAI_API_KEY`):

```toml
[ai]
provider = "openai-compatible"
model = "glm-5.2"

[ai.openai_compat]
base_url = "https://api.z.ai/api/coding/paas/v4/chat/completions"
context_window_size = 128000
max_tokens = 16384
```

**OrcaRouter example:**

[OrcaRouter](https://www.orcarouter.ai) is an OpenAI-compatible gateway to
models from OpenAI, Anthropic, Google, and other providers behind a single
endpoint and API key. Point `base_url` at `https://api.orcarouter.ai/v1` and
use a namespaced model id such as `openai/gpt-4o-mini`:

```toml
[ai]
provider = "openai-compatible"
model = "openai/gpt-4o-mini"

[ai.openai_compat]
base_url = "https://api.orcarouter.ai/v1"
context_window_size = 128000
max_tokens = 16384
```

For OpenAI's own API with an API key (rather than a self-hosted
compatible endpoint), use `docs/examples/Settings.openai-api.toml`:
set `provider = "openai"`, `model = "gpt-5.6-sol"`, and export
`OPENAI_API_KEY`.

Some compatible gateways reject the `temperature` field for reasoning
models. Sashiko retries an explicit unsupported-temperature error without
the field and omits it on later requests to the same endpoint.

`effort` in `[ai.openai_compat]` sets reasoning effort on a reasoning
model, sent as the `reasoning_effort` request field. It is omitted
when unset, so a compatible endpoint that does not implement the
field is unaffected until you set it; one that does not recognize it
may reject the request outright rather than ignore it.

The valid levels belong to the model, not to the API. `"none"` is
legal, and is what a gpt-5.6 chat completion carrying function tools
requires; gpt-5.4-pro rejects `"low"` and takes only `"medium"` and
`"high"`. The value is passed through as configured, so a level the
model does not accept fails every request with a 400.

Reasoning models that return their chain of thought as
`reasoning_content` (DeepSeek, Moonshot/Kimi, z.ai) or `reasoning`
(OpenRouter, newer vLLM) have it kept in the conversation. Set
`send_reasoning_content = true` in `[ai.openai_compat]` to send it back
as `reasoning_content` on each later assistant turn, which thinking
models such as DeepSeek and Kimi require across tool calls. It is off by
default because an endpoint that does not know the field may reject the
request. OpenRouter's structured `reasoning_details` are not read, so
encrypted reasoning from OpenAI and Gemini models routed through it is
lost between turns.

Assistant messages that only carry tool calls are sent without a
`content` field, as the OpenAI API allows. Some compatible endpoints
reject them, and some chat templates (GLM models served by vLLM, for
example) render the missing field as a literal `None` in the prompt. Set
`send_empty_tool_call_content = true` under `[ai.openai_compat]` to send
an empty string instead.

**Gateways that require extra request fields:**

Enterprise gateways in front of an OpenAI-compatible endpoint often
authenticate clients with a key sent in a header next to the bearer
token, such as `x-api-key`. AI providers behind AWS are a common example.
That key differs from the endpoint's `LLM_API_KEY`, so it needs a variable
with a different name. Header values are credentials or auth keys, so they
are read from the environment rather than from settings.
Name each header and the variable under `[ai.openai_compat.extra_headers]`.
The headers are sent with every request and an unset variable
fails at startup.

```toml
[ai.openai_compat]
base_url = "https://llm-gateway.example.com/v1"

[ai.openai_compat.extra_headers]
"x-api-key" = "LLM_CLIENT_API_KEY"
```

```bash
export LLM_CLIENT_API_KEY=...
```

Some gateways also expect client metadata in the request body. Add it
under `[ai.openai_compat.extra_body]`; its fields are merged into the top
level of every request. Fields Sashiko sets itself, such as `model` or
`messages`, are rejected at startup:

```toml
[ai.openai_compat.extra_body]
extraData = { clientName = "sashiko", sessionId = "review" }
```

Unlike header values, body fields are read from the settings file, so
do not put credentials in them.

**Services that cache prompts per replica:**

Each turn of a review stage resends the previous turn's input, so a
service with prompt caching can serve most of it from cache. Some
services keep that cache on each replica, and they route requests that
share a value in a client-supplied header to the same replica. If your
provider documents such a header, name it under `[ai.openai_compat]`:

```toml
[ai.openai_compat]
session_affinity_header = "x-session-affinity"
```

Each stage conversation then sends its own random ID in that header,
in the form `sashiko-conversation-<uuid>`. The ID stays the same for
every turn and retry of the conversation. It never appears in the prompt
or in the response cache key, so enabling the setting keeps cached
responses valid.

`api` in the same table picks the endpoint. It defaults to `"chat"`,
which is `/v1/chat/completions` and the only endpoint a third-party
compatible provider serves. Set it to `"responses"` to reach OpenAI's
`/v1/responses` instead, as `docs/examples/Settings.openai-responses.toml`
does:

```toml
[ai]
provider = "openai"
model = "gpt-5.4"

[ai.openai_compat]
api = "responses"
max_tokens = 65536
effort = "medium"
```

Two things need that endpoint. A gpt-5.6 model rejects any chat
completion carrying function tools unless `effort` is `"none"`, so the
review stages that explore the code run without reasoning; the same
request over `/v1/responses` is accepted. And model access is granted
per endpoint, so a project can be told it has no access to the gpt-5.4
family on chat completions while `/v1/responses` answers normally.
Everything else in `[ai.openai_compat]` applies to both, except
`send_reasoning_content`, `send_empty_tool_call_content`,
`extra_headers`, `session_affinity_header`, and `extra_body`, which shape
a chat completion only.
Setting any of them with `api = "responses"` is refused at startup
rather than ignored.

If a gateway closes idle requests, set `stream = true` for either
OpenAI transport so the endpoint can send events during generation.
Sashiko assembles the full reply before handing it to a review stage.

```toml
[ai.openai_compat]
stream = true
```

An interrupted reply is retried from the start. Chat can treat a reply
as complete without `[DONE]` if it has at least one choice and each
choice has reported a finish reason other than `error`. Chat endpoints
must accept `stream_options.include_usage`, which Sashiko requests for
token counts. Set `api_timeout_secs` to cover the longest expected
request, including generation.

`service_tier` picks the processing tier and is sent on both endpoints,
omitted when unset. `"flex"` halves the per-token price in exchange
for slower responses and a higher rate of 429s, which the usual retry
absorbs. Most of a review's cost is uncached input, so on an expensive
model this is the one setting that moves the bill. Two things go with
it. Raise `api_timeout_secs` to at least 900: a flex response can
outlast the default 300 seconds, and a request the client gives up on
is resent in full and billed again; Sashiko warns at startup when it is
lower. A request the account could not run on flex comes back on the
`default` tier at full price. The first such response logs a warning,
and the debug-level "OpenAI response received" line reports the tier
of every response in its `tier=` field. Only OpenAI's own API accepts
the field, so `provider = "openai-compatible"` refuses it at startup.
