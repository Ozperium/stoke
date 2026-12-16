# Daily visitor budgets

A server that holds one Stoke key can give each visitor an independent allowance. For example, an interview tool can spend one action to answer a question and use a second model call to look up more evidence.

## Configure a trusted server

Use a separate, high-entropy API key for the application. Render its value into a private `stoke.toml` and include it in `STOKE_API_KEYS`. Keep the key and both identity headers under server control. Discard client-supplied identity headers before adding your own. The gateway trusts the authenticated server to establish identity.

```toml
[[keys]]
key = "replace-with-the-server-key"
scopes = ["text"]
visitor_daily_actions = 5
visitor_max_calls_per_action = 2
rate_limit_rpm = 10
```

The example allows five distinct actions per visitor per UTC day. Each action can use up to two gateway calls. All visitors together share the ten-request minute limit on this key. Add `budget_usd` and the model's actual prices to manage metered spend separately. Existing keys without visitor settings retain their previous behavior.

Each inference POST must have exactly one of each of these headers.

| Header | Value assigned by the application server |
| --- | --- |
| `X-Stoke-Visitor` | A random UUID bound to the visitor's verified session or account. The application-specific alias `X-Ozperium-Visitor` is also accepted. Send only one of the two names. |
| `X-Stoke-Action` | A fresh random UUID for each user action. Reuse it only for follow-up calls that belong to that same action. |

The gateway accepts canonical hyphenated UUIDs and normalizes case. Missing, duplicate, malformed and all-zero IDs receive HTTP 400. Identity headers stay at the gateway. The visitor is scoped to the application key, including for loop detection and response caching. The visitor journal retains digests of the visitor and action identities. The gateway keeps USD limits and request frequency shared across the whole key.

## Admission and reporting

Stoke checks visitor budgets on chat completions, route profiles, OpenAI Responses and Anthropic Messages, including streaming. Visitor keys are restricted to text, even when the application also has audio models. Status reads require the usual authentication and consume no visitor actions. The gateway checks the key's budget, rate and loop limits before admitting an action. A request occupying an existing action can still use its remaining pass when no new actions remain.

An admission counts even if the request subsequently hits the cache, fails downstream, or disconnects. The limit covers incoming gateway calls. Routing policies that fan out can make multiple upstream calls. For predictable cost, select one provider per request, bound output tokens and disable caller-selected fan-out.

Admitted requests and visitor limit rejections carry `X-Stoke-Visitor-Limit` and `X-Stoke-Visitor-Remaining`. Both values count actions. HTTP 429 with `X-Stoke-Admission-Denied: 1` indicates a refusal before provider dispatch. A balance on its own does not indicate whether the provider ran. A depleted action's call allowance can cause this even when new actions remain. A key-level rate rejection carries `X-Stoke-Rate-Limited: 1` and does not debit an action.

## Restart recovery

Visitor counts are in memory by default. To preserve them across restarts, set `STOKE_VISITOR_LEDGER` to an absolute path on a persistent volume, for example `/var/lib/stoke/visitor.ledger`. Prepare a private directory writable only by the service account. Stoke creates the file with mode 0600 on Unix. One process owns the exclusive file lock. A second writer, an unsuitable path or a partial current-day record prevents startup. Build with Rust 1.89 or newer for standard-library file locking.

Each accepted call appends a digest of the key-scoped visitor and a digest of the visitor-scoped action. The journal stores no raw IDs, credentials or message text. Stoke syncs each debit before dispatch and clears the previous day's records on startup or the first admission after UTC midnight. A follow-up after midnight counts on the new day. Changing keys creates a new visitor scope.

The daily ledger holds up to 100,000 calls across protected keys. A full or unwritable ledger refuses admission with HTTP 503. The file protects one instance's visitor counts. Deploy a shared application-side quota when running replicas. The separate SQLite ledger at `STOKE_LEDGER_PATH` retains key-level USD spend and rate windows across restarts. Use distinct files for the two ledgers. The cumulative key cap has no monthly reset.

## Verify

```sh
cargo build --locked --bin stoke
cargo test --locked
./scripts/smoke_visitors.sh
```

The smoke test uses a loopback provider, verifies refusal before dispatch, and restarts the gateway against a temporary ledger.
