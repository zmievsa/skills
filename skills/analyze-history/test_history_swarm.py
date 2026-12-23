#!/usr/bin/env -S uv run --no-project python
"""Automated tests for analyze-history export_batches.py and merge_results.py."""

from __future__ import annotations

import json
import sqlite3
import subprocess
import sys
import tempfile
import unittest
from compression import zstd
from pathlib import Path

SKILL_DIR = Path(__file__).resolve().parent
EXPORT_SCRIPT = SKILL_DIR / "export_batches.py"
MERGE_SCRIPT = SKILL_DIR / "merge_results.py"


def create_t3_db(db_path: Path, env_id: str = "env-test-1") -> sqlite3.Connection:
    db_path.parent.mkdir(parents=True, exist_ok=True)
    (db_path.parent / "environment-id").write_text(env_id + "\n", encoding="utf-8")
    conn = sqlite3.connect(db_path)
    conn.executescript(
        """
        CREATE TABLE projection_projects (
            project_id TEXT, title TEXT, workspace_root TEXT, deleted_at TEXT
        );
        CREATE TABLE orchestration_v2_projection_threads (
            thread_id TEXT, project_id TEXT, title TEXT, default_provider TEXT,
            updated_at TEXT, deleted_at TEXT, payload_json TEXT
        );
        CREATE TABLE orchestration_v2_projection_provider_threads (
            provider_thread_id TEXT, thread_id TEXT, driver TEXT, payload_json TEXT
        );
        CREATE TABLE orchestration_v2_projection_turn_items (
            turn_item_id TEXT, thread_id TEXT, ordinal INTEGER, type TEXT, payload_json TEXT
        );
        """
    )
    conn.execute("INSERT INTO projection_projects VALUES ('p1', 'ProjOne', '/tmp/p1', NULL)")
    conn.commit()
    return conn


def write_jsonl(path: Path, records: list[dict]) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text("\n".join(json.dumps(r, ensure_ascii=False) for r in records) + "\n", encoding="utf-8")


class ExportBatchesTests(unittest.TestCase):
    def test__export_batches__t3_and_claude_overlap__should_deduplicate_and_attach_t3_link(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            db = root / "t3" / "userdata" / "statev2.sqlite"
            conn = create_t3_db(db)
            conn.execute(
                "INSERT INTO orchestration_v2_projection_threads VALUES (?, 'p1', 'Claude T3 Thread', 'claudeAgent', '2026-12-09T10:00:00Z', NULL, ?)",
                ("t3-thread-1", json.dumps({"modelSelection": {"model": "claude-opus-5-5"}})),
            )
            conn.execute(
                "INSERT INTO orchestration_v2_projection_provider_threads VALUES ('pt1', 't3-thread-1', 'claudeAgent', ?)",
                (json.dumps({"nativeThreadRef": {"nativeId": "claude-sess-1"}}),),
            )
            conn.execute(
                "INSERT INTO orchestration_v2_projection_turn_items VALUES ('i1', 't3-thread-1', 1, 'user_message', ?)",
                (json.dumps({"text": "From SQLite only"}),),
            )
            # Second thread has no Claude/Codex JSONL -> must come from T3 SQLite directly.
            conn.execute(
                "INSERT INTO orchestration_v2_projection_threads VALUES (?, 'p1', 'Antigravity Thread', 'antigravity', '2026-12-09T11:00:00Z', NULL, ?)",
                ("t3-thread-ag", json.dumps({"modelSelection": {"model": "gemini-4-neon"}})),
            )
            conn.execute(
                "INSERT INTO orchestration_v2_projection_turn_items VALUES ('i2', 't3-thread-ag', 1, 'user_message', ?)",
                (json.dumps({"text": "Check AG pricing"}),),
            )
            conn.execute(
                "INSERT INTO orchestration_v2_projection_turn_items VALUES ('i3', 't3-thread-ag', 2, 'assistant_message', ?)",
                (json.dumps({"text": "Done checking AG pricing"}),),
            )
            conn.commit()
            conn.close()

            claude_dir = root / "claude"
            write_jsonl(
                claude_dir / "-tmp-p1" / "claude-sess-1.jsonl",
                [
                    {"type": "user", "timestamp": "2026-12-09T10:00:01Z", "cwd": "/tmp/p1", "message": {"content": "Check cloud rates"}},
                    {
                        "type": "assistant",
                        "timestamp": "2026-12-09T10:00:02Z",
                        "message": {
                            "model": "claude-opus-5-5",
                            "content": [
                                {"type": "tool_use", "id": "tu_1", "name": "WebSearch", "input": {"query": "Acme Cloud pricing $250"}},
                            ],
                        },
                    },
                    {
                        "type": "user",
                        "timestamp": "2026-12-09T10:00:03Z",
                        "message": {"content": [{"type": "tool_result", "tool_use_id": "tu_1", "content": "Result: $250 data:image/png;base64," + "A" * 400}]},
                    },
                ],
            )
            # Subagent sidechain under the same Claude session.
            write_jsonl(
                claude_dir / "-tmp-p1" / "claude-sess-1" / "subagents" / "agent-sub1.jsonl",
                [
                    {"type": "user", "timestamp": "2026-12-09T10:01:00Z", "message": {"content": "Subagent lookup"}},
                    {"type": "assistant", "timestamp": "2026-12-09T10:01:05Z", "message": {"model": "claude-haiku-5-5", "content": [{"type": "text", "text": "Subagent found X"}]}},
                ],
            )

            out_dir = root / "out"
            proc = subprocess.run(
                [
                    sys.executable,
                    str(EXPORT_SCRIPT),
                    "--out-dir",
                    str(out_dir),
                    "--t3-db",
                    str(db),
                    "--claude-dir",
                    str(claude_dir),
                    "--cowork-dir",
                    str(root / "no-cowork"),
                    "--codex-dir",
                    str(root / "no-codex"),
                    "--antigravity-dir",
                    str(root / "no-agy"),
                ],
                capture_output=True,
                text=True,
                check=True,
            )
            summary = json.loads(proc.stdout)
            self.assertEqual(summary["total_sessions"], 3)  # claude-sess-1 (deduped with t3-thread-1), subagent, t3-thread-ag

            manifest = json.loads((out_dir / "manifest.json").read_text(encoding="utf-8"))
            self.assertIn("t3-thread-1", manifest["entities"])
            self.assertIn("t3-thread-1:agent-sub1", manifest["entities"])
            self.assertIn("t3-thread-ag", manifest["entities"])
            self.assertEqual(manifest["entities"]["t3-thread-1"]["source"], "claude")
            self.assertEqual(manifest["entities"]["t3-thread-1"]["t3_link"], "t3-thread://v2/env-test-1/t3-thread-1")
            self.assertEqual(manifest["entities"]["t3-thread-1:agent-sub1"]["parent_entity_id"], "t3-thread-1")

            batch_text = Path(manifest["batches"][0]["inputFile"]).read_text(encoding="utf-8")
            self.assertIn("TOOL_CALL WebSearch:", batch_text)
            self.assertIn("TOOL_RESULT WebSearch:", batch_text)
            self.assertIn("<base64-omitted>", batch_text)
            self.assertNotIn("From SQLite only", batch_text)  # preferred richer Claude JSONL over T3 SQLite

    def test__export_batches__codex_rollout__should_pair_calls_and_outputs(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            codex_dir = root / "codex"
            write_jsonl(
                codex_dir / "sessions" / "2026" / "12" / "09" / "rollout-1.jsonl",
                [
                    {"type": "session_meta", "timestamp": "2026-12-09T12:00:00Z", "payload": {"id": "codex-1", "cwd": "/tmp/cx"}},
                    {"type": "turn_context", "payload": {"model": "gpt-5.4"}},
                    {"type": "response_item", "payload": {"type": "message", "role": "user", "content": [{"type": "input_text", "text": "Fetch example"}]}},
                    {"type": "response_item", "payload": {"type": "custom_tool_call", "call_id": "c1", "name": "web_fetch", "input": "https://example.com"}},
                    {"type": "response_item", "payload": {"type": "custom_tool_call_output", "call_id": "c1", "output": "Example Domain"}},
                    {"type": "response_item", "payload": {"type": "message", "role": "assistant", "content": [{"type": "output_text", "text": "Got Example Domain"}]}},
                ],
            )
            out_dir = root / "out"
            subprocess.run(
                [
                    sys.executable,
                    str(EXPORT_SCRIPT),
                    "--out-dir",
                    str(out_dir),
                    "--sources",
                    "codex",
                    "--t3-db",
                    str(root / "missing.sqlite"),
                    "--codex-dir",
                    str(codex_dir),
                ],
                check=True,
                capture_output=True,
                text=True,
            )
            manifest = json.loads((out_dir / "manifest.json").read_text(encoding="utf-8"))
            self.assertEqual(manifest["total_sessions"], 1)
            self.assertEqual(manifest["entities"]["codex-1"]["model"], "gpt-5.4")
            txt = Path(manifest["batches"][0]["inputFile"]).read_text(encoding="utf-8")
            self.assertIn("TOOL_CALL web_fetch: https://example.com\nTOOL_RESULT web_fetch: Example Domain", txt)

    def test__export_batches__non_dict_jsonl_lines__should_be_skipped_without_crashing(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            codex_dir = root / "codex"
            rollout = codex_dir / "sessions" / "2026" / "12" / "10" / "rollout-list.jsonl"
            rollout.parent.mkdir(parents=True, exist_ok=True)
            lines = [
                json.dumps(["unexpected", "list", "record"]),
                json.dumps({"type": "session_meta", "timestamp": "2026-12-10T09:00:00Z", "payload": {"id": "codex-list", "cwd": "/tmp/p"}}),
                json.dumps({"type": "turn_context", "payload": {"model": "gpt-6.2-sol"}}),
                json.dumps({"type": "response_item", "payload": {"type": "message", "role": "user", "content": [{"type": "input_text", "text": "hello"}]}}),
                json.dumps({"type": "response_item", "payload": {"type": "message", "role": "assistant", "content": [{"type": "output_text", "text": "hi"}]}}),
            ]
            rollout.write_text("\n".join(lines) + "\n", encoding="utf-8")

            out_dir = root / "out"
            subprocess.run(
                [
                    sys.executable,
                    str(EXPORT_SCRIPT),
                    "--out-dir",
                    str(out_dir),
                    "--sources",
                    "codex",
                    "--t3-db",
                    str(root / "missing.sqlite"),
                    "--codex-dir",
                    str(codex_dir),
                ],
                check=True,
                capture_output=True,
                text=True,
            )
            manifest = json.loads((out_dir / "manifest.json").read_text(encoding="utf-8"))
            self.assertEqual(manifest["total_sessions"], 1)

    def test__export_batches__oversized_multibyte_session__should_split_with_provenance_overlap_and_respect_max_bytes(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            claude_dir = root / "claude"
            # Build a multi-turn session with multibyte UTF-8 text (3 bytes/char) exceeding max_bytes=6000.
            records = []
            for t in range(1, 9):
                records.append({
                    "type": "user",
                    "timestamp": f"2026-12-09T10:0{t}:00Z",
                    "message": {"content": f"ユーザー質問 {t}: 予算は {t * 100} 円です。"},
                })
                records.append({
                    "type": "assistant",
                    "timestamp": f"2026-12-09T10:0{t}:05Z",
                    "message": {"model": "claude-opus-5-5", "content": [{"type": "text", "text": f"回答 {t}: " + ("マルチバイト検証テキスト " * 60)}]},
                })
            write_jsonl(claude_dir / "-tmp-utf8" / "big-utf8.jsonl", records)

            out_dir = root / "out"
            max_bytes = 6_000
            subprocess.run(
                [
                    sys.executable,
                    str(EXPORT_SCRIPT),
                    "--out-dir",
                    str(out_dir),
                    "--sources",
                    "claude",
                    "--t3-db",
                    str(root / "missing.sqlite"),
                    "--claude-dir",
                    str(claude_dir),
                    "--cowork-dir",
                    str(root / "no-cowork"),
                    "--target-bytes",
                    "5000",
                    "--max-bytes",
                    str(max_bytes),
                    "--overlap-turns",
                    "1",
                ],
                check=True,
                capture_output=True,
                text=True,
            )
            manifest = json.loads((out_dir / "manifest.json").read_text(encoding="utf-8"))
            self.assertGreater(manifest["total_batches"], 2)
            # Every batch file must strictly obey the UTF-8 byte cap.
            for b in manifest["batches"]:
                fp = Path(b["inputFile"])
                self.assertLessEqual(fp.stat().st_size, max_bytes, f"{b['id']} exceeded max_bytes")
            # Chunk 2 must repeat metadata, include PROVENANCE with Turn 1 user message, and include an [OVERLAP] turn.
            chunk2_text = Path(manifest["batches"][1]["inputFile"]).read_text(encoding="utf-8")
            self.assertIn("[CHUNK 2/", chunk2_text)
            self.assertIn("entity_id: big-utf8", chunk2_text)
            self.assertIn("PROVENANCE (prior user messages in this session):", chunk2_text)
            self.assertIn("Turn 1: ユーザー質問 1", chunk2_text)
            self.assertIn("[OVERLAP]", chunk2_text)

    def test__export_batches__filter_and_empty_result__should_produce_valid_empty_manifest(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            claude_dir = root / "claude"
            write_jsonl(
                claude_dir / "-tmp-x" / "s1.jsonl",
                [{"type": "user", "timestamp": "2026-12-09T10:00:00Z", "message": {"content": "hello world"}}],
            )
            out_dir = root / "out"
            subprocess.run(
                [
                    sys.executable,
                    str(EXPORT_SCRIPT),
                    "--out-dir",
                    str(out_dir),
                    "--sources",
                    "claude",
                    "--t3-db",
                    str(root / "missing.sqlite"),
                    "--claude-dir",
                    str(claude_dir),
                    "--cowork-dir",
                    str(root / "no-cowork"),
                    "--filter-regex",
                    "WebSearch|WebFetch",
                ],
                check=True,
                capture_output=True,
                text=True,
            )
            manifest = json.loads((out_dir / "manifest.json").read_text(encoding="utf-8"))
            self.assertEqual(manifest["total_sessions"], 0)
            self.assertEqual(manifest["total_batches"], 0)
            self.assertEqual(json.loads((out_dir / "batches.json").read_text(encoding="utf-8")), [])

    def test__export_batches__antigravity_transcript__should_capture_search_web_unwrap_t3_prompt_and_dedupe_t3(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            conv_id = "11111111-2222-3333-4444-555555555555"
            db = root / "t3" / "userdata" / "statev2.sqlite"
            conn = create_t3_db(db)
            conn.execute(
                "INSERT INTO orchestration_v2_projection_threads VALUES (?, 'p1', 'AG Search Thread', 'antigravity', '2026-12-10T10:00:00Z', NULL, ?)",
                ("t3-ag-1", json.dumps({"modelSelection": {"model": "gemini-4-neon"}})),
            )
            conn.execute(
                "INSERT INTO orchestration_v2_projection_provider_threads VALUES ('pt-ag', 't3-ag-1', 'antigravity', ?)",
                (json.dumps({"nativeThreadRef": {"nativeId": conv_id}}),),
            )
            conn.execute(
                "INSERT INTO orchestration_v2_projection_turn_items VALUES ('i1', 't3-ag-1', 1, 'user_message', ?)",
                (json.dumps({"text": "SQLite copy without search_web"}),),
            )
            conn.commit()
            conn.close()

            ag_root = root / "ag"
            tpath = ag_root / "inst" / "brain" / conv_id / ".system_generated" / "logs" / "transcript.jsonl"
            write_jsonl(
                tpath,
                [
                    {
                        "type": "USER_INPUT",
                        "created_at": "2026-12-10T10:00:01Z",
                        "content": "<USER_REQUEST><t3_code_instructions>HUGE BOILERPLATE</t3_code_instructions><user_request>Find cloud hosting rates for Acme</user_request></USER_REQUEST>",
                    },
                    {
                        "type": "PLANNER_RESPONSE",
                        "created_at": "2026-12-10T10:00:02Z",
                        "model": "gemini-4-neon-high",
                        "content": "Searching now.",
                        "tool_calls": [{"name": "search_web", "args": {"query": "Acme hosting $250"}}],
                    },
                    {
                        "type": "GENERIC",
                        "created_at": "2026-12-10T10:00:03Z",
                        "content": "Search results returned $250/mo.",
                    },
                ],
            )

            out_dir = root / "out"
            subprocess.run(
                [
                    sys.executable,
                    str(EXPORT_SCRIPT),
                    "--out-dir",
                    str(out_dir),
                    "--sources",
                    "t3,antigravity",
                    "--t3-db",
                    str(db),
                    "--antigravity-dir",
                    str(ag_root),
                ],
                check=True,
                capture_output=True,
                text=True,
            )
            manifest = json.loads((out_dir / "manifest.json").read_text(encoding="utf-8"))
            self.assertEqual(manifest["total_sessions"], 1)  # deduped with T3 SQLite!
            self.assertEqual(manifest["entities"]["t3-ag-1"]["source"], "antigravity")
            self.assertEqual(manifest["entities"]["t3-ag-1"]["model"], "gemini-4-neon-high")
            self.assertEqual(manifest["entities"]["t3-ag-1"]["t3_link"], "t3-thread://v2/env-test-1/t3-ag-1")
            txt = Path(manifest["batches"][0]["inputFile"]).read_text(encoding="utf-8")
            self.assertIn("Find cloud hosting rates for Acme", txt)
            self.assertNotIn("HUGE BOILERPLATE", txt)
            self.assertIn("TOOL_CALL search_web:", txt)
            self.assertIn("Search results returned $250/mo.", txt)
            self.assertNotIn("SQLite copy without search_web", txt)

    def test__export_batches__codex_zst_and_item_completed__should_decompress_and_extract(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            codex_dir = root / "codex"
            zpath = codex_dir / "archived_sessions" / "rollout-2026-12-09-aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee.jsonl.zst"
            zpath.parent.mkdir(parents=True, exist_ok=True)
            lines = [
                {"type": "session_meta", "timestamp": "2026-12-09T14:00:00Z", "payload": {"id": "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee", "cwd": "/tmp/cx"}},
                {"type": "turn_context", "payload": {"model": "gpt-5.4"}},
                {"type": "event_msg", "payload": {"type": "item_completed", "item": {"type": "UserMessage", "text": "Check compressed rollout"}}},
                {"type": "event_msg", "payload": {"type": "item_completed", "item": {"type": "WebSearch", "query": "compressed query"}}},
                {"type": "event_msg", "payload": {"type": "item_completed", "item": {"type": "AgentMessage", "text": "Done compressed rollout"}}},
            ]
            payload = ("\n".join(json.dumps(r) for r in lines) + "\n").encode("utf-8")
            zpath.write_bytes(zstd.compress(payload))

            out_dir = root / "out"
            subprocess.run(
                [
                    sys.executable,
                    str(EXPORT_SCRIPT),
                    "--out-dir",
                    str(out_dir),
                    "--sources",
                    "codex",
                    "--t3-db",
                    str(root / "missing.sqlite"),
                    "--codex-dir",
                    str(codex_dir),
                ],
                check=True,
                capture_output=True,
                text=True,
            )
            manifest = json.loads((out_dir / "manifest.json").read_text(encoding="utf-8"))
            self.assertEqual(manifest["total_sessions"], 1)
            self.assertIn("aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee", manifest["entities"])
            txt = Path(manifest["batches"][0]["inputFile"]).read_text(encoding="utf-8")
            self.assertIn("Check compressed rollout", txt)
            self.assertIn("TOOL_CALL WebSearch:", txt)

    def test__export_batches__claude_cowork_audit__should_be_discovered_and_exported(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            cw_dir = root / "cowork"
            write_jsonl(
                cw_dir / "acct" / "org" / "local_cw1" / "audit.jsonl",
                [
                    {"type": "user", "session_id": "cw-sess-1", "message": {"content": "Cowork task"}},
                    {"type": "assistant", "message": {"model": "claude-opus-4-6", "content": [{"type": "text", "text": "Cowork done"}]}},
                ],
            )
            out_dir = root / "out"
            subprocess.run(
                [
                    sys.executable,
                    str(EXPORT_SCRIPT),
                    "--out-dir",
                    str(out_dir),
                    "--sources",
                    "claude",
                    "--t3-db",
                    str(root / "missing.sqlite"),
                    "--claude-dir",
                    str(root / "no-claude"),
                    "--cowork-dir",
                    str(cw_dir),
                ],
                check=True,
                capture_output=True,
                text=True,
            )
            manifest = json.loads((out_dir / "manifest.json").read_text(encoding="utf-8"))
            self.assertEqual(manifest["total_sessions"], 1)
            self.assertEqual(manifest["entities"]["cw-sess-1"]["source"], "claude-cowork")


class MergeResultsTests(unittest.TestCase):
    def test__merge_results__multi_chunk_overlap_and_needs_context__should_stitch_dedupe_and_separate(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            manifest = {
                "version": 1,
                "total_sessions": 2,
                "total_batches": 2,
                "batches": [
                    {"id": "batch_001", "chunk_count": 1, "chunks": [{"entity_id": "sess-A", "chunk": 1, "total_chunks": 2}]},
                    {"id": "batch_002", "chunk_count": 2, "chunks": [{"entity_id": "sess-A", "chunk": 2, "total_chunks": 2}, {"entity_id": "sess-B", "chunk": 1, "total_chunks": 1}]},
                ],
                "entities": {
                    "sess-A": {"title": "Session A", "t3_link": "t3-thread://v2/e/sess-A"},
                    "sess-B": {"title": "Session B", "t3_link": "t3-thread://v2/e/sess-B"},
                },
            }
            mpath = root / "manifest.json"
            mpath.write_text(json.dumps(manifest), encoding="utf-8")
            rdir = root / "results"
            rdir.mkdir()
            # batch_001 and batch_002 both emit the exact same overlap finding for sess-A, plus batch_002 emits a distinct finding and a needs_context item for sess-B.
            (rdir / "batch_001.json").write_text(
                json.dumps({
                    "batch_id": "batch_001",
                    "sessions_reviewed": 1,
                    "candidates": [
                        {"entity_id": "sess-A", "query": "Acme $250", "confidence": "clear"},
                    ],
                }),
                encoding="utf-8",
            )
            (rdir / "batch_002.json").write_text(
                json.dumps({
                    "batch_id": "batch_002",
                    "sessions_reviewed": 2,
                    "candidates": [
                        {"thread_id": "sess-A", "query": "Acme $250", "confidence": "clear"},  # same finding from overlap (different key name -> kept as distinct unless normalized; exact dup test below)
                        {"entity_id": "sess-A", "query": "Acme $250", "confidence": "clear"},  # exact duplicate from overlap
                        {"entity_id": "sess-A", "query": "Beta $300", "confidence": "possible"},
                        {"session_id": "sess-B", "query": "limit 100", "needs_context": True},
                    ],
                }),
                encoding="utf-8",
            )
            out = root / "merged.json"
            proc = subprocess.run(
                [sys.executable, str(MERGE_SCRIPT), "--manifest", str(mpath), "--results-dir", str(rdir), "--out", str(out)],
                capture_output=True,
                text=True,
            )
            self.assertEqual(proc.returncode, 0, proc.stderr)
            merged = json.loads(out.read_text(encoding="utf-8"))
            self.assertTrue(merged["coverage"]["complete"])
            self.assertEqual(merged["coverage"]["duplicate_reports_dropped"], 2)
            self.assertEqual(merged["coverage"]["reported_sessions_reviewed"], 3)
            self.assertEqual(merged["summary"]["unique_entities_flagged"], 2)
            self.assertEqual(merged["summary"]["needs_context_entities"], 1)
            self.assertEqual(merged["needs_context"][0]["entity_id"], "sess-B")
            sess_a = next(e for e in merged["entities"] if e["entity_id"] == "sess-A")
            self.assertEqual(sess_a["batches"], ["batch_001", "batch_002"])
            self.assertEqual(sess_a["metadata"]["title"], "Session A")

    def test__merge_results__missing_and_malformed_batches__should_exit_2_and_report_gaps(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            manifest = {
                "version": 1,
                "total_sessions": 3,
                "total_batches": 3,
                "batches": [
                    {"id": "batch_001", "chunk_count": 1, "chunks": []},
                    {"id": "batch_002", "chunk_count": 1, "chunks": []},
                    {"id": "batch_003", "chunk_count": 1, "chunks": []},
                ],
                "entities": {},
            }
            mpath = root / "manifest.json"
            mpath.write_text(json.dumps(manifest), encoding="utf-8")
            rdir = root / "results"
            rdir.mkdir()
            (rdir / "batch_001.json").write_text('[{"entity_id": "e1", "confidence": "uncertain"}]', encoding="utf-8")
            (rdir / "batch_002.json").write_text("{broken json", encoding="utf-8")
            # batch_003.json intentionally missing

            out = root / "merged.json"
            proc = subprocess.run(
                [sys.executable, str(MERGE_SCRIPT), "--manifest", str(mpath), "--results-dir", str(rdir), "--out", str(out)],
                capture_output=True,
                text=True,
            )
            self.assertEqual(proc.returncode, 2)
            merged = json.loads(out.read_text(encoding="utf-8"))
            self.assertFalse(merged["coverage"]["complete"])
            self.assertEqual(merged["coverage"]["missing_batches"], ["batch_003"])
            self.assertEqual(len(merged["coverage"]["malformed_batches"]), 1)
            self.assertEqual(merged["coverage"]["malformed_batches"][0]["batch_id"], "batch_002")
            self.assertEqual(merged["summary"]["needs_context_entities"], 1)

    def test__export_batches__multi_native_and_t3_thread_id_header__should_keep_all_runs_and_print_thread_id(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            db = root / "t3" / "userdata" / "statev2.sqlite"
            conn = create_t3_db(db)
            tid = "thread:project:p1:sched-multi"
            conn.execute(
                "INSERT INTO orchestration_v2_projection_threads VALUES (?, 'p1', 'Daily Job', 'claudeAgent', '2026-12-09T12:00:00Z', NULL, ?)",
                (tid, json.dumps({"modelSelection": {"model": "claude-haiku-5-5"}})),
            )
            for idx, nid in enumerate(("claude-run-1", "claude-run-2"), start=1):
                conn.execute(
                    "INSERT INTO orchestration_v2_projection_provider_threads VALUES (?, ?, 'claudeAgent', ?)",
                    (f"pt-{idx}", tid, json.dumps({"nativeThreadRef": {"nativeId": nid}})),
                )
            conn.commit()
            conn.close()

            claude_dir = root / "claude"
            for nid, msg in (("claude-run-1", "First scheduled run"), ("claude-run-2", "Second scheduled run")):
                write_jsonl(
                    claude_dir / "-tmp-p1" / f"{nid}.jsonl",
                    [
                        {"type": "user", "timestamp": "2026-12-09T12:00:01Z", "cwd": "/tmp/p1", "message": {"content": msg}},
                        {"type": "assistant", "timestamp": "2026-12-09T12:00:05Z", "message": {"model": "claude-haiku-5-5", "content": [{"type": "text", "text": f"Done: {msg}"}]}},
                    ],
                )

            out_dir = root / "out"
            proc = subprocess.run(
                [
                    sys.executable,
                    str(EXPORT_SCRIPT),
                    "--out-dir", str(out_dir),
                    "--t3-db", str(db),
                    "--claude-dir", str(claude_dir),
                    "--cowork-dir", str(root / "no-cowork"),
                    "--codex-dir", str(root / "no-codex"),
                    "--antigravity-dir", str(root / "no-ag"),
                ],
                capture_output=True,
                text=True,
            )
            self.assertEqual(proc.returncode, 0, proc.stderr)
            manifest = json.loads((out_dir / "manifest.json").read_text(encoding="utf-8"))
            self.assertEqual(manifest["total_sessions"], 2)
            self.assertEqual(
                set(manifest["entities"].keys()),
                {f"{tid}::claude:claude-run-1", f"{tid}::claude:claude-run-2"},
            )
            batch_txt = Path(manifest["batches"][0]["inputFile"]).read_text(encoding="utf-8")
            self.assertIn(f"t3_thread_id: {tid}", batch_txt)
            self.assertIn("First scheduled run", batch_txt)
            self.assertIn("Second scheduled run", batch_txt)

    def test__export_batches__scheduled_only_and_thread_ids_file__should_filter_cleanly(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            db = root / "t3" / "userdata" / "statev2.sqlite"
            conn = create_t3_db(db)
            conn.execute("CREATE TABLE scheduled_tasks (task_id TEXT, thread_id TEXT, last_run_at TEXT)")
            conn.execute("INSERT INTO scheduled_tasks VALUES ('st-1', 'bound-sched-1', '2026-12-09T09:00:00Z')")
            for tid, title, nid in (
                ("bound-sched-1", "Bound Job", "sess-bound"),
                ("thread:project:p1:fresh-1", "Fresh Job", "sess-fresh"),
                ("user-thread-99", "Regular Chat", "sess-user"),
            ):
                conn.execute(
                    "INSERT INTO orchestration_v2_projection_threads VALUES (?, 'p1', ?, 'claudeAgent', '2026-12-09T10:00:00Z', NULL, ?)",
                    (tid, title, json.dumps({"modelSelection": {"model": "claude-haiku-5-5"}})),
                )
                conn.execute(
                    "INSERT INTO orchestration_v2_projection_provider_threads VALUES (?, ?, 'claudeAgent', ?)",
                    (f"pt-{nid}", tid, json.dumps({"nativeThreadRef": {"nativeId": nid}})),
                )
            conn.commit()
            conn.close()

            claude_dir = root / "claude"
            for nid, body in (("sess-bound", "Bound body"), ("sess-fresh", "Fresh body"), ("sess-user", "User body")):
                write_jsonl(
                    claude_dir / "-tmp-p1" / f"{nid}.jsonl",
                    [
                        {"type": "user", "timestamp": "2026-12-09T10:00:01Z", "cwd": "/tmp/p1", "message": {"content": body}},
                        {"type": "assistant", "timestamp": "2026-12-09T10:00:05Z", "message": {"model": "claude-haiku-5-5", "content": [{"type": "text", "text": "ok"}]}},
                    ],
                )
            # Subagent under sess-fresh should be skipped when --no-subagents is passed
            write_jsonl(
                claude_dir / "-tmp-p1" / "sess-fresh" / "subagents" / "agent-sub1.jsonl",
                [
                    {"type": "user", "timestamp": "2026-12-09T10:00:02Z", "cwd": "/tmp/p1", "message": {"content": "Subagent work"}},
                    {"type": "assistant", "timestamp": "2026-12-09T10:00:03Z", "message": {"model": "claude-haiku-5-5", "content": [{"type": "text", "text": "sub ok"}]}},
                ],
            )

            # 1) --scheduled-only --no-subagents
            out_sched = root / "out-sched"
            proc = subprocess.run(
                [
                    sys.executable,
                    str(EXPORT_SCRIPT),
                    "--out-dir", str(out_sched),
                    "--scheduled-only",
                    "--no-subagents",
                    "--since", "2026-12-01",
                    "--t3-db", str(db),
                    "--claude-dir", str(claude_dir),
                    "--cowork-dir", str(root / "no-cowork"),
                    "--codex-dir", str(root / "no-codex"),
                    "--antigravity-dir", str(root / "no-ag"),
                ],
                capture_output=True,
                text=True,
            )
            self.assertEqual(proc.returncode, 0, proc.stderr)
            m_sched = json.loads((out_sched / "manifest.json").read_text(encoding="utf-8"))
            self.assertEqual(set(m_sched["entities"].keys()), {"bound-sched-1", "thread:project:p1:fresh-1"})

            # 2) --thread-ids-file (newline-separated with comments)
            ids_txt = root / "ids.txt"
            ids_txt.write_text("# comment\nuser-thread-99\n\n", encoding="utf-8")
            out_ids = root / "out-ids"
            proc2 = subprocess.run(
                [
                    sys.executable,
                    str(EXPORT_SCRIPT),
                    "--out-dir", str(out_ids),
                    "--thread-ids-file", str(ids_txt),
                    "--t3-db", str(db),
                    "--claude-dir", str(claude_dir),
                    "--cowork-dir", str(root / "no-cowork"),
                    "--codex-dir", str(root / "no-codex"),
                    "--antigravity-dir", str(root / "no-ag"),
                ],
                capture_output=True,
                text=True,
            )
            self.assertEqual(proc2.returncode, 0, proc2.stderr)
            m_ids = json.loads((out_ids / "manifest.json").read_text(encoding="utf-8"))
            self.assertEqual(set(m_ids["entities"].keys()), {"user-thread-99"})

            # 3) --thread-ids-file (JSON array)
            ids_json = root / "ids.json"
            ids_json.write_text(json.dumps(["bound-sched-1"]), encoding="utf-8")
            out_json = root / "out-json"
            proc3 = subprocess.run(
                [
                    sys.executable,
                    str(EXPORT_SCRIPT),
                    "--out-dir", str(out_json),
                    "--thread-ids-file", str(ids_json),
                    "--t3-db", str(db),
                    "--claude-dir", str(claude_dir),
                    "--cowork-dir", str(root / "no-cowork"),
                    "--codex-dir", str(root / "no-codex"),
                    "--antigravity-dir", str(root / "no-ag"),
                ],
                capture_output=True,
                text=True,
            )
            self.assertEqual(proc3.returncode, 0, proc3.stderr)
            m_json = json.loads((out_json / "manifest.json").read_text(encoding="utf-8"))
            self.assertEqual(set(m_json["entities"].keys()), {"bound-sched-1"})


if __name__ == "__main__":
    unittest.main()
