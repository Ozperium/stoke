# Stoke

**A self-hosted gateway for controlling model traffic: hard budget caps, loop detection, and local-first routing.**

Latest stable release: [`v0.2.7`](https://github.com/Ozperium/stoke/releases/tag/v0.2.7) (adds [daily visitor budgets](docs/visitors.md) and prompt-cache-friendly Responses requests; `v0.2.6` added the `/mcp` management endpoint). Published availability is recorded in [GitHub Releases](https://github.com/Ozperium/stoke/releases); a source checkout alone is not a published binary. MIT licensed. Stoke ships no models or provider credits.

## Why

Coding agents on metered API keys fail expensively: they retry, loop, and fan out, and billing alerts fire hours after the money is gone. Observability tools tell you what happened. Stoke sits in the request path and decides what happens: requests over a budget cap or caught in a loop are **refused before any provider is called**, not reported afterwards.

Enforce, don't just observe.

## What it does today

Everything below is implemented in this checkout; the proof column in the capability matrix records the relevant source/tests/smokes. Runtime availability still depends on your provider configuration. Anything not implemented or not gateway-selectable is explicitly marked.

### Enforcement primitives

- **[Visitor budgets](docs/visitors.md)** — a trusted application key can grant each visitor a daily action allowance, with a bounded number of gateway calls per action. Optional local storage preserves these counts across restarts.
- **Hard budget caps** — per-API-key spend limits in USD, configured per key in a `[[keys]]` TOML table (each key must also be listed in `STOKE_API_KEYS`) and checked at the request path before any provider call. Over the limit, the request is refused with `429 Budget exceeded`, not alerted on. Streamed responses accrue spend too, read from the provider's own usage report as the stream passes.
- **Rate limiting** — per-key requests-per-minute cap over a sliding 60-second window, set in the same `[[keys]]` table. Enforced on all traffic, streaming included.
- **Loop detection (circuit breaker)** — exact prompt-hash matching plus optional semantic similarity (embedding cosine). 5 similar requests from one key within 60 seconds blocks that key for 120 seconds, with a reason in the error. It runs on all traffic, streaming included. Thresholds are global constants today; per-key tuning is on the roadmap.

### Node-aware routing

A background registry polls each pollable Ollama node's `/api/tags` (models pulled) and `/api/ps` (models loaded in RAM). Placement prefers warm nodes, balances by live in-flight count, breaks ties with latency EWMA, fails over automatically, and excludes unreachable nodes. Streaming requests count as in-flight for their entire lifetime. Per-model stream performance is recorded for routing and federation metadata; the legacy `/v1/ttft` tracker is scaffolding and is not a populated provider-telemetry claim. Context windows and tool-calling capability come from `/api/show`.

Non-streaming responses carry a `stoke_route` field explaining the decision — the chosen node and why every candidate ranked where it did. For streamed requests the same placement is logged and visible via `GET /v1/nodes`. Routing decisions are always inspectable.

### Three-node topology

Stoke keeps the client endpoint stable while its registry discovers model inventory, warm state, health, load, and measured performance from configured capacity. The same pattern scales from one local Ollama to multiple local or federated nodes:

```toml
# gateway receiving client traffic
[[providers]]
name = "ollama-local"
type = "openai_compatible"
base_url = "http://127.0.0.1:11434/v1"
tier = "local"

[[providers]]
name = "gpu-west"
type = "openai_compatible"
base_url = "http://192.168.1.40:11434/v1"
tier = "remote"
models = ["coder-35b"]

[[providers]]
name = "cpu-east"
type = "openai_compatible"
base_url = "http://192.168.1.41:11434/v1"
tier = "remote"
models = ["chat-8b"]

# A federated Stoke is configured the same way, with richer /v1/nodes state.
[[providers]]
name = "studio"
type = "stoke"
base_url = "http://192.168.1.33:8787/v1"
api_key_env = "STUDIO_STOKE_KEY"
tier = "remote"
```

Clients continue to use `OPENAI_BASE_URL=http://localhost:8787/v1`. Stoke polls `GET /v1/nodes`, filters by route policy, prefers eligible warm capacity, and fails over when a node becomes unavailable. Clients do not maintain a topology map.

The authenticated node view is concrete JSON, not a health-only ping:

```json
{
  "nodes": [{
    "name": "gpu-west", "tier": "remote", "healthy": true,
    "models": ["coder-35b"], "warm_models": ["coder-35b"],
    "in_flight": 0, "latency_ewma_ms": 2100
  }]
}
```


Send `"model": "auto"` (or pick it in your agent's model list) and Stoke scores every eligible (model, node) candidate on **estimated cost, predicted latency (from measured stats), and your stated preference order**, then picks. `auto-cheap` weights spend down; `auto-fast` weights speed. Candidates come only from your config and your discovered nodes — Stoke ships with zero model names.

```toml
[auto_route]
fast = "your-small-model"                      # chat + fallback
coder = ["your-35b-coder", "your-8b-coder"]    # ordered: first = preference,
                                               # alternates the optimizer may take
reasoner = "your-reasoning-model"
long_context = "your-128k-model"
quality = "your-cloud-model"                   # quality-mode target + receipts baseline
hedge = true                                   # race small prompts across idle machines
```

Hard fit exclusions, not vibes: prompts that exceed a model's context window, or `tools` requests aimed at models that can't emit structured `tool_calls`, are ruled out with the reason on the receipt.

Every auto response carries the receipt — chosen candidate, every alternative and why it lost, and an honest counterfactual (the *list price* your configured `quality` model would have charged; an estimate, never a quality claim):

```json
"stoke_route": { "node": "studio", "auto": {
  "mode": "auto", "class": "Code",
  "chosen":    { "model": "your-35b-coder", "node": "studio", "warm": true,
                 "est_cost_usd": 0.0, "predicted_ms": 2100 },
  "not_taken": [{ "model": "your-8b-coder", "node": "macbook", "warm": false,
                  "est_cost_usd": 0.0, "predicted_ms": 9800 }],
  "counterfactual_usd_est": 0.0214
}}
```

`GET /v1/budget` aggregates the ledger: total requests, the share served at zero marginal cost, and the cumulative cloud list-price counterfactual.

### Hedged dispatch

Opt-in (`hedge = true`): a small prompt whose model sits on two zero-marginal nodes is fired at **both** — first past prefill wins, the loser's connection drops. Your idle machines race for you; duplicate local compute buys tail latency. Cloud nodes are never hedged, so it can't double a bill.

### Federation

One Stoke can front another — a provider of `type = "stoke"`:

```toml
[[providers]]
name = "studio"
type = "stoke"
base_url = "http://192.168.1.20:8787/v1"
api_key_env = "STUDIO_STOKE_KEY"
tier = "remote"
```

The peer's model inventory, warm state, live load, and available `models_meta` are imported via its `/v1/nodes`. Forwarded requests carry an `x-stoke-hop` header and federation depth is exactly one hop: a deliberate A↔B cycle cannot loop. Treat measured performance as an internal routing signal, not a published latency promise.

The practical win: Ollama on each machine stays bound to `127.0.0.1`. Stoke is the only network-facing door, and it requires auth.

### Fail-closed auth

No API keys configured and no dev flag means **all** requests are rejected — misconfiguration fails closed, not open. Every endpoint except `/health` requires a bearer key, status endpoints included: model inventory and load are reconnaissance data. Federation polling authenticates too.

Because prompts route to your own machines by default, they never leave your infrastructure — data residency by architecture, not by contract.

### Also in the box

- **Response cache** — exact identity is scoped to the caller and named route, and includes the resolved model plus the complete effective request. The release policy applies only to eligible non-streaming `single` routes; route TTL is capped by the existing global retention and expired entries are lazily removed. It is reuse, not secure erasure, and is not a claim about Responses caching.
- **Bounded exact coalescing** — an explicitly enabled named route can let concurrent identical cold requests share one provider execution. The registry stores notification state, not response bodies; followers wait at most five seconds, then re-read the cache or dispatch normally. A coalesced decision has follower visibility, while budget/cost receipts remain at dispatch level.
- **Validated retry hints** — eligible upstream `Retry-After` and `x-should-retry` values are propagated to clients only when their syntax is valid and unambiguous. This is client-facing metadata, not a new internal failover policy.
- **Cost tracking** — non-streaming responses carry a `stoke_cost` field, and both streamed and non-streamed responses record their spend per key, including every call a fan-out pattern makes. Streamed spend is read from the provider's own usage report as the stream passes; if a metered provider reports none, Stoke bills an estimate and says so (`estimated_usd` in `/v1/budget`) rather than booking $0. Prices come from `[pricing.models]` in your config — Stoke ships none, and refuses to serve a model it cannot price on a metered provider rather than meter it at $0. Before dispatching, Stoke holds the most a request could cost against the key's cap and refuses it if the hold would not fit, so concurrent streams cannot overshoot while none of them has been charged yet. `/v1/budget` shows per-key spend, held money, and the configured prices are at `/v1/pricing`. Finite-budget keys support single routing with one dispatch attempt; multi-call routing requires an explicitly unlimited key.
- **Route profiles** — multiple endpoints, each with its own model, routing pattern, plugin chain, and optional `allowed_tiers` egress allowlist. A route set to `["local", "remote"]` refuses cloud fallback before any provider is called.
- **Plugins** — webhook hooks (`pre_request`, `prompt_filter`, `post_response`) in any language; JS/TS plugins behind a compile-time feature flag (`--features js-plugins`); built-in PII redaction and JSONL audit log.
- **OpenAI-compatible** — `/v1/chat/completions` passthrough including SSE streaming and `tool_calls`. Works with any OpenAI-compatible client or agent.

The server release binary is approximately 5.5 MB in the referenced build; the package also ships a separate `stoke-cli` companion binary. Both use TOML config and default to port 8787. No runtime Python dependency is required for the core gateway.

### Crash recovery for the durable budget ledger

Budget spend and in-flight holds live in a SQLite ledger (ADR 0001) and survive
crashes and restarts — a hold written before a provider call stays open until it
is converted to spend or reconciled by an operator. Inspect it and reconcile it
after a crash:

```bash
stoke ledger status             # full key IDs, durable spend, open holds, estimates
stoke ledger reconcile <key_id> # charge a key's unresolved crash holds as real spend
```

Stop **every gateway using the ledger** before reconciling, including older
versions that do not participate in locking. Current gateways hold a shared
lock, and reconciliation requires an exclusive lock. Keep the `<ledger>.lock`
file in place; do not remove or replace it while any gateway or ledger command
is running. Use the same database on a local filesystem, not hard-linked copies.

The ledger path follows the gateway's: `STOKE_LEDGER_PATH`, else
`~/.stoke/ledger.db`. Unresolved holds keep counting against the key until
reconciled. Back up the entire ledger, including its installation salt. Stoke
initializes a newly created ledger file only; it will not initialize an existing
empty file or silently replace an invalid configured path. Startup
refuses an established ledger with a missing or invalid salt instead of
assigning new IDs to its keys.

## Quickstart

The product boundary and the answer to “where do the models come from?” are recorded in [`docs/control-plane-positioning.md`](docs/control-plane-positioning.md). Stoke is a control plane for capacity you attach; it does not ship a hidden model catalogue or provider credits.

The installer downloads the latest stable release from GitHub Releases and checks the archive against its published `.sha256` when a SHA-256 tool is available. The rolling `nightly` channel is a prerelease, not stable.

```bash
curl -sSf https://stokegate.com/install | sh
```

To pin a release for reproducible deployments, pass its tag: `sh -s -- --version v0.2.7`.

For main/nightly behavior, use the explicit `--version nightly` channel. To build the checked-out source yourself:

```bash
git clone https://github.com/Ozperium/stoke.git
cd stoke
cargo build --release
```

```bash
# Guided local setup: discovers Ollama, writes stoke.toml and a protected .env
stoke-cli setup

# Load the generated key and start the gateway
set -a; . ./.env; set +a
stoke-cli serve
```

`stoke-cli setup` defaults to localhost and local Ollama. Use `stoke-cli setup --bind-all` only when serving a LAN, and keep the generated bearer key enabled.

For a fully manual configuration, use this minimal `stoke.toml` for a single local Ollama:

```toml
routing = "single"
default_model = "<model-id-from-your-Ollama>"

[server]
host = "127.0.0.1"
port = 8787

[[providers]]
name = "local"
base_url = "http://127.0.0.1:11434/v1"
tier = "local"
```

(`stoke.example.toml` in the repo shows the full surface.)

Stoke is fail-closed: it serves nothing until you either set keys or explicitly opt into dev mode.

```bash
# real use: comma-separated bearer keys
STOKE_API_KEYS=stk-mykey ./target/release/stoke

# local development only: anonymous access
STOKE_DEV=1 ./target/release/stoke
```

Talk to it:

```bash
curl http://localhost:8787/v1/chat/completions \
  -H "Authorization: Bearer stk-mykey" \
  -H "Content-Type: application/json" \
  -d '{"model": "<model-id-from-your-Ollama>", "messages": [{"role": "user", "content": "Say hello."}]}'
```

Point your agent at it — any OpenAI-compatible client works by setting the base URL. OpenCode is verified end-to-end: configure an OpenAI-compatible provider with

```
base_url = http://localhost:8787/v1
api_key  = stk-mykey
```

and every request your agent makes now passes through budget caps, rate limits, and the loop breaker first.

**Claude Code** speaks the Anthropic Messages API. Add an Anthropic upstream provider:

```toml
[[providers]]
name = "anthropic"
type = "anthropic"
base_url = "https://api.anthropic.com"
api_key_env = "ANTHROPIC_API_KEY"
tier = "cloud"
```

Then launch Claude Code with the gateway environment isolated from the upstream key:

```bash
STOKE_API_KEY=stk-mykey stoke run claude
# Forward Claude arguments after --:
STOKE_API_KEY=stk-mykey stoke run claude -- --print "Review this repository"
```

`stoke run claude` sets `ANTHROPIC_BASE_URL` and `ANTHROPIC_AUTH_TOKEN` for the child process and removes `ANTHROPIC_API_KEY` from that child. The separately running Stoke server keeps the real upstream credential. `POST /v1/messages` runs auth, budget, rate, and loop enforcement, then forwards the request and Claude Code's `anthropic-*` feature headers to Anthropic.

**Running Claude Code against local or Codex models (alias bridge).** `/v1/messages` accepts explicit aliases: `claude-stoke-codex--<model>` dispatches to a configured `codex_subscription` provider over the Responses API, and `claude-stoke-local--<provider>--<model>` translates Messages into chat completions for an `openai_compatible` provider on tier `local`. `GET /v1/models` lists the aliases it will actually route — catalog and dispatch share the same admission gates. Model IDs come from config or live discovery; Stoke ships no model names.

**Codex CLI** uses OpenAI's Responses API. Configure an OpenAI upstream provider and list the Codex model it may use, then run:

```bash
STOKE_API_KEY=stk-mykey stoke run codex
# Non-interactive example:
STOKE_API_KEY=stk-mykey stoke run codex -- exec "Review this repository"
```

The launcher injects a temporary Codex custom provider with `wire_api = "responses"`, points it at Stoke, disables the WebSocket transport, and keeps the client key in `STOKE_API_KEY` rather than argv. Stoke forwards `POST /v1/responses` without translating its request, response, reasoning, tool-call, or SSE event shapes. For native Codex subscription traffic, Stoke can own the credential loaded from the native login at `~/.codex/auth.json` and send it only to the configured first-party Codex endpoint; see the reproducible [Codex + Ollama guide](docs/guides/use-codex-and-ollama-with-stoke.md). Explicit client OAuth remains supported when the client sends it separately. This path does not turn a subscription into per-token USD spend or imply a plan-limit bypass.

**Native ChatGPT/Codex desktop app (macOS).** The desktop app (`ChatGPT.app`, bundle `com.openai.codex`) reads the same `~/.codex/config.toml` as the Codex CLI, so one config serves both — the workflow below is app-first. In `stoke.toml`, add the commented `codex_subscription` provider shown in [`stoke.example.toml`](stoke.example.toml), then put this in `~/.codex/config.toml`:

```toml
model_provider = "stoke"

[model_providers.stoke]
name = "Stoke"
base_url = "http://127.0.0.1:8787/v1"
wire_api = "responses"
requires_openai_auth = true
supports_websockets = false
env_http_headers = { "x-stoke-key" = "STOKE_API_KEY" }
```

Fully quit and reopen the app so it picks up the config, then start a **new** task — a running task keeps its old provider. The app keeps its normal ChatGPT subscription login; Stoke consumes the `x-stoke-key` header for its own enforcement. If the app cannot see `STOKE_API_KEY` in its environment, the desktop app may load it from an owner-only `~/.codex/.env` — create that file with only the variable, readable by your user alone.

What Stoke does with the subscription credential: ChatGPT OAuth/account identity is forwarded **only** for the `codex_subscription` provider, and only to the exact first-party ChatGPT endpoint (`https://chatgpt.com/backend-api/codex`, HTTPS, redirects disabled). That identity is stripped from requests to Ollama and every other provider. Subscription traffic has no per-request price, so it is **not** reported as API-dollar spend in `stoke_cost` or the budget ledger; rate limiting and loop detection still apply to it.

**Claude subscription with opt-in fallback.** A `claude_subscription` provider bills the operator's flat Claude plan (OAuth held by Stoke, exact `api.anthropic.com` destination, redirects disabled). When the plan refuses traffic with a qualified limit error (429/503 plus `usage_limit_reached`/`rate_limit_error`/`overloaded_error`), Stoke can fall back to a named `codex_subscription` provider or to `openai_compatible` tier-`local` providers — off by default, enabled per config:

```toml
[subscription_fallback]
enabled = true
codex_provider = "chatgpt"
allow_local = true
```

A successful fallback is disclosed with `x-stoke-fallback-from`, `x-stoke-fallback-model`, and `x-stoke-node` headers. Dollars a local fallback may spend belong to the caller: the same pricing gate and budget hold the direct path runs apply before any upstream call, and spend is recorded on the caller's key.

To swap the desktop app onto a local model instead, set top-level `model = "<your-local-model>"` in the same `~/.codex/config.toml` and configure that model under a regular local Ollama provider in `stoke.toml`; no protocol translation is needed when Ollama supports `/v1/responses`.

Note: native Claude Desktop cannot forward claude.ai subscription OAuth to third-party inference, so there is no equivalent desktop path for Claude.

## Multi-machine setup

Two machines, direct: point Stoke at both Ollamas. The remote Ollama must listen on the LAN for this variant.

```toml
[[providers]]
name = "macbook"
base_url = "http://127.0.0.1:11434/v1"
tier = "local"

[[providers]]
name = "studio"
base_url = "http://192.168.1.20:11434/v1"
tier = "remote"
models = ["<model-id-from-your-Ollama>", "llama3.3", "gemma4:e4b-mlx"]
```

The registry polls both nodes and places each request on whichever machine has the model warm and the least load.

**Federation alternative** (preferred if you don't want Ollama exposed on the network): run a Stoke on the second machine too, keep its Ollama on `127.0.0.1`, and front it with a `type = "stoke"` provider as shown above. You get the same warm/load-aware placement — the peer reports its state through `/v1/nodes` — with auth at the only open port.

## Endpoints

| Endpoint | What it returns |
|---|---|
| `GET /health` | Liveness. The only endpoint that does not require auth. |
| `GET /ui` | Embedded live control room: budget state, node health, and a real-time enforcement decision feed. In authenticated mode, use the browser's Basic Auth prompt with any username and a Stoke API key as the password. |
| `POST /ui/demo` | Runs five real, repeated requests through Stoke so the live feed visibly shows allowed/cache decisions followed by loop enforcement. |
| `POST /v1/chat/completions` | OpenAI-compatible chat, streaming and `tool_calls` included; non-streaming responses carry `stoke_cost` and `stoke_route` (for streams, placement is in the logs and on `/v1/nodes`). |
| `POST /v1/messages` | Anthropic Messages API — enforced passthrough to a configured `anthropic` provider, including safe `anthropic-*` and `x-claude-code-*` feature headers. Used by `stoke run claude`; cost is in `x-stoke-cost`. |
| `POST /v1/responses` | OpenAI Responses API — native JSON/SSE passthrough to a configured OpenAI-compatible provider. Used by `stoke run codex`; same auth/budget/rate/loop enforcement, with measured stream usage charged when the stream closes. |
| `POST /v1/audio/transcriptions` | OpenAI audio transcription (multipart). The body is forwarded byte-for-byte; JSON, text, SRT/VTT or SSE (`stream=true`) is returned unchanged. Allowed for a key whose app lists a transcription model (or with an explicit `audio.transcribe` scope). See [native audio](docs/audio.md). |
| `POST /v1/audio/speech` | OpenAI text-to-speech. Provider audio bytes (or SSE) are streamed with the provider's `Content-Type`. Allowed for a key whose app lists a speech model (or with an explicit `audio.speech` scope). |
| `GET /v1/models` | Models declared in provider config, per provider (live per-node inventory is on `/v1/nodes`). |
| `GET /v1/nodes` | Live node registry: health, pulled/warm models, in-flight counts, latency EWMA. |
| `GET /v1/budget` | Per-key spend, limits, recent activity, and the receipts ledger (zero-marginal share, cloud list-price counterfactual). |
| `GET /v1/cache` | Cache statistics (exact + semantic layers). |
| `GET /v1/pricing` | The pricing table used for cost calculation. |
| `GET /v1/routes` | Configured route profiles. |
| `POST /mcp` | MCP management endpoint for agents (protocol 2026-07-28 and 2025-era clients). Admin credential only; app keys get `403`. See [agent management](#agent-management-mcp). |

### Native audio

`/v1/audio/transcriptions` and `/v1/audio/speech` run on the same foundations as the text endpoints, with stricter privacy rules:

- **Privacy.** Audio, transcripts and speech input are held in memory only. They are never written to disk, logged, cached, coalesced or hashed. Webhook and JS hooks do not run on these routes.
- **One key for text and audio.** A key bound to an app (`[[keys]] app = "..."`) calls chat, messages, responses *and* the audio endpoints its app has models for; the request's `model` field picks the model. Optional `scopes` narrow a key to exactly the listed endpoints. Keys with neither `app` nor `scopes` keep their text-only behaviour.
- **Apps.** Keys can be bound to an app (`[apps.<name>]`) that has per-endpoint model allowlists and aliases, so the model can be switched without redeploying the client.
- **Key rotation.** Two keys can be valid at once. The old key gets `expires_at` and is rejected from that instant, with no restart.
- **Metering.** Every request, including failed ones, writes a metadata-only row to the durable ledger (`audio_requests`).
- **Limits.** Uploads over the limit get `413` before any provider traffic. Concurrency, requests per minute and audio seconds per day can be capped per key and per app.

Configuration, pricing, errors and limits: [docs/audio.md](docs/audio.md). Proof: `./scripts/smoke_audio.sh`.

### Agent management (MCP)

An agent can manage the gateway over the [Model Context Protocol](https://modelcontextprotocol.io/): `POST /mcp` (Streamable HTTP) or `stoke-cli mcp` (stdio, forwarding to the same endpoint).

- **Protocol.** Revision 2026-07-28 (stateless, `server/discover`, `Mcp-Method`/`Mcp-Name` headers) and the initialize-based 2025-11-25/2025-06-18/2025-03-26 revisions on the same endpoint. Checked against the official MCP Python SDK v2 in both eras.
- **Auth.** A separate admin credential: `STOKE_ADMIN_KEY` (read + write), `STOKE_ADMIN_READ_KEY` (read only) or `[admin] keys` (SHA-256 digests). No credential → `401`; an app key → `403`. Served only on loopback binds unless `[mcp] allow_non_loopback = true`.
- **Tools.** `status`, `list_models`, `list_routes`, `budget`, `usage`, `list_apps_and_keys` (read); `create_key`, `revoke_key`, `set_app_models` (write). No tool returns secrets or request content.
- **Changes.** Created keys and app model overrides are stored digest-only in `stoke.managed.json` (atomic writes, `0600`) and apply to the next request without a restart. `stoke.toml` and the budget ledger are never modified; TOML keys are read-only here. Each change is appended to an audit log without secrets.

Details: [docs/mcp.md](docs/mcp.md). Proof: `python3 scripts/smoke_mcp.py`.

## Scope: what Stoke cannot do

Subscription traffic (e.g. Claude Max/Pro seats) is quota-world, not dollar-world — there is no per-request price to meter, so Stoke cannot dollar-cap it. It can still rate-limit it and kill loops in it. Budget caps in USD apply to metered API traffic, where a request has a price.

## Stable and nightly scope

The [`v0.2.3` security release notes](docs/releases/v0.2.3.md) describe the security migration below; later releases are listed in [GitHub Releases](https://github.com/Ozperium/stoke/releases), and each published release manifest identifies its exact source revision. Nightly remains a separate prerelease channel. Model IDs are discovered or explicitly configured; Stoke ships no model defaults. Cache identity/policy, bounded exact coalescing, validated retry hints, native Responses/Codex authentication, and optional Headroom are documented source capabilities, but verify the target artifact before deployment. Headroom is disabled by default and only filters eligible Responses function outputs; it does not compress streamed responses or promise general savings. See the [optional Headroom guide](docs/guides/optional-headroom.md).

Security-release migration: configure `STOKE_ADMIN_KEY` separately from `STOKE_API_KEYS` for the operator dashboard (`/ui`, including its event stream). Inference keys no longer grant that global view; dashboard demo inference additionally requires an explicit `x-stoke-key`. Nonzero route `budget_usd`/`rate_limit` settings are rejected rather than silently ignored; move these policies to `[[keys]]` (`budget_usd`, `rate_limit_rpm`). Metered finite-budget keys use single routing and enforced output limits; unsupported media/remote-content workloads or mandatory policy paths fail closed. Pattern-based PII redaction remains opt-in and route-scoped, not comprehensive DLP.

## Verification

Claims above are runnable, not asserted:

```bash
cargo test                       # unit + integration tests
./scripts/smoke_responses.sh     # Responses JSON/SSE passthrough and Codex headers
./scripts/smoke_audio.sh         # audio transcription/speech: byte-identical forwarding,
                                 # 413 before upstream, scopes/expiry, privacy grep, ledger rows
./scripts/smoke_client_run.sh    # Claude Code/Codex launcher environment and argv
python3 scripts/smoke_mcp.py     # /mcp: auth (401/403), both protocol eras, create key ->
                                 # /v1/responses -> restart -> revoke -> 401, stdio bridge
./scripts/smoke.sh               # mocks two Ollama nodes: proves discovery, warm-first
                                 # placement, streaming in-flight accounting, failover
                                 # when the warm node dies, and health-based exclusion
./scripts/smoke_federation.sh    # two real gateways in a deliberate A<->B cycle: proves
                                 # fail-closed auth, inventory import, cross-gateway
                                 # routing, the hop guard, and cycle safety
```

Both smoke scripts need only `python3`, `curl`, and `cargo`; no Ollama required.

## Remaining work (not shipped)

Planned, not built. Nothing here is a current-feature claim.

- General model-mapping UX beyond explicit aliases and broader server-tool coverage.
- Homebrew formula and a published container image (a Dockerfile exists; publication is not evidenced here).
- [ ] Per-key loop-detection thresholds in TOML (budget caps and rate limits are already configured per key today)
- [ ] Per-tenant usage entitlement enforcement (per-customer caps for AI products — if you need this, open an issue and talk to us)
- [ ] Enforcement benchmark harness with published p99 overhead, time-to-trip, and false-positive rates
- [ ] OpenTelemetry traces and Prometheus metrics

See the [supported capability and protocol matrix](docs/capability-matrix.md) for the current boundary, activation, auth, gates, caveats, and proof commands. Do not infer shipped capability from research names such as `parallel_vote`, `deliberation`, `test_vote`, or `cascade_test`: the first two are not selected by the gateway dispatcher, and the latter two are refused.

## Stoke and LiteLLM

If you need a gateway that speaks to dozens of providers, lives in a Python ecosystem, and comes with mature observability integrations and a large community, use LiteLLM — it is good at that and further along. Stoke is a different shape: a single enforcing binary you put in front of your own machines, with hard refusal semantics (budget, loops, fail-closed auth) and node-aware placement across local GPUs as the core, not an add-on. Small surface, no runtime dependencies, routing decisions explained in the response (and always inspectable via `/v1/nodes`). If your problem is "stop my agents from spending money and keep prompts on my hardware," that is the problem Stoke is built for.

## For agents

Stoke's users are agents, so it's built to be agent-legible:

- [`AGENTS.md`](AGENTS.md) — how to build, test, and change this repo, and the invariants that must hold.
- [`skills/stoke/SKILL.md`](skills/stoke/SKILL.md) — a runnable procedure for an agent to put itself behind Stoke.
- [`llms.txt`](https://stokegate.com/llms.txt) — a machine-readable summary of what Stoke is and how to use it.

## Contributing

Issues and PRs welcome — the smoke scripts are the fastest way to see the whole system run, and `ARCHITECTURE.md` maps the modules. Keep claims in docs verifiable; that rule is enforced in review (see [`AGENTS.md`](AGENTS.md)).

## License

MIT. The data plane is MIT forever.

---

**[stokegate.com](https://stokegate.com)** · [github.com/Ozperium/stoke](https://github.com/Ozperium/stoke)
