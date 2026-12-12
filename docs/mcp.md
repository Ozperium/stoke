# MCP management endpoint

Stoke exposes its management surface as a [Model Context Protocol](https://modelcontextprotocol.io/)
server so an agent can inspect and manage the local gateway: status, models, routes, budget,
usage, apps and keys.

- **Endpoint:** `POST /mcp` on the gateway listener (Streamable HTTP, JSON responses).
- **stdio:** `stoke-cli mcp` — a stdio transport that forwards to the running gateway's `/mcp`,
  so both transports share one implementation, one auth check and one audit log.
- **Protocol:** revision **2026-07-28** (stateless: no `initialize`, per-request `_meta`,
  `server/discover`, `Mcp-Method`/`Mcp-Name` headers, `resultType` on results) **and** the
  initialize-based revisions **2025-11-25 / 2025-06-18 / 2025-03-26**, on the same endpoint.
- **Auth:** a dedicated admin credential. Ordinary app keys are refused with `403`.

## Enable it

```sh
# A separate secret: never one of STOKE_API_KEYS.
export STOKE_ADMIN_KEY="$(openssl rand -hex 32)"
stoke
```

`/mcp` is served only when `[server] host` is a loopback address (`127.0.0.1`, `::1`,
`localhost`) unless you set `[mcp] allow_non_loopback = true`. It always requires an admin
credential — `STOKE_DEV=1` does not open it.

| Credential | Scope |
|---|---|
| `STOKE_ADMIN_KEY` (env) | read + write (also the `/ui` dashboard password) |
| `STOKE_ADMIN_READ_KEY` (env) | read only |
| `[admin] keys = [{ name, sha256, scopes }]` (TOML) | `read` and/or `write`; only the SHA-256 is stored |

Send it as `Authorization: Bearer <key>` or `X-Stoke-Admin-Key: <key>`.

| Request | Result |
|---|---|
| no credential / unknown key | `401` |
| a valid app key (TOML, env or managed) | `403` |
| a browser `Origin` that is not loopback | `403` (DNS-rebinding guard) |
| admin key | served |

## Tools

All tools take a JSON object with `additionalProperties: false`; invalid arguments return a
tool result with `isError: true`. Read tools are annotated `readOnlyHint: true`; write tools
need an admin key with the `write` scope.

| Tool | Kind | What it does |
|---|---|---|
| `status` | read | Version, uptime, listen address, providers, node health, key/app counts, managed state path |
| `list_models` | read | Providers and their models, default model, routing, priced text/audio models, auto-route roles (static config; no upstream calls) |
| `list_routes` | read | Built-in endpoints and `[[routes]]` profiles |
| `budget` | read | Per key: cap (null = unlimited), durable spend, open holds, remaining; totals |
| `usage` | read | Ledger aggregates over `since_hours` (default 24): audio requests grouped by `key`/`app`/`model`/`endpoint`, and cumulative spend per key |
| `list_apps_and_keys` | read | Apps (allowlists, aliases, source) and keys (id, name, app, scopes, cap, expiry, source, status) — never secrets |
| `create_key` | write | New app key: `app`, `name`, `budget_usd` (required; `0` = unlimited), optional `rate_limit_rpm`, `scopes`, `expires_at` or `expires_in_days`. Returns the secret **once** |
| `revoke_key` | write, destructive, idempotent | Revoke a managed key by id; the next request with it gets `401` |
| `set_app_models` | write, destructive, idempotent | Replace an app's `transcriptions` / `speech` allowlists and/or aliases (only the fields given); creates a managed app if needed |

No tool returns prompts, audio, transcripts or secrets. Keys are identified by ids:
`cfg_<12 hex>` for keys from `stoke.toml` / `STOKE_API_KEYS`, `mk_<16 hex>` for managed keys.

### Limits of the data

- `usage` has a per-model/per-endpoint/time breakdown for **audio** only: the ledger stores one
  metadata row per audio request but only cumulative spend per key for text endpoints.
- `list_models` reports configuration. `GET /v1/models` adds live discovery.
- `set_app_models` manages the audio allowlists apps already have. Text models are not
  app-scoped in Stoke.

## Where changes are stored

`stoke.toml` is never rewritten. Managed keys and app overrides live in a separate state file,
by default `stoke.managed.json` next to `stoke.toml` (`[mcp] state_path` or
`STOKE_MANAGED_PATH` override it):

- Only the SHA-256 of each managed secret is stored, plus a short prefix and the ledger's
  salted key id (for spend reporting).
- Every change is written to a temp file in the same directory (mode `0600`), fsynced and
  renamed over the state file, then published in memory. A failed write changes nothing.
- Changes apply to the next request without a restart. A malformed state file stops the
  gateway at boot rather than starting with a different key set.
- Keys from `stoke.toml` / `STOKE_API_KEYS` are listed but cannot be revoked or edited here.
  App overrides replace only the fields they set; `source` shows `toml`, `managed` or
  `toml+managed`.
- The durable budget ledger is never modified by management calls.

Each successful or refused mutation appends one JSON line to `<state file>.audit.jsonl`
(`0600`) and the gateway log (`stoke::audit` target): timestamp, tool, outcome, admin label
(`env:STOKE_ADMIN_KEY`, `toml:<name>`), client name, and the change — never a secret.

## Clients

Hermes (`~/.hermes/config.yaml`), with the key taken from the environment:

```yaml
mcp_servers:
  stoke:
    url: http://127.0.0.1:8787/mcp
    headers:
      Authorization: "Bearer ${env:STOKE_ADMIN_KEY}"
    protocol: stateless   # 2026-07-28; "auto" also works
```

Any stdio client:

```json
{ "command": "stoke-cli", "args": ["mcp"], "env": { "STOKE_ADMIN_KEY": "…" } }
```

`stoke-cli mcp --url URL` (or `STOKE_MCP_URL`) points the bridge at another gateway; the default
is `$STOKE_URL/mcp`, else `http://127.0.0.1:8787/mcp`.

Raw HTTP, 2026-07-28:

```sh
curl -s http://127.0.0.1:8787/mcp \
  -H "Authorization: Bearer $STOKE_ADMIN_KEY" \
  -H 'Content-Type: application/json' -H 'Accept: application/json, text/event-stream' \
  -H 'MCP-Protocol-Version: 2026-07-28' -H 'Mcp-Method: server/discover' \
  -d '{"jsonrpc":"2.0","id":1,"method":"server/discover","params":{"_meta":{
        "io.modelcontextprotocol/protocolVersion":"2026-07-28",
        "io.modelcontextprotocol/clientCapabilities":{}}}}'
```

## Protocol details

- A request whose `_meta` carries `io.modelcontextprotocol/protocolVersion` is served as
  2026-07-28. It must carry a matching `MCP-Protocol-Version` header, an `Mcp-Method` header
  equal to `method`, and for `tools/call` an `Mcp-Name` header equal to `params.name`
  (`=?base64?…?=` values are decoded). Violations return `400` with `-32020` (HeaderMismatch);
  an unknown version returns `400` with `-32022` and the supported list; an unknown method
  (including the removed `ping` and `logging/setLevel`) returns `404` with `-32601`.
- `initialize` selects the legacy era: the server echoes a supported 2025 revision (else
  `2025-11-25`), mints no `Mcp-Session-Id`, and serves every following POST on its own;
  `ping` works there.
- Notifications get `202`. `GET`/`DELETE` get `405` (no standalone SSE stream). Batches are
  refused. Results of `server/discover` and `tools/list` carry `ttlMs` and
  `cacheScope: "private"`.

## Verification

```sh
cargo test --locked mcp::            # protocol, auth, tools, persistence (in-process HTTP)
python3 scripts/smoke_mcp.py         # real binary: create key → /v1/responses → restart → revoke → 401, stdio bridge
pip install 'mcp>=2'                 # optional: official Python SDK v2 interop
STOKE_ADMIN_KEY=… python3 scripts/mcp_conformance.py --url http://127.0.0.1:8787/mcp --stoke-cli target/debug/stoke-cli
```
