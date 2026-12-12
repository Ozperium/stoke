#!/usr/bin/env python3
"""End-to-end smoke for the /mcp management endpoint (stdlib only).

Starts the real gateway against the stdlib mock Responses provider and checks:
auth (401 without/with a wrong key, 403 for an app key), both protocol eras on
one endpoint, create_key -> the new key works on /v1/responses at once ->
survives a restart -> revoke_key -> 401 at once and after restart, the stdio
bridge (`stoke-cli mcp`), digest-only/owner-only persistence and a secret-free
audit log, and that the TOML key and its ledger spend are untouched.

Usage: python3 scripts/smoke_mcp.py [target/debug/stoke] [target/debug/stoke-cli]
"""
import json
import os
import shutil
import socket
import stat
import subprocess
import sys
import tempfile
import time
import urllib.error
import urllib.request
from typing import Any

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
BIN = os.path.abspath(sys.argv[1] if len(sys.argv) > 1 else os.path.join(ROOT, "target/debug/stoke"))
CLI = os.path.abspath(sys.argv[2] if len(sys.argv) > 2 else os.path.join(ROOT, "target/debug/stoke-cli"))
ADMIN = "smoke-admin-" + os.urandom(12).hex()
APP_KEY = "smoke-app-" + os.urandom(12).hex()
MODERN = "2026-07-28"


def free_port():
    with socket.socket() as s:
        s.bind(("127.0.0.1", 0))
        return s.getsockname()[1]


def http(method, url, body=None, headers=None) -> "tuple[int, Any]":
    data = None if body is None else (body if isinstance(body, bytes) else json.dumps(body).encode())
    req = urllib.request.Request(url, data=data, method=method, headers=headers or {})
    if data is not None:
        req.add_header("content-type", "application/json")
    try:
        with urllib.request.urlopen(req, timeout=20) as resp:
            raw = resp.read()
            return resp.status, (json.loads(raw) if raw else None)
    except urllib.error.HTTPError as e:
        raw = e.read()
        try:
            return e.code, json.loads(raw) if raw else None
        except ValueError:
            return e.code, raw.decode(errors="replace")


def wait_health(port, log):
    for _ in range(100):
        try:
            if http("GET", f"http://127.0.0.1:{port}/health")[0] == 200:
                return
        except OSError:
            pass
        time.sleep(0.1)
    sys.stderr.write(open(log, encoding="utf-8").read())
    raise SystemExit("gateway did not start")


def main():
    tmp = tempfile.mkdtemp(prefix="stoke-mcp-smoke-")
    provider_port, port = free_port(), free_port()
    base = f"http://127.0.0.1:{port}"
    config = os.path.join(tmp, "stoke.toml")
    with open(config, "w", encoding="utf-8") as f:
        f.write(f"""routing = "single"
default_model = "gpt-test"

[server]
host = "127.0.0.1"
port = {port}

[[providers]]
name = "openai-test"
type = "openai"
base_url = "http://127.0.0.1:{provider_port}"
api_key_env = "OPENAI_API_KEY"
models = ["gpt-test", "stt-test"]
tier = "cloud"

[pricing.models."gpt-test"]
input_per_1m = 1.0
output_per_1m = 2.0

[pricing.responses_replay_context_tokens]
"gpt-test" = 900000

[[keys]]
key = "{APP_KEY}"
budget_usd = 100.0
app = "hermes"

[apps.hermes]
""")
    procs = []
    provider = subprocess.Popen(
        [sys.executable, os.path.join(ROOT, "scripts/mock_responses_provider.py"), str(provider_port)],
        stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    procs.append(provider)
    env = dict(os.environ, STOKE_CONFIG=config, STOKE_LEDGER_PATH=os.path.join(tmp, "ledger.db"),
               STOKE_API_KEYS=APP_KEY, STOKE_ADMIN_KEY=ADMIN, OPENAI_API_KEY="upstream-key")
    env.pop("STOKE_DEV", None)
    env.pop("STOKE_MANAGED_PATH", None)
    log = os.path.join(tmp, "stoke.log")

    def start():
        p = subprocess.Popen([BIN], cwd=tmp, env=env, stdout=open(log, "a"), stderr=subprocess.STDOUT)
        procs.append(p)
        wait_health(port, log)
        return p

    def stop(p):
        p.terminate()
        p.wait(timeout=10)

    def mcp_modern(method, params=None, key=ADMIN):
        params = dict(params or {})
        params["_meta"] = {"io.modelcontextprotocol/protocolVersion": MODERN,
                           "io.modelcontextprotocol/clientInfo": {"name": "smoke", "version": "1"},
                           "io.modelcontextprotocol/clientCapabilities": {}}
        headers = {"authorization": f"Bearer {key}", "accept": "application/json, text/event-stream",
                   "mcp-protocol-version": MODERN, "mcp-method": method}
        if "name" in params:
            headers["mcp-name"] = params["name"]
        return http("POST", f"{base}/mcp", {"jsonrpc": "2.0", "id": 1, "method": method, "params": params}, headers)

    def tool(name, args):
        status, body = mcp_modern("tools/call", {"name": name, "arguments": args})
        assert status == 200 and body["result"]["isError"] is False, (name, status, body)
        return body["result"]["structuredContent"]

    def responses(key):
        return http("POST", f"{base}/v1/responses", {"model": "gpt-test", "input": "hello", "stream": False},
                    {"x-stoke-key": key})

    try:
        for _ in range(50):
            try:
                if http("GET", f"http://127.0.0.1:{provider_port}/health")[0] == 200:
                    break
            except OSError:
                time.sleep(0.1)
        gateway = start()

        # Auth: no key 401, wrong key 401, app key 403.
        assert mcp_modern("server/discover", key="")[0] == 401
        assert http("POST", f"{base}/mcp", {}, {})[0] == 401
        assert mcp_modern("server/discover", key="wrong")[0] == 401
        assert mcp_modern("server/discover", key=APP_KEY)[0] == 403
        print("ok auth: none=401 wrong=401 app-key=403")

        # Modern era.
        status, body = mcp_modern("server/discover")
        assert status == 200, body
        assert MODERN in body["result"]["supportedVersions"] and body["result"]["resultType"] == "complete"
        status, body = mcp_modern("tools/list")
        assert len(body["result"]["tools"]) == 9, body
        print("ok modern: server/discover + tools/list (9 tools)")

        # Legacy era on the same endpoint.
        h = {"authorization": f"Bearer {ADMIN}"}
        status, body = http("POST", f"{base}/mcp", {"jsonrpc": "2.0", "id": 0, "method": "initialize", "params": {
            "protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "smoke", "version": "1"}}}, h)
        assert status == 200 and body["result"]["protocolVersion"] == "2025-06-18", body
        status, body = http("POST", f"{base}/mcp", {"jsonrpc": "2.0", "id": 1, "method": "tools/call",
                            "params": {"name": "budget", "arguments": {}}}, dict(h, **{"mcp-protocol-version": "2025-06-18"}))
        assert status == 200 and body["result"]["isError"] is False, body
        print("ok legacy: initialize 2025-06-18 + tools/call")

        # Baseline traffic on the TOML key (spend must survive everything below).
        assert responses(APP_KEY)[0] == 200
        toml_spend = [k for k in tool("budget", {})["keys"] if k["source"] == "toml"][0]["spend_usd"]
        assert toml_spend > 0

        created = tool("create_key", {"app": "hermes", "name": "smoke", "budget_usd": 1.5, "rate_limit_rpm": 60})
        secret, key_id = created["secret"], created["id"]
        status, body = responses(secret)
        assert status == 200 and body["object"] == "response", (status, body)
        status, budget = http("GET", f"{base}/v1/budget", headers={"x-stoke-key": secret})
        assert status == 200 and budget["keys"][0]["limit_usd"] == 1.5 and budget["keys"][0]["spend_usd"] > 0, budget
        print("ok create_key: new key served /v1/responses immediately with its 1.5 USD cap")

        state_path = os.path.join(tmp, "stoke.managed.json")
        raw = open(state_path, encoding="utf-8").read()
        assert secret not in raw and ADMIN not in raw and APP_KEY not in raw
        assert stat.S_IMODE(os.stat(state_path).st_mode) == 0o600
        audit = open(state_path + ".audit.jsonl", encoding="utf-8").read()
        assert "create_key" in audit and secret not in audit and ADMIN not in audit
        listing = json.dumps(tool("list_apps_and_keys", {}))
        assert secret not in listing and APP_KEY not in listing
        print("ok persistence: digest-only state (0600), secret-free audit and listings")

        stop(gateway)
        gateway = start()
        assert responses(secret)[0] == 200, "managed key survives restart"
        status, budget = http("GET", f"{base}/v1/budget", headers={"x-stoke-key": secret})
        assert budget["keys"][0]["limit_usd"] == 1.5, budget
        print("ok restart: managed key and cap restored")

        revoked = tool("revoke_key", {"id": key_id})
        assert revoked["status"] == "revoked"
        assert responses(secret)[0] == 401, "revoked key refused at once"
        stop(gateway)
        gateway = start()
        assert responses(secret)[0] == 401, "revocation survives restart"
        assert responses(APP_KEY)[0] == 200, "TOML key unaffected"
        after = [k for k in tool("budget", {})["keys"] if k["source"] == "toml"][0]
        assert after["spend_usd"] > toml_spend and after["cap_usd"] == 100.0, after
        print("ok revoke_key: 401 immediately and after restart; TOML key/ledger intact")

        # stdio bridge: modern discover + legacy initialize, same implementation.
        lines = [
            {"jsonrpc": "2.0", "id": 1, "method": "server/discover", "params": {"_meta": {
                "io.modelcontextprotocol/protocolVersion": MODERN, "io.modelcontextprotocol/clientCapabilities": {}}}},
            {"jsonrpc": "2.0", "id": 2, "method": "initialize", "params": {
                "protocolVersion": "2025-11-25", "capabilities": {}, "clientInfo": {"name": "stdio", "version": "1"}}},
            {"jsonrpc": "2.0", "method": "notifications/initialized"},
            {"jsonrpc": "2.0", "id": 3, "method": "tools/call", "params": {"name": "status", "arguments": {}}},
        ]
        out = subprocess.run([CLI, "mcp", "--url", f"{base}/mcp"], input="".join(json.dumps(l) + "\n" for l in lines),
                             capture_output=True, text=True, timeout=30,
                             env={"PATH": os.environ.get("PATH", ""), "STOKE_ADMIN_KEY": ADMIN})
        replies = [json.loads(l) for l in out.stdout.splitlines() if l.strip()]
        assert [r["id"] for r in replies] == [1, 2, 3], out
        assert MODERN in replies[0]["result"]["supportedVersions"]
        assert replies[1]["result"]["protocolVersion"] == "2025-11-25"
        assert replies[2]["result"]["structuredContent"]["service"] == "stoke"
        assert ADMIN not in out.stdout and ADMIN not in out.stderr
        bad = subprocess.run([CLI, "mcp", "--url", f"{base}/mcp"], input=json.dumps(lines[0]) + "\n",
                             capture_output=True, text=True, timeout=30,
                             env={"PATH": os.environ.get("PATH", ""), "STOKE_ADMIN_KEY": APP_KEY})
        err = json.loads(bad.stdout.splitlines()[0])
        assert "403" in err["error"]["message"], bad
        print("ok stdio: stoke-cli mcp bridges both eras; app key refused (403)")
        stop(gateway)
        print("smoke_mcp: all checks passed")
    finally:
        for p in procs:
            if p.poll() is None:
                p.kill()
        shutil.rmtree(tmp, ignore_errors=True)


if __name__ == "__main__":
    main()
