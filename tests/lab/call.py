#!/usr/bin/env python3
"""Calls one of the lab's tools from a shell, for CI and for agents whose app
has no MCP connection. Standard library only.

    export SEEDSYNC_LAB_URL=http://127.0.0.1:8765/mcp SEEDSYNC_LAB_TOKEN=...
    tests/lab/call.py                       # lists the tools
    tests/lab/call.py lab_status
    tests/lab/call.py install_build '{"who": "me", "version": "1.1.0"}'

Waits for long jobs and prints their steps as they happen. Exits 1 on an
error, or if a scenario did not pass.
"""

import json
import os
import sys
import urllib.error
import urllib.request

URL = os.environ.get("SEEDSYNC_LAB_URL", "http://127.0.0.1:8765/mcp")


def rpc(method, params):
    body = {"jsonrpc": "2.0", "id": 1, "method": method, "params": params}
    headers = {"Content-Type": "application/json", "Accept": "application/json, text/event-stream",
               "MCP-Protocol-Version": "2025-06-18", "User-Agent": "seedsync-lab-call"}
    # Without a token here, a proxy in between may add the login.
    if token := os.environ.get("SEEDSYNC_LAB_TOKEN"):
        headers["Authorization"] = f"Bearer {token}"
    request = urllib.request.Request(URL, json.dumps(body).encode(), headers)
    try:
        with urllib.request.urlopen(request, timeout=100) as r:
            answer = json.loads(r.read())
    except urllib.error.HTTPError as e:
        sys.exit(f"the lab answered HTTP {e.code}: {e.read().decode(errors='replace')[:300]}")
    except OSError as e:
        sys.exit(f"can't reach the lab at {URL}: {e}")
    if "error" in answer:
        sys.exit(f"error: {answer['error']}")
    return answer["result"]


def tool(name, arguments):
    result = rpc("tools/call", {"name": name, "arguments": arguments})
    text = result["content"][0]["text"]
    if result.get("isError"):
        sys.exit(text)
    return json.loads(text)


def main():
    if len(sys.argv) < 2:
        for t in rpc("tools/list", {})["tools"]:
            print(f"{t['name']}({', '.join(t['inputSchema'].get('properties', {}))})\n    "
                  + " ".join(t["description"].split()))
        return
    arguments = json.loads(sys.argv[2]) if len(sys.argv) > 2 else {}
    answer = tool(sys.argv[1], arguments)
    shown = []
    while answer.get("state") == "running":
        # Only the newest steps come back, so print the ones not seen yet.
        new = answer["steps"]
        for i in range(len(new) + 1):
            if new[: len(new) - i] == shown[-(len(new) - i):] or i == len(new):
                fresh = new[len(new) - i:]
                break
        print(*fresh, sep="\n", end="\n" if fresh else "", file=sys.stderr, flush=True)
        shown += fresh
        answer = tool("job_result", {})
    print(json.dumps(answer, indent=1, ensure_ascii=False))
    result = answer.get("result")
    bad = isinstance(result, dict) and (result.get("failed") or result.get("no_verdict") or result.get("same") is False)
    if answer.get("error") or bad:
        sys.exit(1)


if __name__ == "__main__":
    main()
