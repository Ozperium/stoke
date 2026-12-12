# Stoke Architecture

Stoke's server is a Rust binary (the referenced release build is ~5.5 MB; `stoke-cli` is a
separate companion binary) that sits
between AI agents and model providers. It exposes OpenAI Chat Completions
(`/v1/chat/completions`), OpenAI Responses (`/v1/responses`), and Anthropic Messages
(`/v1/messages`) endpoints, including native SSE and tool-call passthrough, and enforces
policy *before* any provider is called: authentication, per-key budget caps in USD,
per-key rate limits, and loop detection. Requests that violate policy are refused, not
logged-and-forwarded.

Two binaries build from this crate (`Cargo.toml`):

| Binary | Entry | Role |
|---|---|---|
| `stoke` | `src/main.rs` | The gateway server (default port 8787), plus `run claude` / `run codex` client launchers |
| `stoke-cli` | `src/cli.rs` | Companion CLI: `init`, `serve`, `route`, `bench`, `models`, `pricing`, `routes`, `version` |

This document describes the `v0.2.3` source candidate unless a section says otherwise.
The published release manifest identifies its exact source revision. Install options are
a source build, a verified release artifact, or the included Dockerfile; do not treat
nightly as stable or the Dockerfile as a published image.

The launchers are implemented in `src/client_run.rs`. They change only the child
process environment/configuration: Claude Code receives Stoke as its Anthropic base URL,
while Codex receives a temporary custom provider using the Responses wire API. Provider
credentials remain in the separately running gateway process.

## Optional native Responses Headroom

`PluginManager::filter_responses` runs after gateway authentication and admission and before buffered or streaming `/v1/responses` dispatch. The default-off filter sends only eligible `function_call_output.output` strings to a numeric-loopback HTTP worker, authenticated by `STOKE_HEADROOM_TOKEN`; provider and gateway credentials are not sent to that worker. Request and response payloads are bounded at 1 MiB, with at most 128 outputs. Redirects and proxy inheritance are disabled. Missing tokens, timeouts and invalid transformations preserve original outputs; one worker attempt is made. Rust independently validates smaller JSON whitespace/lexeme changes and supported JSON-in-string envelope changes, and computes `x-stoke-headroom`. It does not transform upstream SSE bytes or other protocol paths.

`integrations/headroom/launch.py` starts a single-threaded worker on a child-owned ephemeral port, validates authenticated readiness, and launches Stoke with an owned temporary `STOKE_CONFIG`. The worker has strict JSON/framing checks and read timeouts, but is trusted local code rather than an OS sandbox. The optional macOS arm64 / CPython 3.11 wheel lock and adapter provenance are documented in the [Headroom guide](docs/guides/optional-headroom.md). Core installation does not require Python.

## Request pipeline

Everything below is the actual order of operations in `chat_completions`
(`src/main.rs`), the handler behind `/v1/chat/completions` and every configured route
profile path.

`src/messages.rs` and `src/responses.rs` implement protocol-native passthrough for
Claude Code and Codex respectively. Both reuse fail-closed authentication and run budget,
rate, loop, in-flight reservation, usage accounting, and decision recording before and
around the upstream call. They do not translate either protocol into Chat Completions.
Claude feature headers (`anthropic-*` and `x-claude-code-*`) and Codex Responses headers
are forwarded from an allowlist; the incoming Stoke authorization credential is never
forwarded upstream.

### 1. Authentication (fail-closed middleware)

An axum middleware (`require_auth` in `src/main.rs`) wraps **every** endpoint except
`GET /health`, which stays open for liveness probes. Status endpoints are deliberately
inside the protected surface — model inventory and live load are reconnaissance data.

The rules (`Auth` in `src/budget.rs`):

- `STOKE_API_KEYS` set (comma-separated): requests must carry a matching
  `Authorization: Bearer <gateway-key>` header (or the accepted equivalent Stoke key header).
- No keys configured and `STOKE_DEV` is not `1`: **all requests are rejected** (401).
  There is no accidentally-open state; you must opt into dev mode explicitly.
- `STOKE_DEV=1` with no keys: requests run as the `anonymous` identity (local dev only).

The validated bearer key is the identity that budgets, rate limits, and loop detection
attach to. Runtime-managed keys (created over `/mcp`, stored digest-only in
`stoke.managed.json`) are checked after the static list and take effect, or stop working,
on the next request.

`POST /mcp` is the exception to this flow: it never accepts inference keys (`403`) or dev
mode, only an admin credential (`STOKE_ADMIN_KEY`, `STOKE_ADMIN_READ_KEY` or `[admin] keys`
digests). See [Management (MCP)](#management-mcp).

### 2. Budget, rate limit, and loop checks — before any provider call

The handler hashes the prompt (SHA-256 over model + concatenated message contents +
temperature) and calls `BudgetGuard::check_with_prompt` (`src/budget.rs`). Any failure
returns `429` and the request never reaches a provider:

- **Loop block check.** If the key tripped the loop breaker and the block hasn't
  expired, reject with the remaining block time.
- **Budget cap.** If the key has a USD limit (set per key via the `[[keys]]` config
  table) and cumulative spend has reached it, reject. Spend is recorded as soon as a
  non-streaming request's cost is known — before the response hooks run — and includes
  every provider call the request issued, not just the one whose body is returned.
  Streamed responses accrue spend too: the bytes pass through untouched while a scanner
  reads the provider's usage report, and the key is charged when the stream ends or the
  client disconnects (see [Streaming path](#5-streaming-path)).
- **In-flight reservation.** A stream is charged only when it ends, so between admission
  and completion its money is committed but invisible. Before dispatching, Stoke takes a
  *hold* for the most the request could cost — the prompt's tokens plus `max_tokens`, or
  `[limits] assumed_max_output_tokens` when the caller names none — and refuses the
  request if the hold would carry the key past its cap. Both the admission check and
  every other hold count it. A `SpendReservation` guard releases it on every exit path:
  an early return, the end of the handler, the end of a stream, a client that hung up.
  `/v1/budget` reports the outstanding total as `reserved_usd`.

  The hold is priced against the models that will actually run, not the one the caller
  named. A vote pattern bills each leg at its own model's price, and the requested model
  is often only there to select a provider — pricing the hold against it would leave an
  unpriced base model holding nothing at all while its legs spent real money. So
  `self_consistency` holds one model's cost times its sample count; a parallel vote
  holds the sum over its candidates; a race holds for the dearest of them, since one
  of them wins.

  A cache hit contacts no provider and costs nothing, so the cache is consulted before
  any hold is taken. Because the hold otherwise assumes the worst case, a burst of
  concurrent requests can be refused even though each would have used a fraction of what
  it held. That is the price of a hard stop rather than a ceiling. An unpriced model and
  an uncapped key take no hold at all.
- **Rate limit.** Sliding 60-second window of request timestamps per key; over the
  key's configured requests-per-minute (`rate_limit_rpm` in the `[[keys]]` table),
  reject.
- **Loop detection (circuit breaker).** Two layers count "similar" requests per key
  inside a 60 s window: exact prompt-hash match, plus (when semantic detection is
  enabled via `STOKE_SEMANTIC_CACHE`) embedding cosine similarity above a threshold
  (default 0.85, tunable with `STOKE_LOOP_SEMANTIC_THRESHOLD`). Five similar requests
  in the window block the key for 120 s and clear its history. Thresholds are global
  constants in `src/budget.rs` today, not per-key settings. Embeddings come from an
  Ollama embedding endpoint (`OLLAMA_BASE_URL`, model `STOKE_EMBED_MODEL` — required
  when semantic detection is enabled; without it the semantic layer disables itself
  with a warning and exact-hash detection stays on).

### 3. Federation hop guard

The handler reads the `x-stoke-hop` header (clamped to 16 so forged values can't
overflow the hop+1 arithmetic). A value >= 1 means this request already crossed another
Stoke gateway: every routing path below then excludes providers of type `"stoke"`, so a
request can never bounce between gateways. See [Federation](#federation).

### 4. Route-profile resolution

The request path is matched against `[[routes]]` profiles from the config. Each profile
registers its own POST endpoint at startup and can pin a model, a routing mode,
`vote_models`, and a list of built-in plugins. Profile settings take precedence over
request-body fields, which take precedence over the config default.

Pre-request hooks then run, each able to block (403) or rewrite the request:

1. Webhook `pre_request` plugins (`src/plugins.rs`) — may override model/routing or block.
2. JS/TS `pre_request` plugins (`src/js_plugins.rs`, only with the `js-plugins` feature).
3. Built-in `prompt_harness` (injects a system prompt, if the profile enables it).
4. Webhook `prompt_filter` plugins — may block or redact messages.
5. Built-in `pii_redact` (if the profile enables it) — strips API keys, tokens, emails,
   private keys, and custom patterns from prompts.
6. JS/TS `prompt_filter` plugins.

### 5. Streaming path

If `stream: true` and the routing mode is `single`, the handler ranks candidate nodes
(see [Node registry](#node-registry-and-placement)) and calls `stream_with_failover`
(`src/failover.rs`):

- Candidates are tried best-first. Failover happens **at connect time only** — if a
  provider refuses the connection or returns an error status before streaming begins,
  the next candidate is tried and the failure is recorded against the node.
- An `InflightGuard` is taken when the connect attempt starts. For LLM streams the
  connect phase *is* the prefill, which is exactly the load placement needs to see.
- The winning guard is moved into the response-stream closure, so the node's in-flight
  count stays accurate for the **entire lifetime of the stream** — through prefill and
  generation, until the stream ends or the client disconnects — not just the handler's
  scope.
- The winner's connect time feeds that node's latency EWMA.

The upstream SSE bytes are passed through unmodified as `text/event-stream`.

### 6. Cache lookup (non-streaming, `single` routing)

Only deterministic requests are cacheable: temperature absent or <= 0.01
(`src/cache.rs`). The cache key is SHA-256 over a *scope* + model + prompt text +
`max_tokens`, where the scope is the calling API key and the route path. Entries are
served back only within their own scope — including the semantic layer, which matches
by embedding and would otherwise hand one key's answer to another key asking a merely
similar question.

Lookup is two-layer: exact hash first, then — if `STOKE_SEMANTIC_CACHE` is set — a
semantic search over cached prompt embeddings (cosine similarity threshold 0.92, TTL
3600 s; both fixed at construction in `src/main.rs`). A hit returns immediately with
`"stoke_cache": "hit"` in the response. Named routes may opt into
`response_cache.mode = "exact"` with a positive TTL and may separately enable bounded
exact coalescing. The route TTL is `min(route_ttl, global_ttl)`; expired entries are
removed lazily on lookup/write, not securely erased. Coalescing keeps only a bounded
in-flight notification registry, never response bodies: one leader executes upstream,
followers wait up to five seconds and re-read exact cache before dispatching normally.
Coalescing is limited to eligible non-streaming named routes and does not imply Responses
caching or any provider-native prompt-cache behavior.

### 7. Placement and the provider call

For the default routing mode, `NodeRegistry::rank` orders every eligible provider for
the requested model (warm > cold > unknown; ties broken by tier, live in-flight count,
latency EWMA — details below). The handler then:

- tries up to the top **3** ranked candidates in order;
- holds an `InflightGuard` for each attempt;
- on success, records the elapsed time into the node's latency EWMA and remembers the
  placement decision;
- on a network/5xx failure, records an error against the node and moves on;
- on a 4xx from the provider, **stops immediately** — a deterministic client error
  would just replay identically elsewhere.

Every forwarded request carries `x-stoke-hop: <hop+1>` (`call_provider_hop`,
`src/router.rs`) so a downstream Stoke can enforce the hop guard. Non-Stoke providers
ignore the header.

`auto` routing runs before placement: the scorer in `src/auto_route.rs` picks the
model from the user's `[auto_route]` roles and discovered candidates (estimated cost +
predicted latency + preference order; hard context/tool fit exclusions; modes
`auto`/`auto-cheap`/`auto-fast` via the requested pseudo-model name), attaches the
`stoke_route.auto` receipt, then hands the chosen model to placement like any other
request. When `hedge = true` and a small prompt's model sits on two zero-marginal
nodes, the streaming path races both via `stream_hedged` — first past prefill wins.

Other routing modes (`cascade`, `self_consistency`, `parallel_vote`, `stream_race`)
are experimental multi-model request strategies that live in `src/router.rs`,
`src/stream_fusion.rs`, and `src/auto_route.rs`. They all respect the hop guard.

The `test_vote`/`cascade_test` patterns were removed: they executed caller-supplied
test code with a host Python process (an RCE on every authenticated client, bypassed
by a one-line import). Requests naming them are refused before any provider call;
validation of model output belongs to the client that can verify it.

### 8. Cost tracking and response annotation

`Pricer` (`src/cost.rs`) computes a per-request cost breakdown from the provider's
`usage` field against the operator's `[pricing.models]` table. Stoke ships no prices
and infers none from a model's name.

Providers on a free tier (`local`, `remote`) need no prices: their marginal cost per
request is electricity on hardware you already own, not API dollars. Every other tier
is metered, and `Pricer::allows` refuses to dispatch a model it cannot price. The gate
sits inside `call_provider_hop`, so it covers single routing, the failover chain, and
every fusion fan-out — always before a provider is contacted. Serving an unpriced
model at $0 would leave `budget_usd` blind to the spend, which is the one failure a
spend firewall cannot have. `[pricing] unpriced = "free"` opts out explicitly.

A fusion pattern issues many provider calls and returns one; the returned
`CostBreakdown` carries the sum, so `record_spend` books the whole bill rather than
the winner's share. Spend is recorded before the response hooks run — a plugin that
blocks or rewrites a body cannot un-bill a call that already happened.

`[limits]` bounds how far one inbound request may fan out: `max_n_samples`,
`max_vote_models`, and `allow_caller_routing` (off by default, so a caller cannot
select a multi-call pattern in the request body).

Both the fan-out refusal and the `vote_models` ceiling are enforced on the **resolved**
routing, after the route profile, request body, config default, auto-router, and
`pre_request` plugins have all had their say. Checking earlier would miss any pattern
that resolves out of an alias — the gate stays on what actually dispatches.

The gateway annotates the JSON response with non-standard fields that OpenAI clients
ignore:

- `stoke_cost` — model, token counts, `cost_usd`
- `stoke_elapsed_ms` — end-to-end provider latency
- `stoke_cache` — `"hit"` or `"miss"`
- `stoke_route` (single routing only) — chosen node plus the full ranked explain list:
  why every candidate ranked where it did.

These fields are added on non-streaming responses. Streaming responses are passed
through unmodified and carry no `stoke_*` annotations — a stream's placement decision is
logged, and its live load and latency are visible on `GET /v1/nodes` instead.

### Validated retry hints

Provider error metadata may include `Retry-After` and `x-should-retry` for client
propagation. Stoke forwards only valid, unambiguous values (including a valid HTTP-date
for `Retry-After`); duplicate or malformed values are dropped while the upstream status
and body remain authoritative. These headers inform the client and do not create a new
internal retry/failover policy.

### Native Codex Responses authentication

The Responses gateway supports Ollama/openai-compatible providers and a named native
Codex subscription provider without translating the Responses protocol. With gateway
ownership selected, the credential is read from the existing native Codex login at
`~/.codex/auth.json` by the Stoke process and is sent only to the exact configured
first-party Codex destination. `STOKE_API_KEYS` authenticates the client-to-gateway hop;
the gateway key is never used as the upstream OAuth credential. An explicitly separate
client OAuth credential remains supported and is forwarded only on the subscription
route. Subscription traffic bypasses per-token USD metering, but rate limits, loop
detection, and the provider's own plan limits still apply.

### 9. Post-processing and accounting

- Webhook `post_response` plugins (audit/transform; failures are logged and skipped,
  never fatal).
- Built-ins `code_formatter` and `audit_log` (if enabled by the route profile). The
  audit logger appends JSON lines (timestamp, model, cost, latency, truncated key
  prefix, optionally the body) to a configured file.
- JS/TS `post_response` plugins.
- `BudgetGuard::record_spend` adds the request's cost to the key's cumulative spend —
  this is what the budget cap in step 2 checks against. Non-streaming responses record
  usage directly; streaming responses are metered from SSE usage and charged when the
  stream ends, with an in-flight reservation held before dispatch.
- Cacheable responses are stored (with a prompt embedding when semantic cache is on).

## Node registry and placement

`src/nodes.rs`. The registry holds one entry per configured provider and is the basis
of every placement decision.

### Poll loop

A background task (`spawn_poller`) polls every pollable node on an interval
(`STOKE_NODE_POLL_SECS`, default 10 s; per-request poll timeout 2 s). How a provider is
polled is derived from its config (`PollKind`):

| Provider | Poll |
|---|---|
| `type = "stoke"` (federated gateway) | `GET {base_url}/nodes` with the provider's API key — the peer's status surface is fail-closed too |
| tier `cloud` | **Never polled.** Quota is scarce; health is learned from real traffic |
| `base_url` ending in `/v1` (Ollama-shaped) | `GET /api/tags` (models pulled to disk) + `GET /api/ps` (models loaded in RAM) |
| anything else | Not pollable; treated as unknown capability |

A failed poll marks the node unhealthy and clears its warm set and reported load; a
later successful poll restores it.

### Ranking

`rank(model, providers, exclude_stoke)` scores each candidate:

- **warm (3):** the model is loaded in RAM on that node right now;
- **cold (2):** the model is present on disk (discovered by polling) *or* listed in the
  provider's configured `models`;
- **unknown (1):** the provider has never been polled (cloud, non-Ollama). Kept as a
  fallback tail even if its configured model list doesn't mention the model — partial
  lists are common.

Excluded outright, each with a reason string in the explain list:

- polled and unhealthy (`excluded (unreachable)`),
- polled and verifiably lacking the model (`excluded (model not present)`),
- type `"stoke"` when the hop guard is active (`excluded (hop guard)`).

Ties break by, in order: tier (`local` < `remote` < `cloud`/unknown), live in-flight
count ascending, latency EWMA ascending (alpha 0.3).

**Tag normalization:** Ollama treats a bare name as the `:latest` tag, so matching does
too — `llama3` and `llama3:latest` are the same model, in inventory, warm sets, and
configured lists.

**In-flight accounting** is RAII: `begin(node)` increments an atomic counter and returns
an `InflightGuard` that decrements on drop. Streaming responses hold the guard until the
byte stream finishes, so long generations count as load for their whole duration.

`GET /v1/nodes` exposes the live registry: per node its type, tier, health, model
inventory, warm set, effective in-flight count, latency EWMA, and error count.

## Federation

A provider with `type = "stoke"` is another Stoke gateway. One Stoke can front another —
e.g. a MacBook's gateway forwarding to a Mac Studio's — while each machine keeps its
Ollama bound to `127.0.0.1`. Stoke is the only network-facing door, and it requires auth.

- **Discovery:** the peer is polled via its `/v1/nodes` endpoint, which is richer than
  raw Ollama can report — it carries warmth *and* live in-flight load.
- **Aggregation** (`aggregate_stoke_snapshot`): only the peer's **direct** nodes count.
  Its own federated entries are skipped so state can't echo back through a cycle, and
  unhealthy remote nodes are ignored. Warm models are implicitly present. Reported
  in-flight counts are clamped (per node and in total, cap 10,000) so a corrupted or
  malicious peer can't poison ranking arithmetic.
- **Load accounting is max, not sum:** requests we forward are counted by our local
  guards *and* show up in the peer's self-report once polled. Summing would
  double-count, so the effective in-flight is `max(local, reported)` — local covers
  poll lag, reported covers the peer's other clients.
- **Hop guard:** every forwarded request carries `x-stoke-hop` (incoming value clamped
  to 16, incremented on forward). A gateway that sees hop >= 1 excludes all `"stoke"`
  providers from every routing path. Federation depth is exactly one hop; a deliberate
  A<->B cycle cannot loop. `scripts/smoke_federation.sh` stands up two gateways in
  exactly that cycle and proves inventory import, cross-gateway routing, the hop guard,
  and cycle safety end to end.

## Management (MCP)

`src/mcp.rs` serves `POST /mcp` on the gateway listener (loopback binds only, unless
`[mcp] allow_non_loopback`). One handler serves both protocol eras: a request whose
`_meta` names `io.modelcontextprotocol/protocolVersion` is handled statelessly as
2026-07-28 (headers `MCP-Protocol-Version`, `Mcp-Method`, `Mcp-Name` must mirror the body;
`server/discover`; `resultType` on results); `initialize` selects the 2025-era shape, with no
session ids. `stoke-cli mcp` is a stdio transport that forwards each line to `/mcp`, so
there is a single implementation.

Mutations go through `ManagedStore` (`src/managed.rs`): copy, change, validate, write a temp
file (`0600`), fsync, rename, then publish in memory under a write mutex. `Config` holds the
store and merges it in `key_policy`, `app` and `key_allows_scope`; `Auth` consults it in
`validate`; `security::capped` sees managed caps. A managed key's budget and rate limit are
applied to `BudgetGuard` on first use after start (only its digest is persisted). The
ledger is read (spend, holds, audio rows) but never written by management calls.

## Module map

| File | What it is |
|---|---|
| `src/main.rs` | Axum server: fail-closed auth middleware, all `/v1` endpoints, the `chat_completions` pipeline described above |
| `src/config.rs` | TOML config loading (`./stoke.toml`, then `~/.config/stoke/stoke.toml`), provider/server/route schema, API-key resolution (inline or env var, with a warning for plaintext keys) |
| `src/budget.rs` | `BudgetGuard` (per-key USD caps, sliding-window rate limits, exact + semantic loop circuit breaker) and `Auth` (fail-closed bearer-key validation) |
| `src/nodes.rs` | Node registry: poll loop, warm/cold/unknown ranking with explain strings, RAII in-flight guards, federation polling and aggregation (incl. `models_meta`: context windows, tool capability, measured TTFT/tokens-per-sec), lazy `/api/show` metadata fetch, `record_stream_stats` EWMAs, `/v1/nodes` snapshot |
| `src/failover.rs` | Connect-phase streaming failover across ranked candidates; hands the in-flight guard to the stream so load stays counted for the stream's lifetime; `stream_hedged` races two zero-marginal nodes (hop headers on both attempts) |
| `src/router.rs` | Provider passthrough (`call_provider` / `call_provider_hop` with the hop header), the shared pooled HTTP client, and experimental multi-model request strategies |
| `src/audio.rs` | Native `/v1/audio/transcriptions` and `/v1/audio/speech`: in-memory multipart parsing and byte-for-byte forwarding, app allowlists/aliases, scopes, concurrency/app-rate/daily-seconds limits, audio pricing and budget holds, SSE usage tap, and per-request `audio_requests` ledger rows |
| `src/cache.rs` | Response cache: exact hash layer always on for deterministic requests, semantic embedding layer opt-in, TTL eviction |
| `src/cost.rs` | Operator-configured per-1M-token prices, the fail-closed dispatch gate, and per-request `CostBreakdown` (the `stoke_cost` field) |
| `src/ttft.rs` | Time-to-first-token tracking scaffolding — not yet fed by the request path; live per-node latency EWMA is on `/v1/nodes` instead |
| `src/auto_route.rs` | Auto-routing v2: heuristic prompt classifier (no LLM call, no network) + candidate scorer — every eligible (model, node) pair scored on estimated cost, predicted latency (measured TTFT/tps, cold-load penalty), and the user's preference order; modes `auto`/`auto-cheap`/`auto-fast`; hard fit exclusions (context window, tool capability); emits the `stoke_route.auto` receipt with counterfactual |
| `src/stream_fusion.rs` | Experimental streaming strategies (racing candidate connections, first to respond wins) |
| `src/builtins.rs` | In-process plugins — prompt harness, PII redaction, code formatter, audit logger — plus the `RouteProfile` type |
| `src/plugins.rs` | HTTP webhook plugin hooks (`pre_request`, `prompt_filter`, `post_response`) with SSRF protection on webhook URLs |
| `src/js_plugins.rs` | JS/TS plugin runtime on `deno_core` (V8 on a dedicated thread); compile-time feature `js-plugins`, not built by default |
| `src/mcp.rs` | `/mcp`: dual-era MCP server (2026-07-28 stateless + 2025-era `initialize`), admin auth, tool schemas and the nine management tools |
| `src/managed.rs` | Runtime-managed keys and app overrides: digest-only state file, atomic writes, merged over `[[keys]]`/`[apps]`, audit log |
| `src/cli.rs` | The `stoke-cli` binary: config generation and inspection helpers, and `stoke-cli mcp` (stdio → `/mcp` bridge) |
| `src/lib.rs` | Library re-exports for integration tests |

## Configuration

Config is TOML, searched at `./stoke.toml` then `~/.config/stoke/stoke.toml`
(see `stoke.example.toml` for a starting point):

```toml
routing = "single"         # optional default routing mode; top-level, above [server]
default_model = "<model-id-from-your-provider>" # optional; illustrative placeholder only

[server]
host = "0.0.0.0"   # default 127.0.0.1
port = 8787        # default 8787

[[providers]]
name = "ollama"
type = "openai_compatible"           # or "stoke" for a federated gateway
base_url = "http://127.0.0.1:11434/v1"
api_key = "ollama-local"             # inline key, or:
# api_key_env = "OPENROUTER_API_KEY" # preferred — resolve from environment
tier = "local"                       # "local" | "remote" | "cloud"
# models = ["your-model:tag"] # optional; Ollama nodes are auto-discovered by polling

# A second Stoke gateway as a provider (federation)
# [[providers]]
# name = "studio"
# type = "stoke"
# base_url = "http://192.168.1.33:8787/v1"
# api_key_env = "STUDIO_STOKE_KEY"
# tier = "remote"

# Multi-endpoint route profiles: each gets its own POST path
# [[routes]]
# name = "code"
# path = "/v1/code/completions"
# routing = "single"       # default "auto"
# model = ""               # pin a model; empty keeps the request's model
# vote_models = []
# builtins = ["prompt_harness", "pii_redact", "code_formatter", "audit_log"]

# Auto-routing roles (for routing = "auto"). Roles accept one model or an
# ordered list (first = preference; alternates the optimizer may pick).
# Anything unset resolves from models discovered on your own nodes.
# [auto_route]
# fast = "your-small-model"
# coder = ["your-35b-coder", "your-8b-coder"]
# reasoner = "your-reasoning-model"
# long_context = "your-128k-model"
# quality = "your-cloud-model"   # quality-mode target + receipts counterfactual
# hedge = false                  # race small prompts across idle zero-marginal nodes

# Per-key enforcement policy. Each key here must also appear in STOKE_API_KEYS;
# the limits are applied to the budget guard at startup.
# [[keys]]
# key = "team-alpha"
# budget_usd = 50.0        # hard cumulative spend cap; over it, requests get 429
# rate_limit_rpm = 120     # max requests per rolling 60 s window (0/omitted = unlimited)

# Built-in plugin configuration
# [builtins.prompt_harness]
# mode = "prepend"
# [builtins.prompt_harness.prompts]
# code = "You are an expert code generator."
#
# [builtins.pii_redact]
# patterns = []              # extra regexes on top of the built-in secret patterns
# replacement = "[REDACTED]"
#
# [builtins.code_formatter]
# languages = ["json", "python"]
#
# [builtins.audit_log]
# path = "stoke-audit.jsonl"
# log_body = true

# Webhook plugins (any language — they're just HTTP endpoints)
# [plugins]
# pre_request  = ["http://127.0.0.1:9100/"]
# prompt_filter = ["http://127.0.0.1:9100/filter"]
# post_response = ["http://127.0.0.1:9100/post"]
# scripts = ["plugins/pii-redact.js"]   # requires `cargo build --features js-plugins`
```

Environment variables (server):

| Variable | Effect |
|---|---|
| `STOKE_API_KEYS` | Comma-separated accepted bearer keys. Unset + no `STOKE_DEV=1` = every request rejected |
| `STOKE_DEV` | `1` allows anonymous access when no keys are configured (local dev only) |
| `STOKE_SEMANTIC_CACHE` | Set (any value) to enable the semantic cache layer and semantic loop detection |
| `STOKE_LOOP_SEMANTIC_THRESHOLD` | Cosine similarity that counts as "the same prompt" for loop detection (default 0.85) |
| `STOKE_EMBED_MODEL` | Embedding model for semantic features — required when semantic cache/loop detection is enabled; no default ships |
| `OLLAMA_BASE_URL` | Where embeddings are generated (default `http://127.0.0.1:11434`) |
| `STOKE_NODE_POLL_SECS` | Node registry poll interval in seconds (default 10) |

## HTTP surface and CLI

| Endpoint | Auth | Purpose |
|---|---|---|
| `GET /health` | open | Liveness probe |
| `POST /v1/chat/completions` | required | OpenAI-compatible chat, SSE streaming, `tool_calls` passthrough |
| `POST /v1/messages` | required | Anthropic Messages native passthrough, plus explicitly selected local Chat/Codex bridge aliases; native provider/translation feature limits apply |
| `POST /v1/responses` | required | Native OpenAI Responses JSON/SSE passthrough; metered usage is charged from `response.completed`; subscription traffic is not dollar-metered |
| `POST /v1/audio/transcriptions` | required + `audio.transcribe` (implicit for app keys whose app lists a transcription model) | Native OpenAI transcription: multipart forwarded byte-for-byte, provider body/SSE returned unchanged; see [Native audio endpoints](#native-audio-endpoints) |
| `POST /v1/audio/speech` | required + `audio.speech` (implicit for app keys whose app lists a speech model) | Native OpenAI speech: provider audio streamed with its `Content-Type` |
| `POST <route profile paths>` | required | Same handler with the profile's pinned defaults |
| `GET /ui` | required | Embedded control-room UI; browser Basic Auth uses a Stoke API key as password |
| `POST /ui/demo` | required | Five-request enforcement demo |
| `GET /ui/summary`, `/ui/events`, `/ui/demo` | required | Dashboard summary, SSE event feed, and demo action |
| `GET /v1/models` | required | Actually routable configured/discovered model catalogue |
| `GET /v1/nodes` | required | Live node registry; `models_meta` may contain model metadata/performance |
| `GET /v1/budget` | required | Per-key spend, limits, recent request counts, and the receipts ledger (zero-marginal share + cloud list-price counterfactual, estimates) |
| `GET /v1/pricing` | required | The configured prices behind `stoke_cost` |
| `GET /v1/cache` | required | Cache entry/hit counts |
| `GET /v1/routes` | required | Configured route profiles |
| `GET /v1/ttft` | required | Legacy tracker surface; not fed by the main request path, so do not treat it as populated provider telemetry |

CLI commands are split by binary: `stoke` serves the gateway and launches `stoke run
claude|codex`; `stoke-cli` provides `setup`, `init`, `serve`, `route`, `bench`, `models`,
`pricing`, `routes`, `login-claude`, `ledger`, and `version`. `stoke login-claude` is not
the implemented command; use the binary that owns the command (`stoke-cli login-claude`).

## Native audio endpoints

`src/audio.rs` serves `POST /v1/audio/transcriptions` (multipart) and `POST /v1/audio/speech`
(JSON). Order of operations, all before any provider traffic:

1. **Auth.** `require_auth` and the handler both validate the key. Audio paths answer in the
   OpenAI error shape, and a failed auth still writes a ledger row (key id `-`). Expired
   `[[keys]] expires_at` keys are rejected inside `Auth::validate`. Every endpoint funnels
   through that check, so a rotated key stops working everywhere at its expiry, with no restart.
2. **Scope.** `Config::key_allows_scope` is the single decision for every inference path. A key
   without `scopes` may use every endpoint its models support: text always, plus
   `audio.transcribe` / `audio.speech` when its `[apps.<app>]` lists models for that endpoint,
   so one app key serves chat, messages, responses and audio, selected by `model`. Keys with
   neither `app` nor `scopes` keep the legacy contract (text only). Explicit `scopes` are an
   exact restriction, and `require_auth` enforces `text` on the other inference paths.
   `realtime` is never implicit.
3. **Size.** `Content-Length` is checked against `max_upload_bytes`. The body is then read
   into memory while counting bytes (chunked uploads included), so oversize is `413` with no
   provider traffic. Nothing is spilled to disk. The handler reads the raw body stream, so
   axum's default body limit does not apply.
4. **Parse and resolve.** Stoke parses the multipart in memory, resolves the app alias,
   checks the app allowlist (`403 model_not_allowed`), and selects providers of type
   `openai`/`openai_compatible`/`stoke` whose `models` list the resolved model. The route's
   `allowed_tiers` and the hop guard apply. Unknown models are `400` and are never sent to a
   fallback provider. Media type is judged by extension/MIME (`415`).
5. **Limits and money.** Checked in this order: per-key/app concurrency, app requests per
   minute, the key's durable budget and RPM (`BudgetGuard::check` with no prompt hash, since
   audio is never hashed), and audio seconds per UTC day (summed from ledger rows). Then
   `unpriced = "refuse"` pricing admission and a budget hold sized from file size or input
   length.
6. **Dispatch.** Stoke forwards the original bytes, or replaces only the `model` part for an
   alias. Failover to the next provider for the same model happens only on connect failure,
   before any byte was sent. Transcription has a total timeout; speech has a first-byte timeout.
7. **Respond and settle.** The provider body and `Content-Type` are returned unchanged, plus
   `x-request-id` and `x-stoke-route`. SSE/speech streams pass through chunk by chunk, and a
   tap keeps only the last `usage` object. On completion (stream end or client disconnect),
   Stoke settles the hold from usage (tokens, else duration × `per_minute`, else characters ×
   `per_1m_chars`, else the conservative hold) and writes one `audio_requests` row:
   metadata only, never content. Provider 4xx keeps its status and `type`/`code` with a
   generic message, 5xx becomes `502`, a timeout becomes `504`.

Audio routes never run webhook/JS hooks, the response cache, coalescing or loop detection.
`[audio.<route>] audit_log = true` writes metadata-only JSONL lines. Configuration
reference: [docs/audio.md](docs/audio.md).

## Failure semantics

- **No auth configured:** fail closed. Without `STOKE_API_KEYS` and without
  `STOKE_DEV=1`, every endpoint except `/health` returns 401. There is no open default.
- **Budget exceeded / rate limited / loop tripped:** 429 with a human-readable reason,
  before any provider is contacted. These are refusals, not alerts.
- **Node dies before streaming starts:** connect-phase failover moves to the next
  ranked candidate; the failed attempt's in-flight guard drops and an error is recorded
  against the node.
- **Node dies mid-stream:** the client's SSE stream ends where the upstream died and
  the in-flight guard drops. There is no mid-stream replay — replaying after tokens
  have been delivered would duplicate output. The poll loop marks the node unhealthy on
  its next cycle, excluding it from new placements until it recovers.
- **All candidates fail:** 502 with the last provider error. The non-streaming path
  tries at most the top 3 ranked candidates; a 4xx from a provider stops failover early
  (a deterministic client error would replay identically) and is surfaced as the error.
- **No provider can serve the model:** 404 including the ranking explain list, so you
  can see exactly why each node was excluded.
- **Webhook plugin failures:** a failing `pre_request`/`prompt_filter` webhook blocks
  the request (fail closed on input control); a failing `post_response` webhook is
  logged and skipped (fail open on output transforms).
- **Unhealthy poll results:** the node's warm set and reported load are cleared and it
  is excluded from ranking until a poll succeeds again.

## Verifying this document

Two reproducible harnesses ship in the repo and exercise the behavior described here
against real processes:

- `scripts/smoke.sh` — discovery, warm-node placement, streaming in-flight accounting,
  failover, and health handling on a single gateway.
- `scripts/smoke_federation.sh` — two gateways configured in a deliberate A<->B cycle:
  inventory import over `/v1/nodes`, cross-gateway routing, the hop guard, and cycle
  safety.

## Remaining work (not built or not evidenced as published)

These do not exist in the code today and nothing above claims them:

- General alias/model-mapping UX beyond explicit discovered/configured aliases, and broader
  server-tool coverage. The Messages endpoint and narrow bridges are shipped.
- Homebrew formula and a published container image (a `Dockerfile` builds one today, but
  publication is not evidenced here).
- Per-key loop-detection thresholds via config (per-key budgets and rate limits already
  ship in the `[[keys]]` table; loop thresholds are still global constants).
- Quota-aware cloud escalation and degrade-to-local policy actions.
- Per-tenant usage entitlement enforcement.
- Published enforcement benchmarks (overhead, time-to-trip, false-positive rate).
- OpenTelemetry traces and Prometheus metrics.

For the complete activation/auth/provider/gate/proof matrix, see
[`docs/capability-matrix.md`](docs/capability-matrix.md). The source contains helper
implementations that are not gateway capabilities: `parallel_vote` and `deliberation` are
not selected by main dispatch; `test_vote` and `cascade_test` are explicitly refused.

## Security integration (2026-11-09)

Finite-budget requests support single routing with one upstream attempt. Other routing
patterns require an unlimited key; this avoids guessing a bound for loser races, retries,
generated deliberation prompts or provider fan-out. Text reservations include the full
serialized request and framing overhead, and omitted output bounds are enforced upstream.
Media and hosted/remote content on metered finite keys are refused. JSON and stream paths
own and settle exactly one reservation; uncertain usage settles at least its hold, while
valid final counts (including zero) settle measured cost. Dispatched errors retain the
conservative hold; pre-dispatch refusals cancel it.

RouteProfile budget/rate fields remain deserializable for explicit migration errors:
nonzero values fail validation and direct operators to `[[keys]]`. Global hooks cannot be
enforced on native APIs or their bridge aliases, so these paths refuse them before token
resolution or dispatch. Chat requires successful JS startup/handlers and strict webhook
output responses; protected streaming is refused. Route built-ins remain scoped to their
route.

All `/ui` routes/assets/SSE require `STOKE_ADMIN_KEY` (or explicit unauthenticated local
dev mode), distinct from inference authentication. `/mcp` requires an admin credential
even in dev mode (`[mcp]`, `[admin]`; see `docs/mcp.md`). Demo calls require a separate
`x-stoke-key` and never reuse the operator password. Tenant budget API rows are
caller-scoped and global aggregate receipts are withheld.
