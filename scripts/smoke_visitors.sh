#!/usr/bin/env bash
# Run after cargo build, or set STOKE_BIN to a prebuilt gateway.
set -euo pipefail

REPO_DIR="$(cd "$(dirname "$0")/.." && pwd)"
python3 - "${STOKE_BIN:-$REPO_DIR/target/debug/stoke}" "$REPO_DIR/scripts/mock_counting_provider.py" <<'PY'
import http.client
import json
import pathlib
import socket
import subprocess
import sys
import tempfile
import time
import uuid
from contextlib import contextmanager

binary = pathlib.Path(sys.argv[1]).resolve()

def port():
    with socket.socket() as sock:
        sock.bind(("127.0.0.1", 0))
        return sock.getsockname()[1]

def send(port, method, path, body=None, headers=None):
    conn = http.client.HTTPConnection("127.0.0.1", port, timeout=5)
    try:
        conn.request(method, path, body, headers or {})
        response = conn.getresponse()
        return response.status, response.headers, response.read()
    finally:
        conn.close()

@contextmanager
def serve(cmd, port, path, **options):
    process = subprocess.Popen(cmd, **options)
    try:
        for _ in range(100):
            assert process.poll() is None, f"{cmd[0]} failed to start"
            try:
                if send(port, "GET", path)[0] == 200:
                    break
            except ConnectionRefusedError:
                pass
            time.sleep(.05)
        else:
            raise RuntimeError(f"No response on {port}")
        yield
    finally:
        process.terminate()
        process.wait(timeout=5)

def calls():
    return json.loads(send(upstream, "GET", "/count")[2])["calls"]

def check(path, expected, visitor=None, action=None, remaining=None, stream=False, key="visitors",
          visitor_header="X-Stoke-Visitor", rpm=False):
    headers = {"Content-Type": "application/json", "Authorization": "Bearer " + key}
    if visitor:
        headers[visitor_header] = visitor
    if action:
        headers["X-Stoke-Action"] = action
    prompt = str(uuid.uuid4())
    if path == responses:
        body = json.dumps({"model": "fixture", "input": prompt, "stream": stream})
    else:
        body = json.dumps({"model": "messages-fixture" if path == messages else "fixture",
                           "stream": stream, "temperature": .2, "max_tokens": 64,
                           "messages": [{"role": "user", "content": prompt}]})
    before = calls()
    status, result, data = send(gateway, "POST", path, body, headers)
    assert status == expected, (path, status, expected, data[:100])
    assert calls() - before == int(expected == 200), f"Unexpected upstream calls for {path}"
    assert result.get("X-Stoke-Admission-Denied") == ("1" if expected == 429 else None)
    if remaining is not None:
        assert result.get("X-Stoke-Visitor-Limit") == "2", result
        assert result.get("X-Stoke-Visitor-Remaining") == str(remaining), result
    if stream and status == 200:
        assert (b"response.completed" if path == responses else b"[DONE]") in data, data[:100]
    if rpm:
        assert result.get("X-Stoke-Rate-Limited") == "1"

upstream = port()
with tempfile.TemporaryDirectory() as work, serve([sys.executable, sys.argv[2], str(upstream)], upstream, "/count"):
    gateway = port()
    ledger = pathlib.Path(work) / "visitors"
    (pathlib.Path(work) / "stoke.toml").write_text(f"""
routing = "single"
[server]
host = "127.0.0.1"
port = {gateway}
[[providers]]
name = "mock"
base_url = "http://127.0.0.1:{upstream}/v1"
tier = "local"
models = ["fixture"]
[[providers]]
name = "messages"
type = "anthropic"
base_url = "http://127.0.0.1:{upstream}"
tier = "local"
models = ["messages-fixture"]
[[keys]]
key = "visitors"
scopes = ["text"]
visitor_daily_actions = 2
visitor_max_calls_per_action = 2
rate_limit_rpm = 10
[[keys]]
key = "visitor-rate"
scopes = ["text"]
visitor_daily_actions = 2
visitor_max_calls_per_action = 2
rate_limit_rpm = 2
[[routes]]
name = "review"
path = "/v1/review/completions"
routing = "single"
""")
    def start():
        env = dict(HOME=work, STOKE_API_KEYS="visitors,visitor-rate,ordinary",
                   STOKE_LEDGER_PATH=str(pathlib.Path(work) / "ledger.db"),
                   STOKE_VISITOR_LEDGER=str(ledger))
        return serve([binary], gateway, "/health", cwd=work, env=env)

    chat, review = "/v1/chat/completions", "/v1/review/completions"
    messages, responses = "/v1/messages", "/v1/responses"
    alice, bob, one, two, three = (str(uuid.uuid4()) for _ in range(5))
    with start():
        check(chat, 401, alice, one, key="unknown")
        check(chat, 400, action=one)
        check(responses, 400)
        check(messages, 400, alice, "malformed")
        check(review, 400, "malformed", one)
        check(review, 200, alice, one, remaining=1, stream=True, visitor_header="X-Ozperium-Visitor")
        check(chat, 200, alice, one, remaining=1)
        check(chat, 429, alice, one)
        check(messages, 200, alice, two, remaining=0)
        check(review, 429, alice, three)
        check(chat, 200, bob, one, remaining=1)
        check(chat, 200, key="ordinary")
    with start():
        check(messages, 429, alice, three)
        check(review, 429, alice, one)
        # A follow-up can use the second pass of the last action, even after restart.
        check(responses, 200, alice, two, remaining=0, stream=True)
        check(chat, 200, bob, two, remaining=0)
        # This second key isolates RPM from pre-restart hits in the durable ledger.
        check(chat, 200, alice, one, key="visitor-rate", remaining=1)
        check(chat, 200, bob, one, key="visitor-rate", remaining=1)
        check(review, 429, str(uuid.uuid4()), one, key="visitor-rate", rpm=True)
    print("VISITOR SMOKE PASSED (auth, chat, messages, responses, two passes, streaming, restart, RPM)")
PY
