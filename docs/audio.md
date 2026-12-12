# Native audio endpoints

Stoke serves two OpenAI-compatible audio routes on the same enforcement
foundations as the text endpoints (fail-closed auth, durable ledger, budget
holds, rate limits), with stricter privacy rules because audio is often
personal data.

| Endpoint | In | Out |
|---|---|---|
| `POST /v1/audio/transcriptions` | `multipart/form-data`: `file` + `model` (+ any other OpenAI field) | Provider body and `Content-Type` unchanged (JSON, text, SRT/VTT, or SSE when `stream=true`) |
| `POST /v1/audio/speech` | JSON: `model`, `input`, `voice`, ... | Provider audio bytes (or SSE) streamed with the provider's `Content-Type` |

Both add only `x-request-id` (and `x-stoke-route: <provider name>` once a
provider was chosen). `/v1/audio/translations` is not implemented.

## Request handling

**Transcriptions.** `file` and `model` are required. The multipart body is
held in memory only (never a temp file) and forwarded **byte-for-byte**: the
file bytes, filename and every other field (`response_format`, `language`,
`prompt`, `chunking_strategy`, `timestamp_granularities[]`, `include[]`,
`known_speaker_*[]`, `temperature`, `stream`, ...) reach the provider
unchanged. When an app alias rewrites the model, only the `model` part's value
is replaced. Format/model compatibility is left to the provider. Stoke checks
only that the file looks like audio: extension or MIME in `flac, mp3, mp4,
mpeg, mpga, m4a, ogg, oga, opus, wav, webm`, else `415`.

**Size.** `[audio.transcriptions] max_upload_bytes` (default 25,000,000 bytes)
bounds the whole request body. `Content-Length` is checked before reading,
and bytes are counted while reading, so chunked uploads are caught too. Over the
limit → `413 file_too_large` before any provider traffic. Speech JSON bodies
are limited to `[audio.speech] max_body_bytes` (default 8192) and `input` to
`max_input_chars` (default 4096).

**Streaming.** With `stream=true`, the provider's SSE events
(`transcript.text.delta` / `.segment` / `.done`) are passed through in
provider order as they arrive. Speech audio is always streamed chunk by chunk
and never buffered whole.

**Routing.** Provider types `openai`, `openai_compatible` (for example a local
Whisper, faster-whisper or vLLM server) and `stoke` (federation) are used when
their `models` list contains the resolved model, in config order. An unknown
model is never sent to a fallback provider. The route's `allowed_tiers` and the
federation hop guard apply. Failover to the next provider for the **same**
model happens only when the connection is refused, so no request byte was sent.
After that point Stoke never retries, because a retry could bill the audio twice.

**Timeouts.** Transcription: `timeout_secs` total (default 120 s). Speech:
`first_byte_timeout_secs` until the provider's response headers (default 60 s);
the audio stream itself is not cut by a total timeout.

**No cache, coalescing or loop hashing.** Audio requests never touch the
response cache, coalescer or loop detector.

## Keys, apps, scopes and rotation

```toml
[[keys]]
key = "zoe-2026-12"                 # must also be listed in STOKE_API_KEYS
app = "zoe"                         # no scopes: text + every audio endpoint [apps.zoe] has models for
budget_usd = 5.0
rate_limit_rpm = 30                 # durable, per key (existing)
max_concurrent = 2                  # audio requests in flight, per key
audio_seconds_per_day = 3600        # per key, UTC day

[[keys]]                            # the key being rotated out
key = "zoe-2026-11"
app = "zoe"
expires_at = "2026-12-31T00:00:00Z" # or a Unix timestamp; 401 from then on
```

- **One key for text and audio.** A key bound to an app and without
  `scopes` may use every endpoint its models support: the text endpoints
  (chat, messages, responses, route profiles) always, `audio.transcribe` when
  `[apps.<app>] transcriptions` is non-empty and `audio.speech` when `speech`
  is non-empty. The request's `model` field selects the model (through the
  app's aliases and allowlists on the audio routes), so clients never need a
  separate audio key. Text model routing is unchanged by apps.
- **Scopes are an optional restriction.** A key with `scopes` may use exactly
  the listed ones: `text`, `audio.transcribe`, `audio.speech`, `realtime`
  (`realtime` is never implicit). For example `scopes = ["audio.transcribe"]`
  makes a transcription-only key.
- **Backwards compatible.** A key with neither `app` nor `scopes` (or with no
  `[[keys]]` entry) keeps its pre-audio contract: every text endpoint and no
  audio or realtime endpoint. Read-only status endpoints (`GET /v1/models`,
  ...) need only a valid key.
- **Rotation.** List both keys and give the old one `expires_at`. Both work
  during the overlap. At the expiry instant the old key is rejected with `401`
  on every endpoint, checked per request with no restart. Adding a brand-new key
  still requires a config reload (restart).
- **Apps** bind keys to per-endpoint model allowlists and aliases, so the client
  can keep sending one stable name while the operator switches the model:

```toml
[apps.zoe]
transcriptions = ["gpt-transcribe", "local-whisper"]   # allowlist (resolved models)
speech = ["gpt-tts"]
rate_limit_rpm = 60                 # app-wide, all of its keys (in-process)
max_concurrent = 4
audio_seconds_per_day = 7200

[apps.zoe.transcription_aliases]
"zoe-stt" = "gpt-transcribe"        # switch here, no client redeploy
[apps.zoe.speech_aliases]
"zoe-tts" = "gpt-tts"
```

A model outside the app's list → `403 model_not_allowed`, checked before any
provider traffic. Alias targets must be in the allowlist (checked at boot). A
key without an app may use any model that a provider lists explicitly. A
configured-but-unknown model → `400 model_not_found`.

## Pricing, holds and the ledger

Prices are config, never code. A model with no price on a metered (`cloud`)
provider is refused (`403 model_not_priced`) under `[pricing] unpriced =
"refuse"`. Models on `local`/`remote` tiers need no price.

```toml
[pricing.audio."gpt-transcribe"]
audio_input_per_1m = 6.0     # USD per 1M audio input tokens
input_per_1m = 2.5           # text input tokens (prompt / speech input)
output_per_1m = 10.0         # text output (transcript) / audio output (speech)
per_minute = 0.006           # used when the provider reports only a duration

[pricing.audio."gpt-tts"]
input_per_1m = 0.6
output_per_1m = 12.0
per_1m_chars = 15.0          # used when speech returns no usage
```

A model without a `[pricing.audio]` entry falls back to its
`[pricing.models]` token prices.

- **Transcriptions** are metered from `usage`: token usage first (audio/text
  input tokens and output tokens), then duration (`usage.seconds`, `duration`,
  or the last SRT/VTT cue) times `per_minute`.
- **Speech** is metered from SSE `usage` when present, else input characters
  times `per_1m_chars`.
- **Holds.** Before dispatch, a budget hold is reserved. For transcriptions it
  is sized from the file size (`assumed_bytes_per_second`, capped by
  `max_audio_seconds`, priced every way the model is priced). For speech it is
  sized from the input length. The hold is settled after completion. Without
  measurable usage, the request settles at least its hold (marked
  `estimated`). Dispatched failures keep their conservative hold. A request
  that never left Stoke (every provider refused the connection) settles $0.
- **Ledger rows.** Every request writes one row to `audio_requests` in the
  durable SQLite ledger, including refusals and failures: `request_id`, `app`,
  `key_id` (salted hash, never the secret), `route`, `model`, `provider`,
  `status`, `http_status`, `error_code`, `input_tokens`, `output_tokens`,
  `audio_seconds`, `input_chars`, `bytes_in`, `mime`, `cost_usd`, `estimated`,
  `latency_ms`. The schema has no column that could hold audio or text.
  `audio_seconds_per_day` limits are enforced from these rows.

## Privacy

- Audio, transcripts, prompts and speech input stay in memory for the life of
  the request only. Nothing is written to disk, logged, cached or hashed.
- Webhook and JS hooks (`pre_request`, `prompt_filter`, `post_response`)
  never run on audio routes. `[audio.<route>] audit_log = true` appends a
  **metadata-only** line (the ledger fields above) to `[builtins.audit_log]
  path`, even when `log_body = true`.
- Logs carry metadata only: size, duration if known, MIME, model, status,
  latency and cost. Provider error messages can quote user content, so they are
  never logged or returned. Errors carry the provider's `type`/`code` (when
  they look like identifiers) and a generic message.

## Errors

OpenAI shape, no user content: `{"error": {"type", "code", "message"}}`.

| Status | `code` |
|---|---|
| 400 | `invalid_request` (missing file/model, bad multipart), `model_not_found`, `input_too_long` |
| 401 | `invalid_api_key` (including expired rotated keys) |
| 403 | `insufficient_scope`, `model_not_allowed`, `model_not_priced` |
| 413 | `file_too_large` (speech: `request_too_large`) |
| 415 | `unsupported_media_type` |
| 429 | `rate_limited`, `budget_exceeded`, both with `Retry-After` |
| 4xx | Provider 4xx: original status and the provider's `type`/`code`, with a generic message |
| 502 | `upstream_error` (provider 5xx or an unparseable body) |
| 503 | `no_provider_available` |
| 504 | `upstream_timeout` |

## Route limits

```toml
[audio.transcriptions]
max_upload_bytes = 25000000
timeout_secs = 120
allowed_tiers = []            # e.g. ["local"] to keep audio on owned hardware
audit_log = false
max_audio_seconds = 1500      # hold sizing
assumed_bytes_per_second = 2000
audio_tokens_per_second = 50
output_tokens_per_second = 10

[audio.speech]
max_body_bytes = 8192
max_input_chars = 4096
first_byte_timeout_secs = 60
allowed_tiers = []
audit_log = false
output_tokens_per_char = 20   # hold sizing
```

## Verification

```sh
cargo test audio::               # in-process mock provider, real router + auth middleware
./scripts/smoke_audio.sh         # built binary + scripts/mock_audio_provider.py:
                                 # byte-identical forwarding, 413 with zero upstream
                                 # requests, allowlist/alias, privacy grep after 100
                                 # requests, ledger rows, SSE order, 504/400/502,
                                 # key expiry, scopes, speech streaming
```
