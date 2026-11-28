# DESIGN: Antigravity CLI (`agy`) Provider Support

## Context

Sashiko supports API-backed and CLI-backed providers through the `AiProvider`
trait in `src/ai/mod.rs`. Existing CLI-backed providers (`claude-cli`,
`codex-cli`, `copilot-cli`, `devin-cli`, `kiro-cli`, and `goose`) share two
core pieces in `src/ai/cli_common.rs`:

- `build_prompt()` flattens an `AiRequest` (`system`, conversation history,
  prior `tool_calls`, `tool_result` frames, and `available_tools` schemas) into
  one XML-framed text prompt and instructs the model to reply with a single
  JSON envelope (`{"tool_calls": [...]}` or `{"content": "..."}`).
- `parse_inner_response()` parses the model reply back into an `AiResponse`
  without exposing any CLI-native filesystem, shell, or network tools.

Google Antigravity provides the `agy` CLI (`https://antigravity.google/docs`),
which authenticates against the user's Google or Gemini Enterprise account (or
Application Default Credentials) without requiring a standalone API key. `agy`
exposes a headless streaming JSON mode over stdin/stdout:

```bash
agy --input-format stream-json \
    --output-format stream-json \
    --disable-slash-commands \
    --sandbox \
    --log-file <tempdir>/cli.log \
    --agent sashiko-provider \
    --model <model> \
    [--effort <effort>]
```

In `stream-json` mode, `agy` reads one NDJSON user message line from `stdin`
(`{"event": "user", "message": {"content": "<prompt>"}}`) and emits NDJSON
events (`init`, `step_update`, `result`) on `stdout`, avoiding Linux's
`MAX_ARG_STRLEN` (`E2BIG`) limit on large kernel review prompts while reporting
exact prompt, completion, thinking, and cache-read token counts in the final
`result` event.

## Design Decisions

| Decision | Choice |
|---|---|
| Provider name | `"agy-cli"` |
| Client architecture | `AgyCliProvider` in `src/ai/agy_cli.rs`, reusing `cli_common::{build_prompt, parse_inner_response, spawn_cli, write_prompt_and_wait}` |
| Transport | Full Sashiko prompt written into `.agents/agents/sashiko-provider.md` (bypassing `agy`'s 200 KB `stream-json` user-message truncation cap) + short trigger sent over `agy --input-format stream-json --output-format stream-json` `stdin`/`stdout` |
| Native tool isolation | Per-request `TempDir` containing `.agents/agents/sashiko-provider.md` (`tools: []`), `.agents/hooks.json` (`PreToolUse` deny-all `*` backstop), `--disable-slash-commands`, and `--sandbox` |
| `--json-schema` flag | Omitted intentionally: in `agy` 1.5.x, `--json-schema` requires the built-in `finish` tool, which conflicts with `tools: []` and causes multi-turn retries and double-wrapped strings; `cli_common` framing completes in a single turn |
| Reasoning effort | Supports both `[ai.agy_cli] effort` and per-stage `AiRequest::reasoning_effort` (`low`, `medium`, `high`) when `model` does not already carry an effort suffix (`-low`, `-medium`, `-high`, `-xhigh`, `-max`) |
| State & disk hygiene | Redirects `--log-file` into the per-call `TempDir` and runs best-effort `agy conversations clean --yes <conversation_id>` (plus `~/.gemini/antigravity-cli/brain/<uuid>` removal when `cleanup_conversations = true`) so headless reviews do not accumulate ~425 KB SQLite files per turn |
| Error classification | `AgyCliError` wired into `typed_ai_error()` / `classify_ai_error()`: HTTP 429 / quota / rate-limit errors map to `AiErrorClass::RateLimit`, 5xx / overload / idle timeouts map to `AiErrorClass::Transient`, and auth / invalid-model errors map to `AiErrorClass::Fatal` |
| Worker IPC mapping | Uses the default `"stdio-gemini"` worker IPC transport in `src/reviewer.rs` so daemon and benchmark workers route completions through the parent process (preserving user keyring and `~/.gemini` access across `cmd.env_clear()`) while keeping per-stage `AiRequest::reasoning_effort` enabled on base Gemini models |

## Empirical Validation Against `agy` 1.5.19

1. **Effort vs. Model Slug Compatibility:** `agy models` lists effort-suffixed
   aliases (`gemini-4-carbon-high`, `gemini-3.8-flash-low`, etc.), which reject
   a conflicting `--effort` flag, whereas base family names (`gemini-4-carbon`,
   `gemini-4-argon`, `gemini-3.8-flash`) accept `--effort <level>` cleanly.
   `AgyCliProvider` detects effort-suffixed model slugs and omits `--effort`
   automatically when no explicit `[ai.agy_cli] effort` override is set, while
   enabling Sashiko's dynamic per-stage `ReasoningEffort` on base family names.
2. **Token Accounting:** In `agy`'s `result.usage` object (`input_tokens`,
   `output_tokens`, `thinking_tokens`, `cache_read_tokens`, `total_tokens`),
   `output_tokens` already includes `thinking_tokens` (`input_tokens +
   output_tokens == total_tokens`). `parse_usage()` preserves exact prompt,
   completion, total, and `cached_tokens` without double-counting thinking
   tokens.

## Files

- `src/ai/agy_cli.rs`: `AgyCliProvider`, `AgyCliError` (`ClassifyAiError`),
  isolated `.agents/` workspace builder, NDJSON framing/parsing, best-effort
  conversation cleanup, and offline fake-binary unit/process tests.
- `src/settings.rs`: `AgyCliSettings` (`binary`, `effort`,
  `context_window_size`, `cleanup_conversations`) under `[ai.agy_cli]`.
- `src/ai/mod.rs`: Register `agy_cli`, error classification downcast,
  per-stage effort gating, and `"agy-cli"` provider constructor.
- `docs/examples/Settings.agy-cli.toml`, `docs/llm-providers.md`,
  `docs/configuration.md`, `README.md`: User documentation and example config.
