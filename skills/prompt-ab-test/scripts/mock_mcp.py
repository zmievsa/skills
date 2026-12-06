#!/usr/bin/env python3
"""Minimal zero-dependency stdio MCP server for blind A/B test sandboxes.

Exposes the exact tool names and schemas from a JSON fixture, returns static or
argument-matched responses, and records every tools/call invocation to a JSONL log.

Usage:
  uv run --no-project python scripts/mock_mcp.py --fixture fixture.json --log calls.jsonl
"""

from __future__ import annotations

import argparse
import json
import sys
from datetime import datetime, timezone
from pathlib import Path
from typing import Any


def _matches(rule_match: dict[str, Any], arguments: dict[str, Any]) -> bool:
    for key, expected in rule_match.items():
        if key not in arguments:
            return False
        actual = arguments[key]
        if isinstance(expected, str) and isinstance(actual, str):
            if expected not in actual:
                return False
        elif actual != expected:
            return False
    return True


def _resolve_response(tool_def: dict[str, Any], arguments: dict[str, Any], base_dir: Path) -> tuple[str, bool]:
    for rule in tool_def.get("responses", []):
        if _matches(rule.get("match", {}), arguments):
            return _materialize(rule, base_dir)
    default = tool_def.get("default", {"text": json.dumps({"status": "ok"}), "isError": False})
    return _materialize(default, base_dir)


def _materialize(entry: dict[str, Any], base_dir: Path) -> tuple[str, bool]:
    is_error = bool(entry.get("isError", False))
    if "response_file" in entry:
        p = Path(entry["response_file"])
        if not p.is_absolute():
            p = base_dir / p
        return p.read_text(encoding="utf-8"), is_error
    text = entry.get("text", json.dumps({"status": "ok"}))
    if not isinstance(text, str):
        text = json.dumps(text)
    return text, is_error


def _write_msg(msg: dict[str, Any]) -> None:
    sys.stdout.write(json.dumps(msg, separators=(",", ":")) + "\n")
    sys.stdout.flush()


def _log_call(log_path: Path | None, entry: dict[str, Any]) -> None:
    if log_path is None:
        return
    log_path.parent.mkdir(parents=True, exist_ok=True)
    with log_path.open("a", encoding="utf-8") as fh:
        fh.write(json.dumps(entry, ensure_ascii=False) + "\n")


def serve(fixture_path: Path, log_path: Path | None) -> None:
    fixture = json.loads(fixture_path.read_text(encoding="utf-8"))
    base_dir = fixture_path.parent
    server_name = fixture.get("serverName", "mock-mcp")
    tools_list = fixture.get("tools", [])
    tools_by_name = {t["name"]: t for t in tools_list}

    for raw_line in sys.stdin:
        line = raw_line.strip()
        if not line:
            continue
        try:
            req = json.loads(line)
        except json.JSONDecodeError:
            continue

        req_id = req.get("id")
        method = req.get("method", "")
        params = req.get("params") or {}

        # Notifications have no id and expect no response.
        if req_id is None:
            continue

        if method == "initialize":
            protocol = params.get("protocolVersion", "2024-11-05")
            _write_msg(
                {
                    "jsonrpc": "2.0",
                    "id": req_id,
                    "result": {
                        "protocolVersion": protocol,
                        "capabilities": {"tools": {}},
                        "serverInfo": {"name": server_name, "version": "0.1.0"},
                    },
                }
            )
        elif method == "ping":
            _write_msg({"jsonrpc": "2.0", "id": req_id, "result": {}})
        elif method == "tools/list":
            listed = [
                {
                    "name": t["name"],
                    "description": t.get("description", ""),
                    "inputSchema": t.get(
                        "inputSchema",
                        {"type": "object", "properties": {}, "additionalProperties": True},
                    ),
                }
                for t in tools_list
            ]
            _write_msg({"jsonrpc": "2.0", "id": req_id, "result": {"tools": listed}})
        elif method == "tools/call":
            name = params.get("name", "")
            arguments = params.get("arguments") or {}
            tool_def = tools_by_name.get(name)
            if tool_def is None:
                text = json.dumps({"error": f"Unknown tool: {name}"})
                is_error = True
            else:
                text, is_error = _resolve_response(tool_def, arguments, base_dir)
            _log_call(
                log_path,
                {
                    "ts": datetime.now(timezone.utc).isoformat(),
                    "tool": name,
                    "arguments": arguments,
                    "isError": is_error,
                    "response": text,
                },
            )
            _write_msg(
                {
                    "jsonrpc": "2.0",
                    "id": req_id,
                    "result": {
                        "content": [{"type": "text", "text": text}],
                        "isError": is_error,
                    },
                }
            )
        else:
            _write_msg(
                {
                    "jsonrpc": "2.0",
                    "id": req_id,
                    "error": {"code": -32601, "message": f"Method not found: {method}"},
                }
            )


def main() -> None:
    parser = argparse.ArgumentParser(description="Recording mock MCP server over stdio.")
    parser.add_argument("--fixture", required=True, type=Path, help="Path to JSON tool fixture.")
    parser.add_argument("--log", type=Path, default=None, help="Path to append recorded tool calls (JSONL).")
    args = parser.parse_args()
    serve(args.fixture.resolve(), args.log.resolve() if args.log else None)


if __name__ == "__main__":
    main()
