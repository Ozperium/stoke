#!/bin/sh
# End-to-end proof of the native audio endpoints (/v1/audio/transcriptions,
# /v1/audio/speech) against a stdlib mock provider. Stoke runs with an
# isolated HOME / STOKE_LEDGER_PATH; only processes this script started (by
# saved PID) are stopped. Needs python3 and curl.
set -eu

ROOT=$(CDPATH= cd -- "$(dirname -- "$0")/.." && pwd)
BIN=${STOKE_BIN:-$ROOT/target/debug/stoke}
TMP=$(mktemp -d)
DATA="$TMP/home"      # Stoke's entire data dir: config, ledger, logs, audit JSONL
CLIENT="$TMP/client"  # client-side fixtures and responses (outside the data dir)
mkdir -p "$DATA" "$CLIENT"
PROVIDER_PORT=$((22000 + $$ % 9000))
STOKE_PORT=$((PROVIDER_PORT + 1))
URL="http://127.0.0.1:$STOKE_PORT"
PHRASE="ZOE-PRIVATE-PHRASE-$$-4c1d"
MARKER="ZOE-AUDIO-MARKER-$$-9e2b"
PROVIDER_PID=
STOKE_PID=
SENT=0

cleanup() {
    [ -z "$STOKE_PID" ] || kill "$STOKE_PID" 2>/dev/null || true
    [ -z "$PROVIDER_PID" ] || kill "$PROVIDER_PID" 2>/dev/null || true
    rm -rf "$TMP"
}
trap cleanup EXIT INT TERM

fail() {
    echo "FAIL: $*" >&2
    [ ! -f "$DATA/stoke.log" ] || tail -20 "$DATA/stoke.log" >&2
    exit 1
}

write_config() {
    cat > "$DATA/stoke.toml" <<EOF
[server]
host = "127.0.0.1"
port = $STOKE_PORT

[[providers]]
name = "openai-mock"
type = "openai"
base_url = "http://127.0.0.1:$PROVIDER_PORT/v1"
api_key_env = "OPENAI_API_KEY"
tier = "cloud"
models = ["gpt-transcribe", "stt-400", "stt-500", "stt-slow", "other-stt", "gpt-tts"]

[[providers]]
name = "local-whisper"
type = "openai_compatible"
base_url = "http://127.0.0.1:$PROVIDER_PORT"
tier = "local"
models = ["local-whisper"]

[[providers]]
name = "local-text"
type = "openai_compatible"
base_url = "http://127.0.0.1:$PROVIDER_PORT/v1"
tier = "local"
models = ["chat-local"]

[pricing.audio."gpt-transcribe"]
audio_input_per_1m = 6.0
input_per_1m = 2.5
output_per_1m = 10.0
per_minute = 0.006
[pricing.audio."stt-400"]
per_minute = 0.006
[pricing.audio."stt-500"]
per_minute = 0.006
[pricing.audio."stt-slow"]
per_minute = 0.006
[pricing.audio."other-stt"]
per_minute = 0.006
[pricing.audio."gpt-tts"]
input_per_1m = 0.6
output_per_1m = 12.0
per_1m_chars = 15.0

[apps.zoe]
transcriptions = ["gpt-transcribe", "local-whisper", "stt-400", "stt-500", "stt-slow"]
speech = ["gpt-tts"]
[apps.zoe.transcription_aliases]
"zoe-stt" = "$1"
[apps.zoe.speech_aliases]
"zoe-tts" = "gpt-tts"

[[keys]]
key = "zoe-key-new"
app = "zoe"
scopes = ["audio.transcribe", "audio.speech"]
budget_usd = 5.0

[[keys]]
key = "zoe-key-old"
app = "zoe"
scopes = ["audio.transcribe", "audio.speech"]
expires_at = "2020-01-01T00:00:00Z"

[[keys]]
key = "text-only-key"

# One app key, no scopes: text plus every audio endpoint its app has models for.
[[keys]]
key = "one-app-key"
app = "zoe"
budget_usd = 5.0

[audio.transcriptions]
timeout_secs = 2
audit_log = true

[audio.speech]
audit_log = true

[builtins.audit_log]
path = "$DATA/audit.jsonl"
log_body = true
EOF
}

start_stoke() {
    (
        cd "$DATA"
        exec env -i PATH="$PATH" HOME="$DATA" STOKE_CONFIG="$DATA/stoke.toml" \
            STOKE_LEDGER_PATH="$DATA/.stoke/ledger.db" \
            STOKE_API_KEYS=zoe-key-new,zoe-key-old,text-only-key,one-app-key \
            OPENAI_API_KEY=provider-secret "$BIN" >>"$DATA/stoke.log" 2>&1
    ) &
    STOKE_PID=$!
    attempt=0
    until curl -fsS "$URL/health" >/dev/null 2>&1; do
        attempt=$((attempt + 1))
        [ "$attempt" -lt 100 ] || fail "stoke did not start"
        sleep 0.1
    done
}

stop_stoke() {
    kill "$STOKE_PID" 2>/dev/null || true
    wait "$STOKE_PID" 2>/dev/null || true
    STOKE_PID=
}

# mock_stat count | mock_stat last.model -> one field of the mock's /_stats
mock_stat() {
    curl -fsS "http://127.0.0.1:$PROVIDER_PORT/_stats" | python3 -c '
import json, sys
value = json.load(sys.stdin)
for part in sys.argv[1].split("."):
    value = value[part]
print(value)' "$1"
}

# transcribe KEY MODEL [extra curl args...] -> HTTP status in $CODE. Not run
# in a subshell, so the request counter SENT stays accurate.
transcribe() {
    key=$1
    model=$2
    shift 2
    SENT=$((SENT + 1))
    CODE=$(curl -sS -o "$CLIENT/out.json" -D "$CLIENT/out.headers" -w '%{http_code}' \
        -H "authorization: Bearer $key" \
        -F "file=@$CLIENT/media.ogg;type=audio/ogg" \
        --form-string "model=$model" --form-string response_format=json --form-string language=pl \
        "$@" "$URL/v1/audio/transcriptions" || true)
}

error_code() {
    python3 -c "import json,sys; print(json.load(open(sys.argv[1]))['error']['code'])" "$CLIENT/out.json"
}

# ── Fixtures (client side only) ─────────────────────────────────────────
python3 - "$CLIENT" "$MARKER" <<'PY'
import os, sys
client, marker = sys.argv[1], sys.argv[2].encode()
audio = b"OggS\x00\x02" + marker + os.urandom(4096) + marker
open(os.path.join(client, "media.ogg"), "wb").write(audio)
boundary = "zoe-fixed-boundary-31337"
parts = []
parts.append(f'--{boundary}\r\nContent-Disposition: form-data; name="file"; filename="media.ogg"\r\nContent-Type: audio/ogg\r\n\r\n'.encode() + audio + b"\r\n")
for name, value in (("model", "gpt-transcribe"), ("response_format", "json"), ("language", "pl")):
    parts.append(f'--{boundary}\r\nContent-Disposition: form-data; name="{name}"\r\n\r\n{value}\r\n'.encode())
parts.append(f"--{boundary}--\r\n".encode())
open(os.path.join(client, "zoe.body"), "wb").write(b"".join(parts))
PY
dd if=/dev/zero of="$CLIENT/big.ogg" bs=1048576 count=26 2>/dev/null

MOCK_PHRASE="$PHRASE" SLOW_SECS=4 python3 "$ROOT/scripts/mock_audio_provider.py" "$PROVIDER_PORT" &
PROVIDER_PID=$!
attempt=0
until curl -fsS "http://127.0.0.1:$PROVIDER_PORT/health" >/dev/null 2>&1; do
    attempt=$((attempt + 1))
    [ "$attempt" -lt 50 ] || fail "mock did not start"
    sleep 0.1
done

write_config gpt-transcribe
start_stoke

# ── 1. Zoe-shaped request passes through unchanged ──────────────────────
SENT=$((SENT + 1))
code=$(curl -sS -o "$CLIENT/out.json" -D "$CLIENT/out.headers" -w '%{http_code}' \
    -H 'authorization: Bearer zoe-key-new' \
    -H 'content-type: multipart/form-data; boundary=zoe-fixed-boundary-31337' \
    --data-binary "@$CLIENT/zoe.body" "$URL/v1/audio/transcriptions")
[ "$code" = 200 ] || fail "zoe request: $code"
curl -fsS "http://127.0.0.1:$PROVIDER_PORT/_stats" > "$CLIENT/stats.json"
python3 - "$CLIENT" "$PHRASE" <<'PY'
import hashlib, json, os, sys
client, phrase = sys.argv[1], sys.argv[2]
out = json.load(open(os.path.join(client, "out.json")))
headers = open(os.path.join(client, "out.headers")).read().lower()
last = json.load(open(os.path.join(client, "stats.json")))["last"]
body = open(os.path.join(client, "zoe.body"), "rb").read()
audio = open(os.path.join(client, "media.ogg"), "rb").read()
assert out == {"text": f"Transkrypcja {phrase}", "usage": out["usage"]}, out
assert last["body_sha256"] == hashlib.sha256(body).hexdigest(), "multipart body not byte-identical"
assert last["file_sha256"] == hashlib.sha256(audio).hexdigest(), "audio bytes changed"
assert last["filename"] == "media.ogg" and last["file_content_type"] == "audio/ogg", last
assert (last["model"], last["language"], last["response_format"]) == ("gpt-transcribe", "pl", "json"), last
assert last["authorization"] == "Bearer provider-secret", last
assert "content-type: application/json" in headers and "x-request-id: req_" in headers, headers
PY
transcribe zoe-key-new gpt-transcribe; code=$CODE
[ "$code" = 200 ] || fail "curl -F zoe request: $code"
[ "$(mock_stat last.filename)" = media.ogg ] || fail "filename"
echo "ok 1: Zoe-shaped multipart forwarded byte-identical (body, filename, audio sha256)"

# ── 2. 26 MB upload: 413 before any provider traffic ────────────────────
before=$(mock_stat count)
SENT=$((SENT + 1))
code=$(curl -sS -o "$CLIENT/out.json" -w '%{http_code}' -H 'authorization: Bearer zoe-key-new' \
    -F "file=@$CLIENT/big.ogg;type=audio/ogg" --form-string model=gpt-transcribe \
    "$URL/v1/audio/transcriptions" 2>/dev/null || true)
[ "$code" = 413 ] || fail "26 MB with Content-Length: $code"
[ "$(error_code)" = file_too_large ] || fail "413 code"
SENT=$((SENT + 1))
code=$(curl -sS -o "$CLIENT/out.json" -w '%{http_code}' -H 'authorization: Bearer zoe-key-new' \
    -H 'transfer-encoding: chunked' \
    -F "file=@$CLIENT/big.ogg;type=audio/ogg" --form-string model=gpt-transcribe \
    "$URL/v1/audio/transcriptions" 2>/dev/null || true)
[ "$code" = 413 ] || fail "26 MB chunked: $code"
[ "$(error_code)" = file_too_large ] || fail "413 chunked code"
[ "$(mock_stat count)" = "$before" ] || fail "an oversized upload reached the provider"
echo "ok 2: 26 MB upload -> 413 file_too_large, provider requests unchanged ($before), with and without Content-Length"

# ── 3. Allowlist and alias ──────────────────────────────────────────────
before=$(mock_stat count)
transcribe zoe-key-new other-stt; code=$CODE
[ "$code" = 403 ] && [ "$(error_code)" = model_not_allowed ] || fail "model outside list: $code"
[ "$(mock_stat count)" = "$before" ] || fail "403 reached the provider"
transcribe zoe-key-new zoe-stt; code=$CODE
[ "$code" = 200 ] || fail "alias: $code"
[ "$(mock_stat last.model)" = gpt-transcribe ] || fail "alias did not resolve"
echo "ok 3a: model outside app list -> 403 model_not_allowed, zero upstream; zoe-stt -> gpt-transcribe"

# ── 7. Provider timeout / 400 / 5xx ────────────────────────────────────
transcribe zoe-key-new stt-slow; code=$CODE
[ "$code" = 504 ] && [ "$(error_code)" = upstream_timeout ] || fail "timeout: $code"
transcribe zoe-key-new stt-400; code=$CODE
[ "$code" = 400 ] && [ "$(error_code)" = audio_too_short ] || fail "provider 400: $code"
! grep -q "$PHRASE" "$CLIENT/out.json" || fail "provider message leaked to the client"
transcribe zoe-key-new stt-500; code=$CODE
[ "$code" = 502 ] && [ "$(error_code)" = upstream_error ] || fail "provider 500: $code"
echo "ok 7: provider timeout -> 504, provider 400 -> 400 audio_too_short (message replaced), provider 500 -> 502"

# ── 8. Rotation, scopes, speech ─────────────────────────────────────────
transcribe zoe-key-old gpt-transcribe; code=$CODE
[ "$code" = 401 ] && [ "$(error_code)" = invalid_api_key ] || fail "expired key: $code"
transcribe text-only-key gpt-transcribe; code=$CODE
[ "$code" = 403 ] && [ "$(error_code)" = insufficient_scope ] || fail "unscoped key: $code"
SENT=$((SENT + 1))
code=$(curl -sS -o "$CLIENT/speech.mp3" -D "$CLIENT/speech.headers" -w '%{http_code}' \
    -H 'authorization: Bearer zoe-key-new' -H 'content-type: application/json' \
    -d '{"model":"zoe-tts","input":"Dzień dobry","voice":"alloy","response_format":"mp3"}' \
    "$URL/v1/audio/speech")
[ "$code" = 200 ] || fail "speech: $code"
[ "$(cat "$CLIENT/speech.mp3")" = "ID3-frame-1-frame-2" ] || fail "speech bytes"
grep -qi '^content-type: audio/mpeg' "$CLIENT/speech.headers" || fail "speech content type"
grep -qi '^transfer-encoding: chunked' "$CLIENT/speech.headers" || fail "speech not chunked"
[ "$(mock_stat last.model)" = gpt-tts ] || fail "speech alias"
echo "ok 8: expired rotated key -> 401, unscoped key -> 403, speech streams provider bytes (audio/mpeg, chunked)"

# ── 6. stream=true: SSE in provider order, flushed incrementally ────────
SENT=$((SENT + 1))
python3 - "$CLIENT/media.ogg" "$STOKE_PORT" <<'PY'
import http.client, sys, time
audio = open(sys.argv[1], "rb").read()
boundary = "zoe-stream-boundary"
body = (f'--{boundary}\r\nContent-Disposition: form-data; name="file"; filename="media.ogg"\r\nContent-Type: audio/ogg\r\n\r\n'.encode()
        + audio + b"\r\n"
        + "".join(f'--{boundary}\r\nContent-Disposition: form-data; name="{k}"\r\n\r\n{v}\r\n'
                  for k, v in (("model", "gpt-transcribe"), ("stream", "true"), ("response_format", "json"))).encode()
        + f"--{boundary}--\r\n".encode())
conn = http.client.HTTPConnection("127.0.0.1", int(sys.argv[2]), timeout=30)
conn.request("POST", "/v1/audio/transcriptions", body,
              {"authorization": "Bearer zoe-key-new", "content-type": f"multipart/form-data; boundary={boundary}"})
resp = conn.getresponse()
assert resp.status == 200, resp.status
assert resp.getheader("content-type") == "text/event-stream", resp.getheader("content-type")
start, seen = time.monotonic(), []
while True:
    line = resp.readline()
    if not line:
        break
    if line.startswith(b"event: "):
        seen.append((line[7:].strip().decode(), time.monotonic() - start))
order = [name for name, _ in seen]
assert order == ["transcript.text.delta", "transcript.text.delta", "transcript.text.done"], order
assert seen[-1][1] - seen[0][1] >= 0.6, f"not incremental: {seen}"
print("    arrivals:", ", ".join(f"{n}@{t:.2f}s" for n, t in seen))
PY
echo "ok 6: stream=true -> SSE events in provider order, flushed as they arrive"

# ── 4. Privacy: 100 requests carrying the phrase and the marker ─────────
i=0
while [ "$i" -lt 100 ]; do
    transcribe zoe-key-new gpt-transcribe; code=$CODE
    [ "$code" = 200 ] || fail "privacy request $i: $code"
    i=$((i + 1))
done
grep -q "$PHRASE" "$CLIENT/out.json" || fail "sanity: phrase must be in the client response"
grep -qa "$MARKER" "$CLIENT/media.ogg" || fail "sanity: marker must be in the client audio"
sleep 0.5
if grep -rqa -e "$PHRASE" -e "$MARKER" "$DATA"; then
    grep -rla -e "$PHRASE" -e "$MARKER" "$DATA" >&2
    fail "transcript phrase or audio marker found in the Stoke data dir"
fi
ls "$DATA/.stoke/ledger.db" "$DATA/audit.jsonl" "$DATA/stoke.log" >/dev/null || fail "expected data files"
echo "ok 4: 100 requests; phrase/marker absent from data dir (ledger db+wal, stoke.log, audit.jsonl): $(find "$DATA" -type f | wc -l | tr -d ' ') files scanned"

# ── 3b. Switch the alias by config only (restart, same client) ──────────
stop_stoke
write_config local-whisper
start_stoke
transcribe zoe-key-new zoe-stt; code=$CODE
[ "$code" = 200 ] || fail "alias after switch: $code"
[ "$(mock_stat last.model)" = local-whisper ] || fail "alias switch did not reach upstream"
grep -qi '^x-stoke-route: local-whisper' "$CLIENT/out.headers" || fail "alias switch route"
echo "ok 3b: alias zoe-stt switched to local-whisper by config only"

# ── 9. One app key: chat, responses, transcription and speech ───────────
code=$(curl -sS -o "$CLIENT/chat.json" -w '%{http_code}' -H 'authorization: Bearer one-app-key' \
    -H 'content-type: application/json' \
    -d '{"model":"chat-local","max_tokens":16,"messages":[{"role":"user","content":"hi"}]}' \
    "$URL/v1/chat/completions")
[ "$code" = 200 ] && grep -q text-ok "$CLIENT/chat.json" || fail "one key chat: $code"
code=$(curl -sS -o "$CLIENT/resp.json" -w '%{http_code}' -H 'authorization: Bearer one-app-key' \
    -H 'content-type: application/json' \
    -d '{"model":"chat-local","max_output_tokens":16,"input":"hi"}' "$URL/v1/responses")
[ "$code" = 200 ] && grep -q text-ok "$CLIENT/resp.json" || fail "one key responses: $code"
transcribe one-app-key zoe-stt; code=$CODE
[ "$code" = 200 ] || fail "one key transcription: $code"
SENT=$((SENT + 1))
code=$(curl -sS -o "$CLIENT/speech.mp3" -w '%{http_code}' -H 'authorization: Bearer one-app-key' \
    -H 'content-type: application/json' \
    -d '{"model":"zoe-tts","input":"Dzien dobry","voice":"alloy"}' "$URL/v1/audio/speech")
[ "$code" = 200 ] && [ "$(cat "$CLIENT/speech.mp3")" = "ID3-frame-1-frame-2" ] || fail "one key speech: $code"
[ "$(mock_stat text)" = 2 ] || fail "text upstream count"
transcribe one-app-key chat-local; code=$CODE
[ "$code" = 403 ] && [ "$(error_code)" = model_not_allowed ] || fail "text model on audio: $code"
echo "ok 9: one app key (no scopes) -> chat 200, responses 200, transcription 200, speech 200; text model on audio -> 403"

# ── 5. Ledger: a row with model, units and cost for every request ───────
sleep 0.3
python3 - "$DATA/.stoke/ledger.db" "$SENT" <<'PY'
import sqlite3, sys
db = sqlite3.connect(f"file:{sys.argv[1]}?mode=ro", uri=True)
db.row_factory = sqlite3.Row
rows = db.execute("SELECT * FROM audio_requests ORDER BY id").fetchall()
sent = int(sys.argv[2])
assert len(rows) == sent, (len(rows), sent)
for r in rows:
    assert r["cost_usd"] is not None and r["cost_usd"] >= 0, dict(r)
    assert r["route"] in ("audio.transcriptions", "audio.speech") and r["request_id"].startswith("req_"), dict(r)
    assert "zoe-key" not in (r["key_id"] or ""), "raw key in ledger"
    # The model is known for every request whose body was read: refusals
    # before reading (bad key, missing scope, oversize) never parse it.
    if r["error_code"] not in ("invalid_api_key", "insufficient_scope", "file_too_large"):
        assert r["model"], dict(r)
ok = [r for r in rows if r["http_status"] == 200 and r["route"] == "audio.transcriptions" and r["provider"] == "openai-mock"]
assert ok and all(r["input_tokens"] == 120 and r["output_tokens"] == 12 and r["cost_usd"] > 0 for r in ok)
by_status = {}
for r in rows:
    by_status[r["http_status"]] = by_status.get(r["http_status"], 0) + 1
for status in (400, 401, 403, 413, 502, 504):
    assert by_status.get(status), (status, by_status)
speech = [r for r in rows if r["route"] == "audio.speech"]
assert speech and speech[0]["input_chars"] == 11 and speech[0]["cost_usd"] > 0, [dict(r) for r in speech]
local = [r for r in rows if r["provider"] == "local-whisper"]
assert local and local[0]["cost_usd"] == 0, "owned-hardware tier is unpriced"
print(f"    rows={len(rows)} by_status={dict(sorted(by_status.items()))}")
PY
echo "ok 5: ledger has one row per request ($SENT), incl. failures, with model/units/cost"

stop_stoke
echo "smoke_audio: all checks passed"
