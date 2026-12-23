#![allow(non_snake_case)]

use rusqlite::Connection;
use serde_json::{Value, json};
use std::collections::HashSet;
use std::fs;
use std::path::Path;
use std::process::Command;
use tempfile::TempDir;

const EXPORT_BIN: &str = env!("CARGO_BIN_EXE_export_batches");
const MERGE_BIN: &str = env!("CARGO_BIN_EXE_merge_results");

fn create_t3_db(db_path: &Path, env_id: &str) -> Connection {
    fs::create_dir_all(db_path.parent().unwrap()).unwrap();
    fs::write(db_path.parent().unwrap().join("environment-id"), format!("{env_id}\n")).unwrap();
    let conn = Connection::open(db_path).unwrap();
    conn.execute_batch(
        "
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
        INSERT INTO projection_projects VALUES ('p1', 'ProjOne', '/tmp/p1', NULL);
        ",
    )
    .unwrap();
    conn
}

fn write_jsonl(path: &Path, records: &[Value]) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let content = records
        .iter()
        .map(|r| serde_json::to_string(r).unwrap())
        .collect::<Vec<_>>()
        .join("\n")
        + "\n";
    fs::write(path, content).unwrap();
}

#[test]
fn test__export_batches__t3_and_claude_overlap__should_deduplicate_and_attach_t3_link() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    let db = root.join("t3/userdata/statev2.sqlite");
    let conn = create_t3_db(&db, "env-test-1");
    conn.execute(
        "INSERT INTO orchestration_v2_projection_threads VALUES (?1, 'p1', 'Claude T3 Thread', 'claudeAgent', '2026-12-09T10:00:00Z', NULL, ?2)",
        ("t3-thread-1", json!({"modelSelection": {"model": "claude-opus-5-5"}}).to_string()),
    ).unwrap();
    conn.execute(
        "INSERT INTO orchestration_v2_projection_provider_threads VALUES ('pt1', 't3-thread-1', 'claudeAgent', ?1)",
        [json!({"nativeThreadRef": {"nativeId": "claude-sess-1"}}).to_string()],
    ).unwrap();
    conn.execute(
        "INSERT INTO orchestration_v2_projection_turn_items VALUES ('i1', 't3-thread-1', 1, 'user_message', ?1)",
        [json!({"text": "From SQLite only"}).to_string()],
    ).unwrap();
    conn.execute(
        "INSERT INTO orchestration_v2_projection_threads VALUES (?1, 'p1', 'Antigravity Thread', 'antigravity', '2026-12-09T11:00:00Z', NULL, ?2)",
        ("t3-thread-ag", json!({"modelSelection": {"model": "gemini-4-neon"}}).to_string()),
    ).unwrap();
    conn.execute(
        "INSERT INTO orchestration_v2_projection_turn_items VALUES ('i2', 't3-thread-ag', 1, 'user_message', ?1)",
        [json!({"text": "Check AG pricing"}).to_string()],
    ).unwrap();
    conn.execute(
        "INSERT INTO orchestration_v2_projection_turn_items VALUES ('i3', 't3-thread-ag', 2, 'assistant_message', ?1)",
        [json!({"text": "Done checking AG pricing"}).to_string()],
    ).unwrap();
    drop(conn);

    let claude_dir = root.join("claude");
    let b64_payload = format!("Result: $250 data:image/png;base64,{}", "A".repeat(400));
    write_jsonl(
        &claude_dir.join("-tmp-p1/claude-sess-1.jsonl"),
        &[
            json!({"type": "user", "timestamp": "2026-12-09T10:00:01Z", "cwd": "/tmp/p1", "message": {"content": "Check cloud rates"}}),
            json!({
                "type": "assistant",
                "timestamp": "2026-12-09T10:00:02Z",
                "message": {
                    "model": "claude-opus-5-5",
                    "content": [{"type": "tool_use", "id": "tu_1", "name": "WebSearch", "input": {"query": "Acme Cloud pricing $250"}}]
                }
            }),
            json!({
                "type": "user",
                "timestamp": "2026-12-09T10:00:03Z",
                "message": {"content": [{"type": "tool_result", "tool_use_id": "tu_1", "content": b64_payload}]}
            }),
        ],
    );
    write_jsonl(
        &claude_dir.join("-tmp-p1/claude-sess-1/subagents/agent-sub1.jsonl"),
        &[
            json!({"type": "user", "timestamp": "2026-12-09T10:01:00Z", "message": {"content": "Subagent lookup"}}),
            json!({"type": "assistant", "timestamp": "2026-12-09T10:01:05Z", "message": {"model": "claude-haiku-5-5", "content": [{"type": "text", "text": "Subagent found X"}]}}),
        ],
    );

    let out_dir = root.join("out");
    let out = Command::new(EXPORT_BIN)
        .args([
            "--out-dir", out_dir.to_str().unwrap(),
            "--t3-db", db.to_str().unwrap(),
            "--claude-dir", claude_dir.to_str().unwrap(),
            "--cowork-dir", root.join("no-cowork").to_str().unwrap(),
            "--codex-dir", root.join("no-codex").to_str().unwrap(),
            "--antigravity-dir", root.join("no-agy").to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(out.status.success(), "stderr: {}", String::from_utf8_lossy(&out.stderr));
    let summary: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(summary["total_sessions"], 3);

    let manifest: Value = serde_json::from_str(&fs::read_to_string(out_dir.join("manifest.json")).unwrap()).unwrap();
    assert!(manifest["entities"].get("t3-thread-1").is_some());
    assert!(manifest["entities"].get("t3-thread-1:agent-sub1").is_some());
    assert!(manifest["entities"].get("t3-thread-ag").is_some());
    assert_eq!(manifest["entities"]["t3-thread-1"]["source"], "claude");
    assert_eq!(manifest["entities"]["t3-thread-1"]["t3_link"], "t3-thread://v2/env-test-1/t3-thread-1");
    assert_eq!(manifest["entities"]["t3-thread-1:agent-sub1"]["parent_entity_id"], "t3-thread-1");

    let batch_text = fs::read_to_string(manifest["batches"][0]["inputFile"].as_str().unwrap()).unwrap();
    assert!(batch_text.contains("TOOL_CALL WebSearch:"));
    assert!(batch_text.contains("TOOL_RESULT WebSearch:"));
    assert!(batch_text.contains("<base64-omitted>"));
    assert!(!batch_text.contains("From SQLite only"));
}

#[test]
fn test__export_batches__codex_rollout__should_pair_calls_and_outputs() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    let codex_dir = root.join("codex");
    write_jsonl(
        &codex_dir.join("sessions/2026/12/09/rollout-1.jsonl"),
        &[
            json!({"type": "session_meta", "timestamp": "2026-12-09T12:00:00Z", "payload": {"id": "codex-1", "cwd": "/tmp/cx"}}),
            json!({"type": "turn_context", "payload": {"model": "gpt-5.4"}}),
            json!({"type": "response_item", "payload": {"type": "message", "role": "user", "content": [{"type": "input_text", "text": "Fetch example"}]}}),
            json!({"type": "response_item", "payload": {"type": "custom_tool_call", "call_id": "c1", "name": "web_fetch", "input": "https://example.com"}}),
            json!({"type": "response_item", "payload": {"type": "custom_tool_call_output", "call_id": "c1", "output": "Example Domain"}}),
            json!({"type": "response_item", "payload": {"type": "message", "role": "assistant", "content": [{"type": "output_text", "text": "Got Example Domain"}]}}),
        ],
    );
    let out_dir = root.join("out");
    let out = Command::new(EXPORT_BIN)
        .args([
            "--out-dir", out_dir.to_str().unwrap(),
            "--sources", "codex",
            "--t3-db", root.join("missing.sqlite").to_str().unwrap(),
            "--codex-dir", codex_dir.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(out.status.success(), "stderr: {}", String::from_utf8_lossy(&out.stderr));
    let manifest: Value = serde_json::from_str(&fs::read_to_string(out_dir.join("manifest.json")).unwrap()).unwrap();
    assert_eq!(manifest["total_sessions"], 1);
    assert_eq!(manifest["entities"]["codex-1"]["model"], "gpt-5.4");
    let txt = fs::read_to_string(manifest["batches"][0]["inputFile"].as_str().unwrap()).unwrap();
    assert!(txt.contains("TOOL_CALL web_fetch: https://example.com\nTOOL_RESULT web_fetch: Example Domain"));
}

#[test]
fn test__export_batches__non_dict_jsonl_lines__should_be_skipped_without_crashing() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    let codex_dir = root.join("codex");
    write_jsonl(
        &codex_dir.join("sessions/2026/12/10/rollout-list.jsonl"),
        &[
            json!(["unexpected", "list", "record"]),
            json!({"type": "session_meta", "timestamp": "2026-12-10T09:00:00Z", "payload": {"id": "codex-list", "cwd": "/tmp/p"}}),
            json!({"type": "turn_context", "payload": {"model": "gpt-6.2-sol"}}),
            json!({"type": "response_item", "payload": {"type": "message", "role": "user", "content": [{"type": "input_text", "text": "hello"}]}}),
            json!({"type": "response_item", "payload": {"type": "message", "role": "assistant", "content": [{"type": "output_text", "text": "hi"}]}}),
        ],
    );
    let out_dir = root.join("out");
    let out = Command::new(EXPORT_BIN)
        .args([
            "--out-dir", out_dir.to_str().unwrap(),
            "--sources", "codex",
            "--t3-db", root.join("missing.sqlite").to_str().unwrap(),
            "--codex-dir", codex_dir.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(out.status.success(), "stderr: {}", String::from_utf8_lossy(&out.stderr));
    let manifest: Value = serde_json::from_str(&fs::read_to_string(out_dir.join("manifest.json")).unwrap()).unwrap();
    assert_eq!(manifest["total_sessions"], 1);
}

#[test]
fn test__export_batches__oversized_multibyte_session__should_split_with_provenance_overlap_and_respect_max_bytes() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    let claude_dir = root.join("claude");
    let mut records = Vec::new();
    for t in 1..9 {
        records.push(json!({
            "type": "user",
            "timestamp": format!("2026-12-09T10:0{t}:00Z"),
            "message": {"content": format!("ユーザー質問 {t}: 予算は {} 円です。", t * 100)},
        }));
        records.push(json!({
            "type": "assistant",
            "timestamp": format!("2026-12-09T10:0{t}:05Z"),
            "message": {"model": "claude-opus-5-5", "content": [{"type": "text", "text": format!("回答 {t}: {}", "マルチバイト検証テキスト ".repeat(60))}]},
        }));
    }
    write_jsonl(&claude_dir.join("-tmp-utf8/big-utf8.jsonl"), &records);

    let out_dir = root.join("out");
    let max_bytes: u64 = 6_000;
    let out = Command::new(EXPORT_BIN)
        .args([
            "--out-dir", out_dir.to_str().unwrap(),
            "--sources", "claude",
            "--t3-db", root.join("missing.sqlite").to_str().unwrap(),
            "--claude-dir", claude_dir.to_str().unwrap(),
            "--cowork-dir", root.join("no-cowork").to_str().unwrap(),
            "--target-bytes", "5000",
            "--max-bytes", &max_bytes.to_string(),
            "--overlap-turns", "1",
        ])
        .output()
        .unwrap();
    assert!(out.status.success(), "stderr: {}", String::from_utf8_lossy(&out.stderr));
    let manifest: Value = serde_json::from_str(&fs::read_to_string(out_dir.join("manifest.json")).unwrap()).unwrap();
    assert!(manifest["total_batches"].as_u64().unwrap() > 2);
    for b in manifest["batches"].as_array().unwrap() {
        let fp = Path::new(b["inputFile"].as_str().unwrap());
        assert!(fs::metadata(fp).unwrap().len() <= max_bytes, "{} exceeded max_bytes", b["id"]);
    }
    let chunk2_text = fs::read_to_string(manifest["batches"][1]["inputFile"].as_str().unwrap()).unwrap();
    assert!(chunk2_text.contains("[CHUNK 2/"));
    assert!(chunk2_text.contains("entity_id: big-utf8"));
    assert!(chunk2_text.contains("PROVENANCE (prior user messages in this session):"));
    assert!(chunk2_text.contains("Turn 1: ユーザー質問 1"));
    assert!(chunk2_text.contains("[OVERLAP]"));
}

#[test]
fn test__export_batches__filter_and_empty_result__should_produce_valid_empty_manifest() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    let claude_dir = root.join("claude");
    write_jsonl(
        &claude_dir.join("-tmp-x/s1.jsonl"),
        &[json!({"type": "user", "timestamp": "2026-12-09T10:00:00Z", "message": {"content": "hello world"}})],
    );
    let out_dir = root.join("out");
    let out = Command::new(EXPORT_BIN)
        .args([
            "--out-dir", out_dir.to_str().unwrap(),
            "--sources", "claude",
            "--t3-db", root.join("missing.sqlite").to_str().unwrap(),
            "--claude-dir", claude_dir.to_str().unwrap(),
            "--cowork-dir", root.join("no-cowork").to_str().unwrap(),
            "--filter-regex", "WebSearch|WebFetch",
        ])
        .output()
        .unwrap();
    assert!(out.status.success(), "stderr: {}", String::from_utf8_lossy(&out.stderr));
    let manifest: Value = serde_json::from_str(&fs::read_to_string(out_dir.join("manifest.json")).unwrap()).unwrap();
    assert_eq!(manifest["total_sessions"], 0);
    assert_eq!(manifest["total_batches"], 0);
    let batches_json: Value = serde_json::from_str(&fs::read_to_string(out_dir.join("batches.json")).unwrap()).unwrap();
    assert_eq!(batches_json, json!([]));
}

#[test]
fn test__export_batches__filter_regex_synthesized_label_and_unicode__should_match_without_false_negatives() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    let claude_dir = root.join("claude");
    write_jsonl(
        &claude_dir.join("-tmp-x/s1.jsonl"),
        &[
            json!({"type": "user", "timestamp": "2026-12-09T10:00:00Z", "message": {"content": "Проверь поиск"}}),
            json!({
                "type": "assistant",
                "timestamp": "2026-12-09T10:00:01Z",
                "message": {"model": "claude-opus-5-5", "content": [{"type": "tool_use", "id": "t1", "name": "WebSearch", "input": {"q": "rust"}}]}
            }),
        ],
    );

    // 1) Synthesized label regex ("TOOL_CALL WebSearch:") must bypass raw prefilter and still match
    let out1 = root.join("out1");
    let r1 = Command::new(EXPORT_BIN)
        .args([
            "--out-dir", out1.to_str().unwrap(),
            "--sources", "claude",
            "--t3-db", root.join("missing.sqlite").to_str().unwrap(),
            "--claude-dir", claude_dir.to_str().unwrap(),
            "--cowork-dir", root.join("no-cowork").to_str().unwrap(),
            "--filter-regex", "TOOL_CALL WebSearch:",
        ])
        .output()
        .unwrap();
    assert!(r1.status.success());
    let m1: Value = serde_json::from_str(&fs::read_to_string(out1.join("manifest.json")).unwrap()).unwrap();
    assert_eq!(m1["total_sessions"], 1);

    // 2) Unicode regex must match
    let out2 = root.join("out2");
    let r2 = Command::new(EXPORT_BIN)
        .args([
            "--out-dir", out2.to_str().unwrap(),
            "--sources", "claude",
            "--t3-db", root.join("missing.sqlite").to_str().unwrap(),
            "--claude-dir", claude_dir.to_str().unwrap(),
            "--cowork-dir", root.join("no-cowork").to_str().unwrap(),
            "--filter-regex", "Проверь",
        ])
        .output()
        .unwrap();
    assert!(r2.status.success());
    let m2: Value = serde_json::from_str(&fs::read_to_string(out2.join("manifest.json")).unwrap()).unwrap();
    assert_eq!(m2["total_sessions"], 1);
}

#[test]
fn test__export_batches__antigravity_transcript__should_capture_search_web_unwrap_t3_prompt_and_dedupe_t3() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    let conv_id = "11111111-2222-3333-4444-555555555555";
    let db = root.join("t3/userdata/statev2.sqlite");
    let conn = create_t3_db(&db, "env-test-1");
    conn.execute(
        "INSERT INTO orchestration_v2_projection_threads VALUES (?1, 'p1', 'AG Search Thread', 'antigravity', '2026-12-10T10:00:00Z', NULL, ?2)",
        ("t3-ag-1", json!({"modelSelection": {"model": "gemini-4-neon"}}).to_string()),
    ).unwrap();
    conn.execute(
        "INSERT INTO orchestration_v2_projection_provider_threads VALUES ('pt-ag', 't3-ag-1', 'antigravity', ?1)",
        [json!({"nativeThreadRef": {"nativeId": conv_id}}).to_string()],
    ).unwrap();
    conn.execute(
        "INSERT INTO orchestration_v2_projection_turn_items VALUES ('i1', 't3-ag-1', 1, 'user_message', ?1)",
        [json!({"text": "SQLite copy without search_web"}).to_string()],
    ).unwrap();
    drop(conn);

    let ag_root = root.join("ag");
    let tpath = ag_root.join(format!("inst/brain/{conv_id}/.system_generated/logs/transcript.jsonl"));
    write_jsonl(
        &tpath,
        &[
            json!({
                "type": "USER_INPUT",
                "created_at": "2026-12-10T10:00:01Z",
                "content": "<USER_REQUEST><t3_code_instructions>HUGE BOILERPLATE</t3_code_instructions><user_request>Find cloud hosting rates for Acme</user_request></USER_REQUEST>"
            }),
            json!({
                "type": "PLANNER_RESPONSE",
                "created_at": "2026-12-10T10:00:02Z",
                "model": "gemini-4-neon-high",
                "content": "Searching now.",
                "tool_calls": [{"name": "search_web", "args": {"query": "Acme hosting $250"}}]
            }),
            json!({
                "type": "GENERIC",
                "created_at": "2026-12-10T10:00:03Z",
                "content": "Search results returned $250/mo."
            }),
        ],
    );

    let out_dir = root.join("out");
    let out = Command::new(EXPORT_BIN)
        .args([
            "--out-dir", out_dir.to_str().unwrap(),
            "--sources", "t3,antigravity",
            "--t3-db", db.to_str().unwrap(),
            "--antigravity-dir", ag_root.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(out.status.success(), "stderr: {}", String::from_utf8_lossy(&out.stderr));
    let manifest: Value = serde_json::from_str(&fs::read_to_string(out_dir.join("manifest.json")).unwrap()).unwrap();
    assert_eq!(manifest["total_sessions"], 1);
    assert_eq!(manifest["entities"]["t3-ag-1"]["source"], "antigravity");
    assert_eq!(manifest["entities"]["t3-ag-1"]["model"], "gemini-4-neon-high");
    assert_eq!(manifest["entities"]["t3-ag-1"]["t3_link"], "t3-thread://v2/env-test-1/t3-ag-1");
    let txt = fs::read_to_string(manifest["batches"][0]["inputFile"].as_str().unwrap()).unwrap();
    assert!(txt.contains("Find cloud hosting rates for Acme"));
    assert!(!txt.contains("HUGE BOILERPLATE"));
    assert!(txt.contains("TOOL_CALL search_web:"));
    assert!(txt.contains("Search results returned $250/mo."));
    assert!(!txt.contains("SQLite copy without search_web"));
}

#[test]
fn test__export_batches__codex_zst_and_item_completed__should_decompress_and_extract() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    let codex_dir = root.join("codex");
    let zpath = codex_dir.join("archived_sessions/rollout-2026-12-09-aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee.jsonl.zst");
    fs::create_dir_all(zpath.parent().unwrap()).unwrap();
    let lines = [
        json!({"type": "session_meta", "timestamp": "2026-12-09T14:00:00Z", "payload": {"id": "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee", "cwd": "/tmp/cx"}}),
        json!({"type": "turn_context", "payload": {"model": "gpt-5.4"}}),
        json!({"type": "event_msg", "payload": {"type": "item_completed", "item": {"type": "UserMessage", "text": "Check compressed rollout"}}}),
        json!({"type": "event_msg", "payload": {"type": "item_completed", "item": {"type": "WebSearch", "query": "compressed query"}}}),
        json!({"type": "event_msg", "payload": {"type": "item_completed", "item": {"type": "AgentMessage", "text": "Done compressed rollout"}}}),
    ];
    let payload = lines.iter().map(|r| serde_json::to_string(r).unwrap()).collect::<Vec<_>>().join("\n") + "\n";
    let compressed = zstd::bulk::compress(payload.as_bytes(), 3).unwrap();
    fs::write(&zpath, compressed).unwrap();

    let out_dir = root.join("out");
    let out = Command::new(EXPORT_BIN)
        .args([
            "--out-dir", out_dir.to_str().unwrap(),
            "--sources", "codex",
            "--t3-db", root.join("missing.sqlite").to_str().unwrap(),
            "--codex-dir", codex_dir.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(out.status.success(), "stderr: {}", String::from_utf8_lossy(&out.stderr));
    let manifest: Value = serde_json::from_str(&fs::read_to_string(out_dir.join("manifest.json")).unwrap()).unwrap();
    assert_eq!(manifest["total_sessions"], 1);
    assert!(manifest["entities"].get("aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee").is_some());
    let txt = fs::read_to_string(manifest["batches"][0]["inputFile"].as_str().unwrap()).unwrap();
    assert!(txt.contains("Check compressed rollout"));
    assert!(txt.contains("TOOL_CALL WebSearch:"));
}

#[test]
fn test__export_batches__claude_cowork_audit__should_be_discovered_and_exported() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    let cw_dir = root.join("cowork");
    write_jsonl(
        &cw_dir.join("acct/org/local_cw1/audit.jsonl"),
        &[
            json!({"type": "user", "session_id": "cw-sess-1", "message": {"content": "Cowork task"}}),
            json!({"type": "assistant", "message": {"model": "claude-opus-4-6", "content": [{"type": "text", "text": "Cowork done"}]}}),
        ],
    );
    let out_dir = root.join("out");
    let out = Command::new(EXPORT_BIN)
        .args([
            "--out-dir", out_dir.to_str().unwrap(),
            "--sources", "claude",
            "--t3-db", root.join("missing.sqlite").to_str().unwrap(),
            "--claude-dir", root.join("no-claude").to_str().unwrap(),
            "--cowork-dir", cw_dir.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(out.status.success(), "stderr: {}", String::from_utf8_lossy(&out.stderr));
    let manifest: Value = serde_json::from_str(&fs::read_to_string(out_dir.join("manifest.json")).unwrap()).unwrap();
    assert_eq!(manifest["total_sessions"], 1);
    assert_eq!(manifest["entities"]["cw-sess-1"]["source"], "claude-cowork");
}

#[test]
fn test__export_batches__multi_native_and_t3_thread_id_header__should_keep_all_runs_and_print_thread_id() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    let db = root.join("t3/userdata/statev2.sqlite");
    let conn = create_t3_db(&db, "env-test-1");
    let tid = "thread:project:p1:sched-multi";
    conn.execute(
        "INSERT INTO orchestration_v2_projection_threads VALUES (?1, 'p1', 'Daily Job', 'claudeAgent', '2026-12-09T12:00:00Z', NULL, ?2)",
        (tid, json!({"modelSelection": {"model": "claude-haiku-5-5"}}).to_string()),
    ).unwrap();
    for (idx, nid) in ["claude-run-1", "claude-run-2"].iter().enumerate() {
        conn.execute(
            "INSERT INTO orchestration_v2_projection_provider_threads VALUES (?1, ?2, 'claudeAgent', ?3)",
            (format!("pt-{}", idx + 1), tid, json!({"nativeThreadRef": {"nativeId": nid}}).to_string()),
        ).unwrap();
    }
    drop(conn);

    let claude_dir = root.join("claude");
    for (nid, msg) in [("claude-run-1", "First scheduled run"), ("claude-run-2", "Second scheduled run")] {
        write_jsonl(
            &claude_dir.join(format!("-tmp-p1/{nid}.jsonl")),
            &[
                json!({"type": "user", "timestamp": "2026-12-09T12:00:01Z", "cwd": "/tmp/p1", "message": {"content": msg}}),
                json!({"type": "assistant", "timestamp": "2026-12-09T12:00:05Z", "message": {"model": "claude-haiku-5-5", "content": [{"type": "text", "text": format!("Done: {msg}")}]}}),
            ],
        );
    }

    let out_dir = root.join("out");
    let out = Command::new(EXPORT_BIN)
        .args([
            "--out-dir", out_dir.to_str().unwrap(),
            "--t3-db", db.to_str().unwrap(),
            "--claude-dir", claude_dir.to_str().unwrap(),
            "--cowork-dir", root.join("no-cowork").to_str().unwrap(),
            "--codex-dir", root.join("no-codex").to_str().unwrap(),
            "--antigravity-dir", root.join("no-ag").to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(out.status.success(), "stderr: {}", String::from_utf8_lossy(&out.stderr));
    let manifest: Value = serde_json::from_str(&fs::read_to_string(out_dir.join("manifest.json")).unwrap()).unwrap();
    assert_eq!(manifest["total_sessions"], 2);
    let keys: HashSet<String> = manifest["entities"].as_object().unwrap().keys().cloned().collect();
    assert_eq!(
        keys,
        HashSet::from([format!("{tid}::claude:claude-run-1"), format!("{tid}::claude:claude-run-2")])
    );
    let batch_txt = fs::read_to_string(manifest["batches"][0]["inputFile"].as_str().unwrap()).unwrap();
    assert!(batch_txt.contains(&format!("t3_thread_id: {tid}")));
    assert!(batch_txt.contains("First scheduled run"));
    assert!(batch_txt.contains("Second scheduled run"));
}

#[test]
fn test__export_batches__scheduled_only_and_thread_ids_file__should_filter_cleanly() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    let db = root.join("t3/userdata/statev2.sqlite");
    let conn = create_t3_db(&db, "env-test-1");
    conn.execute_batch(
        "CREATE TABLE scheduled_tasks (task_id TEXT, thread_id TEXT, last_run_at TEXT);
         INSERT INTO scheduled_tasks VALUES ('st-1', 'bound-sched-1', '2026-12-09T09:00:00Z');",
    ).unwrap();
    for (tid, title, nid) in [
        ("bound-sched-1", "Bound Job", "sess-bound"),
        ("thread:project:p1:fresh-1", "Fresh Job", "sess-fresh"),
        ("user-thread-99", "Regular Chat", "sess-user"),
    ] {
        conn.execute(
            "INSERT INTO orchestration_v2_projection_threads VALUES (?1, 'p1', ?2, 'claudeAgent', '2026-12-09T10:00:00Z', NULL, ?3)",
            (tid, title, json!({"modelSelection": {"model": "claude-haiku-5-5"}}).to_string()),
        ).unwrap();
        conn.execute(
            "INSERT INTO orchestration_v2_projection_provider_threads VALUES (?1, ?2, 'claudeAgent', ?3)",
            (format!("pt-{nid}"), tid, json!({"nativeThreadRef": {"nativeId": nid}}).to_string()),
        ).unwrap();
    }
    drop(conn);

    let claude_dir = root.join("claude");
    for (nid, body) in [("sess-bound", "Bound body"), ("sess-fresh", "Fresh body"), ("sess-user", "User body")] {
        write_jsonl(
            &claude_dir.join(format!("-tmp-p1/{nid}.jsonl")),
            &[
                json!({"type": "user", "timestamp": "2026-12-09T10:00:01Z", "cwd": "/tmp/p1", "message": {"content": body}}),
                json!({"type": "assistant", "timestamp": "2026-12-09T10:00:05Z", "message": {"model": "claude-haiku-5-5", "content": [{"type": "text", "text": "ok"}]}}),
            ],
        );
    }
    write_jsonl(
        &claude_dir.join("-tmp-p1/sess-fresh/subagents/agent-sub1.jsonl"),
        &[
            json!({"type": "user", "timestamp": "2026-12-09T10:00:02Z", "cwd": "/tmp/p1", "message": {"content": "Subagent work"}}),
            json!({"type": "assistant", "timestamp": "2026-12-09T10:00:03Z", "message": {"model": "claude-haiku-5-5", "content": [{"type": "text", "text": "sub ok"}]}}),
        ],
    );

    // 1) --scheduled-only --no-subagents
    let out_sched = root.join("out-sched");
    let p1 = Command::new(EXPORT_BIN)
        .args([
            "--out-dir", out_sched.to_str().unwrap(),
            "--scheduled-only", "--no-subagents", "--since", "2026-12-01",
            "--t3-db", db.to_str().unwrap(),
            "--claude-dir", claude_dir.to_str().unwrap(),
            "--cowork-dir", root.join("no-cowork").to_str().unwrap(),
            "--codex-dir", root.join("no-codex").to_str().unwrap(),
            "--antigravity-dir", root.join("no-ag").to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(p1.status.success(), "stderr: {}", String::from_utf8_lossy(&p1.stderr));
    let m_sched: Value = serde_json::from_str(&fs::read_to_string(out_sched.join("manifest.json")).unwrap()).unwrap();
    let k1: HashSet<String> = m_sched["entities"].as_object().unwrap().keys().cloned().collect();
    assert_eq!(k1, HashSet::from(["bound-sched-1".into(), "thread:project:p1:fresh-1".into()]));

    // 2) --thread-ids-file (newline-separated with comments)
    let ids_txt = root.join("ids.txt");
    fs::write(&ids_txt, "# comment\nuser-thread-99\n\n").unwrap();
    let out_ids = root.join("out-ids");
    let p2 = Command::new(EXPORT_BIN)
        .args([
            "--out-dir", out_ids.to_str().unwrap(),
            "--thread-ids-file", ids_txt.to_str().unwrap(),
            "--t3-db", db.to_str().unwrap(),
            "--claude-dir", claude_dir.to_str().unwrap(),
            "--cowork-dir", root.join("no-cowork").to_str().unwrap(),
            "--codex-dir", root.join("no-codex").to_str().unwrap(),
            "--antigravity-dir", root.join("no-ag").to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(p2.status.success(), "stderr: {}", String::from_utf8_lossy(&p2.stderr));
    let m_ids: Value = serde_json::from_str(&fs::read_to_string(out_ids.join("manifest.json")).unwrap()).unwrap();
    let k2: HashSet<String> = m_ids["entities"].as_object().unwrap().keys().cloned().collect();
    assert_eq!(k2, HashSet::from(["user-thread-99".into()]));

    // 3) --thread-ids-file (JSON array)
    let ids_json = root.join("ids.json");
    fs::write(&ids_json, json!(["bound-sched-1"]).to_string()).unwrap();
    let out_json = root.join("out-json");
    let p3 = Command::new(EXPORT_BIN)
        .args([
            "--out-dir", out_json.to_str().unwrap(),
            "--thread-ids-file", ids_json.to_str().unwrap(),
            "--t3-db", db.to_str().unwrap(),
            "--claude-dir", claude_dir.to_str().unwrap(),
            "--cowork-dir", root.join("no-cowork").to_str().unwrap(),
            "--codex-dir", root.join("no-codex").to_str().unwrap(),
            "--antigravity-dir", root.join("no-ag").to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(p3.status.success(), "stderr: {}", String::from_utf8_lossy(&p3.stderr));
    let m_json: Value = serde_json::from_str(&fs::read_to_string(out_json.join("manifest.json")).unwrap()).unwrap();
    let k3: HashSet<String> = m_json["entities"].as_object().unwrap().keys().cloned().collect();
    assert_eq!(k3, HashSet::from(["bound-sched-1".into()]));
}

#[test]
fn test__merge_results__multi_chunk_overlap_and_needs_context__should_stitch_dedupe_and_separate() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    let manifest = json!({
        "version": 1,
        "total_sessions": 2,
        "total_batches": 2,
        "batches": [
            {"id": "batch_001", "chunk_count": 1, "chunks": [{"entity_id": "sess-A", "chunk": 1, "total_chunks": 2}]},
            {"id": "batch_002", "chunk_count": 2, "chunks": [{"entity_id": "sess-A", "chunk": 2, "total_chunks": 2}, {"entity_id": "sess-B", "chunk": 1, "total_chunks": 1}]}
        ],
        "entities": {
            "sess-A": {"title": "Session A", "t3_link": "t3-thread://v2/e/sess-A"},
            "sess-B": {"title": "Session B", "t3_link": "t3-thread://v2/e/sess-B"}
        }
    });
    let mpath = root.join("manifest.json");
    fs::write(&mpath, manifest.to_string()).unwrap();
    let rdir = root.join("results");
    fs::create_dir_all(&rdir).unwrap();
    fs::write(
        rdir.join("batch_001.json"),
        json!({
            "batch_id": "batch_001",
            "sessions_reviewed": 1,
            "candidates": [
                {"entity_id": "sess-A", "query": "Acme $250", "confidence": "clear"}
            ]
        })
        .to_string(),
    ).unwrap();
    fs::write(
        rdir.join("batch_002.json"),
        json!({
            "batch_id": "batch_002",
            "sessions_reviewed": 2,
            "candidates": [
                {"thread_id": "sess-A", "query": "Acme $250", "confidence": "clear"},
                {"entity_id": "sess-A", "query": "Acme $250", "confidence": "clear"},
                {"entity_id": "sess-A", "query": "Beta $300", "confidence": "possible"},
                {"session_id": "sess-B", "query": "limit 100", "needs_context": true}
            ]
        })
        .to_string(),
    ).unwrap();

    let out = root.join("merged.json");
    let proc = Command::new(MERGE_BIN)
        .args([
            "--manifest", mpath.to_str().unwrap(),
            "--results-dir", rdir.to_str().unwrap(),
            "--out", out.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert_eq!(proc.status.code(), Some(0), "stderr: {}", String::from_utf8_lossy(&proc.stderr));
    let merged: Value = serde_json::from_str(&fs::read_to_string(&out).unwrap()).unwrap();
    assert_eq!(merged["coverage"]["complete"], true);
    assert_eq!(merged["coverage"]["duplicate_reports_dropped"], 2);
    assert_eq!(merged["coverage"]["reported_sessions_reviewed"], 3);
    assert_eq!(merged["summary"]["unique_entities_flagged"], 2);
    assert_eq!(merged["summary"]["needs_context_entities"], 1);
    assert_eq!(merged["needs_context"][0]["entity_id"], "sess-B");
    let sess_a = merged["entities"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["entity_id"] == "sess-A")
        .unwrap();
    assert_eq!(sess_a["batches"], json!(["batch_001", "batch_002"]));
    assert_eq!(sess_a["metadata"]["title"], "Session A");
}

#[test]
fn test__merge_results__missing_and_malformed_batches__should_exit_2_and_report_gaps() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    let manifest = json!({
        "version": 1,
        "total_sessions": 3,
        "total_batches": 3,
        "batches": [
            {"id": "batch_001", "chunk_count": 1, "chunks": []},
            {"id": "batch_002", "chunk_count": 1, "chunks": []},
            {"id": "batch_003", "chunk_count": 1, "chunks": []}
        ],
        "entities": {}
    });
    let mpath = root.join("manifest.json");
    fs::write(&mpath, manifest.to_string()).unwrap();
    let rdir = root.join("results");
    fs::create_dir_all(&rdir).unwrap();
    fs::write(rdir.join("batch_001.json"), r#"[{"entity_id": "e1", "confidence": "uncertain"}]"#).unwrap();
    fs::write(rdir.join("batch_002.json"), "{broken json").unwrap();

    let out = root.join("merged.json");
    let proc = Command::new(MERGE_BIN)
        .args([
            "--manifest", mpath.to_str().unwrap(),
            "--results-dir", rdir.to_str().unwrap(),
            "--out", out.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert_eq!(proc.status.code(), Some(2));
    let merged: Value = serde_json::from_str(&fs::read_to_string(&out).unwrap()).unwrap();
    assert_eq!(merged["coverage"]["complete"], false);
    assert_eq!(merged["coverage"]["missing_batches"], json!(["batch_003"]));
    assert_eq!(merged["coverage"]["malformed_batches"].as_array().unwrap().len(), 1);
    assert_eq!(merged["coverage"]["malformed_batches"][0]["batch_id"], "batch_002");
    assert_eq!(merged["summary"]["needs_context_entities"], 1);
}
