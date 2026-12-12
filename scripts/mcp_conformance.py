#!/usr/bin/env python3
"""Interop check of /mcp against the official MCP Python SDK v2 client.

Needs `pip install 'mcp>=2'` (not a Stoke runtime dependency). Runs against a
live gateway: STOKE_ADMIN_KEY must be the admin key, STOKE_APP_KEY optionally
an app key (expected to be refused). Prints a JSON-lines transcript with no
secrets. Exits non-zero on the first failed check.

  python3 scripts/mcp_conformance.py --url http://127.0.0.1:8787/mcp \
      [--stoke-cli target/debug/stoke-cli] [--write]

--write also creates and revokes a throwaway key (the secret is never printed).
"""
import argparse
import asyncio
import json
import os
import sys

from mcp import Client, StdioServerParameters
from mcp.client.streamable_http import streamable_http_client
from mcp.shared._httpx_utils import create_mcp_http_client

EXPECTED_TOOLS = ["status", "list_models", "list_routes", "budget", "usage",
                  "list_apps_and_keys", "create_key", "revoke_key", "set_app_models"]


def emit(**record):
    print(json.dumps(record, sort_keys=True), flush=True)


def http_client(url, key):
    headers = {"authorization": f"Bearer {key}"} if key else {}
    return streamable_http_client(url, http_client=create_mcp_http_client(headers=headers))


async def exercise(label, client, expect_version, write=False, app=None):
    async with client as c:
        version = c.protocol_version
        assert version == expect_version, (label, version)
        tools = (await c.list_tools()).tools
        names = [t.name for t in tools]
        assert names == EXPECTED_TOOLS, names
        hints = {t.name: (t.annotations.read_only_hint, t.annotations.destructive_hint) for t in tools}
        assert hints["revoke_key"] == (False, True) and hints["status"][0] is True, hints
        status = await c.call_tool("status", {})
        assert not status.is_error, status
        data = status.structured_content
        emit(check=label, protocol_version=version, tools=len(names),
             server_version=data["version"], server_info=(c.server_info.name if c.server_info else None))
        budget = await c.call_tool("budget", {})
        assert not budget.is_error
        bad = await c.call_tool("usage", {"group_by": ["prompt"]})
        assert bad.is_error, "invalid arguments are tool errors"
        if write:
            created = await c.call_tool("create_key", {"app": app, "name": f"conformance-{label}", "budget_usd": 0.01,
                                                       "expires_in_days": 1})
            assert not created.is_error, created
            key = created.structured_content
            assert key["secret"].startswith("sk-stoke-")
            revoked = await c.call_tool("revoke_key", {"id": key["id"]})
            assert not revoked.is_error and revoked.structured_content["status"] == "revoked"
            emit(check=f"{label}:create+revoke", id=key["id"], secret="<redacted>", status="revoked")


async def expect_refused(label, url, key):
    try:
        async with Client(http_client(url, key)) as c:
            await c.list_tools()
    except BaseException as e:  # noqa: BLE001 - any connect/auth failure is the pass condition
        emit(check=label, refused=True, error=type(e).__name__)
        return
    raise AssertionError(f"{label}: connection was not refused")


async def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--url", default="http://127.0.0.1:8787/mcp")
    ap.add_argument("--stoke-cli")
    ap.add_argument("--write", action="store_true")
    ap.add_argument("--app", default="hermes")
    args = ap.parse_args()
    admin = os.environ.get("STOKE_ADMIN_KEY", "")
    if not admin:
        sys.exit("STOKE_ADMIN_KEY is required")
    import importlib.metadata as md
    emit(check="sdk", mcp_version=md.version("mcp"))

    await exercise("http:auto", Client(http_client(args.url, admin)), "2026-07-28", args.write, args.app)
    await exercise("http:2026-07-28", Client(http_client(args.url, admin), mode="2026-07-28"), "2026-07-28")
    await exercise("http:legacy", Client(http_client(args.url, admin), mode="legacy"), "2025-11-25", args.write, args.app)
    if args.stoke_cli:
        params = StdioServerParameters(command=os.path.abspath(args.stoke_cli), args=["mcp", "--url", args.url],
                                       env={"STOKE_ADMIN_KEY": admin})
        await exercise("stdio:auto", Client(params), "2026-07-28")
        await exercise("stdio:legacy", Client(params, mode="legacy"), "2025-11-25")
    await expect_refused("http:no-key", args.url, "")
    if os.environ.get("STOKE_APP_KEY"):
        await expect_refused("http:app-key", args.url, os.environ["STOKE_APP_KEY"])
    emit(check="all", ok=True)


if __name__ == "__main__":
    asyncio.run(main())
