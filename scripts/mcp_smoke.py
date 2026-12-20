#!/usr/bin/env python3
"""Stdio JSON-RPC smoke test for the Rust `mark-mcp` binary (stdlib only)."""

from __future__ import annotations

import argparse
import json
import os
import shutil
import subprocess
import sys
from pathlib import Path
from typing import Any

REPO_ROOT = Path(__file__).resolve().parents[1]


def resolve_binary(explicit: str | None) -> str:
    if explicit:
        return explicit
    env_bin = os.environ.get("MARK_MCP_BIN")
    if env_bin:
        return env_bin
    for rel in ("target/release/mark-mcp", "target/debug/mark-mcp"):
        candidate = REPO_ROOT / rel
        if candidate.is_file():
            return str(candidate)
    found = shutil.which("mark-mcp")
    if found:
        return found
    raise SystemExit("mark-mcp binary not found; build with `cargo build --release`")


def rpc(proc: subprocess.Popen[str], req: dict[str, Any]) -> dict[str, Any]:
    assert proc.stdin is not None and proc.stdout is not None
    proc.stdin.write(json.dumps(req) + "\n")
    proc.stdin.flush()
    line = proc.stdout.readline()
    if not line:
        stderr = proc.stderr.read() if proc.stderr else ""
        raise RuntimeError(f"mark-mcp exited early: {stderr}")
    return json.loads(line)


def main() -> None:
    parser = argparse.ArgumentParser(description="Smoke test mark-mcp over stdio")
    parser.add_argument("--bin", dest="binary", help="Path to mark-mcp binary")
    parser.add_argument("--query", default="kubernetes", help="Sample search query")
    args = parser.parse_args()

    binary = resolve_binary(args.binary)
    proc = subprocess.Popen(
        [binary],
        stdin=subprocess.PIPE,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
    )
    try:
        init = rpc(
            proc,
            {
                "jsonrpc": "2.0",
                "id": 1,
                "method": "initialize",
                "params": {"protocolVersion": "2024-11-05"},
            },
        )
        assert "result" in init, f"initialize failed: {init}"

        tools_resp = rpc(proc, {"jsonrpc": "2.0", "id": 2, "method": "tools/list"})
        tools = [t["name"] for t in tools_resp["result"]["tools"]]
        print("TOOLS:", tools)
        assert {"search_history", "get_session", "list_recent"} <= set(tools)

        search = rpc(
            proc,
            {
                "jsonrpc": "2.0",
                "id": 3,
                "method": "tools/call",
                "params": {
                    "name": "search_history",
                    "arguments": {"query": args.query, "mode": "keyword", "limit": 3},
                },
            },
        )
        print("\n=== search_history ===")
        print(search["result"]["content"][0]["text"][:600])

        rec = rpc(
            proc,
            {
                "jsonrpc": "2.0",
                "id": 4,
                "method": "tools/call",
                "params": {"name": "list_recent", "arguments": {"limit": 2}},
            },
        )
        rec_text = rec["result"]["content"][0]["text"]
        print("\n=== list_recent ===")
        print(rec_text[:400])

        first_line = rec_text.splitlines()[0] if rec_text.splitlines() else ""
        if "[" in first_line and "]" in first_line:
            sid = first_line.split("[", 1)[1].split("]", 1)[0]
            full = rpc(
                proc,
                {
                    "jsonrpc": "2.0",
                    "id": 5,
                    "method": "tools/call",
                    "params": {
                        "name": "get_session",
                        "arguments": {"session_id": sid},
                    },
                },
            )
            print("\n=== get_session", sid, "===")
            print(full["result"]["content"][0]["text"][:400])
    finally:
        if proc.stdin:
            proc.stdin.close()
        proc.wait(timeout=10)
        if proc.returncode != 0:
            stderr = proc.stderr.read() if proc.stderr else ""
            sys.exit(f"mark-mcp exited with {proc.returncode}: {stderr}")


if __name__ == "__main__":
    main()
