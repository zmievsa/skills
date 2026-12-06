#!/usr/bin/env python3
"""Slice a Claude or Codex session transcript before a target line for blind A/B replay.

Usage:
  # Stage a Claude session slice (lines 1..N-1) under a fresh UUID for --resume --fork-session:
  uv run --no-project python scripts/slice_session.py claude \
      --source /path/to/session.jsonl --before-line 248 --cwd /tmp/sandbox-repo

  # Remove a staged Claude slice after the A/B run:
  uv run --no-project python scripts/slice_session.py cleanup --path /path/to/staged.jsonl

  # Stage an isolated CODEX_HOME with a sliced rollout (supports .jsonl and .jsonl.zst):
  uv run --no-project python scripts/slice_session.py codex \
      --source /path/to/rollout.jsonl --before-line 160 --codex-home /tmp/codex-var-a
"""

from __future__ import annotations

import argparse
import json
import os
import re
import shutil
import subprocess
import uuid
from datetime import datetime, timezone
from pathlib import Path
from typing import Any


def encode_claude_cwd(cwd: str) -> str:
    resolved = os.path.realpath(cwd)
    return re.sub(r"[^a-zA-Z0-9-]", "-", resolved)


def _read_jsonl_lines(path: Path) -> list[str]:
    if path.suffix == ".zst":
        res = subprocess.run(["zstdcat", str(path)], check=True, capture_output=True, text=True)
        return res.stdout.splitlines()
    return path.read_text(encoding="utf-8").splitlines()


def _extract_user_prompt(raw_line: str) -> str | None:
    try:
        rec = json.loads(raw_line)
    except json.JSONDecodeError:
        return None
    if rec.get("type") != "user":
        return None
    content = (rec.get("message") or {}).get("content", "")
    if isinstance(content, str):
        return content
    if isinstance(content, list):
        parts = [b.get("text", "") for b in content if isinstance(b, dict) and b.get("type") == "text"]
        text = "\n".join(p for p in parts if p)
        return text or None
    return None


def _drop_trailing_dangling_tool_uses(records: list[dict[str, Any]]) -> list[dict[str, Any]]:
    """Ensure the sliced Claude prefix does not end on an assistant tool_use without its tool_result."""
    out = list(records)
    while out:
        last = out[-1]
        if last.get("type") != "assistant":
            break
        content = (last.get("message") or {}).get("content", [])
        if isinstance(content, list) and any(
            isinstance(b, dict) and b.get("type") == "tool_use" for b in content
        ):
            out.pop()
            continue
        break
    return out


def slice_claude(
    source: Path,
    before_line: int,
    cwd: str | None,
    out_path: Path | None,
    session_id: str | None,
    claude_projects_root: Path | None = None,
) -> dict[str, Any]:
    lines = _read_jsonl_lines(source)
    if before_line < 2 or before_line > len(lines) + 1:
        raise ValueError(f"--before-line must be between 2 and {len(lines) + 1} (got {before_line})")

    prefix_raw = lines[: before_line - 1]
    next_prompt = _extract_user_prompt(lines[before_line - 1]) if before_line <= len(lines) else None

    parsed: list[dict[str, Any]] = []
    source_cwd: str | None = None
    for raw in prefix_raw:
        if not raw.strip():
            continue
        rec = json.loads(raw)
        if source_cwd is None and isinstance(rec.get("cwd"), str):
            source_cwd = rec["cwd"]
        parsed.append(rec)

    parsed = _drop_trailing_dangling_tool_uses(parsed)
    target_cwd = os.path.realpath(cwd) if cwd else (os.path.realpath(source_cwd) if source_cwd else os.getcwd())
    new_sid = session_id or str(uuid.uuid4())

    rewritten: list[str] = []
    for rec in parsed:
        if "sessionId" in rec:
            rec["sessionId"] = new_sid
        if "cwd" in rec:
            rec["cwd"] = target_cwd
        rewritten.append(json.dumps(rec, ensure_ascii=False))

    if out_path is None:
        root = claude_projects_root or (Path.home() / ".claude" / "projects")
        enc = encode_claude_cwd(target_cwd)
        out_path = root / enc / f"{new_sid}.jsonl"

    out_path.parent.mkdir(parents=True, exist_ok=True)
    out_path.write_text("\n".join(rewritten) + "\n", encoding="utf-8")

    return {
        "session_id": new_sid,
        "jsonl_path": str(out_path),
        "cwd": target_cwd,
        "sliced_records": len(rewritten),
        "extracted_next_prompt": next_prompt,
        "replay_cmd": [
            "claude",
            "-p",
            "--resume",
            new_sid,
            "--fork-session",
            "--no-session-persistence",
            "--system-prompt-snapshot",
            "off",
        ],
    }


def slice_codex(
    source: Path,
    before_line: int,
    codex_home: Path,
    auth_source: Path | None = None,
    agents_md: Path | None = None,
    skills_dir: Path | None = None,
    config_toml: Path | None = None,
    session_id: str | None = None,
) -> dict[str, Any]:
    lines = _read_jsonl_lines(source)
    if before_line < 2 or before_line > len(lines) + 1:
        raise ValueError(f"--before-line must be between 2 and {len(lines) + 1} (got {before_line})")

    codex_home.mkdir(parents=True, exist_ok=True)
    src_auth = auth_source or (Path.home() / ".codex" / "auth.json")
    dst_auth = codex_home / "auth.json"
    if src_auth.exists() and not dst_auth.exists():
        dst_auth.symlink_to(src_auth)

    if agents_md is not None:
        shutil.copy2(agents_md, codex_home / "AGENTS.md")
    if config_toml is not None:
        shutil.copy2(config_toml, codex_home / "config.toml")
    if skills_dir is not None:
        dst_skills = codex_home / "skills"
        if dst_skills.exists():
            shutil.rmtree(dst_skills)
        shutil.copytree(skills_dir, dst_skills, symlinks=True)

    new_sid = session_id or str(uuid.uuid4())
    now = datetime.now(timezone.utc)
    sess_dir = codex_home / "sessions" / now.strftime("%Y") / now.strftime("%m") / now.strftime("%d")
    sess_dir.mkdir(parents=True, exist_ok=True)
    rollout_path = sess_dir / f"rollout-{now.strftime('%Y-%m-%dT%H-%M-%S')}-{new_sid}.jsonl"

    rewritten: list[str] = []
    for raw in lines[: before_line - 1]:
        if not raw.strip():
            continue
        rec = json.loads(raw)
        if rec.get("type") == "session_meta" and isinstance(rec.get("payload"), dict):
            rec["payload"]["id"] = new_sid
        rewritten.append(json.dumps(rec, ensure_ascii=False))

    rollout_path.write_text("\n".join(rewritten) + "\n", encoding="utf-8")

    return {
        "session_id": new_sid,
        "codex_home": str(codex_home),
        "rollout_path": str(rollout_path),
        "sliced_records": len(rewritten),
        "replay_env": {"CODEX_HOME": str(codex_home)},
        "replay_cmd": ["codex", "exec", "fork", new_sid],
    }


def cleanup_path(path: Path) -> dict[str, Any]:
    removed = False
    if path.exists():
        path.unlink()
        removed = True
    parent_removed = False
    parent = path.parent
    if parent.exists() and not any(parent.iterdir()):
        parent.rmdir()
        parent_removed = True
    return {"removed": removed, "parent_removed": parent_removed, "path": str(path)}


def main() -> None:
    parser = argparse.ArgumentParser(description="Slice Claude or Codex transcripts for A/B replay.")
    sub = parser.add_subparsers(dest="cmd", required=True)

    p_cl = sub.add_parser("claude", help="Stage a sliced Claude JSONL for --resume --fork-session.")
    p_cl.add_argument("--source", required=True, type=Path)
    p_cl.add_argument("--before-line", required=True, type=int)
    p_cl.add_argument("--cwd", default=None)
    p_cl.add_argument("--out", type=Path, default=None)
    p_cl.add_argument("--session-id", default=None)

    p_cx = sub.add_parser("codex", help="Stage an isolated CODEX_HOME with a sliced rollout.")
    p_cx.add_argument("--source", required=True, type=Path)
    p_cx.add_argument("--before-line", required=True, type=int)
    p_cx.add_argument("--codex-home", required=True, type=Path)
    p_cx.add_argument("--agents-md", type=Path, default=None)
    p_cx.add_argument("--skills-dir", type=Path, default=None)
    p_cx.add_argument("--config-toml", type=Path, default=None)
    p_cx.add_argument("--session-id", default=None)

    p_clean = sub.add_parser("cleanup", help="Delete a temporary staged session file.")
    p_clean.add_argument("--path", required=True, type=Path)

    args = parser.parse_args()
    if args.cmd == "claude":
        result = slice_claude(args.source, args.before_line, args.cwd, args.out, args.session_id)
    elif args.cmd == "codex":
        result = slice_codex(
            args.source,
            args.before_line,
            args.codex_home,
            agents_md=args.agents_md,
            skills_dir=args.skills_dir,
            config_toml=args.config_toml,
            session_id=args.session_id,
        )
    else:
        result = cleanup_path(args.path)

    print(json.dumps(result, indent=2, ensure_ascii=False))


if __name__ == "__main__":
    main()
