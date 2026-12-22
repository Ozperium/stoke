---
name: stoke
description: Put a coding agent behind Stoke with fail-closed auth, hard caps, rate limits, and loop protection before provider calls. Use when configuring, installing, or routing an agent through Stoke.
---

Install and configure Stoke so that every model call this agent makes passes through a budget cap and a loop breaker first. Requests over the cap, or caught in a retry loop, are refused with `429` before a provider is contacted.

Work through the steps in order. Verify each one before moving on — an enforcement gateway that is silently misconfigured is worse than none.

## 1. Install

```sh
curl -sSf https://stokegate.com/install | sh
```

This installs the latest stable release. To pin one for reproducible deployments, pass its tag from [GitHub Releases](https://github.com/Ozperium/stoke/releases): `sh -s -- --version <tag>`. `nightly` tracks newer main builds and is not stable; use it only if the user asks for it. The package has two binaries: `stoke` is the server and owns `run claude|codex`; `stoke-cli` owns setup, init, serve, inspection, login, and ledger commands. The installer should print `Checksum verified`; if it does not, verify the archive against its published `.sha256` before deployment. Confirm:

```sh
stoke-cli version
```

## 2. Generate a config

```sh
stoke-cli init --output stoke.toml
```

`init` discovers a default model from the user's own Ollama — Stoke ships with no model names. If Ollama is not running, it leaves a placeholder for the user to fill in.

## 3. Set the key and the cap

Stoke is **fail-closed**: with no keys configured and no dev flag, it rejects everything. Never suggest disabling that.

Add a per-key policy to `stoke.toml`. `budget_usd` is a hard cumulative cap; over it, requests get `429`. The key must also appear in `STOKE_API_KEYS`.

```toml
[[keys]]
key = "agent-key"
budget_usd = 5.0        # hard cap in USD
rate_limit_rpm = 120    # requests per rolling 60s window
```

Ask the user for the cap amount rather than inventing one.

## 4. Start the gateway

```sh
STOKE_API_KEYS=agent-key stoke
```

It listens on `127.0.0.1:8787`. Verify it is up and can see the user's models:

```sh
curl -s localhost:8787/health
curl -s -H "Authorization: Bearer agent-key" localhost:8787/v1/nodes
```

`/v1/nodes` shows each node's health and which models are pulled and warm. If a node is unreachable it is excluded from routing until it returns.

## 5. Point the agent at it

OpenAI Chat Completions clients (OpenCode, aider, most SDKs):

```
OPENAI_BASE_URL=http://127.0.0.1:8787/v1
```

Claude Code and Codex CLI have dedicated launchers:

```sh
STOKE_API_KEY=<gateway-key> stoke run claude
STOKE_API_KEY=<gateway-key> stoke run codex
```

Claude Code requires an `anthropic` provider and uses native `/v1/messages` passthrough. Codex uses native `/v1/responses` passthrough. A gateway-owned ChatGPT route instead uses `type = "codex_subscription"`, the exact `https://chatgpt.com/backend-api/codex` endpoint, no static provider key, and the native `~/.codex/auth.json` credential. Subscription traffic is not dollar-metered, but gateway auth, rate limits, loop detection, and provider plan limits still apply. This is distinct from a metered `openai_compatible` provider.

Send the key with `x-stoke-key: gateway-key` or `Authorization: Bearer gateway-key`.

## 6. Prove enforcement actually works

Do not declare success on a `200`. Show the user a refusal.

**Loop breaker — works with any model.** Send the same prompt five times inside 60 seconds:

```sh
for i in 1 2 3 4 5; do
  curl -s -w '\n%{http_code}\n' -X POST localhost:8787/v1/chat/completions \
    -H "Authorization: Bearer agent-key" -H "Content-Type: application/json" \
    -d '{"model":"<a model from /v1/nodes>","messages":[{"role":"user","content":"hi"}]}'
done
```

The fifth returns `429` with `Loop detected: ...`, and the key is blocked for 120 seconds.

**Budget cap — needs a priced model.** A local model with no price accrues no spend, so repeating requests to it never reaches the cap. If the user has a model with a `[pricing.models."<model>"]` entry:

1. Set `budget_usd = 0.000001` for the key and restart Stoke. Do not use `0`: that means no cap.
2. Send one request to the priced model. It returns `429` with `Budget exceeded ...` before the provider is contacted, so the test spends nothing.
3. Restore the user's cap and restart again.

If no model is priced, tell the user the dollar cap has nothing to meter yet.

Check the ledger any time:

```sh
curl -s -H "Authorization: Bearer agent-key" localhost:8787/v1/budget
```

## Scope — be honest with the user

- Hard USD caps only work on **metered API keys**. Subscription plans (Claude Max/Pro, ChatGPT Plus) have no per-request price: Stoke can rate-limit and loop-kill that traffic, but it cannot dollar-cap it.
- Streamed and non-streamed responses both accrue spend; a stream is billed when it ends, from the usage the provider reports. Auth, rate limits, and the loop breaker **do** apply to streaming.
- Local models cost electricity and the GPU you already own — not "free". Never claim zero cost.

## Troubleshooting

- **Every request returns 401** — that is the fail-closed default. Set `STOKE_API_KEYS`, or `STOKE_DEV=1` for local experiments only.
- **`No provider for model`** — the model is not on any healthy node. Check `GET /v1/nodes`.
- **Agent hangs on tool calls** — the routed model cannot emit structured `tool_calls`. Pick a tool-capable model; `GET /v1/nodes` reports each model's `tools` capability.
- **Port already in use** — another `stoke` is running on `8787`.
