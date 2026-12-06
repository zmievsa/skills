"""Regression tests for prompt-ab-test replay and mock MCP scripts."""

from __future__ import annotations

import json
import subprocess
import sys
from pathlib import Path

SCRIPTS_DIR = Path(__file__).resolve().parent
MOCK_MCP = SCRIPTS_DIR / "mock_mcp.py"
SLICE_SESSION = SCRIPTS_DIR / "slice_session.py"


def _run_mcp_requests(fixture_path: Path, log_path: Path, requests: list[dict]) -> list[dict]:
    payload = "\n".join(json.dumps(r) for r in requests) + "\n"
    res = subprocess.run(
        [sys.executable, str(MOCK_MCP), "--fixture", str(fixture_path), "--log", str(log_path)],
        input=payload,
        capture_output=True,
        text=True,
        check=True,
        timeout=15,
    )
    return [json.loads(line) for line in res.stdout.splitlines() if line.strip()]


def test__mock_mcp__when_initialized_and_tools_called__should_match_responses_and_log_calls(tmp_path: Path) -> None:
    snap = tmp_path / "thread_snap.txt"
    snap.write_text("historical thread output", encoding="utf-8")

    fixture = {
        "serverName": "test-server",
        "tools": [
            {
                "name": "schedule_task",
                "description": "Schedule a job",
                "inputSchema": {"type": "object", "properties": {"prompt": {"type": "string"}}},
                "responses": [{"match": {"prompt": "special"}, "text": "matched-special"}],
                "default": {"text": "{\"scheduled\": true}"},
            },
            {
                "name": "read_thread",
                "description": "Read a thread",
                "default": {"response_file": str(snap)},
            },
        ],
    }
    fixture_path = tmp_path / "fixture.json"
    fixture_path.write_text(json.dumps(fixture), encoding="utf-8")
    log_path = tmp_path / "calls.jsonl"

    responses = _run_mcp_requests(
        fixture_path,
        log_path,
        [
            {"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"protocolVersion": "2024-11-05"}},
            {"jsonrpc": "2.0", "method": "notifications/initialized"},
            {"jsonrpc": "2.0", "id": 2, "method": "tools/list"},
            {"jsonrpc": "2.0", "id": 3, "method": "tools/call", "params": {"name": "schedule_task", "arguments": {"prompt": "normal run"}}},
            {"jsonrpc": "2.0", "id": 4, "method": "tools/call", "params": {"name": "schedule_task", "arguments": {"prompt": "a special case"}}},
            {"jsonrpc": "2.0", "id": 5, "method": "tools/call", "params": {"name": "read_thread", "arguments": {}}},
            {"jsonrpc": "2.0", "id": 6, "method": "tools/call", "params": {"name": "missing_tool", "arguments": {}}},
        ],
    )

    assert len(responses) == 6
    assert responses[0]["result"]["serverInfo"]["name"] == "test-server"
    assert [t["name"] for t in responses[1]["result"]["tools"]] == ["schedule_task", "read_thread"]
    assert responses[2]["result"]["content"][0]["text"] == '{"scheduled": true}'
    assert responses[2]["result"]["isError"] is False
    assert responses[3]["result"]["content"][0]["text"] == "matched-special"
    assert responses[4]["result"]["content"][0]["text"] == "historical thread output"
    assert responses[5]["result"]["isError"] is True

    logged = [json.loads(line) for line in log_path.read_text(encoding="utf-8").splitlines()]
    assert [e["tool"] for e in logged] == ["schedule_task", "schedule_task", "read_thread", "missing_tool"]
    assert logged[1]["arguments"] == {"prompt": "a special case"}


def test__slice_claude__when_cut_before_user_turn_with_dangling_tool_use__should_strip_dangling_and_rewrite_metadata(
    tmp_path: Path,
) -> None:
    src = tmp_path / "orig.jsonl"
    records = [
        {"type": "user", "uuid": "u1", "parentUuid": None, "sessionId": "old-sid", "cwd": "/orig/dir", "message": {"role": "user", "content": "hi"}},
        {"type": "assistant", "uuid": "a1", "parentUuid": "u1", "sessionId": "old-sid", "cwd": "/orig/dir", "message": {"role": "assistant", "content": [{"type": "text", "text": "hello"}]}},
        {"type": "assistant", "uuid": "a2", "parentUuid": "a1", "sessionId": "old-sid", "cwd": "/orig/dir", "message": {"role": "assistant", "content": [{"type": "tool_use", "id": "t1", "name": "Read", "input": {}}]}},
        {"type": "user", "uuid": "u2", "parentUuid": "a2", "sessionId": "old-sid", "cwd": "/orig/dir", "message": {"role": "user", "content": "Replay me!"}},
    ]
    src.write_text("\n".join(json.dumps(r) for r in records) + "\n", encoding="utf-8")

    sandbox_cwd = tmp_path / "sandbox_cwd"
    sandbox_cwd.mkdir()
    out_jsonl = tmp_path / "staged" / "new-sid.jsonl"

    res = subprocess.run(
        [
            sys.executable,
            str(SLICE_SESSION),
            "claude",
            "--source",
            str(src),
            "--before-line",
            "4",
            "--cwd",
            str(sandbox_cwd),
            "--out",
            str(out_jsonl),
            "--session-id",
            "new-sid",
        ],
        capture_output=True,
        text=True,
        check=True,
    )
    info = json.loads(res.stdout)
    assert info["session_id"] == "new-sid"
    assert info["sliced_records"] == 2
    assert info["extracted_next_prompt"] == "Replay me!"
    assert "--system-prompt-snapshot" in info["replay_cmd"]

    sliced = [json.loads(line) for line in out_jsonl.read_text(encoding="utf-8").splitlines()]
    assert len(sliced) == 2
    assert all(r["sessionId"] == "new-sid" for r in sliced)
    assert all(r["cwd"] == str(sandbox_cwd.resolve()) for r in sliced)

    clean = subprocess.run(
        [sys.executable, str(SLICE_SESSION), "cleanup", "--path", str(out_jsonl)],
        capture_output=True,
        text=True,
        check=True,
    )
    clean_info = json.loads(clean.stdout)
    assert clean_info["removed"] is True
    assert not out_jsonl.exists()


def test__slice_codex__when_isolated_home_staged__should_rewrite_session_meta_and_copy_overlays(
    tmp_path: Path,
) -> None:
    src = tmp_path / "rollout.jsonl"
    records = [
        {"type": "session_meta", "payload": {"id": "old-codex-id", "cwd": "/orig"}},
        {"type": "response_item", "payload": {"role": "user", "content": "first"}},
        {"type": "response_item", "payload": {"role": "user", "content": "second"}},
    ]
    src.write_text("\n".join(json.dumps(r) for r in records) + "\n", encoding="utf-8")

    agents = tmp_path / "AGENTS.md"
    agents.write_text("Variant B instructions\n", encoding="utf-8")
    codex_home = tmp_path / "codex_home"

    res = subprocess.run(
        [
            sys.executable,
            str(SLICE_SESSION),
            "codex",
            "--source",
            str(src),
            "--before-line",
            "3",
            "--codex-home",
            str(codex_home),
            "--agents-md",
            str(agents),
            "--session-id",
            "fork-sid-1",
        ],
        capture_output=True,
        text=True,
        check=True,
    )
    info = json.loads(res.stdout)
    assert info["session_id"] == "fork-sid-1"
    assert info["sliced_records"] == 2
    assert (codex_home / "AGENTS.md").read_text(encoding="utf-8") == "Variant B instructions\n"

    rollout = Path(info["rollout_path"])
    sliced = [json.loads(line) for line in rollout.read_text(encoding="utf-8").splitlines()]
    assert len(sliced) == 2
    assert sliced[0]["payload"]["id"] == "fork-sid-1"
