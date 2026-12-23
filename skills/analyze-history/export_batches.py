#!/usr/bin/env -S uv run --no-project python
"""Export deduplicated agent history sessions into UTF-8 byte-bounded swarm batches.

Sources (deduplicated via T3 statev2.sqlite nativeThreadRef.nativeId):
  - Antigravity transcript.jsonl (~/.t3/userdata/providers/antigravity, ~/.gemini/antigravity*)
    Preferred over T3 SQLite because T3 does not project Antigravity native search_web calls.
  - Claude Code / Desktop JSONL (~/.claude/projects/, including subagents/)
    and Claude Cowork audit.jsonl (~/Library/Application Support/Claude/local-agent-mode-sessions/)
  - Codex rollouts: BOTH .jsonl and .jsonl.zst (~/.codex/sessions/, ~/.codex/archived_sessions/)
  - T3 Code SQLite threads not backed by any richer transcript above (~/.t3/userdata/statev2.sqlite)

Guarantees:
  - Every batch file is <= --max-bytes UTF-8 bytes (default 77,000 B ~= 35k tokens).
  - Never splits a tool call away from its result (atomic turn units).
  - Oversized sessions split on turn boundaries, repeating metadata + prior user
    messages (provenance header) and 1 overlapping turn across consecutive chunks.
  - Emits manifest.json (for merge_results.py coverage checks) and batches.json
    (ready for ~/.agents/skills/swarm/run-swarm.py --batches-json).
"""

from __future__ import annotations

import argparse
import dataclasses
import datetime as dt
import json
import os
import re
import sqlite3
import subprocess
from pathlib import Path
from typing import Any

try:
    from compression import zstd as _stdlib_zstd  # Python 3.14+ stdlib (PEP 784)
except ImportError:  # pragma: no cover
    _stdlib_zstd = None

DEFAULT_TARGET_BYTES = 55_000  # ~25k tokens at ~2.2 UTF-8 bytes/token
DEFAULT_MAX_BYTES = 77_000  # ~35k tokens hard cap
DEFAULT_MAX_SESSIONS_PER_BATCH = 10
DEFAULT_OVERLAP_TURNS = 1
DEFAULT_MAX_TOOL_CHARS = 4_000
MAX_PROVENANCE_BYTES = 6_000
BASE64_RE = re.compile(r"(data:image/[a-zA-Z0-9.+-]+;base64,)[A-Za-z0-9+/=]{200,}")
LONG_B64_RE = re.compile(r"[A-Za-z0-9+/]{500,}={0,2}")
UUID_RE = re.compile(r"[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}", re.I)
USER_REQ_TAG_RE = re.compile(r"<user_request>\s*(.*?)\s*</user_request>", re.S)


@dataclasses.dataclass
class Turn:
    index: int
    user_text: str
    rendered: str


@dataclasses.dataclass
class Session:
    entity_id: str
    source: str
    title: str
    model: str
    updated_at: str
    group_key: str
    t3_thread_id: str | None
    t3_link: str | None
    raw_path: str | None
    parent_entity_id: str | None
    turns: list[Turn]


def scrub_text(text: str, limit: int) -> str:
    text = BASE64_RE.sub(r"\1<base64-omitted>", text)
    text = LONG_B64_RE.sub("<long-blob-omitted>", text)
    if len(text) > limit:
        return text[:limit] + f"\n...[truncated {len(text) - limit} chars]"
    return text


def utf8_len(s: str) -> int:
    return len(s.encode("utf-8"))


def truncate_utf8(s: str, max_bytes: int) -> str:
    b = s.encode("utf-8")
    if len(b) <= max_bytes:
        return s
    return b[: max(0, max_bytes - 24)].decode("utf-8", errors="ignore") + "\n...[truncated]"


def iso_date_from_mtime(path: Path) -> str:
    return dt.datetime.fromtimestamp(path.stat().st_mtime, tz=dt.timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ")


def read_text_maybe_zst(path: Path) -> str:
    if path.suffix != ".zst":
        return path.read_text(encoding="utf-8", errors="replace")
    raw = path.read_bytes()
    if _stdlib_zstd is not None:
        return _stdlib_zstd.decompress(raw).decode("utf-8", errors="replace")
    proc = subprocess.run(["zstd", "-dc", str(path)], capture_output=True, check=True)
    return proc.stdout.decode("utf-8", errors="replace")


def load_t3_metadata(db_path: Path) -> tuple[str | None, dict[str, dict[str, Any]], dict[str, dict[str, Any]]]:
    """Return (env_id, by_native_id, threads_by_id) from statev2.sqlite (read-only)."""
    if not db_path.is_file():
        return None, {}, {}
    env_file = db_path.parent / "environment-id"
    env_id = env_file.read_text(encoding="utf-8").strip() if env_file.is_file() else None

    conn = sqlite3.connect(f"file:{db_path}?mode=ro", uri=True)
    try:
        projects: dict[str, tuple[str, str]] = {}
        try:
            for pid, title, root in conn.execute("SELECT project_id, title, workspace_root FROM projection_projects"):
                projects[pid] = (title or "", root or "")
        except sqlite3.OperationalError:
            pass

        threads: dict[str, dict[str, Any]] = {}
        for tid, pid, title, provider, updated_at, pjson in conn.execute(
            "SELECT thread_id, project_id, title, default_provider, updated_at, payload_json "
            "FROM orchestration_v2_projection_threads WHERE deleted_at IS NULL"
        ):
            proj_title, proj_root = projects.get(pid or "", ("", ""))
            model = ""
            if pjson:
                try:
                    pj = json.loads(pjson)
                    model = (pj.get("modelSelection") or {}).get("model") or ""
                except Exception:
                    pass
            link = f"t3-thread://v2/{env_id}/{tid}" if env_id else tid
            threads[tid] = {
                "thread_id": tid,
                "project_id": pid or "",
                "project_title": proj_title,
                "project_root": proj_root,
                "title": title or "",
                "provider": provider or "",
                "model": model,
                "updated_at": updated_at or "",
                "link": link,
            }

        by_native: dict[str, dict[str, Any]] = {}
        native_pairs: list[tuple[str, str, str]] = []
        native_by_thread: dict[str, set[str]] = {}
        for tid, driver, pjson in conn.execute(
            "SELECT thread_id, driver, payload_json FROM orchestration_v2_projection_provider_threads"
        ):
            if not pjson or tid not in threads:
                continue
            try:
                pj = json.loads(pjson)
            except Exception:
                continue
            native_id = (pj.get("nativeThreadRef") or {}).get("nativeId")
            if native_id:
                native_pairs.append((tid, driver or "", native_id))
                native_by_thread.setdefault(tid, set()).add(native_id)
        for tid, driver, native_id in native_pairs:
            by_native[native_id] = {
                **threads[tid],
                "driver": driver,
                "multi_native": len(native_by_thread.get(tid, ())) > 1,
            }
    finally:
        conn.close()
    return env_id, by_native, threads


def load_scheduled_thread_ids(db_path: Path, since: str | None = None) -> set[str]:
    """Return all T3 thread_ids belonging to scheduled tasks (active or retired) in statev2.sqlite."""
    if not db_path.is_file():
        return set()
    conn = sqlite3.connect(f"file:{db_path}?mode=ro", uri=True)
    tids: set[str] = set()
    try:
        try:
            if since:
                rows = conn.execute(
                    "SELECT thread_id FROM scheduled_tasks WHERE thread_id IS NOT NULL "
                    "AND (last_run_at IS NULL OR last_run_at >= ?)",
                    (since,),
                )
            else:
                rows = conn.execute("SELECT thread_id FROM scheduled_tasks WHERE thread_id IS NOT NULL")
            for (tid,) in rows:
                if tid:
                    tids.add(tid)
        except sqlite3.OperationalError:
            pass
        try:
            if since:
                rows = conn.execute(
                    "SELECT thread_id FROM orchestration_v2_projection_threads "
                    "WHERE thread_id LIKE 'thread:project:%' AND updated_at >= ?",
                    (since,),
                )
            else:
                rows = conn.execute(
                    "SELECT thread_id FROM orchestration_v2_projection_threads "
                    "WHERE thread_id LIKE 'thread:project:%'"
                )
            for (tid,) in rows:
                if tid:
                    tids.add(tid)
        except sqlite3.OperationalError:
            pass
    finally:
        conn.close()
    return tids


def load_thread_ids_file(path: Path) -> set[str]:
    """Read thread IDs from a JSON array file or newline-separated text file."""
    text = path.read_text(encoding="utf-8").strip()
    if not text:
        return set()
    if text.startswith("["):
        data = json.loads(text)
        if not isinstance(data, list):
            raise SystemExit(f"--thread-ids-file JSON must be an array: {path}")
        return {str(x).strip() for x in data if str(x).strip()}
    return {
        line.strip()
        for line in text.splitlines()
        if line.strip() and not line.strip().startswith("#")
    }


def extract_claude_session(
    path: Path,
    by_native: dict[str, dict[str, Any]],
    max_tool_chars: int,
    *,
    is_cowork: bool = False,
) -> Session | None:
    is_subagent = path.parent.name == "subagents"
    session_id = path.parent.name if is_cowork else path.stem
    parent_sid = path.parent.parent.name if is_subagent else None

    records: list[dict[str, Any]] = []
    for line in path.read_text(encoding="utf-8", errors="replace").splitlines():
        if not line.strip():
            continue
        try:
            obj = json.loads(line)
            if isinstance(obj, dict):
                records.append(obj)
        except json.JSONDecodeError:
            continue
    if not records:
        return None

    tool_results: dict[str, str] = {}
    model = ""
    title = ""
    updated_at = iso_date_from_mtime(path)
    cwd = ""
    for r in records:
        if is_cowork and isinstance(r.get("session_id"), str) and r["session_id"]:
            session_id = r["session_id"]
        ts = r.get("timestamp")
        if isinstance(ts, str) and ts:
            updated_at = ts
        if not cwd and isinstance(r.get("cwd"), str):
            cwd = r["cwd"]
        if r.get("type") == "custom-title" and r.get("customTitle"):
            title = str(r["customTitle"])
        msg = r.get("message") or {}
        if r.get("type") == "assistant" and not model and msg.get("model"):
            model = str(msg["model"])
        if r.get("type") == "user":
            content = msg.get("content")
            if isinstance(content, list):
                for blk in content:
                    if isinstance(blk, dict) and blk.get("type") == "tool_result":
                        tid = str(blk.get("tool_use_id") or "")
                        c = blk.get("content")
                        txt = c if isinstance(c, str) else json.dumps(c, ensure_ascii=False)
                        if tid:
                            tool_results[tid] = scrub_text(txt, max_tool_chars)

    t3_info = by_native.get(session_id) or (by_native.get(parent_sid) if parent_sid else None)

    turns: list[Turn] = []
    cur_user = ""
    cur_parts: list[str] = []
    seen_tools: set[str] = set()

    def flush_turn() -> None:
        nonlocal cur_user, cur_parts
        if not cur_user and not cur_parts:
            return
        turns.append(Turn(index=len(turns) + 1, user_text=cur_user, rendered="\n".join(cur_parts).strip()))
        cur_user = ""
        cur_parts = []

    for r in records:
        rtype = r.get("type")
        msg = r.get("message") or {}
        if rtype == "user":
            content = msg.get("content")
            user_texts: list[str] = []
            if isinstance(content, str):
                user_texts.append(content)
            elif isinstance(content, list):
                for blk in content:
                    if isinstance(blk, dict) and blk.get("type") == "text" and blk.get("text"):
                        user_texts.append(str(blk["text"]))
            joined = "\n".join(user_texts).strip()
            if joined:
                flush_turn()
                cur_user = scrub_text(joined, 4000)
                cur_parts.append(f"USER:\n{cur_user}")
        elif rtype == "assistant":
            content = msg.get("content")
            if isinstance(content, str) and content.strip():
                cur_parts.append(f"ASSISTANT:\n{scrub_text(content.strip(), 4000)}")
            elif isinstance(content, list):
                for blk in content:
                    if not isinstance(blk, dict):
                        continue
                    btype = blk.get("type")
                    if btype == "text" and blk.get("text"):
                        cur_parts.append(f"ASSISTANT:\n{scrub_text(str(blk['text']).strip(), 4000)}")
                    elif btype == "tool_use":
                        tid = str(blk.get("id") or "")
                        if tid and tid in seen_tools:
                            continue
                        if tid:
                            seen_tools.add(tid)
                        tname = str(blk.get("name") or "tool")
                        inp = scrub_text(json.dumps(blk.get("input", {}), ensure_ascii=False), 2000)
                        res = tool_results.get(tid, "<no result recorded>")
                        cur_parts.append(f"TOOL_CALL {tname}: {inp}\nTOOL_RESULT {tname}: {res}")
    flush_turn()
    if not turns:
        return None

    if is_subagent and t3_info:
        entity_id = f"{t3_info['thread_id']}:{session_id}"
    elif t3_info:
        entity_id = (
            f"{t3_info['thread_id']}::claude:{session_id}"
            if t3_info.get("multi_native")
            else t3_info["thread_id"]
        )
    else:
        entity_id = session_id
    final_title = title or (t3_info["title"] if t3_info else session_id)
    group_key = (t3_info["project_title"] or t3_info["project_root"]) if t3_info else (cwd or path.parent.name)
    source = "claude-cowork" if is_cowork else ("claude-subagent" if is_subagent else "claude")
    return Session(
        entity_id=entity_id,
        source=source,
        title=final_title,
        model=model or (t3_info["model"] if t3_info else ""),
        updated_at=updated_at,
        group_key=group_key,
        t3_thread_id=t3_info["thread_id"] if t3_info else None,
        t3_link=t3_info["link"] if t3_info else None,
        raw_path=str(path),
        parent_entity_id=(t3_info["thread_id"] if (is_subagent and t3_info) else parent_sid),
        turns=turns,
    )


def extract_antigravity_session(
    path: Path,
    by_native: dict[str, dict[str, Any]],
    max_tool_chars: int,
) -> Session | None:
    conv_id = ""
    for part in path.parts:
        if UUID_RE.fullmatch(part):
            conv_id = part
    session_id = conv_id or path.parent.name

    records: list[dict[str, Any]] = []
    for line in path.read_text(encoding="utf-8", errors="replace").splitlines():
        if not line.strip():
            continue
        try:
            obj = json.loads(line)
            if isinstance(obj, dict):
                records.append(obj)
        except json.JSONDecodeError:
            continue
    if not records:
        return None

    model = ""
    updated_at = iso_date_from_mtime(path)
    turns: list[Turn] = []
    cur_user = ""
    cur_parts: list[str] = []

    def flush_turn() -> None:
        nonlocal cur_user, cur_parts
        if not cur_user and not cur_parts:
            return
        turns.append(Turn(index=len(turns) + 1, user_text=cur_user, rendered="\n".join(cur_parts).strip()))
        cur_user = ""
        cur_parts = []

    for r in records:
        ts = r.get("created_at") or r.get("timestamp")
        if isinstance(ts, str) and ts:
            updated_at = ts
        if not model and isinstance(r.get("model"), str) and r["model"]:
            model = r["model"]
        rtype = str(r.get("type") or "")
        role = str(r.get("role") or "")
        tool = str(r.get("tool") or r.get("tool_name") or r.get("name") or "")

        if rtype == "USER_INPUT" or role == "user":
            raw_content = str(r.get("content") or r.get("text") or "").strip()
            # Unwrap T3's <USER_REQUEST><t3_code_instructions>...<user_request>...</user_request> envelope.
            m = USER_REQ_TAG_RE.search(raw_content)
            user_txt = (m.group(1) if m else raw_content).strip()
            if user_txt:
                flush_turn()
                cur_user = scrub_text(user_txt, 4000)
                cur_parts.append(f"USER:\n{cur_user}")
        elif rtype == "PLANNER_RESPONSE" or role == "assistant":
            txt = str(r.get("content") or r.get("text") or "").strip()
            if txt:
                cur_parts.append(f"ASSISTANT:\n{scrub_text(txt, 4000)}")
            if isinstance(r.get("tool_calls"), list):
                for tc in r["tool_calls"]:
                    if not isinstance(tc, dict):
                        continue
                    tn = str(tc.get("name") or "tool")
                    args = tc.get("args") if "args" in tc else tc.get("arguments", {})
                    cur_parts.append(f"TOOL_CALL {tn}: {scrub_text(json.dumps(args, ensure_ascii=False), 2000)}")
        elif rtype == "GENERIC":
            txt = str(r.get("content") or r.get("text") or "").strip()
            if txt:
                cur_parts.append(f"TOOL_RESULT: {scrub_text(txt, max_tool_chars)}")
        elif tool:
            args = r.get("args") if "args" in r else r.get("arguments", {})
            out = r.get("output") if "output" in r else r.get("result", "")
            args_s = args if isinstance(args, str) else json.dumps(args, ensure_ascii=False)
            out_s = out if isinstance(out, str) else json.dumps(out, ensure_ascii=False)
            cur_parts.append(f"TOOL_CALL {tool}: {scrub_text(args_s, 2000)}\nTOOL_RESULT {tool}: {scrub_text(out_s, max_tool_chars)}")
    flush_turn()
    if not turns:
        return None

    t3_info = by_native.get(session_id)
    ag_entity_id = (
        (
            f"{t3_info['thread_id']}::antigravity:{session_id}"
            if t3_info.get("multi_native")
            else t3_info["thread_id"]
        )
        if t3_info
        else session_id
    )
    return Session(
        entity_id=ag_entity_id,
        source="antigravity",
        title=(t3_info["title"] if t3_info else session_id),
        model=model or (t3_info["model"] if t3_info else ""),
        updated_at=updated_at,
        group_key=(t3_info["project_title"] or t3_info["project_root"]) if t3_info else "antigravity",
        t3_thread_id=t3_info["thread_id"] if t3_info else None,
        t3_link=t3_info["link"] if t3_info else None,
        raw_path=str(path),
        parent_entity_id=None,
        turns=turns,
    )


def extract_codex_session(
    path: Path,
    by_native: dict[str, dict[str, Any]],
    max_tool_chars: int,
) -> Session | None:
    try:
        raw_text = read_text_maybe_zst(path)
    except Exception:
        return None

    records: list[dict[str, Any]] = []
    for line in raw_text.splitlines():
        if not line.strip():
            continue
        if '"token_count"' in line and '"web' not in line.lower():
            continue
        try:
            obj = json.loads(line)
            if isinstance(obj, dict):
                records.append(obj)
        except json.JSONDecodeError:
            continue
    if not records:
        return None

    m_uuid = UUID_RE.search(path.name)
    session_id = m_uuid.group(0) if m_uuid else path.stem
    cwd = ""
    model = ""
    updated_at = iso_date_from_mtime(path)
    tool_outputs: dict[str, str] = {}
    has_response_messages = False

    for r in records:
        ts = r.get("timestamp")
        if isinstance(ts, str) and ts:
            updated_at = ts
        rtype = r.get("type")
        p = r.get("payload") or {}
        if not isinstance(p, dict):
            continue
        if rtype == "session_meta":
            if p.get("id"):
                session_id = str(p["id"])
            if p.get("cwd"):
                cwd = str(p["cwd"])
            if p.get("model") and not model:
                model = str(p["model"])
        elif rtype == "turn_context" or p.get("type") == "thread_settings_applied":
            if p.get("model"):
                model = str(p["model"])
        elif rtype == "response_item":
            pt = p.get("type")
            if pt == "message":
                has_response_messages = True
            elif pt in ("function_call_output", "custom_tool_call_output", "mcp_tool_call_output"):
                cid = str(p.get("call_id") or "")
                out = p.get("output")
                txt = out if isinstance(out, str) else json.dumps(out, ensure_ascii=False)
                if cid:
                    tool_outputs[cid] = scrub_text(txt, max_tool_chars)

    turns: list[Turn] = []
    cur_user = ""
    cur_parts: list[str] = []

    def flush_turn() -> None:
        nonlocal cur_user, cur_parts
        if not cur_user and not cur_parts:
            return
        turns.append(Turn(index=len(turns) + 1, user_text=cur_user, rendered="\n".join(cur_parts).strip()))
        cur_user = ""
        cur_parts = []

    for r in records:
        rtype = r.get("type")
        p = r.get("payload") or {}
        if not isinstance(p, dict):
            continue
        ptype = p.get("type")

        if rtype == "response_item":
            if ptype == "message":
                role = p.get("role")
                content = p.get("content")
                if isinstance(content, str):
                    joined = content.strip()
                else:
                    joined = "\n".join(
                        str(b.get("text"))
                        for b in (content or [])
                        if isinstance(b, dict) and b.get("text")
                    ).strip()
                if not joined:
                    continue
                if role == "user":
                    flush_turn()
                    cur_user = scrub_text(joined, 4000)
                    cur_parts.append(f"USER:\n{cur_user}")
                elif role == "assistant":
                    cur_parts.append(f"ASSISTANT:\n{scrub_text(joined, 4000)}")
            elif ptype in ("function_call", "custom_tool_call", "mcp_tool_call"):
                cid = str(p.get("call_id") or "")
                name = str(p.get("name") or p.get("tool") or ptype)
                raw_args = p.get("arguments") if "arguments" in p else p.get("input", "")
                args_txt = raw_args if isinstance(raw_args, str) else json.dumps(raw_args, ensure_ascii=False)
                res = tool_outputs.get(cid, "<no result recorded>")
                cur_parts.append(f"TOOL_CALL {name}: {scrub_text(args_txt, 2000)}\nTOOL_RESULT {name}: {res}")
            elif ptype == "web_search_call":
                action = scrub_text(json.dumps(p.get("action") or p, ensure_ascii=False), 1000)
                cur_parts.append(f"TOOL_CALL web_search: {action}")
        elif rtype == "event_msg" and ptype == "item_completed":
            it = p.get("item")
            if not isinstance(it, dict):
                continue
            itp = it.get("type")
            if itp == "UserMessage" and not has_response_messages:
                txt = str(it.get("content") or it.get("text") or "").strip()
                if txt:
                    flush_turn()
                    cur_user = scrub_text(txt, 4000)
                    cur_parts.append(f"USER:\n{cur_user}")
            elif itp == "AgentMessage" and not has_response_messages:
                txt = str(it.get("content") or it.get("text") or "").strip()
                if txt:
                    cur_parts.append(f"ASSISTANT:\n{scrub_text(txt, 4000)}")
            elif itp in ("Extension", "WebSearch"):
                name = str(it.get("name") or itp)
                cur_parts.append(f"TOOL_CALL {name}: {scrub_text(json.dumps(it, ensure_ascii=False), 1500)}")
            elif itp == "McpToolCall":
                srv = it.get("server") or ""
                tn = it.get("tool") or it.get("name") or "mcp"
                full_tn = f"{srv}:{tn}" if srv else str(tn)
                args_s = scrub_text(json.dumps(it.get("arguments", {}), ensure_ascii=False), 2000)
                out_s = scrub_text(json.dumps(it.get("result", ""), ensure_ascii=False), max_tool_chars)
                cur_parts.append(f"TOOL_CALL {full_tn}: {args_s}\nTOOL_RESULT {full_tn}: {out_s}")
            elif itp == "CommandExecution":
                cmd = str(it.get("command") or "")
                out_s = scrub_text(str(it.get("aggregated_output") or it.get("output") or ""), max_tool_chars)
                if cmd:
                    cur_parts.append(f"TOOL_CALL shell: {scrub_text(cmd, 1500)}\nTOOL_RESULT shell: {out_s}")
    flush_turn()
    if not turns:
        return None

    t3_info = by_native.get(session_id)
    codex_entity_id = (
        (
            f"{t3_info['thread_id']}::codex:{session_id}"
            if t3_info.get("multi_native")
            else t3_info["thread_id"]
        )
        if t3_info
        else session_id
    )
    return Session(
        entity_id=codex_entity_id,
        source="codex",
        title=(t3_info["title"] if t3_info else session_id),
        model=model or (t3_info["model"] if t3_info else ""),
        updated_at=updated_at,
        group_key=(t3_info["project_title"] or t3_info["project_root"]) if t3_info else (cwd or "codex"),
        t3_thread_id=t3_info["thread_id"] if t3_info else None,
        t3_link=t3_info["link"] if t3_info else None,
        raw_path=str(path),
        parent_entity_id=None,
        turns=turns,
    )


def extract_t3_only_sessions(
    db_path: Path,
    threads: dict[str, dict[str, Any]],
    covered_thread_ids: set[str],
    since: str | None,
    max_tool_chars: int,
) -> list[Session]:
    if not db_path.is_file():
        return []
    wanted = [
        tid
        for tid, meta in threads.items()
        if tid not in covered_thread_ids and (not since or (meta["updated_at"] or "") >= since)
    ]
    if not wanted:
        return []
    conn = sqlite3.connect(f"file:{db_path}?mode=ro", uri=True)
    sessions: list[Session] = []
    try:
        for tid in wanted:
            rows = conn.execute(
                "SELECT type, payload_json FROM orchestration_v2_projection_turn_items "
                "WHERE thread_id = ? ORDER BY ordinal ASC",
                (tid,),
            ).fetchall()
            if not rows:
                continue
            turns: list[Turn] = []
            cur_user = ""
            cur_parts: list[str] = []

            def flush() -> None:
                nonlocal cur_user, cur_parts
                if not cur_user and not cur_parts:
                    return
                turns.append(Turn(index=len(turns) + 1, user_text=cur_user, rendered="\n".join(cur_parts).strip()))
                cur_user = ""
                cur_parts = []

            for itype, pjson in rows:
                if not pjson:
                    continue
                try:
                    pj = json.loads(pjson)
                except Exception:
                    continue
                text = pj.get("text") or pj.get("detail") or ""
                if not isinstance(text, str):
                    text = json.dumps(text, ensure_ascii=False)
                if itype == "user_message" and text.strip():
                    flush()
                    cur_user = scrub_text(text.strip(), 4000)
                    cur_parts.append(f"USER:\n{cur_user}")
                elif itype == "assistant_message" and text.strip():
                    cur_parts.append(f"ASSISTANT:\n{scrub_text(text.strip(), 4000)}")
                elif itype in ("dynamic_tool", "command_execution", "web_search", "subagent"):
                    cur_parts.append(f"ITEM[{itype}]: {scrub_text(text.strip(), max_tool_chars)}")
            flush()
            if not turns:
                continue
            meta = threads[tid]
            sessions.append(
                Session(
                    entity_id=tid,
                    source=f"t3-{meta['provider'] or 'db'}",
                    title=meta["title"] or tid,
                    model=meta["model"],
                    updated_at=meta["updated_at"],
                    group_key=meta["project_title"] or meta["project_root"] or "t3",
                    t3_thread_id=tid,
                    t3_link=meta["link"],
                    raw_path=None,
                    parent_entity_id=None,
                    turns=turns,
                )
            )
    finally:
        conn.close()
    return sessions


def build_session_header(session: Session) -> str:
    lines = [
        "SESSION_START",
        f"entity_id: {session.entity_id}",
        f"source: {session.source}",
        f"title: {session.title}",
        f"model: {session.model or 'unknown'}",
        f"updated_at: {session.updated_at}",
    ]
    if session.t3_thread_id:
        lines.append(f"t3_thread_id: {session.t3_thread_id}")
    if session.t3_link:
        lines.append(f"t3_link: {session.t3_link}")
    if session.raw_path:
        lines.append(f"raw_path: {session.raw_path}")
    if session.parent_entity_id:
        lines.append(f"parent_entity_id: {session.parent_entity_id}")
    return "\n".join(lines) + "\n"


def build_provenance_block(prior_turns: list[Turn]) -> str:
    user_lines = [f"- Turn {t.index}: {t.user_text.splitlines()[0][:240]}" for t in prior_turns if t.user_text.strip()]
    if not user_lines:
        return ""
    block = "PROVENANCE (prior user messages in this session):\n" + "\n".join(user_lines) + "\n"
    return truncate_utf8(block, MAX_PROVENANCE_BYTES)


def split_session_into_chunks(
    session: Session,
    max_bytes: int,
    overlap_turns: int,
) -> list[dict[str, Any]]:
    """Split a session into 1 or more UTF-8 byte-bounded chunks on turn boundaries."""
    header = build_session_header(session)
    footer = "\nSESSION_END\n"
    rendered_turns = [f"--- TURN {t.index} ---\n{t.rendered}" for t in session.turns]
    full = header + "\n".join(rendered_turns) + footer
    if utf8_len(full) <= max_bytes:
        return [{"entity_id": session.entity_id, "chunk": 1, "total_chunks": 1, "text": full, "bytes": utf8_len(full)}]

    raw_chunks: list[tuple[int, int, str]] = []
    i = 0
    n = len(session.turns)
    while i < n:
        ov_start = max(0, i - overlap_turns) if i > 0 else 0
        prov = build_provenance_block(session.turns[:ov_start]) if ov_start > 0 else ""
        fixed_prefix = header + prov
        budget = max(2_000, max_bytes - utf8_len(fixed_prefix) - utf8_len(footer) - 180)

        parts: list[str] = []
        used = 0
        ov_cap = max(600, int(budget * 0.35))
        for k in range(ov_start, i):
            ov_txt = f"--- TURN {session.turns[k].index} [OVERLAP] ---\n{session.turns[k].rendered}"
            rem = ov_cap - used
            if rem <= 200:
                break
            if utf8_len(ov_txt) + 1 > rem:
                ov_txt = truncate_utf8(ov_txt, rem - 1)
            parts.append(ov_txt)
            used += utf8_len(ov_txt) + 1

        start_new = i
        while i < n:
            t_txt = rendered_turns[i]
            t_b = utf8_len(t_txt) + 1
            if parts and used + t_b > budget:
                break
            if not parts and t_b > budget:
                parts.append(truncate_utf8(t_txt, budget))
                i += 1
                break
            parts.append(t_txt)
            used += t_b
            i += 1

        if i == start_new:
            parts.append(truncate_utf8(rendered_turns[i], budget))
            i += 1

        raw_chunks.append((start_new + 1, i, prov + "\n".join(parts)))

    total = len(raw_chunks)
    out: list[dict[str, Any]] = []
    for idx, (t_start, t_end, body) in enumerate(raw_chunks, 1):
        banner = (
            f"[CHUNK {idx}/{total} of {session.entity_id}; turns {t_start}-{t_end} of {n}; "
            "if a verdict depends on omitted turns, set needs_context: true]\n"
        )
        text = header + banner + body + footer
        if utf8_len(text) > max_bytes:
            allowed = max_bytes - utf8_len(header) - utf8_len(banner) - utf8_len(footer)
            text = header + banner + truncate_utf8(body, allowed) + footer
        out.append({
            "entity_id": session.entity_id,
            "chunk": idx,
            "total_chunks": total,
            "turn_range": [t_start, t_end],
            "text": text,
            "bytes": utf8_len(text),
        })
    return out


def pack_chunks_into_batches(
    sessions: list[Session],
    target_bytes: int,
    max_bytes: int,
    max_sessions_per_batch: int,
    overlap_turns: int,
) -> tuple[list[dict[str, Any]], dict[str, list[str]]]:
    """Group semantically (group_key, updated_at, entity_id), then pack into byte-bounded batches."""
    ordered = sorted(sessions, key=lambda s: (s.group_key, s.updated_at, s.entity_id))
    all_chunks: list[dict[str, Any]] = []
    for s in ordered:
        all_chunks.extend(split_session_into_chunks(s, max_bytes=max_bytes, overlap_turns=overlap_turns))

    batches: list[dict[str, Any]] = []
    cur_chunks: list[dict[str, Any]] = []
    cur_bytes = 0
    sep = "\n\n"
    sep_b = utf8_len(sep)

    def flush() -> None:
        nonlocal cur_chunks, cur_bytes
        if not cur_chunks:
            return
        bid = f"batch_{len(batches) + 1:03d}"
        text = sep.join(c["text"] for c in cur_chunks)
        batches.append({
            "id": bid,
            "text": text,
            "bytes": utf8_len(text),
            "chunks": [
                {
                    "entity_id": c["entity_id"],
                    "chunk": c["chunk"],
                    "total_chunks": c["total_chunks"],
                    **({"turn_range": c["turn_range"]} if "turn_range" in c else {}),
                }
                for c in cur_chunks
            ],
        })
        cur_chunks = []
        cur_bytes = 0

    for c in all_chunks:
        add_b = c["bytes"] + (sep_b if cur_chunks else 0)
        would_exceed_target = cur_chunks and (cur_bytes + add_b > target_bytes)
        would_exceed_max = cur_chunks and (cur_bytes + add_b > max_bytes)
        too_many_items = cur_chunks and (len(cur_chunks) >= max_sessions_per_batch)
        if would_exceed_max or would_exceed_target or too_many_items:
            flush()
        cur_chunks.append(c)
        cur_bytes += c["bytes"] + (sep_b if len(cur_chunks) > 1 else 0)
    flush()

    entity_to_batches: dict[str, list[str]] = {}
    for b in batches:
        for c in b["chunks"]:
            lst = entity_to_batches.setdefault(c["entity_id"], [])
            if b["id"] not in lst:
                lst.append(b["id"])
    return batches, entity_to_batches


def export_history(
    out_dir: Path,
    *,
    sources: set[str],
    since: str | None = None,
    filter_regex: str | None = None,
    thread_ids: set[str] | None = None,
    scheduled_only: bool = False,
    include_subagents: bool = True,
    t3_db: Path | None = None,
    claude_dir: Path | None = None,
    cowork_dir: Path | None = None,
    codex_dir: Path | None = None,
    antigravity_dirs: list[Path] | None = None,
    results_dir: Path | None = None,
    target_bytes: int = DEFAULT_TARGET_BYTES,
    max_bytes: int = DEFAULT_MAX_BYTES,
    max_sessions_per_batch: int = DEFAULT_MAX_SESSIONS_PER_BATCH,
    overlap_turns: int = DEFAULT_OVERLAP_TURNS,
    max_tool_chars: int = DEFAULT_MAX_TOOL_CHARS,
) -> dict[str, Any]:
    home = Path.home()
    t3_home = Path(os.environ.get("T3CODE_HOME") or home / ".t3")
    t3_db = t3_db if t3_db is not None else t3_home / "userdata" / "statev2.sqlite"
    claude_dir = claude_dir if claude_dir is not None else home / ".claude" / "projects"
    cowork_dir = (
        cowork_dir
        if cowork_dir is not None
        else home / "Library" / "Application Support" / "Claude" / "local-agent-mode-sessions"
    )
    codex_dir = codex_dir if codex_dir is not None else home / ".codex"
    ag_dirs = (
        antigravity_dirs
        if antigravity_dirs is not None
        else [
            t3_home / "userdata" / "providers" / "antigravity",
            home / ".gemini" / "antigravity",
            home / ".gemini" / "antigravity-cli",
        ]
    )

    _, by_native, t3_threads = load_t3_metadata(t3_db)
    target_thread_ids: set[str] | None = None
    if scheduled_only:
        target_thread_ids = load_scheduled_thread_ids(t3_db, since)
    if thread_ids is not None:
        target_thread_ids = (
            (target_thread_ids & thread_ids) if target_thread_ids is not None else set(thread_ids)
        )
    if target_thread_ids is not None:
        t3_threads = {tid: meta for tid, meta in t3_threads.items() if tid in target_thread_ids}
        by_native = {nid: meta for nid, meta in by_native.items() if meta.get("thread_id") in target_thread_ids}

    sessions: list[Session] = []
    covered_t3_threads: set[str] = set()
    seen_entities: set[str] = set()
    seen_raw_paths: set[str] = set()

    def register_session(s: Session, *, cover_t3: bool = True) -> None:
        if s.raw_path and s.raw_path in seen_raw_paths:
            return
        if s.entity_id in seen_entities:
            if not s.raw_path:
                return
            rp = Path(s.raw_path)
            suffix = rp.parent.parent.parent.name if rp.name == "transcript.jsonl" else (
                rp.parent.name if rp.name == "audit.jsonl" else rp.stem
            )
            cand = f"{s.entity_id}::{s.source}:{suffix}"
            n = 2
            while cand in seen_entities:
                cand = f"{s.entity_id}::{s.source}:{suffix}:{n}"
                n += 1
            s.entity_id = cand
        seen_entities.add(s.entity_id)
        if s.raw_path:
            seen_raw_paths.add(s.raw_path)
        if cover_t3 and s.t3_thread_id:
            covered_t3_threads.add(s.t3_thread_id)
        if scheduled_only and s.title:
            s.group_key = s.title
        sessions.append(s)

    if "antigravity" in sources:
        for root in ag_dirs:
            if not root.is_dir():
                continue
            for p in sorted(root.rglob("transcript.jsonl")):
                if since and iso_date_from_mtime(p) < since:
                    continue
                if target_thread_ids is not None and p.parent.parent.parent.name not in by_native:
                    continue
                s = extract_antigravity_session(p, by_native, max_tool_chars=max_tool_chars)
                if not s or (since and s.updated_at < since):
                    continue
                if target_thread_ids is not None and s.t3_thread_id not in target_thread_ids:
                    continue
                register_session(s)

    if "claude" in sources:
        if claude_dir.is_dir():
            for p in sorted(claude_dir.rglob("*.jsonl")):
                is_sub = p.parent.name == "subagents"
                if is_sub and not include_subagents:
                    continue
                if since and iso_date_from_mtime(p) < since:
                    continue
                if target_thread_ids is not None:
                    lookup_id = p.parent.parent.name if is_sub else p.stem
                    if lookup_id not in by_native:
                        continue
                s = extract_claude_session(p, by_native, max_tool_chars=max_tool_chars)
                if not s or (since and s.updated_at < since):
                    continue
                if target_thread_ids is not None and s.t3_thread_id not in target_thread_ids:
                    continue
                register_session(s, cover_t3=(s.source == "claude"))
        if target_thread_ids is None and cowork_dir.is_dir():
            for p in sorted(cowork_dir.rglob("audit.jsonl")):
                if since and iso_date_from_mtime(p) < since:
                    continue
                s = extract_claude_session(p, by_native, max_tool_chars=max_tool_chars, is_cowork=True)
                if not s or (since and s.updated_at < since):
                    continue
                register_session(s, cover_t3=False)

    if "codex" in sources and codex_dir.is_dir():
        for sub in ("sessions", "archived_sessions"):
            root = codex_dir / sub
            if not root.is_dir():
                continue
            codex_files = sorted(
                p for p in root.rglob("*") if p.is_file() and (p.name.endswith(".jsonl") or p.name.endswith(".jsonl.zst"))
            )
            for p in codex_files:
                if since and iso_date_from_mtime(p) < since:
                    continue
                if target_thread_ids is not None:
                    uuids = UUID_RE.findall(p.name)
                    if uuids and not any(u in by_native for u in uuids):
                        continue
                s = extract_codex_session(p, by_native, max_tool_chars=max_tool_chars)
                if not s or (since and s.updated_at < since):
                    continue
                if target_thread_ids is not None and s.t3_thread_id not in target_thread_ids:
                    continue
                register_session(s)

    if "t3" in sources:
        for s in extract_t3_only_sessions(t3_db, t3_threads, covered_t3_threads, since, max_tool_chars):
            if target_thread_ids is not None and s.t3_thread_id not in target_thread_ids:
                continue
            register_session(s, cover_t3=False)

    if filter_regex:
        pat = re.compile(filter_regex)
        sessions = [s for s in sessions if any(pat.search(t.rendered) for t in s.turns)]

    batches, entity_to_batches = pack_chunks_into_batches(
        sessions,
        target_bytes=target_bytes,
        max_bytes=max_bytes,
        max_sessions_per_batch=max_sessions_per_batch,
        overlap_turns=overlap_turns,
    )

    out_dir.mkdir(parents=True, exist_ok=True)
    batches_dir = out_dir / "batches"
    batches_dir.mkdir(parents=True, exist_ok=True)
    res_dir = results_dir or (out_dir / "results")

    batches_json_items: list[dict[str, Any]] = []
    manifest_batches: list[dict[str, Any]] = []
    for b in batches:
        fp = batches_dir / f"{b['id']}.txt"
        fp.write_text(b["text"], encoding="utf-8")
        batches_json_items.append({
            "id": b["id"],
            "inputFile": str(fp.resolve()),
            "outputFile": str((res_dir / f"{b['id']}.json").resolve()),
        })
        manifest_batches.append({
            "id": b["id"],
            "inputFile": str(fp.resolve()),
            "bytes": b["bytes"],
            "chunk_count": len(b["chunks"]),
            "chunks": b["chunks"],
        })

    manifest = {
        "version": 1,
        "created_at": dt.datetime.now(tz=dt.timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ"),
        "config": {
            "sources": sorted(sources),
            "since": since,
            "filter_regex": filter_regex,
            "scheduled_only": scheduled_only,
            "thread_ids_count": len(target_thread_ids) if target_thread_ids is not None else None,
            "include_subagents": include_subagents,
            "target_bytes": target_bytes,
            "max_bytes": max_bytes,
            "max_sessions_per_batch": max_sessions_per_batch,
            "overlap_turns": overlap_turns,
        },
        "total_sessions": len(sessions),
        "total_batches": len(batches),
        "batches": manifest_batches,
        "entities": {
            s.entity_id: {
                "source": s.source,
                "title": s.title,
                "model": s.model,
                "updated_at": s.updated_at,
                "t3_thread_id": s.t3_thread_id,
                "t3_link": s.t3_link,
                "raw_path": s.raw_path,
                "parent_entity_id": s.parent_entity_id,
                "turn_count": len(s.turns),
                "batches": entity_to_batches.get(s.entity_id, []),
            }
            for s in sessions
        },
    }

    (out_dir / "manifest.json").write_text(json.dumps(manifest, indent=2, ensure_ascii=False), encoding="utf-8")
    (out_dir / "batches.json").write_text(json.dumps(batches_json_items, indent=2, ensure_ascii=False), encoding="utf-8")
    return manifest


def main() -> int:
    ap = argparse.ArgumentParser(description="Export deduplicated agent history into UTF-8 byte-bounded swarm batches.")
    ap.add_argument("--out-dir", required=True, help="Output directory (writes batches/, manifest.json, batches.json).")
    ap.add_argument("--since", help="Only include sessions updated on or after YYYY-MM-DD.")
    ap.add_argument("--filter-regex", help="Only include sessions whose rendered content matches this regex.")
    ap.add_argument("--thread-ids-file", help="Path to JSON array or newline-separated list of T3 thread_ids to include.")
    ap.add_argument(
        "--scheduled-only",
        action="store_true",
        help="Only export T3 scheduled-task threads (scheduled_tasks + thread:project:*), grouped by job title.",
    )
    ap.add_argument("--no-subagents", action="store_true", help="Skip Claude subagents/*.jsonl files.")
    ap.add_argument("--sources", default="t3,claude,codex,antigravity", help="Comma-separated sources: t3,claude,codex,antigravity.")
    ap.add_argument("--t3-db", help="Override path to statev2.sqlite.")
    ap.add_argument("--claude-dir", help="Override path to ~/.claude/projects.")
    ap.add_argument("--cowork-dir", help="Override path to Claude Cowork local-agent-mode-sessions.")
    ap.add_argument("--codex-dir", help="Override path to ~/.codex.")
    ap.add_argument("--antigravity-dir", action="append", help="Override Antigravity root dir (repeatable).")
    ap.add_argument("--results-dir", help="Expected worker JSON output directory (default: <out-dir>/results).")
    ap.add_argument("--target-bytes", type=int, default=DEFAULT_TARGET_BYTES)
    ap.add_argument("--max-bytes", type=int, default=DEFAULT_MAX_BYTES)
    ap.add_argument("--max-sessions-per-batch", type=int, default=DEFAULT_MAX_SESSIONS_PER_BATCH)
    ap.add_argument("--overlap-turns", type=int, default=DEFAULT_OVERLAP_TURNS)
    ap.add_argument("--max-tool-chars", type=int, default=DEFAULT_MAX_TOOL_CHARS)
    args = ap.parse_args()

    thread_ids = load_thread_ids_file(Path(args.thread_ids_file)) if args.thread_ids_file else None
    manifest = export_history(
        Path(args.out_dir),
        sources={s.strip() for s in args.sources.split(",") if s.strip()},
        since=args.since,
        filter_regex=args.filter_regex,
        thread_ids=thread_ids,
        scheduled_only=args.scheduled_only,
        include_subagents=not args.no_subagents,
        t3_db=Path(args.t3_db) if args.t3_db else None,
        claude_dir=Path(args.claude_dir) if args.claude_dir else None,
        cowork_dir=Path(args.cowork_dir) if args.cowork_dir else None,
        codex_dir=Path(args.codex_dir) if args.codex_dir else None,
        antigravity_dirs=[Path(d) for d in args.antigravity_dir] if args.antigravity_dir else None,
        results_dir=Path(args.results_dir) if args.results_dir else None,
        target_bytes=args.target_bytes,
        max_bytes=args.max_bytes,
        max_sessions_per_batch=args.max_sessions_per_batch,
        overlap_turns=args.overlap_turns,
        max_tool_chars=args.max_tool_chars,
    )
    print(
        json.dumps({
            "total_sessions": manifest["total_sessions"],
            "total_batches": manifest["total_batches"],
            "manifest": str((Path(args.out_dir) / "manifest.json").resolve()),
            "batches_json": str((Path(args.out_dir) / "batches.json").resolve()),
        }),
    )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
