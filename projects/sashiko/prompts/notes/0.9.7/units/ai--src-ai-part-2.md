# ai — src/ai (part 2)

This unit contains the sparse-vector similarity search engine for pre-existing bug deduplication (`vector_search.rs`), the Google Cloud Vertex AI multi-model routing provider (`vertex.rs`), and the vLLM OpenAI-compatible local inference provider (`vllm.rs`). `VertexClient` authenticates with Google Cloud IAM access tokens and routes requests to Anthropic `rawPredict` or Google `generateContent` endpoints by model prefix. `VllmClient` translates `AiRequest` to vLLM with client-side context budget truncation, `<think>` block extraction, and opt-in guided JSON and tool calling.

## Architecture & Data Flow

- `BugVector::cosine_similarity` computes the dot product of shared feature keys without dividing by vector magnitudes, relying on every `BugVector` from `extract_bug_vector` or `BugVector::from_json` having unit L2 norm. Broken by: constructing/mutating `BugVector::features` or storing raw weights in `bug.vector_json` without L2 normalization. [F179]
- For `ModelFamily::Gemini`, `VertexClient::new` folds `effort` and `thinking` into `self.thinking` via `normalize_gemini_thinking` (`effort` takes precedence, uppercased) and sets `self.effort` to `None`, because `generate_gemini` only passes `self.thinking` to `gemini::translate_ai_request_with_options`. Broken by: storing Gemini effort only in `VertexClient::effort` or bypassing `normalize_gemini_thinking`. [F181]
- `VllmClient::generate_content` reserves `max_tokens.unwrap_or(context_window_size / 4)` and passes 90% of the remaining window to `fit_messages_to_budget`, which estimates tokens via `TokenBudget::approximate_tokens` (byte-length arithmetic, avoiding synchronous BPE/HuggingFace tokenizers on the async executor and matching `keep_bytes` byte units), allocates budget smallest-message-first, guards `keep_bytes = content.len() * allowed[i] / counts[i]` with `if counts[i] == 0 || allowed[i] >= counts[i] { continue; }`, and truncates with `crate::utils::utf8_prefix(content, keep_bytes)` rather than raw `&content[..keep_bytes]`. [F227, F228, F229, F238]
- `VllmClient::cache_identity` hashes `model`, `max_tokens`, `enable_thinking`, `guided_json`, `enable_tools`, and `base_url` via `crate::ai::cache_identity_with`. Broken by: adding a request-shaping config field to `VllmClient` without including it in `cache_identity`. [F192]

## Synchronization

- In `VertexClient::generate_gemini`, when `max_tokens_explicit` is false, `gemini::effective_defaulted_max_tokens` and `gemini::strip_max_output_tokens_on_rejection` coordinate via lock-free `self.max_tokens_unsupported: AtomicBool` to retry a 400 `maxOutputTokens` rejection once without `max_output_tokens` and omit it thereafter. Broken by: passing `Some(self.max_tokens)` directly, omitting the retry/update, or replacing `AtomicBool` with a mutex held across `post_gemini_request(&gemini_req).await`. [F193, F234]

## Object Lifetimes

- `VertexClient` must fetch a fresh Google Cloud access token via `get_access_token` from its owned `AccessTokenCredentials` on every `post_claude_request` and `post_gemini_request` call (including each continuation hop in `generate_gemini`). Broken by: resolving `credentials.access_token()` once in `VertexClient::new` or before the `MAX_CONTINUATION_HOPS` loop and caching a static `Authorization` header. [F198]
- `VllmClient::new` must configure `.timeout(Duration::from_secs(api_timeout_secs))` on its owned `reqwest::Client` so stalled vLLM servers abort in-flight `post_request` calls. Broken by: using `reqwest::Client::new()` or omitting the timeout. [F199]

## API Contracts

- `src/ai/vector_search.rs` is gated behind `#[cfg(feature = "server")]` (`crate::db::Bug`) and `src/ai/vertex.rs` behind `#[cfg(feature = "vertex")]` (`google_cloud_auth`), while `src/ai/vllm.rs` compiles unconditionally. Broken by: importing `vector_search` or `vertex` without their feature flags. [F244]
- `VertexClient::cache_identity` and `build_cache_identity` must hash `model`, `thinking`, `effort`, `self.max_tokens`, `region`, and `project_id`. Broken by: omitting any of those fields or mutating the cache key when `max_tokens_unsupported` flips at runtime. [F195]
- `find_top_candidates` filters `known_bugs` to `cosine_similarity >= threshold`, sorts descending, and truncates the returned `Vec<CandidateMatch>` to at most `top_n` (`DEFAULT_TOP_CANDIDATES = 20`) before downstream `DedupSession`. [F226]
- `translate_vllm_response` populates `AiResponse.thought` from `VllmMessage.reasoning_content` or `VllmMessage.reasoning` when present, or else calls `split_think_block` to strip a leading `<think>...</think>` block from `content` (yielding `content: None` if `<think>` is unclosed). Broken by: leaving inline or unclosed `<think>` text in `AiResponse.content`, breaking JSON parsing. [F191]
- In `translate_vllm_request`, when `guided_json` is `false`, `AiResponseFormat::format_json_schema_instruction` must be appended to the system prompt (creating a `"system"` `VllmMessage` if `request.system` is `None`) with `VllmRequest::response_format` set to `None`; when `guided_json` is `true`, `response_format` is set instead without injecting the system prompt instruction. [F236]

## Error Handling

- `VertexClient::send_claude_request`, `VertexClient::send_gemini_request`, and `VllmClient::post_request` must map `.send().await` and HTTP 2xx `.text().await` errors to transient errors (`claude::transport_error`, `gemini::transport_error`, `VllmError::TransientError`). Broken by: using `.context(...)?`, which produces an untyped `anyhow::Error` classified as `AiErrorClass::Fatal`. [F197]
- `VllmClient::post_request` maps HTTP send failures, 2xx body read failures, and 5xx responses to `VllmError::TransientError` and 429 to `RateLimitExceeded`, while 401/403 (`AuthenticationError`), 2xx JSON parse errors, and 4xx `ApiError` responses classify as `AiErrorClass::Fatal`. All transport errors, body-read errors, and non-2xx bodies must pass through `crate::utils::redact_secret` before logging or storing in `VllmError`. [F204, F245]
- On non-2xx responses in `VertexClient::send_claude_request`, `Retry-After` headers must be parsed via `claude::retry_after_header` (capped at `MAX_RETRY_AFTER`) and error bodies sanitized via `claude::loggable_body` before building `ClaudeError` variants. [F201]
- In `VertexClient::generate_gemini`, any `post_gemini_request` error during a continuation hop must propagate immediately via `?` (discarding `acc`), whereas reaching `gemini::MAX_CONTINUATION_HOPS` with `next_continuation_token` still `Some` logs a warning and returns `gemini::translate_ai_response(acc)`. [F203]
- `find_top_candidates` must fall back to recomputing a candidate bug's vector via `extract_bug_vector` whenever `bug.vector_json` is `None` or `BugVector::from_json` returns `None`, rather than skipping the bug or failing the search. [F208]

## External Contracts

- `BugVector::to_json` and `BugVector::from_json` serialize and deserialize `features: HashMap<String, f32>` directly as a flat JSON object (`{"tok:foo": 0.5}`) rather than `{ "features": ... }`, and `extract_bug_vector` / `add_file_path_features` must preserve feature key prefixes (`tok:`, `sub:`, `sub_part:`, `file:`, `fname:`, `dir:`, `sym:`, `sym_part:`) and `locations` JSON keys (`"file"`, `"function_or_symbol"`). Broken by: deriving/serializing the outer `BugVector` struct or renaming prefixes/keys without migrating persisted `bug_vectors.vector_json` rows. [F211, F242]
- `build_endpoint_url` in `src/ai/vertex.rs` must route `"global"` to `https://aiplatform.googleapis.com`, `"us"` and `"eu"` to `https://aiplatform.{region}.rep.googleapis.com`, and other regions to `https://{region}-aiplatform.googleapis.com`, using `anthropic`/`rawPredict` for Claude and `google`/`generateContent` for Gemini. [F213]
- `claude_request_body` translates an `AiRequest` via `claude::translate_ai_request` into `VertexClaudeRequest`, which omits `model` (encoded in the Vertex endpoint URL) and includes `anthropic_version: "vertex-2023-10-16"` in the JSON body. [F184]
- `VllmClient::normalize_base_url` requires `<scheme>://<host>`, maps empty, `"/v1"`, and `"/v1/chat/completions"` paths to `"/v1/chat/completions"`, preserves any custom path already ending in `"/chat/completions"`, and returns `Err` for any other path. [F216]
- `translate_vllm_request` must set `VllmRequest::tools` to `None` whenever `enable_tools` is `false` or `request.tools` is empty, and set `VllmRequest::max_tokens` to `None` when `max_tokens` is `None`. [F218]

## Known Pitfalls

- `translate_vllm_request` initializes `VllmRequest.model` to `String::new()`, relying on `VllmClient::generate_content` to assign `vllm_req.model = self.model.clone()` before serialization. Broken by: serializing and sending `VllmRequest` from `translate_vllm_request` without setting `vllm_req.model`. [F187]
- In `VertexClient::generate_gemini`, each continuation hop must pass `gemini_req.continuation_token.as_deref()` to `gemini::next_continuation_token`, assign the returned token to `gemini_req.continuation_token`, and merge the hop response into `acc` via `gemini::merge_continuation_response` up to `MAX_CONTINUATION_HOPS`. [F183]
