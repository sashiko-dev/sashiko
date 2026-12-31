# Configuration Reference

Sashiko is configured through three files:

- **Settings.toml** -- application settings (AI, server, git, review)
- **projects/\<project\>/mailing_lists.toml** -- per-mailing-list tracking, embargo, email delivery, and Patchwork policy
- **[projects/\<project\>/bugs_access.toml](#projectsprojectbugs_accesstoml)** -- optional bug and embargo access grants and `MAINTAINERS` access overrides

This page is the complete reference. The files in the repository are
starting points, each with one job:

- `Settings.toml` at the repository root is the daemon configuration
  shipped in the container image.
- [docs/examples/Settings.example.toml](examples/Settings.example.toml) is
  the minimal local-review configuration that `sashiko init` writes.
- The other `docs/examples/Settings.<provider>.toml` files are complete
  local-review configurations for each LLM provider.
- `docs/examples/Settings.forge-*.toml` are fragments to merge into a full
  `Settings.toml`.
- [docs/examples/mailing_lists.example.toml](examples/mailing_lists.example.toml)
  illustrates the mailing list policy file.

All settings can also be overridden via environment variables using the
`SASHIKO` prefix with `__` (double underscore) as the separator (e.g.
`SASHIKO__AI__PROVIDER=gemini`).

Every command reads one file, the first of `--settings`, `$SASHIKO_CONFIG`,
`Settings.toml` in the working directory, and `~/.config/sashiko.toml` (or
`$XDG_CONFIG_HOME/sashiko.toml`).

The daemon and `sashiko review` read the same shape, so one file serves both.
`[database]`, `[server]`, and `[git]` are optional, since a local review has
none of them; the daemon refuses to start without `[database] url`,
`[git] repository_path`, and `[review] worktree_dir`.

For LLM provider-specific setup (API keys, auth, provider features), see
the [LLM Provider Configuration Guide](llm-providers.md).

## Settings.toml sections

### Top-level keys

| Key | Type | Default | Description |
|-----|------|---------|-------------|
| `log_level` | string | `"info"` | Default log filter for the daemon (e.g. `"warn"`, `"info"`, `"debug"`, or a full `EnvFilter` directive such as `"info,hyper=debug"`). Bare levels (`"info"`, `"debug"`, `"trace"`) apply to `sashiko` while clamping noisy third-party crates to `"warn"`. `RUST_LOG` overrides everything when set, `--debug` forces `"warn,sashiko=debug"`, and `sashiko review` / `sashiko scan` default to `"warn"` unless `--debug` or `RUST_LOG` is passed. |

### `[project]`

Optional. Describes the project this configuration is for.

| Key | Type | Default | Description |
|-----|------|---------|-------------|
| `kind` | string | -- | Project this file is for: `"linux"`, `"sashiko"`, `"gcc"`, `"qemu"`, `"zephyr"`, `"e2fsprogs"`, `"llvm"`, `"binutils-gdb"`, `"cpython"`, or `"openjdk"`. When set, it is checked against the project selected by `--project` / `SASHIKO_PROJECT`, and a mismatch is an error. When absent, the file is accepted for any project. |
| `name` | string | `""` | Display name shown in the web UI. |
| `description` | string | `""` | Optional instance note shown in the web UI About dialog (in addition to the standard Sashiko overview). |
| `domain` | string | `""` | Public hostname used to build links to the web UI in forge comments (`https://<domain>/#/patchset/...`). Falls back to `sashiko.sashiko.dev` when empty. |
| `attribution` | string | -- | Actor name recorded on bug discoveries. Defaults to `domain`, or `"sashiko"` when neither is set. |

### `[forge]`

Optional. Controls forge (GitHub/GitLab) webhook integration, GitHub App comment posting, and periodic GitHub Pulls REST API reconciliation.

| Key | Type | Default | Description |
|-----|------|---------|-------------|
| `enabled` | bool | `false` | Enable forge webhook endpoint, outbox worker, and periodic PR poller. |
| `disable_nntp` | bool | `true` | Disable NNTP ingestion when forge is enabled. |
| `provider` | string | -- | Forge provider: `"github"` or `"gitlab"`. |
| `webhook_secret` | string | -- | Webhook signing token or shared secret for authenticating incoming requests. When configured, requests are authenticated via signature verification, which is the only way a forge can authenticate. See the [Webhook Security Guide](WEBHOOK_SECURITY.md). |
| `api_token` | string | -- | Forge API token. Posts reviews to GitHub and authenticates pull request polling when no GitHub App is configured, and authenticates HTTPS fetches of branches from gitlab.com. Prefer `SASHIKO__FORGE__API_TOKEN` over writing it to disk. |
| `post_mode` | string | `"off"` | Whether reviews are posted back to the pull request: `"off"` (not posted), `"dry_run"` (recorded in the outbox as Dry-Run, never sent), or `"live"` (posted, after any embargo). Posting is implemented for GitHub only. |
| `app_id` | integer | -- | GitHub App ID. Together with `installation_id` and a private key, posting and pull request polling authenticate as the App instead of with `api_token`. |
| `installation_id` | integer | -- | GitHub App installation ID. |
| `app_private_key` | string | -- | GitHub App private key (PEM). Takes precedence over `app_private_key_path`. |
| `app_private_key_path` | string | -- | Path to the GitHub App private key (PEM). |
| `repos` | string or list | `[]` | GitHub `"owner/repo"` repositories to reconcile periodically via the Pulls REST API (accepts a TOML array or a comma-separated string via `SASHIKO__FORGE__REPOS`). When empty and `forge.enabled = true`, auto-detects the GitHub repository from the `origin` remote of `git.repository_path`. |
| `poll_interval_secs` | integer | `120` | Interval in seconds between periodic GitHub Pulls REST API reconciliation passes (`0` disables polling while keeping webhook ingestion active). |
| `bot_login` | string | unset | Forge login Sashiko posts reviews as. Fetched PR comments that start with the Sashiko review header are ignored as Sashiko's own output only when posted by this login; when unset, only when posted by a GitHub App account (login ending in `[bot]`). |

> **Security:** When `Settings.toml` contains secrets, restrict file
> permissions: `chmod 600 Settings.toml`.

### `[database]`

| Key | Type | Default | Description |
|-----|------|---------|-------------|
| `url` | string | `""` | Path to the local SQLite database file (or `":memory:"` for in-memory testing). Required by the daemon, which refuses to start without it; the shipped `Settings.toml` uses `"sashiko.db"`. The daemon writes its local operator token (`.sashiko-local-token`) beside a local database file. |
| `token` | string | `""` | Deprecated setting retained for configuration compatibility; ignored because remote database URLs are not supported. |

### `[mailing_lists]`

| Key | Type | Default | Description |
|-----|------|---------|-------------|
| `track` | string or list | `[]` | Optional override for mailing lists to monitor via NNTP. When empty (default), tracked lists are loaded from `projects/<project>/mailing_lists.toml` (all entries with `track = true`). Accepts a TOML array or a comma-separated string. |

### `[nntp]`

| Key | Type | Default | Description |
|-----|------|---------|-------------|
| `server` | string | `""` | NNTP server hostname. Empty disables NNTP ingestion; the shipped `Settings.toml` uses `"nntp.lore.kernel.org"`. |
| `port` | integer | `119` | NNTP server port. |
| `tls` | bool | `false` | Wrap the session in TLS (implicit NNTPS). |
| `concurrency` | integer | `4` | Maximum number of concurrent NNTP worker connections polling tracked mailing lists in parallel (must be at least `1`). |

Setting `tls` does not change `port`; set it to `563` as well when
enabling NNTPS. The certificate is verified against the host trust
store, so an internal CA must be installed there. `lore.kernel.org`
offers no TLS-protected NNTP, so this is for internal mirrors.

### `[smtp]`

Optional. If omitted, Sashiko sends no email: no review emails, sign-in
links or bug assignment notices. Even when present, `dry_run` defaults to
`true` as a safety measure.

| Key | Type | Default | Description |
|-----|------|---------|-------------|
| `transport` | string | `smtp` | Delivery method: `smtp` or `sendmail`. |
| `server` | string | -- | SMTP server hostname. Required for `smtp`. |
| `port` | integer | -- | SMTP server port. Required for `smtp`. |
| `username` | string | -- | SMTP username (optional). |
| `password` | string | -- | SMTP password (optional). |
| `sendmail_path` | string | `/usr/sbin/sendmail` | Sendmail binary to invoke. |
| `sender_address` | string | -- | From address for review emails. |
| `reply_to` | string | -- | Reply-To address for review emails (optional). Email addressed to a person, such as a sign-in link, carries none. |
| `dry_run` | bool | `true` | When true, emails are logged but not sent. |

The `smtp` transport connects over implicit TLS, so it cannot reach a
submission service that offers only cleartext. The `sendmail`
transport pipes the message to the local MTA instead, which leaves
transport security and queueing to the host's mail configuration. It
ignores `server` and `port`. Supplying credentials alongside it is
rejected when the configuration loads. A `sendmail_path` that is not
an executable file is rejected at startup, unless `dry_run` is on,
since a dry run never invokes it.

A message the local MTA accepts is queued, not delivered. Sashiko
records it as sent once sendmail exits zero, so a later rejection
arrives as a bounce that only the host mail configuration sees. A
sendmail that has not exited after 60 seconds is killed and the
message marked failed.

### `[ai]`

Core AI settings that apply to all providers.

| Key | Type | Default | Description |
|-----|------|---------|-------------|
| `provider` | string | -- | LLM provider: `gemini`, `claude`, `agy-cli`, `agy-acp`, `claude-cli`, `codex-cli`, `copilot-cli`, `devin-cli`, `kiro-cli`, `goose` (alias `goose-cli`), `openai`, `openai-compatible`, `ollama`, `vllm`, `bedrock`, `vertex`. `bedrock` and `vertex` need a build with `--features bedrock` / `--features vertex`; without it their `[ai.bedrock]` / `[ai.vertex]` table is rejected as an unknown field. |
| `model` | string | -- | Model identifier (provider-specific). |
| `max_input_tokens` | integer | `150000` | Maximum input tokens per request. |
| `max_interactions` | integer | `100` | Maximum tool-call rounds per review turn. |
| `temperature` | float | `1.0` | Sampling temperature. |
| `api_timeout_secs` | integer | `300` | Timeout for individual API calls (seconds). |
| `log_turns` | bool | `false` | Log each AI request/response turn at info level. Verbose but useful for debugging. |
| `response_cache` | bool | `false` | Cache AI responses to disk. The daemon keeps the cache beside its database; a local review, which has none, keeps it under `$XDG_DATA_HOME/sashiko/`. Entries are keyed on the provider's own settings as well as the request, so changing `model`, an endpoint, a reasoning level, or an output cap misses the entries recorded under the old value rather than replaying them. A local review records its responses whatever this is set to, and replays them only with this set or under `sashiko review --resume`. |
| `response_cache_ttl_days` | integer | `7` | TTL for cached responses (days). Entries stranded by a settings change age out on this schedule. |
| `max_rps` | float | -- | Maximum outgoing AI review requests per second across the review pipeline (e.g. `1.0`, or `0.2` for one request every 5 seconds). Unset or `0` disables RPS pacing. |
| `max_tpm` | integer | -- | Maximum tokens per minute (trailing 60-second sliding-window limit on completed uncached input + completion tokens) across the review pipeline. Unset or `0` disables client-side TPM throttling. |

#### `[ai.claude]`

Settings specific to the Claude API provider (`provider = "claude"`).

| Key | Type | Default | Description |
|-----|------|---------|-------------|
| `prompt_caching` | bool | `true` | Enable Anthropic prompt caching (5-minute TTL). |
| `max_tokens` | integer | `32768` | Max output tokens per response, thinking included. |
| `base_url` | string | -- | Full Messages endpoint URL, e.g. `https://proxy.example.com/v1/messages`, for proxies like Portkey. Defaults to `$ANTHROPIC_BASE_URL/v1/messages`, or the Anthropic API. |
| `client_cert` | path | -- | PEM file holding a certificate and its private key, presented as the TLS client identity to endpoints that authenticate callers with mutual TLS. |
| `thinking` | string | -- | Thinking mode, sent as `thinking.type`: `"adaptive"` (Opus 4.6, Sonnet 4.6, and later), or `"disabled"` where the model allows it. |
| `effort` | string | -- | Effort level, sent as `output_config.effort`: `"low"`, `"medium"`, `"high"`, `"xhigh"`, `"max"`. Which levels a model accepts, and its default, vary by model. |
| `stream` | bool | `false` | Request server-sent events to help keep idle connections open during generation. Sashiko assembles the full message before returning it to the review stage and also accepts a regular JSON reply. |

#### `[ai.claude_cli]`

Settings for the Claude Code CLI provider (`provider = "claude-cli"`).

| Key | Type | Default | Description |
|-----|------|---------|-------------|
| `effort` | string | -- | Thinking effort: `"low"`, `"medium"`, `"high"`, `"xhigh"`, `"max"`. With `[review] effort` set, the stages that mode runs at low or medium use that level whatever is set here, and the stages it runs at high use this level when it is `"xhigh"` or `"max"` and `"high"` otherwise. |

#### `[ai.agy_cli]`

Settings for the Google Antigravity CLI provider (`provider = "agy-cli"`).

| Key | Type | Default | Description |
|-----|------|---------|-------------|
| `binary` | string | `"agy"` | Path to the `agy` binary. |
| `effort` | string | -- | Reasoning effort passed via `--effort`: `"low"`, `"medium"`, `"high"`, `"xhigh"`, `"max"`. Leave unset on base model names (such as `"gemini-4-carbon"`) to use per-stage `[review] effort`. |
| `context_window_size` | integer | `150000` | Context window size advertised to Sashiko's token budgeter. Keep `max_input_tokens` below this (e.g. `120000`) to fit within `agy`'s internal trajectory serializer budget. |
| `cleanup_conversations` | bool | `true` | Delete each temporary CLI conversation after completion via `agy conversations clean`. |

#### `[ai.agy_acp]`

Settings for Antigravity's ACP provider (`provider = "agy-acp"`). The
agent receives only the current stage's tools through a request-scoped
loopback MCP server. A binary path supplied by a reviewed checkout is
ignored; configure a non-default binary in a trusted settings file or
environment variable.

| Key | Type | Default | Description |
|-----|------|---------|-------------|
| `binary` | string | `"agy"` | Antigravity executable used with the `acp` subcommand. |
| `effort` | string | -- | ACP `thought_level` selector; if set, overrides per-stage `[review] effort`. |
| `context_window_size` | integer | `150000` | Context window advertised to Sashiko's token budgeter. |

#### `[ai.codex_cli]`

Settings for the Codex CLI provider (`provider = "codex-cli"`).
Use a Codex CLI with local app-server daemon support. Sashiko reads
the daemon's model catalog via `model/list` and requests the selected
access program via `cyberAccessProgram` on each `turn/start`.

| Key | Type | Default | Description |
|-----|------|---------|-------------|
| `auto_start` | bool | `true` | Start the local Codex daemon with Codex defaults if stopped. Set to `false` to require a running daemon. When settings come from the invoking checkout, target repository or reused worktree, or Git cannot resolve a required repository root, local AI commands require a running daemon unless you set `SASHIKO__AI__CODEX_CLI__AUTO_START=true` in the environment. |
| `effort` | string | -- | Reasoning effort: `"none"`, `"minimal"`, `"low"`, `"medium"`, `"high"`, `"xhigh"`, `"max"`. Set on each thread. A run whose effort is substituted by an enterprise-managed requirements layer fails. |
| `cyber_access_program` | string | `"auto"` | `"auto"` uses the highest tier the daemon advertises for the model in `availableAccessPrograms.cyber`. If the lookup fails or the model has no recognized tier, Sashiko warns and omits the field, leaving the account default in effect. Override with `"standard"`, `"daybreak_blue"`, or `"daybreak_red"` when needed; Codex still enforces access. |
| `fallbacks` | array of tables | `[]` | Ordered alternatives for a recorded cybersecurity-policy refusal or a completed Codex turn with `sashiko_completed: false` on a live thread. Sashiko tries each configured route at most once, including models at the same cyber tier. The fallback applies only to that turn; later turns try the primary model again. Other failures, including HTTP 403 alone, do not switch models. |
| `model_overrides` | array of tables | `[]` | Per-model metadata overrides for models the local Codex catalog has not yet refreshed to (or reports stale values for). Each entry requires `model` and at least one of `context_window` or a non-`auto` `cyber_access_program`. When set, the window override wins over both the catalog and the built-in `200000` window fallback. The per-model cyber tier applies only when the route's own tier is `auto`. Unknown fields are rejected. |

For example, keep Astra for ordinary stages and retry a rejected stage on a
Blue-capable model at a higher reasoning effort:

```toml
[ai]
provider = "codex-cli"
model = "gpt-6.3-astra"

[ai.codex_cli]
effort = "medium"

[[ai.codex_cli.fallbacks]]
model = "gpt-6-sol"
effort = "high"
```

Each fallback accepts `model`, `effort`, and `cyber_access_program`. The cyber
tier defaults to `"auto"` independently for each model. A fallback with no
`effort` uses the model's advertised default. If the catalog lacks that
default, set the effort explicitly or the route change fails. On returning
to the primary model, Sashiko restores the effort reported when the thread
opened. Sashiko shares the first successful catalog lookup across all
stages of a patch-series review. A later request can retry a failed lookup.
Codex controls when the daemon refreshes its catalog. The result describes
capabilities, not an authorization grant; Codex can still refuse a request.

If a stage is refused and no configured route remains, its error recommends
configuring a fallback when the daemon's catalog advertises
untried models with access to a higher cyber tier. It lists their model names
and tiers, including an eligible primary model at a higher tier if its
current tier was explicitly lowered. These are candidates, not automatic
retries or guarantees of acceptance. No recommendation is inferred from a
failed catalog refresh.

A fallback requires a stage conversation ID and an accepted turn recorded on
the original live Codex thread. If Codex refuses `turn/start` before
recording a turn, or if the thread cannot be reused, the stage returns an
error. Sashiko does not reconstruct the request, copy partial output to a
new thread, or schedule a separate fallback retry.

If a completed turn reports `{"sashiko_completed":false,"reason":"..."}`,
Sashiko tries the next configured route on the same thread. A missing
reason or empty result arrays do not hide the marker. It must be on the
whole response object, including fenced JSON, to trigger a fallback.
Quoting it in a text report does not trigger one. A JSON stage can still
stop on a selected object in surrounding prose. The reason is diagnostic
and does not select a cyber tier.
Without a usable fallback, the stage stops without a worker retry.
Legacy status text remains terminal even when a fallback is configured.

The primary tier follows normal settings precedence, including for a
repository's own settings file. `SASHIKO__AI__CODEX_CLI__CYBER_ACCESS_PROGRAM`
overrides the file. If neither specifies a tier, Sashiko uses `auto`, even
if the file omits `[ai.codex_cli]`. A value other than `auto` requests that
exact tier, not a minimum. Codex enforces the account's access.

Fallbacks receive review context, so direct reviews, scans, benchmarks
and bug evaluation ignore fallback lists from both the checkout where
the command was invoked and the target repository. This applies even
when `--repo` or the settings file selects a different target. Direct
workers also check the worktree passed to `--reuse-worktree`. A plain
directory outside a Git worktree does not count as a checkout.
`benchmark --analyze-only` ignores `--repo`.
Daemon workers using stdio leave model selection to the parent. A daemon
whose settings file resolves inside `git.repository_path` also drops
checkout-supplied fallbacks and `model_overrides` unless they are set in
the environment. Configure fallbacks outside these checkouts or in the
environment.
`SASHIKO__AI__CODEX_CLI__FALLBACKS` replaces the entire list with a JSON
array, for example `[{"model":"gpt-6-sol","effort":"high"}]`. Set it to
`[]` to clear the list.

A `model_overrides` entry may pin the context window advertised through
`ProviderCapabilities` and may pin a per-model cyber tier that applies only
when the route's own tier is `auto`: an explicit `cyber_access_program` (or
fallback route tier), including its environment override, wins over the
per-model tier. Each entry must set at least one of `context_window` or a
non-`auto` `cyber_access_program`. The window is optional advertised
metadata for the primary model; the daemon enforces the real limit, so only
the cyber tier changes what the daemon requests. When set, the window wins
over the catalog and the built-in `200000` fallback. Like fallbacks, the
list is ignored from untrusted checkouts (including a daemon whose settings
file resolves inside `git.repository_path`) unless set in the environment.
`SASHIKO__AI__CODEX_CLI__MODEL_OVERRIDES` replaces the entire list with a
JSON array, for example
`[{"model":"gpt-6.3-astra","context_window":500000}]`. Set it to `[]` to
clear the list.

#### `[ai.gemini]`

Settings for the Gemini provider (`provider = "gemini"`).

| Key | Type | Default | Description |
|-----|------|---------|-------------|
| `max_tokens` | integer | model-derived | Max output tokens per response, thinking included (`generationConfig.maxOutputTokens`). Defaults to `131072` on Gemini 4+ models with Long Decodes v2 (`CONTINUATION` support) and is omitted on pre-Gemini-4 models (or when set to `0`) so the backend uses the model default. |
| `thinking_level` | string | -- | Default thinking level sent as `thinkingConfig.thinkingLevel` (`"LOW"`, `"MEDIUM"`, `"HIGH"`) when a stage does not specify a per-request reasoning effort. On Gemini 4+ models every stage specifies one (see `[review] effort`), so only `"LOW"` has an effect there: it selects `effort = "low"` when `[review] effort` is unset. |
| `base_url` | string | `https://generativelanguage.googleapis.com` | API base URL. `GOOGLE_GEMINI_BASE_URL` or `GEMINI_BASE_URL` take precedence when set. |
| `proxy_command` | string | -- | Shell command that starts a local HTTP proxy on demand; `{port_file}` is replaced with a file the command writes its port to. `GEMINI_PROXY_COMMAND` takes precedence. |
| `auth_token_command` | string | -- | Shell command whose output is sent as a Bearer token. `GEMINI_AUTH_TOKEN` (a literal token) and `GEMINI_AUTH_TOKEN_COMMAND` take precedence. |

#### `[ai.openai_compat]`

Settings for the OpenAI providers (`provider = "openai"` or `provider = "openai-compatible"`).

| Key | Type | Default | Description |
|-----|------|---------|-------------|
| `base_url` | string | model-derived | API endpoint URL. Derived from the model name, `https://api.openai.com/v1/chat/completions` for anything unrecognized. |
| `context_window_size` | integer | model-derived | Context window size. `128000` for most models. |
| `max_tokens` | integer | `4096` | Max output tokens per response. With `provider = "openai"` it is sent as `max_completion_tokens`, which bounds reasoning tokens as well as the reply. |
| `effort` | string | -- | Reasoning effort, sent as `reasoning_effort` on `/v1/chat/completions` and as `reasoning.effort` on `/v1/responses`, and omitted entirely when unset. The valid set belongs to the model rather than to the API: `"none"` is legal, and is what a gpt-5.6 chat completion carrying function tools requires, while gpt-5.4-pro takes only `"medium"` and `"high"`. A level the model rejects comes back as a 400, which is fatal. Applies to both `provider = "openai"` and `provider = "openai-compatible"`; a compatible endpoint that does not implement the field may reject the request, so leave it unset there. |
| `send_reasoning_content` | bool | `false` | Send the chain of thought a reasoning model returned (as `reasoning_content` or `reasoning`) back as `reasoning_content` on later assistant turns. Thinking models such as DeepSeek and Kimi reject a tool-call follow-up without it; an endpoint that does not know the field may reject the request. |
| `send_empty_tool_call_content` | bool | `false` | Send `content: ""` in messages that carry only tool calls instead of omitting the field. Enable it for endpoints that reject such messages or whose chat templates render the missing field as `None`. |
| `extra_headers` | table | empty | HTTP headers added to every request, as `"Header-Name" = "ENV_VAR"` pairs: each value is read from the named environment variable, never from the settings file, since these can be extra authorization headers. A header named here replaces the one Sashiko would send, `Authorization` included. An unset or empty variable, an invalid name or value, or the same header named twice in different case fails at startup. Header names, never values, join the response cache identity, so a header must not change the reply. |
| `session_affinity_header` | string | -- | HTTP header that carries a conversation ID, `sashiko-conversation-<uuid>`, on every request. Each review stage conversation gets its own random ID, and all of its turns and retries share it. Set it to the header your provider documents for routing one conversation's requests to the same replica, which keeps that replica's prompt cache warm. Unset sends no header. The ID never enters the prompt or the response cache key. An invalid header name, or one also set in `extra_headers`, fails at startup. Chat endpoint only. |
| `extra_body` | table | empty | Top-level JSON fields added to every request body. Fields Sashiko sets itself (`model`, `messages`, `tools`, `temperature`, `max_tokens`, `max_completion_tokens`, `response_format`, `reasoning_effort`, `service_tier`) are rejected at startup; set reasoning effort with `effort` instead. |
| `api` | string | `"chat"` | Which OpenAI endpoint to speak: `"chat"` for `/v1/chat/completions`, or `"responses"` for `/v1/responses`. Only OpenAI's own API serves the latter, and it is the only endpoint that accepts function tools and a reasoning effort in the same request. |
| `service_tier` | string | -- | Processing tier, one of `"auto"`, `"default"`, `"flex"`, `"priority"`, or `"scale"`, sent as `service_tier` on both endpoints and omitted when unset. `"flex"` runs at half the standard per-token price with higher latency and more 429s, which the usual retry absorbs; raise `api_timeout_secs` to at least `900` with it, since a flex response can take longer than the default timeout and a timed-out request is retried and billed again. `"priority"` pays more for lower latency. Only OpenAI's own API accepts the field, so it is an error with `provider = "openai-compatible"`. |
| `stream` | bool | `false` | Request server-sent events on either endpoint. Sashiko assembles the full reply and accepts regular JSON as a fallback. Chat requests ask for `stream_options.include_usage` to get token counts. With streaming enabled, `extra_body` cannot set `stream` or `stream_options`. `api_timeout_secs` still bounds the whole request. |

#### `[ai.ollama]`

Settings for the Ollama provider (`provider = "ollama"`).

| Key | Type | Default | Description |
|-----|------|---------|-------------|
| `base_url` | string | `"http://localhost:11434"` | Server URL; `/api/chat` is appended unless present. |
| `context_window_size` | integer | `128000` | Sent as `num_ctx`. Keep `max_input_tokens` below it, leaving room for `max_tokens`. |
| `max_tokens` | integer | `4096` | Max output tokens, sent as `num_predict`. |
| `think` | string | -- | Requested thinking level for reasoning models. Sashiko currently sends it inside `options`, where Ollama does not read it, so it has no effect. |

#### `[ai.vllm]`

Settings for the vLLM provider (`provider = "vllm"`). An API key, if the
server needs one, comes from `VLLM_API_KEY` or `LLM_API_KEY`.

| Key | Type | Default | Description |
|-----|------|---------|-------------|
| `base_url` | string | `"http://localhost:8000"` | Server URL. |
| `context_window_size` | integer | `32768` | Should match the server's `--max-model-len`. |
| `max_tokens` | integer | -- | Completion token limit. Unset lets vLLM generate up to the remaining context. |
| `enable_thinking` | bool | -- | Enable or disable thinking for reasoning models (e.g. Qwen3) via `chat_template_kwargs`. Unset keeps the model default. |
| `guided_json` | bool | `false` | Enforce JSON responses with guided decoding. Only for backends that support it. |
| `enable_tools` | bool | `false` | Forward tool definitions. Requires a server started with `--enable-auto-tool-choice` and `--tool-call-parser`, which otherwise rejects the request. |

#### `[ai.devin_cli]`

Settings for the Devin CLI provider (`provider = "devin-cli"`). An empty
`[ai] model` uses the Devin default.

| Key | Type | Default | Description |
|-----|------|---------|-------------|
| `agent_config` | string | -- | Declarative agent config (JSON or YAML) passed as `--agent-config`, e.g. one that disables all tools. |
| `config` | string | -- | Devin config file passed as `--config`, e.g. with deny-all permission rules. |

#### `[ai.bedrock]`

Settings for AWS Bedrock (`provider = "bedrock"`). Only exists in a build
with `--features bedrock`. OpenAI foundation model IDs (`openai.*`) use the
OpenAI Responses API on bedrock-mantle, see
[LLM providers](llm-providers.md#openai-models-bedrock-mantle); all other
models use the Converse API.

| Key | Type | Default | Description |
|-----|------|---------|-------------|
| `region` | string | AWS SDK default chain | AWS region, e.g. `"us-east-1"`. |
| `prompt_caching` | bool | `true` | Anthropic prompt caching on the Converse API; set `false` for non-Anthropic models there. On bedrock-mantle it sends `prompt_cache_options` with breakpoints on the system prompt and last user message. |
| `max_tokens` | integer | `8192` | Max output tokens per call. On bedrock-mantle this is `max_output_tokens`, which includes reasoning tokens, so raise it for high effort levels. |
| `thinking` | string | -- | `"adaptive"` for Anthropic models; unset disables thinking. Ignored on bedrock-mantle. |
| `effort` | string | -- | `"low"`, `"medium"`, `"high"`, `"xhigh"` (Opus 4.7 only), `"max"`. Sent as `output_config.effort`, or as `reasoning.effort` for model IDs containing `openai.`. |
| `openai_api` | string | `"mantle"` | API for OpenAI foundation model IDs (`openai.*`): `"mantle"` sends them to the OpenAI Responses API on bedrock-mantle, `"converse"` keeps them on the Converse API. Inference profile IDs (`global.openai.*`) and ARNs always use Converse. |
| `mantle_base_url` | string | `https://bedrock-mantle.<region>.api.aws/v1` | bedrock-mantle API root, ending in `/v1` or `/responses`. Needed for models served under `/openai/v1`. A region in the URL also selects the signing region. |
| `prompt_cache_ttl` | string | -- | bedrock-mantle prompt cache TTL, sent as `prompt_cache_options.ttl` (e.g. `"30m"`). Unset uses the service default. |

#### `[ai.vertex]`

Settings for Google Cloud Vertex AI (`provider = "vertex"`). Only exists in
a build with `--features vertex`. A `claude-` model uses Anthropic's API, a
`gemini-` model Google's.

| Key | Type | Default | Description |
|-----|------|---------|-------------|
| `project_id` | string | env | GCP project. Falls back to `ANTHROPIC_VERTEX_PROJECT_ID`, then `GOOGLE_CLOUD_PROJECT`; one of them is required. |
| `region` | string | `"us-east5"` | GCP region, e.g. `"global"`. Falls back to `CLOUD_ML_REGION`, then `GOOGLE_CLOUD_LOCATION`. |
| `prompt_caching` | bool | `true` | Claude only. |
| `max_tokens` | integer | model-derived | Max output tokens. Claude: `8192`. Gemini: `[ai.gemini] max_tokens`, else the Gemini default above. |
| `thinking` | string | -- | Claude: `"adaptive"`, or `"disabled"` where the model allows it. Gemini: fallback thinking level (`"LOW"`, `"MEDIUM"`, `"HIGH"`), defaulting to `[ai.gemini] thinking_level`. |
| `effort` | string | -- | Claude: `"low"`, `"medium"`, `"high"`, `"xhigh"`, `"max"`. Gemini: thinking level, taking precedence over `thinking`. |

#### `[ai.kiro_cli]`

Settings for the Kiro CLI provider (`provider = "kiro-cli"`).

| Key | Type | Default | Description |
|-----|------|---------|-------------|
| `binary` | string | `"kiro-cli"` | Path to the kiro-cli binary. |
| `agent` | string | -- | Custom agent name (optional). |
| `context_window_size` | integer | `200000` | Context window size. |

#### `[ai.goose_cli]`

Settings for the goose provider (`provider = "goose"`).

| Key | Type | Default | Description |
|-----|------|---------|-------------|
| `binary` | string | `"goose"` | Path to the goose binary. |
| `goose_provider` | string | `"openai"` | Backend goose itself talks to, passed as GOOSE_PROVIDER. |
| `env` | table | `{}` | Environment for the goose child process, e.g. `OPENAI_HOST`. goose inherits Sashiko's environment and these entries win over it, but they cannot override the variables Sashiko pins to keep goose a completion backend (`GOOSE_MODE`, `GOOSE_MODEL`, `GOOSE_PROVIDER`, `GOOSE_CONTEXT_LIMIT`, `XDG_CONFIG_HOME`, `XDG_DATA_HOME`, `XDG_STATE_HOME`). |
| `context_window_size` | integer | `128000` | Context window size. goose adds roughly 5k tokens of its own prompt, so keep `max_input_tokens` well below this. |

### `[server]`

| Key | Type | Default | Description |
|-----|------|---------|-------------|
| `host` | string | `"::"` | Listen address. `"::"` binds to all interfaces (IPv4 and IPv6). |
| `port` | integer | `8080` | Listen port for the web UI and API. |
| `read_only` | bool | `false` | When true, disables write API endpoints. Set automatically by `--no-api`. |
| `public_base_url` | string | -- | The URL the service is reachable at from outside, with no trailing slash. Required whenever `[smtp]` is configured: sign-in links and bug links are mailed, and the bind address names no host a recipient can open. The server refuses to start without it. |
| `jwt_secret` | string | -- | Signs sign-in links and session tokens. Without it, sign-in returns `501` and no identity can be established. Keep it stable: replacing it invalidates every session and every unopened link. Prefer `SASHIKO__SERVER__JWT_SECRET` over writing it to disk. |
| `metrics_token` | string | -- | Optional bearer token required on `GET /metrics` (`Authorization: Bearer <token>`). Prefer `SASHIKO__SERVER__METRICS_TOKEN` over writing it to disk. When unset, `GET /metrics` is readable without authentication (and never includes restricted per-subsystem bug counts). Accepted exclusively on `/metrics`; never grants API or bug access. |
| `log_sign_in_links` | bool | `false` | Writes sign-in links to the log. For a developer machine with no real users; a link in a log is a credential anyone reading the log can spend. |
| `analytics_id` | string | -- | Optional Google Analytics measurement ID (for example `G-...`) loaded on non-auth web UI pages. Unset by default so self-hosted deployments make no third-party analytics requests; never loaded on `/auth/verify`. |
| `testing_mode` | bool | `false` | **Never enable on a reachable server.** Grants every caller operator capabilities and full bug access without signing in. For automated tests only. |
| `caller_identity_header` | string | -- | Optional trusted reverse-proxy request header (for example `"X-Sashiko-Caller"`) carrying the caller's email for submitter attribution and blocklist checks on `/api/submit`. Does not grant ACL permissions. When set, identity is taken exclusively from that single header (never falling back to JWT, failing closed with `400` on duplicate or malformed headers); when unset, verified `AuthUser` JWT sessions are attributed automatically. |
| `allow_non_loopback_proxy_header` | bool | `false` | When `false`, setting `caller_identity_header` refuses non-loopback `server.host` bind addresses (`127.0.0.0/8`, `::1`, or `localhost`). Set `true` only when isolated behind a firewall/perimeter proxy. |

Local tooling (`sashiko-cli`, the benchmark) authenticates with a token
rather than an address. On every start the server writes a random one to
`.sashiko-local-token` beside the database, readable only by its own user,
and the tools present it automatically. Nothing is inferred from where a
request comes from, since a reverse proxy in front of a loopback bind makes
an internet request look local.

### `[server.acl]`

Capability lists, matched against the address a caller signed in with. Every
list is empty by default, which grants nothing (fail-closed). The local
operator token covers `ingest`, `cancel` and `review` for tooling that can read
the server's token file, so these lists are only about remote, identified
callers.

| Key | Type | Description |
|-----|------|-------------|
| `admins` | list | All capabilities, including root-level maintenance operations. |
| `security` | list | Reads and comments on every bug and reads raw AI transcripts. Grants no ingest, cancel or review. |
| `bug_reporters` | list | May file new bugs over HTTP. Empty means only admins can. |
| `ingest` | list | May submit patches (`/api/submit`). |
| `cancel` | list | May halt running workloads. |
| `review` | list | May trigger AI analyses of existing patches. |
| `blocklist` | list | Denies everything, overriding every grant above. |

Each list accepts either a TOML array or a comma separated string, so a
deployment can name its operators through the environment instead of baking
them into the image:

```bash
SASHIKO__SERVER__ACL__ADMINS="first@example.org,second@example.org"
```

### `[git]`

| Key | Type | Default | Description |
|-----|------|---------|-------------|
| `repository_path` | string | -- | Path to the git repository of the project under review, used for patch application and context. The daemon refuses to start unless it is a git repository; `sashiko repo sync` clones or refreshes it. |
| `repack_stale_age_hours` | integer | `24` | Maximum age in hours before orphaned `tmp_pack_*` files and stale `fetch-pack` `.keep` locks in `<objects>/pack` are removed prior to `git repack` (`0` disables cleanup, maximum `8760`). |

#### `[[git.custom_remotes]]`

Optional array of additional git remotes to track.

| Key | Type | Default | Description |
|-----|------|---------|-------------|
| `name` | string | -- | Remote name. Required. |
| `url` | string | -- | Remote URL. Required. |
| `check_all_branches` | bool | -- | Try all branches as baselines. Required -- omitting it is a parse error, not a default of `false`. |
| `only_branches` | list | -- | Additional specific branches to try (optional). Additive: when `check_all_branches` or `branch_patterns` is also configured, these are appended to candidate branches rather than replacing them. |
| `branch_patterns` | list | -- | Optional wildcard glob patterns for selective refspec fetching and candidate matching (e.g. `["linux-*.y", "net-*"]`). Each pattern must contain exactly one `*` wildcard; exact branch names without wildcards (which cause `git fetch` to abort if absent on the remote) should be placed in `only_branches`. Refspecs with `?`, spaces, or multiple `*` wildcards are rejected. |

Baselines are tried in order and the first one the series applies to wins.
A tree taken from a MAINTAINERS `T:` entry without a branch resolves to the
remote's HEAD. When that HEAD is a strict ancestor of the local mainline ref,
it is tried after every other candidate instead of in its usual place: it has
no commit that mainline lacks, and on some trees HEAD points to a commit dated
years ago.
Custom remotes are tried after any `base-commit:` trailer and the MAINTAINERS
subsystem heuristic, but **before** linux-next and mainline. A subsystem topic
branch is where a series was actually developed, whereas linux-next carries a
snapshot of that branch which lags by at least one daily build -- and shares no
SHAs with it once the maintainer rebases.

Use this to reach topic branches that the MAINTAINERS `T:` entry doesn't name.
For example, the NFSD entry lists a tree but no branch, so the only candidate it
yields is `cel/HEAD` (a symref to `cel/master`):

```toml
[[git.custom_remotes]]
name = "cel"
url = "git://git.kernel.org/pub/scm/linux/kernel/git/cel/linux.git"
check_all_branches = false
only_branches = ["nfsd-next", "nfsd-testing"]
```

To selectively fetch only matching branches from large remotes without downloading
the entire remote tree, specify `branch_patterns`:

```toml
[[git.custom_remotes]]
name = "net-next"
url = "https://git.kernel.org/pub/scm/linux/kernel/git/netdev/net-next.git"
check_all_branches = true
branch_patterns = ["linux-*.y", "net-*"]
only_branches = ["main"]
```

Match `name` and `url` to a remote already in the repository when one exists.
`ensure_remote` rewrites the URL whenever the configured one differs, so an
`https://` URL here against a `git://` remote flips it back and forth on every
pass.

### `[review]`

| Key | Type | Default | Description |
|-----|------|---------|-------------|
| `concurrency` | integer | -- | Number of concurrent reviews. Required: a file without it fails to load. |
| `auto_review` | bool | `true` | Queue completed patchsets for review automatically. When `false`, a fully ingested patchset waits in the `Awaiting Review` status until an operator starts the review with `sashiko-cli rerun <ID>` (or `POST /api/patchset/rerun`). |
| `worktree_dir` | string | -- | Directory for git worktrees used during daemon reviews. The daemon empties it on startup, so it must hold nothing else. |
| `timeout_seconds` | integer | `3600` | Maximum time per review (seconds). Idle wait time spent parked on shared rate limits (RPS/TPM pacing or 429 backoff) while no requests of this review are in flight is credited back to the deadline. |
| `max_retries` | integer | `3` | Daemon retry count shared by patch reviews, git commit/range/PR fetches, Patchwork updates and forge deliveries. Zero disables retries for all four. |
| `preparation_timeout_seconds` | positive integer | `1800` | Maximum time per daemon preparation attempt, before AI execution, excluding cleanup. Covers input loading, baseline/prerequisite resolution, checkout and patch application. Each cleanup has a separate 120-second budget and pauses the preparation deadline. See the [configuration fragment](examples/review-preparation.example.toml). |
| `preparation_max_retries` | integer | `3` | Additional preparation attempts after a timeout, using fresh worktrees after cleanup and 5-second incremental backoff capped at 30 seconds. Set to `0` to disable retries. Cleanup failures stop retries; ordinary application failures do not consume this retry budget. Independent of AI retries. |
| `max_lines_changed` | integer | `10000` | Skip patches with more changed lines than this. |
| `max_files_touched` | integer | `200` | Skip patches touching more files than this. |
| `ignore_files` | list | `[]` | File patterns to skip during review (e.g. `MAINTAINERS`). |
| `email_policy_path` | string | `projects/<project>/mailing_lists.toml` | Path to the mailing list and email delivery policy file. The default, and the legacy values `"email_policy.toml"` and `"/app/email_policy.toml"`, resolve to the file of the project selected by `--project`; any other path is used as given. |
| `max_total_tokens` | integer | `10000000` | Maximum cumulative uncached tokens (input + output, including thinking tokens) per review. Cached tokens are excluded. Set to 0 to disable. |
| `use_code_notes` | bool | `true` | Load code notes (`notes/<set>/` in the project's prompt directory, built with `sashiko notes build`) into reviews. |
| `code_notes_scope` | string | `"unit"` | `"unit"` inlines the whole note of every unit the patch touches; `"touched"` keeps only the rules that name an identifier the patch's diff touches. |
| `max_total_output_tokens` | integer | `2000000` | Maximum cumulative output tokens (including thinking tokens) per review. Set to 0 to disable. |
| `skip_unchanged_clean` | bool | `false` | Skip the model run for a patch whose diff matches, modulo rebase noise (mail headers and footers, `index` lines, and the line ranges on `@@` hunk headers), a patch already reviewed to completion with no findings. The patch gets a `Skipped` review that names the review it inherits from. Reviews that had findings are never reused, and neither is a review that ran less of the pipeline than this one would: a `cheap` or `--stages` review is reused only by a review narrowed the same way. A review whose patch mail drew a reply from anyone but Sashiko is not reused either. An inherited verdict posts a Patchwork check and sends no mail. |
| `skip_unchanged_clean_max_age_days` | integer | `90` | Only a clean review completed within this many days is reused. |
| `skip_unchanged_clean_any_model` | bool | `false` | Reuse a clean review produced by a different model or prompt set. Off by default so a model or prompt change re-reviews everything. Does not extend to a `cheap` or `--stages` review. |
| `skip_unchanged_clean_require_same_baseline` | bool | `false` | Reuse a clean review only when it ran against the same tree: the same baseline commit, with the patches ahead of it in the series unchanged as well. Off by default because a reposted series nearly always lands on a newer tip. |
| `effort` | string | `"mid"` (Gemini 4+) | Reasoning effort mode for Gemini models and the `claude-cli` and `agy-acp` providers (defaults to `"mid"` on Gemini 4+ when unset; explicitly set levels also apply to supported providers). Options: `"low"`, `"mid"` (alias `"medium"`), `"high"`, or `"dynamic"`. Can also be set via `--effort`. |
| `cheap` | bool | `false` | Combine all exploratory analysis stages into a single `"analysis"` pass (skipping `planning`) while keeping consolidation and ground-truth verification intact. Reduces prompt-prefix token usage at some cost in deep specialist recall. Can also be enabled per run via `--cheap`. |
| `design` | bool | `false` | Experimental (`sashiko review` only; ignored by the daemon). Run the four-stage series design assessment alongside bug review and append a separate Design Assessment section / `design_assessment` JSON field. Can also be enabled per run via `--design`. |
| `local_exec` | bool | `false` | Allow the model to run build/compile commands in the review worktree through a restricted `local_exec` tool. Off by default (also enabled per run with `--allow-local-exec`) and only honoured for a single-commit local `sashiko review HEAD` against the operator's own checkout (`current_tree`); it is never offered for a range or a named branch, and the daemon ignores it with a warning. This is an allowlist, not a sandbox: it runs the reviewed tree's own build recipes as the operator (with a reduced environment), so reviewing an untrusted patch means running its code; whether the tree is trusted is the operator's responsibility. In a checkout that ships its own Settings.toml the user config is not read, so enable it via --settings with an absolute path outside the checkout, or SASHIKO_CONFIG. |
| `local_exec_commands` | list | `[]` | Exact commands the `local_exec` tool may run, each executed in the review worktree. An empty or blank list disables the tool. |
| `local_exec_timeout_seconds` | integer | `600` | Seconds one `local_exec` command may run before it is killed, clamped to 1..=600; at most 4 builds run per review. |
| `default_priority` | integer | `500` | Default queue dispatch priority for patchsets without matching priority rules. |
| `batch_window_secs` | integer | `30` | Sliding window duration in seconds for author batch submission deprioritization. Set to 0 to disable sliding-window deprioritization. |
| `batch_tiers` | list | `[]` | Sliding-window batch thresholds (`[[review.batch_tiers]]`) that demote queue priority for bulk submissions. Fields: `min_size` (integer), `priority` (integer). |
| `priority_rules` | list | `[]` | Regex rules matching subject prefixes (`[[review.priority_rules]]`) to assign elevated queue priority tiers. Fields: `regex` (string), `priority` (integer). |
| `docs` | list | `[]` | Stage-scoped external documentation sources (`[[review.docs]]`). Each entry accepts `name` (required identifier; `"builtin_notes"` is reserved), `path` (required path to a directory of `.md`/`.txt`/`.rst`/`.adoc` files, a single text/Markdown file, or a JSON corpus from `sashiko docs build`), `stages` (list or comma-separated string, default `["all"]`; scope to specific stages such as `["hardware"]` or `["security"]` as needed), optional `prompt_hint`, and optional `paths` repository path filters. Supports indexed environment variables (`SASHIKO__REVIEW__DOCS__0__NAME`, `SASHIKO__REVIEW__DOCS__0__PATH`, `SASHIKO__REVIEW__DOCS__0__STAGES`, `SASHIKO__REVIEW__DOCS__0__PROMPT_HINT`, `SASHIKO__REVIEW__DOCS__0__PATHS`) and repeatable `--docs <PATH>` CLI flags on `sashiko review`, `sashiko benchmark`, and `sashiko scan`. On local `review`, `scan`, `benchmark`, and `sashiko-cli local` / non-daemon `worker` runs, `[[review.docs]]` entries from a repo-local `Settings.toml` inside the checkout (or a relative fallback config) are ignored as untrusted; configure them in `~/.config/sashiko.toml`, an absolute out-of-tree `--settings`/`SASHIKO_CONFIG` file, `SASHIKO__REVIEW__DOCS__*`, or `--docs`. |

#### External Documentation Example (`[[review.docs]]`)

```toml
[[review.docs]]
name = "hw_specs"
path = "/srv/specs/hardware_datasheets"   # directory of .md/.txt/.rst files or JSON corpus
stages = ["hardware"]
prompt_hint = "Hardware datasheets and errata for driver register and behavior checks."
paths = ["drivers/"]

[[review.docs]]
name = "threat_model"
path = "/srv/security/threat-model.md"
stages = ["security"]
prompt_hint = "Custom threat model and trust boundaries."
```

For large multi-hundred-page PDF datasheets, pre-index them once into a compact JSON corpus with optional C-driver register bridges:

```bash
sashiko docs build \
  --pdf "Device Reference:drivers/crypto/:/path/to/datasheet.pdf" \
  --repo /path/to/linux \
  --output specs_corpus.json
```

> **Confidentiality warning for public daemons:** Review transcripts (`reviews.logs`,
> served without authentication by `/api/review` and `/api/review_log` for non-embargoed
> reviews) store seeded `<external_docs>` excerpts and verbatim `spec_*` tool outputs, and
> review reports may quote retrieved text. Public or unauthenticated daemon deployments
> must **only** configure public, redistributable documents in `[[review.docs]]`. Restrict
> NDA datasheets and internal threat models to private/authenticated deployments or local
> CLI runs (`sashiko review --docs`, `sashiko scan --docs`).

See [designs/DESIGN_EXTERNAL_DOCS.md](../designs/DESIGN_EXTERNAL_DOCS.md) for the full retrieval and trust-boundary design.

#### Optional TLA+ (TLC) Protocol-Model Stage (`[review.tla]`)

Off by default in `Settings.toml`. Enables the strictly opt-in `tla` expert stage for Linux patch reviews, backed by a sandboxed, stage-scoped `run_tlc` tool. The container image built by `Dockerfile` bundles `openjdk-17-jre-headless` and stock `tla2tools.jar` `v1.8.0` at `/opt/sashiko/tla2tools.jar`, but the stage remains disabled unless explicitly enabled (for example via `SASHIKO__REVIEW__TLA__ENABLED=true` and `SASHIKO__REVIEW__TLA__JAR_PATH=/opt/sashiko/tla2tools.jar` on `sashiko.dev`).

| Key | Type | Default | Description |
|-----|------|---------|-------------|
| `enabled` | bool | `false` | Enable the opt-in `tla` stage for Linux reviews. When `false`, coordinator prompts and tool declarations are unchanged. |
| `jar_path` | string | -- | Absolute path to a stock `tla2tools.jar` (must not contain a Java classpath separator such as `:`, or `;` on Windows). Required when `enabled = true`; Sashiko never auto-discovers it from the working directory. |
| `java_binary` | string | `"java"` | Absolute path or bare executable name for the Java runtime (must be non-empty, contain no NUL or whitespace, and if relative contain no `/` or `\` path separators). |
| `max_concurrency` | integer | `2` | Maximum concurrent TLC/PlusCal JVMs per process (`1..=16`). In `sashiko review`, patches in a series run concurrently and share one semaphore. In daemon mode each active review runs in its own `sashiko worker` subprocess with its own semaphore (and a single turn may issue parallel `run_tlc` calls), so daemon-wide peak JVMs can reach up to `review.concurrency * max_concurrency`. |
| `max_heap_mb` | integer | `512` | Per-JVM maximum heap in MiB (`-Xmx`, `64..=4096`). |
| `workers` | integer | `2` | TLC worker threads and JVM `ActiveProcessorCount` (`1..=8`). |
| `max_depth` | integer | `50` | Default and upper-bound BFS depth (`-depth`, `1..=100`). |
| `timeout_secs` | integer | `30` | Wall-clock timeout per TLC run in seconds (`1..=120`; PlusCal translation is capped at `min(15, timeout_secs)`). |
| `max_calls_per_stage` | integer | `6` | Maximum accepted `run_tlc` invocations per `tla` stage (`1..=20`). |
| `max_exec_lines` | integer | `800` | Maximum changed executable lines in `.c`/`.h`/`.rs` files (excluding docs, tests, bindings, scripts, configs, blanks, and comments) for the coordinator to consider `tla` (`1..=10000`). |

Install a JRE and download the **stock** `tla2tools.jar` release from the upstream TLA+ releases page (for example into `~/.local/share/tla/tla2tools.jar` or `/opt/sashiko/tla2tools.jar`). Do **not** install `apt install tla` (that is the unrelated GNU Arch VCS) and do **not** put `CommunityModules` on the classpath (it adds external I/O and command-execution modules).

```toml
[review.tla]
enabled = true
jar_path = "/opt/sashiko/tla2tools.jar"
java_binary = "java"
max_concurrency = 2
max_heap_mb = 512
workers = 2
max_depth = 50
timeout_secs = 30
max_calls_per_stage = 6
max_exec_lines = 800
```

> **Untrusted checkouts:** Like `[[review.docs]]`, `[review.tla]` entries loaded from a settings file inside the reviewed checkout, target repository, or reused worktree are ignored. Configure `[review.tla]` in an out-of-tree `--settings` or `SASHIKO_CONFIG` file, `~/.config/sashiko.toml`, or `SASHIKO__REVIEW__TLA__*` environment variables (for example `SASHIKO__REVIEW__TLA__ENABLED=true` and `SASHIKO__REVIEW__TLA__JAR_PATH=/opt/sashiko/tla2tools.jar`). Partial environment overrides fail closed to disabled.

> **Explicit `--stages tla` and reuse:** Requesting `--stages tla` when `[review.tla]` is disabled or missing an existing `jar_path`, or combining `tla` with `--cheap` or `analysis`, returns an error rather than running zero stages. When `skip_unchanged_clean` is enabled, Sashiko tracks TLA coverage separately (`reviews.tla`), so pre-TLA clean reviews are not reused for TLA-enabled or `--stages tla` runs.

See [designs/DESIGN_TLA_STAGE.md](../designs/DESIGN_TLA_STAGE.md) for gating rules, sandbox limits, and pilot evaluation notes.

### `[linux_bug]`

Controls pre-existing bug tracking and background analysis for the configured project (`linux`, `gcc`, `sashiko`, `qemu`, `zephyr`, `e2fsprogs`, `llvm`, `binutils-gdb`, `cpython`, or `openjdk`).
The section is also accepted as `[bugs]` (preferred for non-Linux configurations), and `fix_check_enabled` as
`verify_fixes`.
By default (`enabled = false`), pre-existing issues discovered during patch
reviews are ignored and the background bug worker is not started.

| Key | Type | Default | Description |
|-----|------|---------|-------------|
| `enabled` | bool | `false` | Enable pre-existing bug tracking, the `/api/bug/analyze` endpoint, and the background `BugWorker`. |
| `concurrency` | integer | `4` | Maximum number of concurrent bug analyses run by the background `BugWorker`. |
| `fix_check_enabled` | bool | `false` | Enable periodic verification of whether open bugs have been fixed in the project's upstream mainline branch (`master` for Linux, GCC, and QEMU; `main` for Sashiko and Zephyr). |
| `lease_ttl_seconds` | integer | `300` | How long a worker's claim on a bug stays valid without renewal. If the worker dies, the bug becomes claimable again once this elapses. |
| `max_attempts` | integer | `3` | How many analysis attempts a bug gets before it is abandoned. Abandoned bugs are never retried automatically. |
| `fix_check_interval_seconds` | integer | `21600` | Interval in seconds between periodic upstream fix checks against the mainline tree. Set to `0` to disable periodic checks. |
| `fix_check_batch_size` | integer | `50` | Maximum number of open bugs evaluated per upstream fix check cycle. |
| `security_eval_enabled` | bool | `true` | Automatically evaluate canonical verified bugs for security importance (CVSS v4.0 + project threat model) upon discovery and during periodic background backfill sweeps when `BugWorker` is active. |
| `security_eval_interval_seconds` | integer | `60` | Interval in seconds between periodic background security evaluation sweeps over unevaluated or manually queued canonical bugs. Set to `0` to disable periodic sweeps. |
| `security_eval_batch_size` | integer | `25` | Maximum number of canonical bugs evaluated per periodic security evaluation sweep. |

### `[subsystems]`

Controls how patches and emails are categorized into subsystems for targeted reviews and specific email policies. By default, this section is empty, meaning the system relies on fallback heuristics (like identifying `@vger.kernel.org` addresses) to determine subsystems.

This feature is **globally active** and applies to both mailing list (NNTP) and Forge (Webhook) ingestion.

| Key | Type | Default | Description |
|-----|------|---------|-------------|
| `mapping` | list of objects | `[]` | A list of rules mapping a regular expression pattern to a subsystem name. |

Each mapping object in the list requires two fields:
* `pattern` (string): A regular expression used for matching.
* `name` (string): The resulting subsystem name if the pattern matches.

**How it works:**
- **For Git Forges (Webhooks):** The system applies the `pattern` against the **file paths** modified by a pull request (e.g., matching `^drivers/net/.*`).
- **For Mailing Lists (NNTP):** The system applies the `pattern` against the **To and Cc email addresses** of the incoming patch email.

When a patch is tagged with a subsystem, it can trigger subsystem-specific AI review rules (context loading) and specific email/embargo policies defined in `projects/<project>/mailing_lists.toml`.

```toml
[subsystems]
mapping = [
    { pattern = ".*drivers/.*", name = "Drivers" },
    { pattern = ".*net/.*", name = "Networking" },
    { pattern = ".*fs/.*", name = "Filesystems" },
    { pattern = ".*mm/.*", name = "Memory Management" },
]
```

## `projects/<project>/mailing_lists.toml`

Controls which mailing lists Sashiko tracks via NNTP, embargo delays, how Sashiko routes or suppresses review emails, and Patchwork check delivery. See [projects/linux/mailing_lists.toml](../projects/linux/mailing_lists.toml), [docs/examples/mailing_lists.example.toml](examples/mailing_lists.example.toml), and the [Guide for Kernel Maintainers](../projects/linux/MAINTAINERS_GUIDE.md).

| Key | Type | Default | Description |
|-----|------|---------|-------------|
| `defaults.track` | bool | `true` | Whether listed mailing lists are tracked via NNTP by default. |
| `defaults.embargo_hours` | integer | `0` | Hours to wait before publishing a review with findings. Clean reviews are released immediately after the complete patchset review succeeds. |
| `defaults.respin_pacing_hours` | integer | `24` | Minimum hours between a mailing-list revision and its previous version when no maintainer (`M:`/`R:`, catch-all maintainer, `bugs_access.toml` `read_write` grant, or `server.acl.admins`) replied or released the prior embargo early. Set `0` to disable. Applies only to NNTP mailing-list submissions from non-maintainers (forge PRs, git imports, and API submissions are exempt). Combines with `embargo_hours` via `MAX`; clean reviews still release immediately. See [designs/DESIGN_RESPIN_PACING.md](../designs/DESIGN_RESPIN_PACING.md). |
| `defaults.reply_to` | list | `[]` | Recipient targets when findings are present: `"author"`, `"list"`, `"recipients"`. |
| `defaults.positive_review` | string | `"none"` | Who receives a review email when patches review clean: `"none"`, `"author"`, or `"all"`. Single-patch submissions receive a reply on the patch; multi-patch series receive a single consolidated summary email replying to the cover letter (or patch 1) whenever at least one patch is clean, while patches with findings still receive individual inline replies. |
| `defaults.failed_review` | string | `"none"` | Opt-in notification when a patchset fails to apply or fails review after exhausting all retries: `"none"` (default), `"author"`, or `"all"`. |
| `defaults.mute_all` | bool | `false` | Suppress all email sending for this scope. |
| `defaults.cc` | list | `[]` | Static CC addresses always included on review emails. |
| `defaults.ignored_emails` | list | `[]` | Author addresses whose patches are skipped at ingestion, so they are never reviewed or mailed. Matched as case-insensitive substrings of the author address. |
| `defaults.patchwork` | table | disabled | Patchwork settings (same keys as `patchwork.*` below) for patches that match no list section. |
| `defaults.report_preexisting_bugs` | bool or string | `true` (`"high"`) | Whether reviews of the first non-RFC posting of a series (an RFC never reports, and neither does a later round) mention a pre-existing bug that sits in the code the patch touches or repeats the defect it fixes. Accepts `true`, `false` (or `"none"`), or a severity floor (`"low"`, `"medium"`, `"high"`, `"critical"`, case-insensitive; `true` uses `"high"`). Only Linux reviews do this. At most one such bug is mentioned for small patches and two for larger ones, only after a check that it is not security-sensitive and is still present with the patch applied, and each bug is mentioned at most once across all reviews. Also accepted as `[defaults.related_preexisting]` (`enabled`, `min_severity`). See [designs/DESIGN_RELATED_PREEXISTING_BUGS.md](../designs/DESIGN_RELATED_PREEXISTING_BUGS.md). |

Each mailing list is configured as a `["<list-email>"]` table (e.g. `["bpf@vger.kernel.org"]`). Omitted fields inherit from `[defaults]`. Each mailing list section accepts:

| Key | Type | Default | Description |
|-----|------|---------|-------------|
| `track` | bool | `defaults.track` | Whether Sashiko ingests patches from this mailing list via NNTP. |
| `nntp_group` | string | derived from email | Explicit Lore NNTP group override when the group name cannot be derived by reversing the email domain and appending the list's local part. The groups of `devicetree@vger.kernel.org`, `b.a.t.m.a.n@lists.open-mesh.org` and `intel-wired-lan@lists.osuosl.org` are built in. |
| `embargo_hours` | integer | `defaults.embargo_hours` | Hours to wait before publishing a review with findings. For a series sent to several lists, the lowest value set explicitly on a matched list wins, preferring lists whose `subject_prefixes` match the subject; `defaults.embargo_hours` applies only when no matched list sets one. Setting `0` on a list is therefore not redundant. |
| `respin_pacing_hours` | integer | `defaults.respin_pacing_hours` | Minimum hours between a rapid mailing-list revision and its previous version (`0` disables pacing). Uses the same cross-posting precedence as `embargo_hours`: the lowest value set explicitly on a matched list wins, preferring lists whose `subject_prefixes` match the subject, and `defaults.respin_pacing_hours` applies only when no matched list sets one. |
| `subject_prefixes` | list | `[]` | Subject prefix tags (e.g. `["net", "net-next"]`) used to disambiguate `embargo_hours` and `respin_pacing_hours` on cross-posted series. Only considered on a list that sets the respective delay field itself. |
| `reply_to` | list | `defaults.reply_to` | Recipient targets for this list (`"author"`, `"list"`, `"recipients"`). |
| `positive_review` | string | `defaults.positive_review` | Positive review delivery mode (`"none"`, `"author"`, `"all"`). |
| `failed_review` | string | `defaults.failed_review` | Opt-in failure notification mode (`"none"`, `"author"`, `"all"`) for patchsets that fail to apply or fail review after retries. Cross-posted lists that do not opt in never receive failure emails. |
| `mute_all` | bool | `defaults.mute_all` | Suppress all email sending for patches matching this list. |
| `cc` | list | `[]` | Additional static CC addresses for this list (merged with `defaults.cc`). |
| `ignored_emails` | list | `[]` | Additional ignored author addresses, with the same meaning as `defaults.ignored_emails`. They apply to patches on every list, not only this one. |
| `patchwork.enabled` | bool | `false` | Enable Patchwork integration for this mailing list. |
| `patchwork.api_url` | string | -- | Patchwork REST API URL (e.g. `https://patchwork.kernel.org/api/1.3`). Trailing slashes are stripped automatically. Invalid schemes are rejected with a warning. |
| `patchwork.token` | string | -- | Patchwork API token. Can also be set via `SASHIKO_PATCHWORK_TOKEN` env var (fills in where token is omitted in TOML). |
| `patchwork.email` | string | -- | Email address for email-based Patchwork notifications. |
| `patchwork.min_severity` | string | -- | Minimum finding severity to include in patchwork checks. Findings below this threshold are excluded. Accepts: `Low`, `Medium`, `High`, `Critical` (case-insensitive). Default: all findings included. |
| `patchwork.fail_severity` | string | `High` | Minimum severity of NEW findings that triggers the `fail` check state instead of `warning`. New findings at or above this threshold produce `fail`; below it produce `warning`. Pre-existing findings never affect the check state. |
| `report_preexisting_bugs` | bool or string | `defaults.report_preexisting_bugs` | Turns related pre-existing bug mentions off (`false` or `"none"`), on (`true`), or sets the minimum severity floor (`"low"`, `"medium"`, `"high"`, `"critical"`) for patches sent to this list. For a patch sent to several lists, any matched list that sets `false` (or `"none"`) turns them off; otherwise the strictest matched floor wins. Also accepted as `related_preexisting.enabled` and `related_preexisting.min_severity`. |
| `ingest_filter.allowed_subject_prefixes` | list | `[]` | Subject prefix tags (e.g. `["e2fsprogs"]`, case-insensitive) that explicitly mark an NNTP patch or cover letter on a shared mailing list as belonging to this project unless `ignored_paths` matches. |
| `ingest_filter.ignored_subject_prefixes` | list | `[]` | Subject prefix tags (e.g. `["fstests", "xfstests"]`, case-insensitive) whose NNTP patches and cover letters are skipped at ingestion on this list. |
| `ingest_filter.allowed_paths` | list | `[]` | Repository path patterns (directory prefixes ending in `/`, narrow prefix globs ending in `*`, or exact file paths) used on shared NNTP lists. When non-empty and no `allowed_subject_prefixes` tag matched, only patches or cover-letter diffstats touching at least one matching path (and no `ignored_paths`) create patchsets. |
| `ingest_filter.ignored_paths` | list | `[]` | Repository path patterns whose NNTP patches or cover-letter diffstats are skipped at ingestion on this list. |
| `baselines` | list of tables | `[]` | Ordered list of per-subsystem baseline tree rules (`[["<list>".baselines]]`) tried ahead of the `MAINTAINERS` heuristic, `[[git.custom_remotes]]`, `linux-next`, and mainline (after explicit `base-commit:` and version/stable tags). Each entry accepts `url` (required git URL), `branches` (optional ordered literal branch list), `branch_patterns` (optional list of single-`*` git refspec patterns such as `["nvme-*"]` expanded against the remote's tracking refs in descending committer-date then version order), `max_branches` (optional cap from `1` to `16` on branches expanded by `branch_patterns`, default `3`; only valid with `branch_patterns`), `subject_prefixes` (optional case-insensitive bracketed tags such as `["bpf-next"]`), and `paths` (optional repository path patterns; rules with non-empty `paths` apply only when at least one touched file matches). When both `branches` and `branch_patterns` are omitted, the remote's `HEAD` is used. Matched rules run by specificity (prefix+path > prefix > path > unconditional > sibling fallback), preserving declaration order on ties. |

### Author-only delivery

A mailing list can be **tracked** (its patches are ingested and reviewed) while **not pinging** that list with the review email — sending only to the patch author instead:

```toml
["intel-xe@lists.freedesktop.org"]
reply_to = ["author"]
```

### Patchwork integration

Sashiko can report review results as
[checks](https://patchwork.readthedocs.io/en/latest/usage/overview/#checks)
on a Patchwork instance. Two delivery modes are available and can be
enabled simultaneously for the same mailing list.

**API mode** posts checks directly to the Patchwork REST API with
retry-queuing (3 attempts, exponential backoff). Requires a maintainer
API token. Note: Patchwork tokens grant full project-maintainer
permissions (state changes, delegation, etc.), not just check access.

```toml
["netdev@vger.kernel.org".patchwork]
enabled = true
api_url = "https://patchwork.kernel.org/api/1.3"
token = "your-api-token"   # or set SASHIKO_PATCHWORK_TOKEN env var
```

Patchwork keeps one copy of a cross-posted patch per project. The check
goes to the copy whose project `list_email` is a mailing list configured
for that `api_url`. If no copy matches, it goes to the first one returned.

**Email mode** sends a structured notification email to a bot address.
A local script (such as
[pw_tools](https://github.com/mchehab/pw_tools)) parses the email and
posts the check. This avoids giving Sashiko a write token.

```toml
["linux-media@vger.kernel.org".patchwork]
enabled = true
email = "pw-bot@lists.example.org"
```

#### Severity filtering and check state mapping

By default, all findings are included in the patchwork check count.
Set `min_severity` to exclude findings below a threshold. When all
findings fall below the threshold, the check is posted as `success`.

The check state depends only on **new** findings (not pre-existing):

- `fail` -- new findings at or above `fail_severity` (default: `High`)
- `warning` -- new findings below `fail_severity`
- `success` -- no new findings (pre-existing findings are still
  shown in the description but do not affect the state)

The check description shows a per-severity breakdown with
pre-existing counts in parentheses, dropping zero-count severities.
For example: `Critical: 1 · High: 2 (1 pre-existing)`.

```toml
["netdev@vger.kernel.org".patchwork]
enabled = true
api_url = "https://patchwork.kernel.org/api/1.3"
min_severity = "Medium"    # exclude Low findings entirely
fail_severity = "High"     # High+ new findings = fail (default)
```

Edge case behaviors:

- Missing or null `preexisting` flag on a finding is treated as new
- When `min_severity` filters out all findings, the check is `success`
  with "Sashiko AI review found no regressions"
- When only pre-existing findings remain after filtering, the check
  is `success` but the description shows the pre-existing breakdown

#### Email notification format

When email mode is enabled, Sashiko sends a plain-text email with:

- **To**: the configured `patchwork.email` address
- **Subject**: `[sashiko-check] {status} - {patch_subject}`
- **Body** (one key-value pair per line):

```
msgid: <message-id>
status: success|warning
description: Sashiko AI review found N potential issue(s)
target_url: https://sashiko.dev/#/patchset/...
context: sashiko
```

Downstream tools can parse this format with simple line splitting.

## `projects/<project>/bugs_access.toml`

Extends or overrides `MAINTAINERS` strictly for Sashiko access control (bugs,
embargoed review results, review transcripts, and sign-in eligibility) across
all projects. Mail routing, `T:` baseline trees, contributor authority, and the
subsystem names displayed for a bug or patchset still follow `MAINTAINERS` (or
directory prefixes on projects without `MAINTAINERS`). A missing file means no
grants; on Linux, a legacy `projects/linux/upstream_maintainers.toml` is still
loaded with a deprecation warning when `projects/linux/bugs_access.toml` is
absent.

```toml
# 1. Upstream pull-request receivers: widen paths for an existing MAINTAINERS
#    section's M:/R: maintainers.
[[grant]]
section = "ARM AND ARM64 SoC SUB-ARCHITECTURES (COMMON PARTS)"
paths = ["arch/*/boot/dts/", "drivers/soc/", "drivers/firmware/"]

# 2. Subsystem developer group: grant separate read-only (`read`) and
#    read-write (`read_write` / `"read-write"`) access on an existing section.
[[grant]]
section = "BTRFS FILE SYSTEM"
read = ["dev1@example.org", "Developer Two <dev2@example.org>"]
read_write = ["co-maintainer@example.org"]

# 3. Custom or standalone path grant (works on Linux and non-Linux projects):
[[grant]]
section = "BTRFS ZONED" # optional when `paths` + (`read` or `read_write`) are set
paths = ["fs/btrfs/zoned.*"]
exclude_paths = ["fs/btrfs/tests/"]
read = ["zoned-reader@example.org"]
read_write = ["zoned-lead@example.org"]

# 4. Override an existing MAINTAINERS section's emails or paths:
[[grant]]
section = "LEGACY SUBSYSTEM"
replace_emails = true
read_write = ["active-maintainer@example.org"]
exclude_paths = ["drivers/legacy/unmaintained/"]
```

| Key | Type | Default | Description |
|-----|------|---------|-------------|
| `section` | string | optional | Existing `MAINTAINERS` section title (matched case- and whitespace-insensitively) or a custom section title. Optional when `paths` and at least one of `read` / `read_write` are non-empty. |
| `paths` | list | `[]` | `MAINTAINERS` `F:`-style file patterns to include. A trailing slash covers the whole subtree. Whole-tree patterns (`*`, `*/`, `**`) are rejected. |
| `exclude_paths` | list | `[]` | `MAINTAINERS` `X:`-style file patterns to exclude (takes precedence over `paths` and inherited `F:`/`N:` patterns). |
| `replace_paths` | bool | `false` | Discard inherited `MAINTAINERS` `F:`/`X:`/`N:` patterns for `section` and match only `paths` minus `exclude_paths`. Requires non-empty `paths`. |
| `read` | list | `[]` | Bare addresses (`user@domain`) or `Name <user@domain>` entries granted read-only access: may sign in, list and read bugs in the **Bugs** tab (including reproducers), and view embargoed reviews and transcripts, without commenting or changing state. |
| `read_write` | list | `[]` | Addresses granted full maintainer read-write access (also accepted as `"read-write"`): may comment, attach fixes/reproducers, close, dismiss, assign, deduplicate, re-evaluate security, and release embargoes. |
| `exclude_emails` | list | `[]` | Addresses removed from `section` before `read` and `read_write` apply. |
| `replace_emails` | bool | `false` | Discard inherited `MAINTAINERS` `M:`/`R:` addresses for `section` before applying `read` and `read_write`. |
| `access` | string | `"read_write"` | Optional `"read"` or `"read_write"` (`"read-write"`) for path-only grants on an existing `MAINTAINERS` section when `read` and `read_write` are omitted. |

The file is read at startup. Malformed entries, catch-all sections (`THE REST`),
missing `MAINTAINERS` sections without both `paths` and `read`/`read_write`, and
entries combining `paths` and `read`/`read_write` on an existing `MAINTAINERS`
section without `replace_paths` or `replace_emails` are dropped with an error.
Email-only edits (`read`, `read_write`, `exclude_emails`, `replace_emails`)
take effect immediately in memory with no database walk; when path rules change,
startup reconciles stored access rows across existing bugs and patchsets.

## Environment variables

| Variable | Description |
|----------|-------------|
| `LLM_API_KEY` | API key for the configured LLM provider (universal fallback). |
| `GEMINI_API_KEY` | API key for Gemini (takes precedence over `LLM_API_KEY`). |
| `ANTHROPIC_API_KEY` | API key for Claude (takes precedence over `ANTHROPIC_AUTH_TOKEN` and `LLM_API_KEY`). |
| `ANTHROPIC_CUSTOM_HEADERS` | Extra HTTP headers for the Claude API, one `Name: value` per line. |
| `OPENAI_API_KEY` | API key for OpenAI-compatible providers (takes precedence over `LLM_API_KEY`). |
| `VLLM_API_KEY` | API key for a vLLM server started with `--api-key` (takes precedence over `LLM_API_KEY`). |
| `AWS_BEARER_TOKEN_BEDROCK` | Long-term Amazon Bedrock API key for OpenAI models on bedrock-mantle. Unset derives short-term keys from the AWS credential chain. |
| `ANTHROPIC_BASE_URL` | Override the Claude API base URL (for proxies). |
| `GOOGLE_GEMINI_BASE_URL`, `GEMINI_BASE_URL` | Gemini API base URL; outranks `[ai.gemini] base_url`. |
| `GEMINI_PROXY_COMMAND`, `GEMINI_AUTH_TOKEN_COMMAND`, `GEMINI_AUTH_TOKEN` | Outrank `[ai.gemini] proxy_command` / `auth_token_command`; `GEMINI_AUTH_TOKEN` is a literal Bearer token. |
| `ANTHROPIC_VERTEX_PROJECT_ID`, `GOOGLE_CLOUD_PROJECT` | GCP project ID for the Vertex AI provider, in that order. |
| `CLOUD_ML_REGION`, `GOOGLE_CLOUD_LOCATION` | GCP region for the Vertex AI provider, in that order. |
| `SASHIKO_CONFIG` | Settings file to read when `--settings` is not given. |
| `SASHIKO_PROJECT` | Project to review (`linux`, `sashiko`, `gcc`, `qemu`, `zephyr`, `e2fsprogs`, `llvm`, `binutils-gdb`, `cpython` or `openjdk`), like `--project`. |
| `SASHIKO_SERVER` | Override daemon URL for CLI commands. |
| `SASHIKO__*` | Override any Settings.toml value (e.g. `SASHIKO__AI__PROVIDER`). |
| `SASHIKO__FORGE__WEBHOOK_SECRET` | Override webhook secret from Settings.toml. Avoids storing the secret on disk. |
| `SASHIKO__SERVER__JWT_SECRET` | Sign-in signing secret, kept out of the file for the same reason. |
| `SASHIKO_PATCHWORK_TOKEN` | Patchwork API token. Fills in `patchwork.token` for enabled subsystems that have `api_url` set but no explicit token in TOML. |
| `NO_COLOR` | Disable ANSI color output. |
| `SASHIKO_LOG_PLAIN` | Use plain log format (no level/target/timestamp). |
