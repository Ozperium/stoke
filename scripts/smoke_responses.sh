#!/bin/sh
set -eu

ROOT=$(CDPATH= cd -- "$(dirname -- "$0")/.." && pwd)
BIN=${STOKE_BIN:-$ROOT/target/debug/stoke}
TMP=$(mktemp -d)
PROVIDER_PORT=$((21000 + $$ % 10000))
STOKE_PORT=$((PROVIDER_PORT + 1))
PROVIDER_PID=
STOKE_PID=

cleanup() {
    [ -z "$STOKE_PID" ] || kill "$STOKE_PID" 2>/dev/null || true
    [ -z "$PROVIDER_PID" ] || kill "$PROVIDER_PID" 2>/dev/null || true
    rm -rf "$TMP"
}
trap cleanup EXIT INT TERM

cat > "$TMP/stoke.toml" <<EOF
[server]
host = "127.0.0.1"
port = $STOKE_PORT

routing = "single"
default_model = "gpt-test"

[[providers]]
name = "openai-test"
type = "openai"
base_url = "http://127.0.0.1:$PROVIDER_PORT"
api_key_env = "OPENAI_API_KEY"
models = ["gpt-test"]
tier = "cloud"

[pricing.models."gpt-test"]
input_per_1m = 1.0
output_per_1m = 2.0

[pricing.responses_replay_context_tokens]
"gpt-test" = 900000

[[keys]]
key = "test-key"
budget_usd = 1.0

[[keys]]
key = "tight-test-key"
budget_usd = 0.01
EOF

: > "$TMP/count.log"
CAPTURE_FILE="$TMP/capture.json" COUNT_FILE="$TMP/count.log" python3 "$ROOT/scripts/mock_responses_provider.py" "$PROVIDER_PORT" &
PROVIDER_PID=$!
attempt=0
until curl -fsS "http://127.0.0.1:$PROVIDER_PORT/health" >/dev/null 2>&1; do
    attempt=$((attempt + 1))
    [ "$attempt" -lt 50 ] || exit 1
    sleep 0.1
done
(
    cd "$TMP"
    exec env STOKE_LEDGER_PATH="${TMP}/ledger.db" STOKE_API_KEYS=test-key,tight-test-key OPENAI_API_KEY=upstream-key "$BIN" >"$TMP/stoke.log" 2>&1
) &
STOKE_PID=$!

attempt=0
until curl -fsS "http://127.0.0.1:$STOKE_PORT/health" >/dev/null 2>&1; do
    attempt=$((attempt + 1))
    if [ "$attempt" -ge 50 ]; then
        cat "$TMP/stoke.log" >&2
        exit 1
    fi
    sleep 0.1
done

curl -fsS \
    -H 'authorization: Bearer test-key' \
    -H 'content-type: application/json' \
    -H 'openai-beta: responses=experimental' \
    -H 'originator: codex_cli_rs' \
    -d '{"model":"gpt-test","input":"hello","stream":false}' \
    "http://127.0.0.1:$STOKE_PORT/v1/responses" > "$TMP/response.json"

python3 - "$TMP/response.json" "$TMP/capture.json" <<'PY'
import json
import sys

response = json.load(open(sys.argv[1], encoding="utf-8"))
capture = json.load(open(sys.argv[2], encoding="utf-8"))
assert response["object"] == "response", response
assert response["usage"] == {"input_tokens": 13, "output_tokens": 8, "total_tokens": 21}, response
assert capture["path"] == "/v1/responses", capture
assert capture["authorization"] == "Bearer upstream-key", capture
assert capture["openai_beta"] == "responses=experimental", capture
assert capture["originator"] == "codex_cli_rs", capture
assert capture["body"]["input"] == "hello", capture
PY

curl -fsSN -D "$TMP/stream.headers" \
    -H 'authorization: Bearer test-key' \
    -H 'content-type: application/json' \
    -H 'openai-beta: responses=experimental' \
    -H 'originator: codex_cli_rs' \
    -d '{"model":"gpt-test","input":"stream me","stream":true}' \
    "http://127.0.0.1:$STOKE_PORT/v1/responses" > "$TMP/stream.txt"

python3 - "$TMP/stream.txt" "$TMP/capture.json" "$TMP/stream.headers" <<'PY'
import json
import sys

stream = open(sys.argv[1], encoding="utf-8").read()
capture = json.load(open(sys.argv[2], encoding="utf-8"))
headers = open(sys.argv[3], encoding="utf-8").read().lower()
assert "event: response.output_text.delta" in stream, stream
assert '"delta": "mock stream"' in stream, stream
assert "event: response.completed" in stream, stream
assert '"input_tokens": 13' in stream, stream
assert capture["body"]["stream"] is True, capture
assert capture["authorization"] == "Bearer upstream-key", capture
assert "x-stoke-node: openai-test" in headers, headers
assert "x-stoke-billing-mode:" not in headers, headers
assert "x-stoke-cost:" not in headers, headers
PY

curl -fsS \
    -H 'authorization: Bearer test-key' \
    "http://127.0.0.1:$STOKE_PORT/v1/budget" > "$TMP/budget.json"
python3 - "$TMP/budget.json" <<'PY'
import json
import sys

budget = json.load(open(sys.argv[1], encoding="utf-8"))
assert budget["keys"], budget
key = budget["keys"][0]
expected = 2 * (13 * 1.0 + 8 * 2.0) / 1_000_000
assert abs(key["spend_usd"] - expected) < 1e-9, (key, expected)
assert abs(key["reserved_usd"]) < 1e-9, key
PY

# Encrypted reasoning replay is sized, in order, by the count recorded when the
# item passed through Stoke, then by the provider's free input-token count, and
# only then by the configured full context (0.9 USD here, over the tight cap).
replay() {
    printf '{"model":"gpt-test","store":false,"stream":true,"max_output_tokens":512,"prompt_cache_key":"fixture-cache","include":["reasoning.encrypted_content"],"input":[{"type":"reasoning","encrypted_content":"%s","summary":[]},{"type":"function_call_output","call_id":"call_fixture","output":"fixture-result"}]}\n' "$1" > "$TMP/replay.json"
    curl -sS -o "$TMP/replay.txt" -w '%{http_code}' -H "authorization: Bearer $2" \
        -H 'content-type: application/json' --data-binary "@$TMP/replay.json" \
        "http://127.0.0.1:$STOKE_PORT/v1/responses"
}
counts() { wc -l < "$TMP/count.log" | tr -d ' '; }

# (A) Unknown and uncountable: full reserve refuses before any dispatch.
cp "$TMP/capture.json" "$TMP/capture-before-replay.json"
[ "$(replay fixture-uncountable tight-test-key)" = 429 ]
cmp "$TMP/capture.json" "$TMP/capture-before-replay.json"
[ "$(counts)" = 1 ]
python3 - "$TMP/count.log" <<'PY'
import json, sys
call = json.loads(open(sys.argv[1]).read().splitlines()[-1])
assert call["authorization"] == "Bearer upstream-key", call
assert "stream" not in call["keys"] and "input" in call["keys"] and "model" in call["keys"], call
PY
# The full reserve still fits the larger cap and forwards the request unchanged.
[ "$(replay fixture-uncountable test-key)" = 200 ]
python3 - "$TMP/replay.json" "$TMP/capture.json" "$TMP/replay.txt" <<'PY'
import json
import sys

expected = json.load(open(sys.argv[1]))
capture = json.load(open(sys.argv[2]))
assert capture["body"] == expected, capture
assert "event: response.completed" in open(sys.argv[3]).read()
PY

# (B) Unknown but countable: the provider's count sizes the hold.
[ "$(replay fixture-opaque tight-test-key)" = 200 ]
[ "$(counts)" = 3 ]

# (C) Minted through Stoke (stream and JSON wires): no count call is needed.
for wire in true false; do
    curl -fsS -H 'authorization: Bearer tight-test-key' -H 'content-type: application/json' \
        -d "{\"model\":\"gpt-test\",\"store\":false,\"stream\":$wire,\"max_output_tokens\":512,\"include\":[\"reasoning.encrypted_content\"],\"input\":\"mint\"}" \
        "http://127.0.0.1:$STOKE_PORT/v1/responses" > /dev/null
done
sleep 0.3
[ "$(replay mock-sealed-stream tight-test-key)" = 200 ]
[ "$(replay mock-sealed-json tight-test-key)" = 200 ]
[ "$(counts)" = 3 ]
curl -fsS -H 'authorization: Bearer tight-test-key' \
    "http://127.0.0.1:$STOKE_PORT/v1/budget" > "$TMP/tight-budget.json"
python3 - "$TMP/tight-budget.json" <<'PY'
import json, sys
key = json.load(open(sys.argv[1]))["keys"][0]
assert key["reserved_usd"] < 1e-9 and key["spend_usd"] < 0.01, key
PY

# Subscription streaming uses a separate response builder and must disclose
# flat-plan billing without fabricating a dollar cost.
kill "$STOKE_PID" 2>/dev/null || true
wait "$STOKE_PID" 2>/dev/null || true
STOKE_PID=

mkdir -p "$TMP/home/.codex"
cat > "$TMP/home/.codex/auth.json" <<'EOF'
{"tokens":{"access_token":"fixture-codex-token","account_id":"fixture-account","refresh_token":"fixture-refresh"}}
EOF

cat > "$TMP/stoke.toml" <<EOF
[server]
host = "127.0.0.1"
port = $STOKE_PORT

routing = "single"
default_model = "gpt-test"

[[providers]]
name = "codex-test"
type = "codex_subscription"
base_url = "http://127.0.0.1:$PROVIDER_PORT/v1"
tier = "subscription"
models = ["gpt-test"]

[[keys]]
key = "test-key"
budget_usd = 1.0
EOF

(
    cd "$TMP"
    exec env HOME="$TMP/home" STOKE_LEDGER_PATH="${TMP}/ledger-subscription.db" \
        STOKE_API_KEYS=test-key \
        STOKE_TEST_SUBSCRIPTION_BASES="http://127.0.0.1:$PROVIDER_PORT/v1" \
        "$BIN" >"$TMP/stoke-subscription.log" 2>&1
) &
STOKE_PID=$!

attempt=0
until curl -fsS "http://127.0.0.1:$STOKE_PORT/health" >/dev/null 2>&1; do
    attempt=$((attempt + 1))
    if [ "$attempt" -ge 50 ]; then
        cat "$TMP/stoke-subscription.log" >&2
        exit 1
    fi
    sleep 0.1
done

curl -fsSN -D "$TMP/subscription-stream.headers" \
    -H 'authorization: Bearer test-key' \
    -H 'content-type: application/json' \
    -d '{"model":"gpt-test","input":"subscription stream","stream":true}' \
    "http://127.0.0.1:$STOKE_PORT/v1/responses" > "$TMP/subscription-stream.txt"

python3 - "$TMP/subscription-stream.txt" "$TMP/subscription-stream.headers" <<'PY'
import sys

stream = open(sys.argv[1], encoding="utf-8").read()
headers = open(sys.argv[2], encoding="utf-8").read().lower()
assert "event: response.completed" in stream, stream
assert "x-stoke-node: codex-test" in headers, headers
assert "x-stoke-billing-mode: chatgpt_subscription" in headers, headers
assert "x-stoke-cost:" not in headers, headers
PY

printf 'responses non-stream + stream disclosure smoke: ok\n'
