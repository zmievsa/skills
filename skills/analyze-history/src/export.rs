use clap::Parser;
use jiff::Timestamp;
use rayon::prelude::*;
use regex::Regex;
use rusqlite::{Connection, OpenFlags};
use serde_json::{Map, Value, json};
use std::collections::{HashMap, HashSet};
use std::env;
use std::fs::{self, File};
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::LazyLock;
use walkdir::WalkDir;

pub const DEFAULT_TARGET_BYTES: usize = 55_000;
pub const DEFAULT_MAX_BYTES: usize = 77_000;
pub const DEFAULT_MAX_SESSIONS_PER_BATCH: usize = 10;
pub const DEFAULT_OVERLAP_TURNS: usize = 1;
pub const DEFAULT_MAX_TOOL_CHARS: usize = 4_000;
const MAX_PROVENANCE_BYTES: usize = 6_000;

static BASE64_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(data:image/[a-zA-Z0-9.+-]+;base64,)[A-Za-z0-9+/=]{200,}").unwrap()
});
static UUID_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}").unwrap()
});
static UUID_FULL_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$").unwrap()
});
static USER_REQ_TAG_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?s)<user_request>\s*(.*?)\s*</user_request>").unwrap());

#[derive(Parser, Debug)]
#[command(about = "Export deduplicated agent history into UTF-8 byte-bounded swarm batches.")]
pub struct ExportArgs {
    /// Output directory (writes batches/, manifest.json, batches.json).
    #[arg(long = "out-dir")]
    pub out_dir: PathBuf,

    /// Only include sessions updated on or after YYYY-MM-DD.
    #[arg(long)]
    pub since: Option<String>,

    /// Only include sessions whose rendered content matches this regex.
    #[arg(long = "filter-regex")]
    pub filter_regex: Option<String>,

    /// Path to JSON array or newline-separated list of T3 thread_ids to include.
    #[arg(long = "thread-ids-file")]
    pub thread_ids_file: Option<PathBuf>,

    /// Only export T3 scheduled-task threads (scheduled_tasks + thread:project:*), grouped by job title.
    #[arg(long = "scheduled-only")]
    pub scheduled_only: bool,

    /// Skip Claude subagents/*.jsonl files.
    #[arg(long = "no-subagents")]
    pub no_subagents: bool,

    /// Comma-separated sources: t3,claude,codex,antigravity.
    #[arg(long, default_value = "t3,claude,codex,antigravity")]
    pub sources: String,

    /// Override path to statev2.sqlite.
    #[arg(long = "t3-db")]
    pub t3_db: Option<PathBuf>,

    /// Override path to ~/.claude/projects.
    #[arg(long = "claude-dir")]
    pub claude_dir: Option<PathBuf>,

    /// Override path to Claude Cowork local-agent-mode-sessions.
    #[arg(long = "cowork-dir")]
    pub cowork_dir: Option<PathBuf>,

    /// Override path to ~/.codex.
    #[arg(long = "codex-dir")]
    pub codex_dir: Option<PathBuf>,

    /// Override Antigravity root dir (repeatable).
    #[arg(long = "antigravity-dir")]
    pub antigravity_dir: Vec<PathBuf>,

    /// Expected worker JSON output directory (default: <out-dir>/results).
    #[arg(long = "results-dir")]
    pub results_dir: Option<PathBuf>,

    #[arg(long = "target-bytes", default_value_t = DEFAULT_TARGET_BYTES)]
    pub target_bytes: usize,

    #[arg(long = "max-bytes", default_value_t = DEFAULT_MAX_BYTES)]
    pub max_bytes: usize,

    #[arg(long = "max-sessions-per-batch", default_value_t = DEFAULT_MAX_SESSIONS_PER_BATCH)]
    pub max_sessions_per_batch: usize,

    #[arg(long = "overlap-turns", default_value_t = DEFAULT_OVERLAP_TURNS)]
    pub overlap_turns: usize,

    #[arg(long = "max-tool-chars", default_value_t = DEFAULT_MAX_TOOL_CHARS)]
    pub max_tool_chars: usize,
}

#[derive(Clone, Debug)]
struct Turn {
    index: usize,
    user_text: String,
    rendered: String,
}

#[derive(Clone, Debug)]
struct Session {
    entity_id: String,
    source: String,
    title: String,
    model: String,
    updated_at: String,
    group_key: String,
    t3_thread_id: Option<String>,
    t3_link: Option<String>,
    raw_path: Option<String>,
    parent_entity_id: Option<String>,
    turns: Vec<Turn>,
}

#[derive(Clone, Debug)]
struct ThreadMeta {
    thread_id: String,
    project_title: String,
    project_root: String,
    title: String,
    provider: String,
    model: String,
    updated_at: String,
    link: String,
    multi_native: bool,
}

enum CompiledMatcher {
    Fast(Regex),
    Fancy(fancy_regex::Regex),
}

struct CompiledFilter {
    matcher: CompiledMatcher,
    raw_prefilter: Option<regex::bytes::Regex>,
}

impl CompiledFilter {
    fn compile(pattern: &str) -> Result<Self, String> {
        let matcher = match Regex::new(pattern) {
            Ok(re) => CompiledMatcher::Fast(re),
            Err(_) => {
                let re = fancy_regex::Regex::new(pattern)
                    .map_err(|e| format!("Invalid --filter-regex '{pattern}': {e}"))?;
                CompiledMatcher::Fancy(re)
            }
        };
        let raw_prefilter = if is_safe_raw_prefilter(pattern) {
            regex::bytes::Regex::new(pattern).ok()
        } else {
            None
        };
        Ok(Self {
            matcher,
            raw_prefilter,
        })
    }

    fn is_match_str(&self, s: &str) -> bool {
        match &self.matcher {
            CompiledMatcher::Fast(re) => re.is_match(s),
            CompiledMatcher::Fancy(re) => re.is_match(s).unwrap_or(false),
        }
    }

    fn matches_raw_bytes(&self, bytes: &[u8]) -> bool {
        match &self.raw_prefilter {
            Some(re) => re.is_match(bytes),
            None => true,
        }
    }

    fn has_raw_prefilter(&self) -> bool {
        self.raw_prefilter.is_some()
    }
}

/// Returns true only when matching raw JSONL bytes cannot produce false negatives
/// relative to matching rendered turns (ASCII-only, no synthesized labels, no
/// multiline/quote/escape-sensitive constructs).
fn is_safe_raw_prefilter(pattern: &str) -> bool {
    if !pattern.is_ascii() {
        return false;
    }
    let lower = pattern.to_ascii_lowercase();
    for forbidden in [
        "user:",
        "assistant:",
        "tool_call",
        "tool_result",
        "item[",
        "base64-omitted",
        "long-blob-omitted",
        "truncated",
        "no result recorded",
        "\\n",
        "\\r",
        "\\t",
        "\\\\",
        "\\\"",
        "\"",
        "^",
        "$",
        "\n",
        "\r",
    ] {
        if lower.contains(forbidden) {
            return false;
        }
    }
    true
}

fn is_b64_char(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'+' || b == b'/'
}

/// Replace runs matching `[A-Za-z0-9+/]{500,}={0,2}` with `<long-blob-omitted>`
/// in a single linear pass with zero allocations when no match exists.
fn replace_long_b64(text: &str) -> std::borrow::Cow<'_, str> {
    let bytes = text.as_bytes();
    if bytes.len() < 500 {
        return std::borrow::Cow::Borrowed(text);
    }
    let mut out: Option<String> = None;
    let mut last_copied = 0usize;
    let mut i = 0usize;
    while i < bytes.len() {
        if is_b64_char(bytes[i]) {
            let start = i;
            while i < bytes.len() && is_b64_char(bytes[i]) {
                i += 1;
            }
            if i - start >= 500 {
                let mut eqs = 0usize;
                while i < bytes.len() && bytes[i] == b'=' && eqs < 2 {
                    i += 1;
                    eqs += 1;
                }
                let buf = out.get_or_insert_with(|| String::with_capacity(text.len().min(8192)));
                buf.push_str(&text[last_copied..start]);
                buf.push_str("<long-blob-omitted>");
                last_copied = i;
            }
        } else {
            i += 1;
        }
    }
    match out {
        Some(mut buf) => {
            buf.push_str(&text[last_copied..]);
            std::borrow::Cow::Owned(buf)
        }
        None => std::borrow::Cow::Borrowed(text),
    }
}

pub fn scrub_text(text: &str, limit: usize) -> String {
    if text.len() < 200 && text.len() <= limit {
        return text.to_string();
    }
    let step1: std::borrow::Cow<'_, str> = if text.len() >= 210 && text.contains("data:image/") {
        BASE64_RE.replace_all(text, "${1}<base64-omitted>")
    } else {
        std::borrow::Cow::Borrowed(text)
    };
    let step2 = replace_long_b64(&step1);
    if step2.len() <= limit {
        return step2.into_owned();
    }
    let mut char_count = 0usize;
    let mut cut_byte = None;
    for (byte_idx, _) in step2.char_indices() {
        if char_count == limit {
            cut_byte = Some(byte_idx);
        }
        char_count += 1;
    }
    if let Some(byte_idx) = cut_byte {
        if char_count > limit {
            return format!(
                "{}\n...[truncated {} chars]",
                &step2[..byte_idx],
                char_count - limit
            );
        }
    }
    step2.into_owned()
}

pub fn truncate_utf8(s: &str, max_bytes: usize) -> String {
    if s.len() <= max_bytes {
        return s.to_string();
    }
    let cut = max_bytes.saturating_sub(24);
    let end = s.floor_char_boundary(cut);
    format!("{}\n...[truncated]", &s[..end])
}

fn iso_date_from_mtime(path: &Path) -> String {
    let Ok(meta) = fs::metadata(path) else {
        return String::new();
    };
    let Ok(mtime) = meta.modified() else {
        return String::new();
    };
    match Timestamp::try_from(mtime) {
        Ok(ts) => ts.strftime("%Y-%m-%dT%H:%M:%SZ").to_string(),
        Err(_) => String::new(),
    }
}

fn now_utc_iso() -> String {
    Timestamp::now().strftime("%Y-%m-%dT%H:%M:%SZ").to_string()
}

fn home_dir() -> PathBuf {
    env::var_os("HOME")
        .or_else(|| env::var_os("USERPROFILE"))
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."))
}

fn open_ro_sqlite(db_path: &Path) -> Result<Connection, String> {
    let conn = Connection::open_with_flags(
        db_path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(|e| format!("Failed to open sqlite {}: {e}", db_path.display()))?;
    let _ = conn.busy_timeout(std::time::Duration::from_millis(5000));
    Ok(conn)
}

fn load_t3_metadata(
    db_path: &Path,
) -> (
    Option<String>,
    HashMap<String, ThreadMeta>,
    HashMap<String, ThreadMeta>,
) {
    if !db_path.is_file() {
        return (None, HashMap::new(), HashMap::new());
    }
    let env_id = db_path
        .parent()
        .map(|p| p.join("environment-id"))
        .and_then(|f| fs::read_to_string(f).ok())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());

    let Ok(conn) = open_ro_sqlite(db_path) else {
        return (env_id, HashMap::new(), HashMap::new());
    };

    let mut projects: HashMap<String, (String, String)> = HashMap::new();
    if let Ok(mut stmt) = conn.prepare(
        "SELECT project_id, title, workspace_root FROM projection_projects",
    ) {
        if let Ok(rows) = stmt.query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, Option<String>>(1)?.unwrap_or_default(),
                row.get::<_, Option<String>>(2)?.unwrap_or_default(),
            ))
        }) {
            for r in rows.flatten() {
                projects.insert(r.0, (r.1, r.2));
            }
        }
    }

    let mut threads: HashMap<String, ThreadMeta> = HashMap::new();
    if let Ok(mut stmt) = conn.prepare(
        "SELECT thread_id, project_id, title, default_provider, updated_at, payload_json \
         FROM orchestration_v2_projection_threads WHERE deleted_at IS NULL",
    ) {
        if let Ok(rows) = stmt.query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, Option<String>>(1)?.unwrap_or_default(),
                row.get::<_, Option<String>>(2)?.unwrap_or_default(),
                row.get::<_, Option<String>>(3)?.unwrap_or_default(),
                row.get::<_, Option<String>>(4)?.unwrap_or_default(),
                row.get::<_, Option<String>>(5)?,
            ))
        }) {
            for (tid, pid, title, provider, updated_at, pjson) in rows.flatten() {
                let (proj_title, proj_root) = projects
                    .get(&pid)
                    .cloned()
                    .unwrap_or_else(|| (String::new(), String::new()));
                let mut model = String::new();
                if let Some(pj_str) = pjson {
                    if let Ok(pj) = serde_json::from_str::<Value>(&pj_str) {
                        if let Some(m) = pj
                            .get("modelSelection")
                            .and_then(|v| v.get("model"))
                            .and_then(Value::as_str)
                        {
                            model = m.to_string();
                        }
                    }
                }
                let link = match &env_id {
                    Some(eid) => format!("t3-thread://v2/{eid}/{tid}"),
                    None => tid.clone(),
                };
                threads.insert(
                    tid.clone(),
                    ThreadMeta {
                        thread_id: tid,
                        project_title: proj_title,
                        project_root: proj_root,
                        title,
                        provider,
                        model,
                        updated_at,
                        link,
                        multi_native: false,
                    },
                );
            }
        }
    }

    let mut native_pairs: Vec<(String, String)> = Vec::new();
    let mut native_by_thread: HashMap<String, HashSet<String>> = HashMap::new();
    if let Ok(mut stmt) = conn.prepare(
        "SELECT thread_id, payload_json FROM orchestration_v2_projection_provider_threads",
    ) {
        if let Ok(rows) = stmt.query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, Option<String>>(1)?))
        }) {
            for (tid, pjson) in rows.flatten() {
                if !threads.contains_key(&tid) {
                    continue;
                }
                let Some(pj_str) = pjson else { continue };
                let Ok(pj) = serde_json::from_str::<Value>(&pj_str) else {
                    continue;
                };
                if let Some(nid) = pj
                    .get("nativeThreadRef")
                    .and_then(|v| v.get("nativeId"))
                    .and_then(Value::as_str)
                {
                    if !nid.is_empty() {
                        native_pairs.push((tid.clone(), nid.to_string()));
                        native_by_thread
                            .entry(tid)
                            .or_default()
                            .insert(nid.to_string());
                    }
                }
            }
        }
    }

    let mut by_native: HashMap<String, ThreadMeta> = HashMap::new();
    for (tid, nid) in native_pairs {
        if let Some(base) = threads.get(&tid) {
            let mut m = base.clone();
            m.multi_native = native_by_thread.get(&tid).map(HashSet::len).unwrap_or(0) > 1;
            by_native.insert(nid, m);
        }
    }
    (env_id, by_native, threads)
}

fn load_scheduled_thread_ids(db_path: &Path, since: Option<&str>) -> HashSet<String> {
    let mut tids = HashSet::new();
    if !db_path.is_file() {
        return tids;
    }
    let Ok(conn) = open_ro_sqlite(db_path) else {
        return tids;
    };

    if let Some(s) = since {
        if let Ok(mut stmt) = conn.prepare(
            "SELECT thread_id FROM scheduled_tasks WHERE thread_id IS NOT NULL \
             AND (last_run_at IS NULL OR last_run_at >= ?)",
        ) {
            if let Ok(rows) = stmt.query_map([s], |r| r.get::<_, Option<String>>(0)) {
                for tid in rows.flatten().flatten() {
                    if !tid.is_empty() {
                        tids.insert(tid);
                    }
                }
            }
        }
        if let Ok(mut stmt) = conn.prepare(
            "SELECT thread_id FROM orchestration_v2_projection_threads \
             WHERE thread_id LIKE 'thread:project:%' AND updated_at >= ?",
        ) {
            if let Ok(rows) = stmt.query_map([s], |r| r.get::<_, Option<String>>(0)) {
                for tid in rows.flatten().flatten() {
                    if !tid.is_empty() {
                        tids.insert(tid);
                    }
                }
            }
        }
    } else {
        if let Ok(mut stmt) =
            conn.prepare("SELECT thread_id FROM scheduled_tasks WHERE thread_id IS NOT NULL")
        {
            if let Ok(rows) = stmt.query_map([], |r| r.get::<_, Option<String>>(0)) {
                for tid in rows.flatten().flatten() {
                    if !tid.is_empty() {
                        tids.insert(tid);
                    }
                }
            }
        }
        if let Ok(mut stmt) = conn.prepare(
            "SELECT thread_id FROM orchestration_v2_projection_threads \
             WHERE thread_id LIKE 'thread:project:%'",
        ) {
            if let Ok(rows) = stmt.query_map([], |r| r.get::<_, Option<String>>(0)) {
                for tid in rows.flatten().flatten() {
                    if !tid.is_empty() {
                        tids.insert(tid);
                    }
                }
            }
        }
    }
    tids
}

fn load_thread_ids_file(path: &Path) -> Result<HashSet<String>, String> {
    let text = fs::read_to_string(path)
        .map_err(|e| format!("Failed to read --thread-ids-file {}: {e}", path.display()))?;
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Ok(HashSet::new());
    }
    if trimmed.starts_with('[') {
        let val: Value = serde_json::from_str(trimmed)
            .map_err(|e| format!("Invalid JSON in --thread-ids-file {}: {e}", path.display()))?;
        let arr = val
            .as_array()
            .ok_or_else(|| format!("--thread-ids-file JSON must be an array: {}", path.display()))?;
        let mut out = HashSet::new();
        for x in arr {
            let s = match x {
                Value::String(v) => v.trim().to_string(),
                other => other.to_string().trim().to_string(),
            };
            if !s.is_empty() {
                out.insert(s);
            }
        }
        return Ok(out);
    }
    let mut out = HashSet::new();
    for line in text.lines() {
        let l = line.trim();
        if !l.is_empty() && !l.starts_with('#') {
            out.insert(l.to_string());
        }
    }
    Ok(out)
}

fn reader_matches_prefilter<R: std::io::Read>(mut reader: R, filter: &CompiledFilter) -> bool {
    const CHUNK: usize = 256 * 1024;
    const OVERLAP: usize = 4 * 1024;
    let mut buf = vec![0u8; CHUNK + OVERLAP];
    let mut carry = 0usize;
    loop {
        match reader.read(&mut buf[carry..]) {
            Ok(0) => return false,
            Ok(n) => {
                let valid = carry + n;
                if filter.matches_raw_bytes(&buf[..valid]) {
                    return true;
                }
                let keep = valid.min(OVERLAP);
                buf.copy_within(valid - keep..valid, 0);
                carry = keep;
            }
            Err(_) => return false,
        }
    }
}

fn file_matches_prefilter(path: &Path, filter: &CompiledFilter) -> bool {
    if !filter.has_raw_prefilter() {
        return true;
    }
    let Ok(file) = File::open(path) else {
        return false;
    };
    let is_zst = path.extension().and_then(|s| s.to_str()) == Some("zst");
    if is_zst {
        let Ok(dec) = zstd::stream::Decoder::new(file) else {
            return false;
        };
        reader_matches_prefilter(dec, filter)
    } else {
        reader_matches_prefilter(file, filter)
    }
}

fn val_to_text(v: &Value) -> String {
    match v {
        Value::Null => String::new(),
        Value::String(s) => s.clone(),
        other => serde_json::to_string(other).unwrap_or_default(),
    }
}

fn non_empty_str<'a>(v: Option<&'a Value>) -> Option<&'a str> {
    v.and_then(Value::as_str).filter(|s| !s.is_empty())
}

fn first_str<'a>(obj: &'a Map<String, Value>, keys: &[&str]) -> String {
    for k in keys {
        if let Some(v) = obj.get(*k) {
            match v {
                Value::Null => continue,
                Value::String(s) if s.is_empty() => continue,
                Value::String(s) => return s.clone(),
                other => {
                    let s = other.to_string();
                    if !s.is_empty() {
                        return s;
                    }
                }
            }
        }
    }
    String::new()
}

fn stream_jsonl_objects(path: &Path, skip_codex_token_count: bool) -> Option<Vec<Map<String, Value>>> {
    let file = File::open(path).ok()?;
    let is_zst = path.extension().and_then(|s| s.to_str()) == Some("zst");
    let mut records = Vec::new();
    let mut handle_reader = |mut reader: Box<dyn BufRead>| {
        let mut buf = Vec::with_capacity(8192);
        loop {
            buf.clear();
            match reader.read_until(b'\n', &mut buf) {
                Ok(0) => break,
                Ok(_) => {
                    let line = String::from_utf8_lossy(&buf);
                    let trimmed = line.trim();
                    if trimmed.is_empty() {
                        continue;
                    }
                    if skip_codex_token_count
                        && trimmed.contains("\"token_count\"")
                        && !trimmed.to_ascii_lowercase().contains("\"web")
                    {
                        continue;
                    }
                    if let Ok(Value::Object(map)) = serde_json::from_str::<Value>(trimmed) {
                        records.push(map);
                    }
                }
                Err(_) => break,
            }
        }
    };
    if is_zst {
        let dec = zstd::stream::Decoder::new(file).ok()?;
        handle_reader(Box::new(BufReader::with_capacity(64 * 1024, dec)));
    } else {
        handle_reader(Box::new(BufReader::with_capacity(64 * 1024, file)));
    }
    Some(records)
}

fn flush_turn(turns: &mut Vec<Turn>, cur_user: &mut String, cur_parts: &mut Vec<String>) {
    if cur_user.is_empty() && cur_parts.is_empty() {
        return;
    }
    let rendered = cur_parts.join("\n").trim().to_string();
    let idx = turns.len() + 1;
    turns.push(Turn {
        index: idx,
        user_text: std::mem::take(cur_user),
        rendered,
    });
    cur_parts.clear();
}

fn extract_claude_session(
    path: &Path,
    by_native: &HashMap<String, ThreadMeta>,
    max_tool_chars: usize,
    is_cowork: bool,
) -> Option<Session> {
    let parent_name = path.parent().and_then(|p| p.file_name()).and_then(|s| s.to_str());
    let is_subagent = parent_name == Some("subagents");
    let mut session_id = if is_cowork {
        parent_name.unwrap_or_default().to_string()
    } else {
        path.file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or_default()
            .to_string()
    };
    let parent_sid = if is_subagent {
        path.parent()
            .and_then(|p| p.parent())
            .and_then(|p| p.file_name())
            .and_then(|s| s.to_str())
            .map(String::from)
    } else {
        None
    };

    let records = stream_jsonl_objects(path, false)?;
    if records.is_empty() {
        return None;
    }

    let mut tool_results: HashMap<String, String> = HashMap::new();
    let mut model = String::new();
    let mut title = String::new();
    let mut updated_at = iso_date_from_mtime(path);
    let mut cwd = String::new();

    for r in &records {
        if is_cowork {
            if let Some(sid) = non_empty_str(r.get("session_id")) {
                session_id = sid.to_string();
            }
        }
        if let Some(ts) = non_empty_str(r.get("timestamp")) {
            updated_at = ts.to_string();
        }
        if cwd.is_empty() {
            if let Some(c) = r.get("cwd").and_then(Value::as_str) {
                cwd = c.to_string();
            }
        }
        let rtype = r.get("type").and_then(Value::as_str).unwrap_or("");
        if rtype == "custom-title" {
            if let Some(ct) = r.get("customTitle") {
                if !ct.is_null() {
                    let s = val_to_text(ct);
                    if !s.is_empty() {
                        title = s;
                    }
                }
            }
        }
        let msg = r.get("message").and_then(Value::as_object);
        if rtype == "assistant" && model.is_empty() {
            if let Some(m) = msg.and_then(|m| m.get("model")).filter(|v| !v.is_null()) {
                let ms = val_to_text(m);
                if !ms.is_empty() {
                    model = ms;
                }
            }
        }
        if rtype == "user" {
            if let Some(Value::Array(blocks)) = msg.and_then(|m| m.get("content")) {
                for blk in blocks {
                    let Some(bobj) = blk.as_object() else { continue };
                    if bobj.get("type").and_then(Value::as_str) == Some("tool_result") {
                        let tid = bobj
                            .get("tool_use_id")
                            .map(val_to_text)
                            .unwrap_or_default();
                        if !tid.is_empty() {
                            let c = bobj.get("content").unwrap_or(&Value::Null);
                            let txt = match c {
                                Value::String(s) => s.clone(),
                                other => serde_json::to_string(other).unwrap_or_default(),
                            };
                            tool_results.insert(tid, scrub_text(&txt, max_tool_chars));
                        }
                    }
                }
            }
        }
    }

    let t3_info = by_native
        .get(&session_id)
        .or_else(|| parent_sid.as_ref().and_then(|ps| by_native.get(ps)));

    let mut turns: Vec<Turn> = Vec::new();
    let mut cur_user = String::new();
    let mut cur_parts: Vec<String> = Vec::new();
    let mut seen_tools: HashSet<String> = HashSet::new();

    for r in &records {
        let rtype = r.get("type").and_then(Value::as_str).unwrap_or("");
        let msg = r.get("message").and_then(Value::as_object);
        if rtype == "user" {
            let mut user_texts: Vec<String> = Vec::new();
            match msg.and_then(|m| m.get("content")) {
                Some(Value::String(s)) => user_texts.push(s.clone()),
                Some(Value::Array(blocks)) => {
                    for blk in blocks {
                        if let Some(bobj) = blk.as_object() {
                            if bobj.get("type").and_then(Value::as_str) == Some("text") {
                                if let Some(t) = bobj.get("text").filter(|v| !v.is_null()) {
                                    let ts = val_to_text(t);
                                    if !ts.is_empty() {
                                        user_texts.push(ts);
                                    }
                                }
                            }
                        }
                    }
                }
                _ => {}
            }
            let joined = user_texts.join("\n").trim().to_string();
            if !joined.is_empty() {
                flush_turn(&mut turns, &mut cur_user, &mut cur_parts);
                cur_user = scrub_text(&joined, 4000);
                cur_parts.push(format!("USER:\n{cur_user}"));
            }
        } else if rtype == "assistant" {
            match msg.and_then(|m| m.get("content")) {
                Some(Value::String(s)) => {
                    let trimmed = s.trim();
                    if !trimmed.is_empty() {
                        cur_parts.push(format!("ASSISTANT:\n{}", scrub_text(trimmed, 4000)));
                    }
                }
                Some(Value::Array(blocks)) => {
                    for blk in blocks {
                        let Some(bobj) = blk.as_object() else { continue };
                        match bobj.get("type").and_then(Value::as_str) {
                            Some("text") => {
                                if let Some(t) = bobj.get("text").filter(|v| !v.is_null()) {
                                    let ts = val_to_text(t);
                                    let trimmed = ts.trim();
                                    if !trimmed.is_empty() {
                                        cur_parts.push(format!(
                                            "ASSISTANT:\n{}",
                                            scrub_text(trimmed, 4000)
                                        ));
                                    }
                                }
                            }
                            Some("tool_use") => {
                                let tid = bobj.get("id").map(val_to_text).unwrap_or_default();
                                if !tid.is_empty() && !seen_tools.insert(tid.clone()) {
                                    continue;
                                }
                                let tname = bobj
                                    .get("name")
                                    .filter(|v| !v.is_null())
                                    .map(val_to_text)
                                    .filter(|s| !s.is_empty())
                                    .unwrap_or_else(|| "tool".to_string());
                                let empty_obj = json!({});
                                let inp_val = bobj.get("input").unwrap_or(&empty_obj);
                                let inp = scrub_text(
                                    &serde_json::to_string(inp_val).unwrap_or_default(),
                                    2000,
                                );
                                let res = tool_results
                                    .get(&tid)
                                    .map(String::as_str)
                                    .unwrap_or("<no result recorded>");
                                cur_parts.push(format!(
                                    "TOOL_CALL {tname}: {inp}\nTOOL_RESULT {tname}: {res}"
                                ));
                            }
                            _ => {}
                        }
                    }
                }
                _ => {}
            }
        }
    }
    flush_turn(&mut turns, &mut cur_user, &mut cur_parts);
    if turns.is_empty() {
        return None;
    }

    let entity_id = if is_subagent {
        if let Some(t3) = t3_info {
            format!("{}:{session_id}", t3.thread_id)
        } else {
            session_id.clone()
        }
    } else if let Some(t3) = t3_info {
        if t3.multi_native {
            format!("{}::claude:{session_id}", t3.thread_id)
        } else {
            t3.thread_id.clone()
        }
    } else {
        session_id.clone()
    };

    let final_title = if !title.is_empty() {
        title
    } else if let Some(t3) = t3_info {
        t3.title.clone()
    } else {
        session_id.clone()
    };
    let group_key = if let Some(t3) = t3_info {
        if !t3.project_title.is_empty() {
            t3.project_title.clone()
        } else {
            t3.project_root.clone()
        }
    } else if !cwd.is_empty() {
        cwd
    } else {
        parent_name.unwrap_or_default().to_string()
    };
    let source = if is_cowork {
        "claude-cowork"
    } else if is_subagent {
        "claude-subagent"
    } else {
        "claude"
    };
    let final_model = if !model.is_empty() {
        model
    } else {
        t3_info.map(|t| t.model.clone()).unwrap_or_default()
    };

    Some(Session {
        entity_id,
        source: source.to_string(),
        title: final_title,
        model: final_model,
        updated_at,
        group_key,
        t3_thread_id: t3_info.map(|t| t.thread_id.clone()),
        t3_link: t3_info.map(|t| t.link.clone()),
        raw_path: Some(path.to_string_lossy().into_owned()),
        parent_entity_id: if is_subagent {
            t3_info
                .map(|t| t.thread_id.clone())
                .or(parent_sid)
        } else {
            parent_sid
        },
        turns,
    })
}

fn antigravity_conv_id(path: &Path) -> String {
    let mut conv_id = String::new();
    for comp in path.components() {
        if let Some(s) = comp.as_os_str().to_str() {
            if UUID_FULL_RE.is_match(s) {
                conv_id = s.to_string();
            }
        }
    }
    if conv_id.is_empty() {
        path.parent()
            .and_then(|p| p.file_name())
            .and_then(|s| s.to_str())
            .unwrap_or_default()
            .to_string()
    } else {
        conv_id
    }
}

fn extract_antigravity_session(
    path: &Path,
    by_native: &HashMap<String, ThreadMeta>,
    max_tool_chars: usize,
) -> Option<Session> {
    let session_id = antigravity_conv_id(path);
    let records = stream_jsonl_objects(path, false)?;
    if records.is_empty() {
        return None;
    }

    let mut model = String::new();
    let mut updated_at = iso_date_from_mtime(path);
    let mut turns: Vec<Turn> = Vec::new();
    let mut cur_user = String::new();
    let mut cur_parts: Vec<String> = Vec::new();

    for r in &records {
        if let Some(ts) = non_empty_str(r.get("created_at")).or_else(|| non_empty_str(r.get("timestamp"))) {
            updated_at = ts.to_string();
        }
        if model.is_empty() {
            if let Some(m) = non_empty_str(r.get("model")) {
                model = m.to_string();
            }
        }
        let rtype = r.get("type").map(val_to_text).unwrap_or_default();
        let role = r.get("role").map(val_to_text).unwrap_or_default();
        let tool = first_str(r, &["tool", "tool_name", "name"]);

        if rtype == "USER_INPUT" || role == "user" {
            let raw_content = first_str(r, &["content", "text"]);
            let raw_trimmed = raw_content.trim();
            let user_txt = if let Some(caps) = USER_REQ_TAG_RE.captures(raw_trimmed) {
                caps.get(1).map(|m| m.as_str()).unwrap_or("").trim()
            } else {
                raw_trimmed
            };
            if !user_txt.is_empty() {
                flush_turn(&mut turns, &mut cur_user, &mut cur_parts);
                cur_user = scrub_text(user_txt, 4000);
                cur_parts.push(format!("USER:\n{cur_user}"));
            }
        } else if rtype == "PLANNER_RESPONSE" || role == "assistant" {
            let txt = first_str(r, &["content", "text"]);
            let trimmed = txt.trim();
            if !trimmed.is_empty() {
                cur_parts.push(format!("ASSISTANT:\n{}", scrub_text(trimmed, 4000)));
            }
            if let Some(Value::Array(tcs)) = r.get("tool_calls") {
                for tc in tcs {
                    let Some(tobj) = tc.as_object() else { continue };
                    let tn = tobj
                        .get("name")
                        .filter(|v| !v.is_null())
                        .map(val_to_text)
                        .filter(|s| !s.is_empty())
                        .unwrap_or_else(|| "tool".to_string());
                    let empty = json!({});
                    let args = tobj
                        .get("args")
                        .or_else(|| tobj.get("arguments"))
                        .unwrap_or(&empty);
                    cur_parts.push(format!(
                        "TOOL_CALL {tn}: {}",
                        scrub_text(&serde_json::to_string(args).unwrap_or_default(), 2000)
                    ));
                }
            }
        } else if rtype == "GENERIC" {
            let txt = first_str(r, &["content", "text"]);
            let trimmed = txt.trim();
            if !trimmed.is_empty() {
                cur_parts.push(format!("TOOL_RESULT: {}", scrub_text(trimmed, max_tool_chars)));
            }
        } else if !tool.is_empty() {
            let empty_obj = json!({});
            let empty_str = Value::String(String::new());
            let args = r.get("args").or_else(|| r.get("arguments")).unwrap_or(&empty_obj);
            let out = r.get("output").or_else(|| r.get("result")).unwrap_or(&empty_str);
            let args_s = match args {
                Value::String(s) => s.clone(),
                other => serde_json::to_string(other).unwrap_or_default(),
            };
            let out_s = match out {
                Value::String(s) => s.clone(),
                other => serde_json::to_string(other).unwrap_or_default(),
            };
            cur_parts.push(format!(
                "TOOL_CALL {tool}: {}\nTOOL_RESULT {tool}: {}",
                scrub_text(&args_s, 2000),
                scrub_text(&out_s, max_tool_chars)
            ));
        }
    }
    flush_turn(&mut turns, &mut cur_user, &mut cur_parts);
    if turns.is_empty() {
        return None;
    }

    let t3_info = by_native.get(&session_id);
    let ag_entity_id = match t3_info {
        Some(t3) if t3.multi_native => format!("{}::antigravity:{session_id}", t3.thread_id),
        Some(t3) => t3.thread_id.clone(),
        None => session_id.clone(),
    };
    let group_key = match t3_info {
        Some(t3) if !t3.project_title.is_empty() => t3.project_title.clone(),
        Some(t3) => t3.project_root.clone(),
        None => "antigravity".to_string(),
    };
    let final_model = if !model.is_empty() {
        model
    } else {
        t3_info.map(|t| t.model.clone()).unwrap_or_default()
    };

    Some(Session {
        entity_id: ag_entity_id,
        source: "antigravity".to_string(),
        title: t3_info.map(|t| t.title.clone()).unwrap_or(session_id),
        model: final_model,
        updated_at,
        group_key,
        t3_thread_id: t3_info.map(|t| t.thread_id.clone()),
        t3_link: t3_info.map(|t| t.link.clone()),
        raw_path: Some(path.to_string_lossy().into_owned()),
        parent_entity_id: None,
        turns,
    })
}

fn extract_codex_session(
    path: &Path,
    by_native: &HashMap<String, ThreadMeta>,
    max_tool_chars: usize,
) -> Option<Session> {
    let records = stream_jsonl_objects(path, true)?;
    if records.is_empty() {
        return None;
    }

    let fname = path.file_name().and_then(|s| s.to_str()).unwrap_or("");
    let mut session_id = UUID_RE
        .find(fname)
        .map(|m| m.as_str().to_string())
        .unwrap_or_else(|| {
            path.file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or_default()
                .to_string()
        });
    let mut cwd = String::new();
    let mut model = String::new();
    let mut updated_at = iso_date_from_mtime(path);
    let mut tool_outputs: HashMap<String, String> = HashMap::new();
    let mut has_response_messages = false;

    for r in &records {
        if let Some(ts) = non_empty_str(r.get("timestamp")) {
            updated_at = ts.to_string();
        }
        let rtype = r.get("type").and_then(Value::as_str).unwrap_or("");
        let Some(p) = r.get("payload").and_then(Value::as_object) else {
            continue;
        };
        if rtype == "session_meta" {
            if let Some(id) = p.get("id").filter(|v| !v.is_null()) {
                let s = val_to_text(id);
                if !s.is_empty() {
                    session_id = s;
                }
            }
            if let Some(c) = p.get("cwd").filter(|v| !v.is_null()) {
                let s = val_to_text(c);
                if !s.is_empty() {
                    cwd = s;
                }
            }
            if model.is_empty() {
                if let Some(m) = p.get("model").filter(|v| !v.is_null()) {
                    let s = val_to_text(m);
                    if !s.is_empty() {
                        model = s;
                    }
                }
            }
        } else if rtype == "turn_context"
            || p.get("type").and_then(Value::as_str) == Some("thread_settings_applied")
        {
            if let Some(m) = p.get("model").filter(|v| !v.is_null()) {
                let s = val_to_text(m);
                if !s.is_empty() {
                    model = s;
                }
            }
        } else if rtype == "response_item" {
            match p.get("type").and_then(Value::as_str) {
                Some("message") => has_response_messages = true,
                Some("function_call_output" | "custom_tool_call_output" | "mcp_tool_call_output") => {
                    let cid = p.get("call_id").map(val_to_text).unwrap_or_default();
                    if !cid.is_empty() {
                        let out = p.get("output").unwrap_or(&Value::Null);
                        let txt = match out {
                            Value::String(s) => s.clone(),
                            other => serde_json::to_string(other).unwrap_or_default(),
                        };
                        tool_outputs.insert(cid, scrub_text(&txt, max_tool_chars));
                    }
                }
                _ => {}
            }
        }
    }

    let mut turns: Vec<Turn> = Vec::new();
    let mut cur_user = String::new();
    let mut cur_parts: Vec<String> = Vec::new();

    for r in &records {
        let rtype = r.get("type").and_then(Value::as_str).unwrap_or("");
        let Some(p) = r.get("payload").and_then(Value::as_object) else {
            continue;
        };
        let ptype = p.get("type").and_then(Value::as_str).unwrap_or("");

        if rtype == "response_item" {
            if ptype == "message" {
                let role = p.get("role").and_then(Value::as_str).unwrap_or("");
                let joined = match p.get("content") {
                    Some(Value::String(s)) => s.trim().to_string(),
                    Some(Value::Array(arr)) => arr
                        .iter()
                        .filter_map(|b| b.as_object())
                        .filter_map(|b| b.get("text").filter(|v| !v.is_null()))
                        .map(val_to_text)
                        .filter(|s| !s.is_empty())
                        .collect::<Vec<_>>()
                        .join("\n")
                        .trim()
                        .to_string(),
                    _ => String::new(),
                };
                if joined.is_empty() {
                    continue;
                }
                if role == "user" {
                    flush_turn(&mut turns, &mut cur_user, &mut cur_parts);
                    cur_user = scrub_text(&joined, 4000);
                    cur_parts.push(format!("USER:\n{cur_user}"));
                } else if role == "assistant" {
                    cur_parts.push(format!("ASSISTANT:\n{}", scrub_text(&joined, 4000)));
                }
            } else if matches!(ptype, "function_call" | "custom_tool_call" | "mcp_tool_call") {
                let cid = p.get("call_id").map(val_to_text).unwrap_or_default();
                let name = first_str(p, &["name", "tool"]);
                let name = if name.is_empty() {
                    ptype.to_string()
                } else {
                    name
                };
                let empty_s = Value::String(String::new());
                let raw_args = p
                    .get("arguments")
                    .or_else(|| p.get("input"))
                    .unwrap_or(&empty_s);
                let args_txt = match raw_args {
                    Value::String(s) => s.clone(),
                    other => serde_json::to_string(other).unwrap_or_default(),
                };
                let res = tool_outputs
                    .get(&cid)
                    .map(String::as_str)
                    .unwrap_or("<no result recorded>");
                cur_parts.push(format!(
                    "TOOL_CALL {name}: {}\nTOOL_RESULT {name}: {res}",
                    scrub_text(&args_txt, 2000)
                ));
            } else if ptype == "web_search_call" {
                let action_val = p.get("action").cloned().unwrap_or_else(|| Value::Object(p.clone()));
                let action = scrub_text(&serde_json::to_string(&action_val).unwrap_or_default(), 1000);
                cur_parts.push(format!("TOOL_CALL web_search: {action}"));
            }
        } else if rtype == "event_msg" && ptype == "item_completed" {
            let Some(it) = p.get("item").and_then(Value::as_object) else {
                continue;
            };
            let itp = it.get("type").and_then(Value::as_str).unwrap_or("");
            if itp == "UserMessage" && !has_response_messages {
                let txt = first_str(it, &["content", "text"]);
                let trimmed = txt.trim();
                if !trimmed.is_empty() {
                    flush_turn(&mut turns, &mut cur_user, &mut cur_parts);
                    cur_user = scrub_text(trimmed, 4000);
                    cur_parts.push(format!("USER:\n{cur_user}"));
                }
            } else if itp == "AgentMessage" && !has_response_messages {
                let txt = first_str(it, &["content", "text"]);
                let trimmed = txt.trim();
                if !trimmed.is_empty() {
                    cur_parts.push(format!("ASSISTANT:\n{}", scrub_text(trimmed, 4000)));
                }
            } else if matches!(itp, "Extension" | "WebSearch") {
                let name = it
                    .get("name")
                    .filter(|v| !v.is_null())
                    .map(val_to_text)
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| itp.to_string());
                let dumped = serde_json::to_string(&Value::Object(it.clone())).unwrap_or_default();
                cur_parts.push(format!("TOOL_CALL {name}: {}", scrub_text(&dumped, 1500)));
            } else if itp == "McpToolCall" {
                let srv = it.get("server").map(val_to_text).unwrap_or_default();
                let tn = first_str(it, &["tool", "name"]);
                let tn = if tn.is_empty() { "mcp".to_string() } else { tn };
                let full_tn = if !srv.is_empty() {
                    format!("{srv}:{tn}")
                } else {
                    tn
                };
                let empty_obj = json!({});
                let empty_s = Value::String(String::new());
                let args_s = scrub_text(
                    &serde_json::to_string(it.get("arguments").unwrap_or(&empty_obj))
                        .unwrap_or_default(),
                    2000,
                );
                let out_s = scrub_text(
                    &serde_json::to_string(it.get("result").unwrap_or(&empty_s))
                        .unwrap_or_default(),
                    max_tool_chars,
                );
                cur_parts.push(format!(
                    "TOOL_CALL {full_tn}: {args_s}\nTOOL_RESULT {full_tn}: {out_s}"
                ));
            } else if itp == "CommandExecution" {
                let cmd = it.get("command").map(val_to_text).unwrap_or_default();
                let out_s = scrub_text(&first_str(it, &["aggregated_output", "output"]), max_tool_chars);
                if !cmd.is_empty() {
                    cur_parts.push(format!(
                        "TOOL_CALL shell: {}\nTOOL_RESULT shell: {out_s}",
                        scrub_text(&cmd, 1500)
                    ));
                }
            }
        }
    }
    flush_turn(&mut turns, &mut cur_user, &mut cur_parts);
    if turns.is_empty() {
        return None;
    }

    let t3_info = by_native.get(&session_id);
    let codex_entity_id = match t3_info {
        Some(t3) if t3.multi_native => format!("{}::codex:{session_id}", t3.thread_id),
        Some(t3) => t3.thread_id.clone(),
        None => session_id.clone(),
    };
    let group_key = match t3_info {
        Some(t3) if !t3.project_title.is_empty() => t3.project_title.clone(),
        Some(t3) => t3.project_root.clone(),
        None if !cwd.is_empty() => cwd,
        None => "codex".to_string(),
    };
    let final_model = if !model.is_empty() {
        model
    } else {
        t3_info.map(|t| t.model.clone()).unwrap_or_default()
    };

    Some(Session {
        entity_id: codex_entity_id,
        source: "codex".to_string(),
        title: t3_info.map(|t| t.title.clone()).unwrap_or(session_id),
        model: final_model,
        updated_at,
        group_key,
        t3_thread_id: t3_info.map(|t| t.thread_id.clone()),
        t3_link: t3_info.map(|t| t.link.clone()),
        raw_path: Some(path.to_string_lossy().into_owned()),
        parent_entity_id: None,
        turns,
    })
}

fn extract_t3_only_sessions(
    db_path: &Path,
    threads: &HashMap<String, ThreadMeta>,
    covered_thread_ids: &HashSet<String>,
    since: Option<&str>,
    max_tool_chars: usize,
    filter: Option<&CompiledFilter>,
) -> Vec<Session> {
    if !db_path.is_file() {
        return Vec::new();
    }
    let mut wanted: Vec<&String> = threads
        .iter()
        .filter(|(tid, meta)| {
            !covered_thread_ids.contains(*tid)
                && since.is_none_or(|s| meta.updated_at.as_str() >= s)
        })
        .map(|(tid, _)| tid)
        .collect();
    if wanted.is_empty() {
        return Vec::new();
    }
    wanted.sort();

    let Ok(conn) = open_ro_sqlite(db_path) else {
        return Vec::new();
    };
    let Ok(mut stmt) = conn.prepare(
        "SELECT type, payload_json FROM orchestration_v2_projection_turn_items \
         WHERE thread_id = ? ORDER BY ordinal ASC",
    ) else {
        return Vec::new();
    };

    let mut sessions = Vec::new();
    for tid in wanted {
        let Ok(rows_iter) = stmt.query_map([tid], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, Option<String>>(1)?,
            ))
        }) else {
            continue;
        };
        let rows: Vec<(String, String)> = rows_iter
            .flatten()
            .filter_map(|(itype, pjson)| pjson.map(|p| (itype, p)))
            .collect();
        if rows.is_empty() {
            continue;
        }
        if let Some(flt) = filter {
            if flt.has_raw_prefilter()
                && !rows.iter().any(|(_, pj)| flt.matches_raw_bytes(pj.as_bytes()))
            {
                continue;
            }
        }

        let mut turns: Vec<Turn> = Vec::new();
        let mut cur_user = String::new();
        let mut cur_parts: Vec<String> = Vec::new();

        for (itype, pjson) in rows {
            let Ok(Value::Object(pj)) = serde_json::from_str::<Value>(&pjson) else {
                continue;
            };
            let text_val = pj
                .get("text")
                .filter(|v| !v.is_null())
                .or_else(|| pj.get("detail").filter(|v| !v.is_null()));
            let text = match text_val {
                Some(Value::String(s)) => s.clone(),
                Some(other) => serde_json::to_string(other).unwrap_or_default(),
                None => String::new(),
            };
            let trimmed = text.trim();
            if trimmed.is_empty() {
                continue;
            }
            if itype == "user_message" {
                flush_turn(&mut turns, &mut cur_user, &mut cur_parts);
                cur_user = scrub_text(trimmed, 4000);
                cur_parts.push(format!("USER:\n{cur_user}"));
            } else if itype == "assistant_message" {
                cur_parts.push(format!("ASSISTANT:\n{}", scrub_text(trimmed, 4000)));
            } else if matches!(
                itype.as_str(),
                "dynamic_tool" | "command_execution" | "web_search" | "subagent"
            ) {
                cur_parts.push(format!(
                    "ITEM[{itype}]: {}",
                    scrub_text(trimmed, max_tool_chars)
                ));
            }
        }
        flush_turn(&mut turns, &mut cur_user, &mut cur_parts);
        if turns.is_empty() {
            continue;
        }
        let meta = &threads[tid];
        let group_key = if !meta.project_title.is_empty() {
            meta.project_title.clone()
        } else if !meta.project_root.is_empty() {
            meta.project_root.clone()
        } else {
            "t3".to_string()
        };
        let provider = if meta.provider.is_empty() {
            "db"
        } else {
            meta.provider.as_str()
        };
        sessions.push(Session {
            entity_id: tid.clone(),
            source: format!("t3-{provider}"),
            title: if meta.title.is_empty() {
                tid.clone()
            } else {
                meta.title.clone()
            },
            model: meta.model.clone(),
            updated_at: meta.updated_at.clone(),
            group_key,
            t3_thread_id: Some(tid.clone()),
            t3_link: Some(meta.link.clone()),
            raw_path: None,
            parent_entity_id: None,
            turns,
        });
    }
    sessions
}

fn build_session_header(session: &Session) -> String {
    let mut lines = vec![
        "SESSION_START".to_string(),
        format!("entity_id: {}", session.entity_id),
        format!("source: {}", session.source),
        format!("title: {}", session.title),
        format!(
            "model: {}",
            if session.model.is_empty() {
                "unknown"
            } else {
                session.model.as_str()
            }
        ),
        format!("updated_at: {}", session.updated_at),
    ];
    if let Some(tid) = &session.t3_thread_id {
        lines.push(format!("t3_thread_id: {tid}"));
    }
    if let Some(link) = &session.t3_link {
        lines.push(format!("t3_link: {link}"));
    }
    if let Some(rp) = &session.raw_path {
        lines.push(format!("raw_path: {rp}"));
    }
    if let Some(peid) = &session.parent_entity_id {
        lines.push(format!("parent_entity_id: {peid}"));
    }
    let mut out = lines.join("\n");
    out.push('\n');
    out
}

fn build_provenance_block(prior_turns: &[Turn]) -> String {
    let mut user_lines = Vec::new();
    for t in prior_turns {
        if !t.user_text.trim().is_empty() {
            let first_line = t.user_text.lines().next().unwrap_or("");
            let preview: String = first_line.chars().take(240).collect();
            user_lines.push(format!("- Turn {}: {preview}", t.index));
        }
    }
    if user_lines.is_empty() {
        return String::new();
    }
    let block = format!(
        "PROVENANCE (prior user messages in this session):\n{}\n",
        user_lines.join("\n")
    );
    truncate_utf8(&block, MAX_PROVENANCE_BYTES)
}

struct Chunk {
    entity_id: String,
    chunk: usize,
    total_chunks: usize,
    turn_range: Option<[usize; 2]>,
    text: String,
    bytes: usize,
}

fn split_session_into_chunks(session: &Session, max_bytes: usize, overlap_turns: usize) -> Vec<Chunk> {
    let header = build_session_header(session);
    let footer = "\nSESSION_END\n";
    let rendered_turns: Vec<String> = session
        .turns
        .iter()
        .map(|t| format!("--- TURN {} ---\n{}", t.index, t.rendered))
        .collect();
    let full = format!("{header}{}{footer}", rendered_turns.join("\n"));
    if full.len() <= max_bytes {
        let bytes = full.len();
        return vec![Chunk {
            entity_id: session.entity_id.clone(),
            chunk: 1,
            total_chunks: 1,
            turn_range: None,
            text: full,
            bytes,
        }];
    }

    let mut raw_chunks: Vec<(usize, usize, String)> = Vec::new();
    let mut i = 0usize;
    let n = session.turns.len();
    while i < n {
        let ov_start = if i > 0 { i.saturating_sub(overlap_turns) } else { 0 };
        let prov = if ov_start > 0 {
            build_provenance_block(&session.turns[..ov_start])
        } else {
            String::new()
        };
        let fixed_prefix_len = header.len() + prov.len();
        let budget = max_bytes
            .saturating_sub(fixed_prefix_len + footer.len() + 180)
            .max(2_000);

        let mut parts: Vec<String> = Vec::new();
        let mut used = 0usize;
        let ov_cap = ((budget as f64 * 0.35) as usize).max(600);
        for k in ov_start..i {
            let mut ov_txt = format!(
                "--- TURN {} [OVERLAP] ---\n{}",
                session.turns[k].index, session.turns[k].rendered
            );
            let rem = ov_cap.saturating_sub(used);
            if rem <= 200 {
                break;
            }
            if ov_txt.len() + 1 > rem {
                ov_txt = truncate_utf8(&ov_txt, rem - 1);
            }
            used += ov_txt.len() + 1;
            parts.push(ov_txt);
        }

        let start_new = i;
        while i < n {
            let t_txt = &rendered_turns[i];
            let t_b = t_txt.len() + 1;
            if !parts.is_empty() && used + t_b > budget {
                break;
            }
            if parts.is_empty() && t_b > budget {
                parts.push(truncate_utf8(t_txt, budget));
                i += 1;
                break;
            }
            parts.push(t_txt.clone());
            used += t_b;
            i += 1;
        }

        if i == start_new {
            parts.push(truncate_utf8(&rendered_turns[i], budget));
            i += 1;
        }

        raw_chunks.push((start_new + 1, i, format!("{prov}{}", parts.join("\n"))));
    }

    let total = raw_chunks.len();
    let mut out = Vec::with_capacity(total);
    for (idx_zero, (t_start, t_end, body)) in raw_chunks.into_iter().enumerate() {
        let idx = idx_zero + 1;
        let banner = format!(
            "[CHUNK {idx}/{total} of {}; turns {t_start}-{t_end} of {n}; \
             if a verdict depends on omitted turns, set needs_context: true]\n",
            session.entity_id
        );
        let mut text = format!("{header}{banner}{body}{footer}");
        if text.len() > max_bytes {
            let allowed = max_bytes.saturating_sub(header.len() + banner.len() + footer.len());
            text = format!("{header}{banner}{}{footer}", truncate_utf8(&body, allowed));
        }
        let bytes = text.len();
        out.push(Chunk {
            entity_id: session.entity_id.clone(),
            chunk: idx,
            total_chunks: total,
            turn_range: Some([t_start, t_end]),
            text,
            bytes,
        });
    }
    out
}

struct Batch {
    id: String,
    text: String,
    bytes: usize,
    chunks: Vec<Value>,
}

fn pack_chunks_into_batches(
    sessions: &[Session],
    target_bytes: usize,
    max_bytes: usize,
    max_sessions_per_batch: usize,
    overlap_turns: usize,
) -> (Vec<Batch>, HashMap<String, Vec<String>>) {
    let mut ordered: Vec<&Session> = sessions.iter().collect();
    ordered.sort_by(|a, b| {
        a.group_key
            .cmp(&b.group_key)
            .then_with(|| a.updated_at.cmp(&b.updated_at))
            .then_with(|| a.entity_id.cmp(&b.entity_id))
    });

    let mut all_chunks: Vec<Chunk> = Vec::new();
    for s in ordered {
        all_chunks.extend(split_session_into_chunks(s, max_bytes, overlap_turns));
    }

    let mut batches: Vec<Batch> = Vec::new();
    let mut cur_chunks: Vec<Chunk> = Vec::new();
    let mut cur_bytes = 0usize;
    let sep = "\n\n";
    let sep_b = sep.len();

    let flush = |batches: &mut Vec<Batch>, cur_chunks: &mut Vec<Chunk>, cur_bytes: &mut usize| {
        if cur_chunks.is_empty() {
            return;
        }
        let bid = format!("batch_{:03}", batches.len() + 1);
        let text = cur_chunks
            .iter()
            .map(|c| c.text.as_str())
            .collect::<Vec<_>>()
            .join(sep);
        let bytes = text.len();
        let chunks_meta = cur_chunks
            .iter()
            .map(|c| {
                let mut m = Map::new();
                m.insert("entity_id".into(), json!(c.entity_id));
                m.insert("chunk".into(), json!(c.chunk));
                m.insert("total_chunks".into(), json!(c.total_chunks));
                if let Some(tr) = c.turn_range {
                    m.insert("turn_range".into(), json!(tr));
                }
                Value::Object(m)
            })
            .collect();
        batches.push(Batch {
            id: bid,
            text,
            bytes,
            chunks: chunks_meta,
        });
        cur_chunks.clear();
        *cur_bytes = 0;
    };

    for c in all_chunks {
        let add_b = c.bytes + if cur_chunks.is_empty() { 0 } else { sep_b };
        let would_exceed_target = !cur_chunks.is_empty() && (cur_bytes + add_b > target_bytes);
        let would_exceed_max = !cur_chunks.is_empty() && (cur_bytes + add_b > max_bytes);
        let too_many_items = !cur_chunks.is_empty() && (cur_chunks.len() >= max_sessions_per_batch);
        if would_exceed_max || would_exceed_target || too_many_items {
            flush(&mut batches, &mut cur_chunks, &mut cur_bytes);
        }
        cur_bytes += c.bytes + if cur_chunks.is_empty() { 0 } else { sep_b };
        cur_chunks.push(c);
    }
    flush(&mut batches, &mut cur_chunks, &mut cur_bytes);

    let mut entity_to_batches: HashMap<String, Vec<String>> = HashMap::new();
    for b in &batches {
        for c in &b.chunks {
            if let Some(eid) = c.get("entity_id").and_then(Value::as_str) {
                let lst = entity_to_batches.entry(eid.to_string()).or_default();
                if !lst.contains(&b.id) {
                    lst.push(b.id.clone());
                }
            }
        }
    }
    (batches, entity_to_batches)
}

fn should_prune_antigravity_dir(name: &str) -> bool {
    matches!(
        name,
        "steps"
            | "tasks"
            | "messages"
            | "scratch"
            | "cache"
            | "Cache"
            | "GPUCache"
            | "Code Cache"
            | "crashes"
            | "log"
            | "browser_recordings"
            | "node_modules"
            | ".git"
            | "target"
    )
}

fn collect_antigravity_files(roots: &[PathBuf]) -> Vec<PathBuf> {
    let mut paths = Vec::new();
    for root in roots {
        if !root.is_dir() {
            continue;
        }
        let mut root_paths = Vec::new();
        let mut it = WalkDir::new(root).into_iter();
        while let Some(Ok(entry)) = it.next() {
            if entry.depth() > 0 && entry.file_type().is_dir() {
                let name = entry.file_name().to_str().unwrap_or("");
                if name == "brain" {
                    // Direct stat into brain/<conv-id>/.system_generated/logs/transcript.jsonl
                    // avoids descending into thousands of step/media/artifact files per conversation.
                    if let Ok(rd) = fs::read_dir(entry.path()) {
                        for child in rd.flatten() {
                            let cand = child
                                .path()
                                .join(".system_generated")
                                .join("logs")
                                .join("transcript.jsonl");
                            if cand.is_file() {
                                root_paths.push(cand);
                            }
                        }
                    }
                    it.skip_current_dir();
                    continue;
                }
                if should_prune_antigravity_dir(name) {
                    it.skip_current_dir();
                    continue;
                }
            } else if entry.file_type().is_file() && entry.file_name() == "transcript.jsonl" {
                root_paths.push(entry.into_path());
            }
        }
        root_paths.sort();
        paths.extend(root_paths);
    }
    paths
}

fn collect_claude_files(claude_dir: &Path, include_subagents: bool) -> Vec<PathBuf> {
    if !claude_dir.is_dir() {
        return Vec::new();
    }
    let mut paths = Vec::new();
    for entry in WalkDir::new(claude_dir)
        .into_iter()
        .filter_entry(|e| {
            if !include_subagents && e.file_type().is_dir() && e.file_name() == "subagents" {
                return false;
            }
            true
        })
        .flatten()
    {
        if entry.file_type().is_file()
            && entry.path().extension().and_then(|s| s.to_str()) == Some("jsonl")
        {
            paths.push(entry.into_path());
        }
    }
    paths.sort();
    paths
}

fn collect_cowork_files(cowork_dir: &Path) -> Vec<PathBuf> {
    if !cowork_dir.is_dir() {
        return Vec::new();
    }
    let mut paths = Vec::new();
    for entry in WalkDir::new(cowork_dir).into_iter().flatten() {
        if entry.file_type().is_file() && entry.file_name() == "audit.jsonl" {
            paths.push(entry.into_path());
        }
    }
    paths.sort();
    paths
}

fn collect_codex_files(codex_dir: &Path) -> Vec<PathBuf> {
    let mut paths = Vec::new();
    for sub in ["sessions", "archived_sessions"] {
        let root = codex_dir.join(sub);
        if !root.is_dir() {
            continue;
        }
        let mut sub_paths = Vec::new();
        for entry in WalkDir::new(&root).into_iter().flatten() {
            if entry.file_type().is_file() {
                if let Some(name) = entry.file_name().to_str() {
                    if name.ends_with(".jsonl") || name.ends_with(".jsonl.zst") {
                        sub_paths.push(entry.into_path());
                    }
                }
            }
        }
        sub_paths.sort();
        paths.extend(sub_paths);
    }
    paths
}

pub fn export_history(args: &ExportArgs) -> Result<Value, String> {
    let sources: HashSet<String> = args
        .sources
        .split(',')
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    let since = args.since.as_deref();
    let filter = match &args.filter_regex {
        Some(pat) => Some(CompiledFilter::compile(pat)?),
        None => None,
    };
    let thread_ids = match &args.thread_ids_file {
        Some(p) => Some(load_thread_ids_file(p)?),
        None => None,
    };

    let home = home_dir();
    let t3_home = env::var_os("T3CODE_HOME")
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| home.join(".t3"));
    let t3_db = args
        .t3_db
        .clone()
        .unwrap_or_else(|| t3_home.join("userdata").join("statev2.sqlite"));
    let claude_dir = args
        .claude_dir
        .clone()
        .unwrap_or_else(|| home.join(".claude").join("projects"));
    let cowork_dir = args.cowork_dir.clone().unwrap_or_else(|| {
        home.join("Library")
            .join("Application Support")
            .join("Claude")
            .join("local-agent-mode-sessions")
    });
    let codex_dir = args.codex_dir.clone().unwrap_or_else(|| home.join(".codex"));
    let ag_dirs = if args.antigravity_dir.is_empty() {
        vec![
            t3_home.join("userdata").join("providers").join("antigravity"),
            home.join(".gemini").join("antigravity"),
            home.join(".gemini").join("antigravity-cli"),
        ]
    } else {
        args.antigravity_dir.clone()
    };

    let (_, mut by_native, mut t3_threads) = load_t3_metadata(&t3_db);
    let mut target_thread_ids: Option<HashSet<String>> = None;
    if args.scheduled_only {
        target_thread_ids = Some(load_scheduled_thread_ids(&t3_db, since));
    }
    if let Some(tids) = thread_ids {
        target_thread_ids = Some(match target_thread_ids {
            Some(existing) => existing.intersection(&tids).cloned().collect(),
            None => tids,
        });
    }
    if let Some(target) = &target_thread_ids {
        t3_threads.retain(|tid, _| target.contains(tid));
        by_native.retain(|_, meta| target.contains(&meta.thread_id));
    }

    let mut sessions: Vec<Session> = Vec::new();
    let mut covered_t3_threads: HashSet<String> = HashSet::new();
    let mut seen_entities: HashSet<String> = HashSet::new();
    let mut seen_raw_paths: HashSet<String> = HashSet::new();

    let register_session = |mut s: Session,
                            cover_t3: bool,
                            scheduled_only: bool,
                            sessions: &mut Vec<Session>,
                            covered_t3_threads: &mut HashSet<String>,
                            seen_entities: &mut HashSet<String>,
                            seen_raw_paths: &mut HashSet<String>| {
        if let Some(rp) = &s.raw_path {
            if seen_raw_paths.contains(rp) {
                return;
            }
        }
        if seen_entities.contains(&s.entity_id) {
            let Some(rp_str) = &s.raw_path else { return };
            let rp = Path::new(rp_str);
            let fname = rp.file_name().and_then(|x| x.to_str()).unwrap_or("");
            let suffix = if fname == "transcript.jsonl" {
                rp.parent()
                    .and_then(|p| p.parent())
                    .and_then(|p| p.parent())
                    .and_then(|p| p.file_name())
                    .and_then(|x| x.to_str())
                    .unwrap_or("")
            } else if fname == "audit.jsonl" {
                rp.parent()
                    .and_then(|p| p.file_name())
                    .and_then(|x| x.to_str())
                    .unwrap_or("")
            } else {
                rp.file_stem().and_then(|x| x.to_str()).unwrap_or("")
            };
            let mut cand = format!("{}::{}:{suffix}", s.entity_id, s.source);
            let mut n = 2usize;
            while seen_entities.contains(&cand) {
                cand = format!("{}::{}:{suffix}:{n}", s.entity_id, s.source);
                n += 1;
            }
            s.entity_id = cand;
        }
        seen_entities.insert(s.entity_id.clone());
        if let Some(rp) = &s.raw_path {
            seen_raw_paths.insert(rp.clone());
        }
        if cover_t3 {
            if let Some(tid) = &s.t3_thread_id {
                covered_t3_threads.insert(tid.clone());
            }
        }
        if scheduled_only && !s.title.is_empty() {
            s.group_key = s.title.clone();
        }
        sessions.push(s);
    };

    // 1. Antigravity
    if sources.contains("antigravity") {
        let candidates: Vec<PathBuf> = collect_antigravity_files(&ag_dirs)
            .into_iter()
            .filter(|p| {
                if let Some(s) = since {
                    if iso_date_from_mtime(p).as_str() < s {
                        return false;
                    }
                }
                if target_thread_ids.is_some() {
                    let conv_id = antigravity_conv_id(p);
                    if !by_native.contains_key(&conv_id) {
                        return false;
                    }
                }
                true
            })
            .collect();

        // Mark T3 threads backed by Antigravity files as covered before raw prefiltering
        // so extract_t3_only_sessions doesn't re-scan SQLite for prefiltered-out files.
        if filter.as_ref().is_some_and(CompiledFilter::has_raw_prefilter) {
            for p in &candidates {
                let conv_id = antigravity_conv_id(p);
                if let Some(t3) = by_native.get(&conv_id) {
                    if fs::metadata(p).map(|m| m.len() > 0).unwrap_or(false) {
                        covered_t3_threads.insert(t3.thread_id.clone());
                    }
                }
            }
        }

        let extracted: Vec<Option<Session>> = candidates
            .par_iter()
            .map(|p| {
                if let Some(flt) = &filter {
                    if !file_matches_prefilter(p, flt) {
                        return None;
                    }
                }
                let s = extract_antigravity_session(p, &by_native, args.max_tool_chars)?;
                if let Some(since_str) = since {
                    if s.updated_at.as_str() < since_str {
                        return None;
                    }
                }
                if let Some(target) = &target_thread_ids {
                    if !s.t3_thread_id.as_ref().is_some_and(|tid| target.contains(tid)) {
                        return None;
                    }
                }
                Some(s)
            })
            .collect();

        for s in extracted.into_iter().flatten() {
            register_session(
                s,
                true,
                args.scheduled_only,
                &mut sessions,
                &mut covered_t3_threads,
                &mut seen_entities,
                &mut seen_raw_paths,
            );
        }
    }

    // 2. Claude + Cowork
    if sources.contains("claude") {
        let candidates: Vec<PathBuf> = collect_claude_files(&claude_dir, !args.no_subagents)
            .into_iter()
            .filter(|p| {
                let is_sub = p.parent().and_then(|x| x.file_name()).and_then(|s| s.to_str())
                    == Some("subagents");
                if is_sub && args.no_subagents {
                    return false;
                }
                if let Some(s) = since {
                    if iso_date_from_mtime(p).as_str() < s {
                        return false;
                    }
                }
                if target_thread_ids.is_some() {
                    let lookup_id = if is_sub {
                        p.parent()
                            .and_then(|x| x.parent())
                            .and_then(|x| x.file_name())
                            .and_then(|s| s.to_str())
                            .unwrap_or("")
                    } else {
                        p.file_stem().and_then(|s| s.to_str()).unwrap_or("")
                    };
                    if !by_native.contains_key(lookup_id) {
                        return false;
                    }
                }
                true
            })
            .collect();

        if filter.as_ref().is_some_and(CompiledFilter::has_raw_prefilter) {
            for p in &candidates {
                let is_sub = p.parent().and_then(|x| x.file_name()).and_then(|s| s.to_str())
                    == Some("subagents");
                if !is_sub {
                    if let Some(stem) = p.file_stem().and_then(|s| s.to_str()) {
                        if let Some(t3) = by_native.get(stem) {
                            if fs::metadata(p).map(|m| m.len() > 0).unwrap_or(false) {
                                covered_t3_threads.insert(t3.thread_id.clone());
                            }
                        }
                    }
                }
            }
        }

        let extracted: Vec<Option<Session>> = candidates
            .par_iter()
            .map(|p| {
                if let Some(flt) = &filter {
                    if !file_matches_prefilter(p, flt) {
                        return None;
                    }
                }
                let s = extract_claude_session(p, &by_native, args.max_tool_chars, false)?;
                if let Some(since_str) = since {
                    if s.updated_at.as_str() < since_str {
                        return None;
                    }
                }
                if let Some(target) = &target_thread_ids {
                    if !s.t3_thread_id.as_ref().is_some_and(|tid| target.contains(tid)) {
                        return None;
                    }
                }
                Some(s)
            })
            .collect();

        for s in extracted.into_iter().flatten() {
            let cover = s.source == "claude";
            register_session(
                s,
                cover,
                args.scheduled_only,
                &mut sessions,
                &mut covered_t3_threads,
                &mut seen_entities,
                &mut seen_raw_paths,
            );
        }

        if target_thread_ids.is_none() {
            let cw_candidates: Vec<PathBuf> = collect_cowork_files(&cowork_dir)
                .into_iter()
                .filter(|p| since.is_none_or(|s| iso_date_from_mtime(p).as_str() >= s))
                .collect();
            let cw_extracted: Vec<Option<Session>> = cw_candidates
                .par_iter()
                .map(|p| {
                    if let Some(flt) = &filter {
                        if !file_matches_prefilter(p, flt) {
                            return None;
                        }
                    }
                    let s = extract_claude_session(p, &by_native, args.max_tool_chars, true)?;
                    if let Some(since_str) = since {
                        if s.updated_at.as_str() < since_str {
                            return None;
                        }
                    }
                    Some(s)
                })
                .collect();
            for s in cw_extracted.into_iter().flatten() {
                register_session(
                    s,
                    false,
                    args.scheduled_only,
                    &mut sessions,
                    &mut covered_t3_threads,
                    &mut seen_entities,
                    &mut seen_raw_paths,
                );
            }
        }
    }

    // 3. Codex
    if sources.contains("codex") && codex_dir.is_dir() {
        let candidates: Vec<PathBuf> = collect_codex_files(&codex_dir)
            .into_iter()
            .filter(|p| {
                if let Some(s) = since {
                    if iso_date_from_mtime(p).as_str() < s {
                        return false;
                    }
                }
                if target_thread_ids.is_some() {
                    let fname = p.file_name().and_then(|s| s.to_str()).unwrap_or("");
                    let uuids: Vec<&str> = UUID_RE.find_iter(fname).map(|m| m.as_str()).collect();
                    if !uuids.is_empty() && !uuids.iter().any(|u| by_native.contains_key(*u)) {
                        return false;
                    }
                }
                true
            })
            .collect();

        if filter.as_ref().is_some_and(CompiledFilter::has_raw_prefilter) {
            for p in &candidates {
                let fname = p.file_name().and_then(|s| s.to_str()).unwrap_or("");
                for m in UUID_RE.find_iter(fname) {
                    if let Some(t3) = by_native.get(m.as_str()) {
                        if fs::metadata(p).map(|md| md.len() > 0).unwrap_or(false) {
                            covered_t3_threads.insert(t3.thread_id.clone());
                        }
                    }
                }
            }
        }

        let extracted: Vec<Option<Session>> = candidates
            .par_iter()
            .map(|p| {
                if let Some(flt) = &filter {
                    if !file_matches_prefilter(p, flt) {
                        return None;
                    }
                }
                let s = extract_codex_session(p, &by_native, args.max_tool_chars)?;
                if let Some(since_str) = since {
                    if s.updated_at.as_str() < since_str {
                        return None;
                    }
                }
                if let Some(target) = &target_thread_ids {
                    if !s.t3_thread_id.as_ref().is_some_and(|tid| target.contains(tid)) {
                        return None;
                    }
                }
                Some(s)
            })
            .collect();

        for s in extracted.into_iter().flatten() {
            register_session(
                s,
                true,
                args.scheduled_only,
                &mut sessions,
                &mut covered_t3_threads,
                &mut seen_entities,
                &mut seen_raw_paths,
            );
        }
    }

    // 4. T3-only SQLite
    if sources.contains("t3") {
        for s in extract_t3_only_sessions(
            &t3_db,
            &t3_threads,
            &covered_t3_threads,
            since,
            args.max_tool_chars,
            filter.as_ref(),
        ) {
            if let Some(target) = &target_thread_ids {
                if !s.t3_thread_id.as_ref().is_some_and(|tid| target.contains(tid)) {
                    continue;
                }
            }
            register_session(
                s,
                false,
                args.scheduled_only,
                &mut sessions,
                &mut covered_t3_threads,
                &mut seen_entities,
                &mut seen_raw_paths,
            );
        }
    }

    // Final exact filter check on rendered turns (guarantees zero false positives).
    if let Some(flt) = &filter {
        sessions.retain(|s| s.turns.iter().any(|t| flt.is_match_str(&t.rendered)));
    }

    let (batches, entity_to_batches) = pack_chunks_into_batches(
        &sessions,
        args.target_bytes,
        args.max_bytes,
        args.max_sessions_per_batch,
        args.overlap_turns,
    );

    fs::create_dir_all(&args.out_dir)
        .map_err(|e| format!("Failed to create {}: {e}", args.out_dir.display()))?;
    let batches_dir = args.out_dir.join("batches");
    fs::create_dir_all(&batches_dir)
        .map_err(|e| format!("Failed to create {}: {e}", batches_dir.display()))?;
    let res_dir = args
        .results_dir
        .clone()
        .unwrap_or_else(|| args.out_dir.join("results"));
    let abs_out_dir = fs::canonicalize(&args.out_dir).unwrap_or_else(|_| args.out_dir.clone());
    let abs_res_dir = if res_dir.is_absolute() {
        res_dir
    } else {
        env::current_dir()
            .map(|cwd| cwd.join(&res_dir))
            .unwrap_or(res_dir)
    };

    let mut batches_json_items: Vec<Value> = Vec::with_capacity(batches.len());
    let mut manifest_batches: Vec<Value> = Vec::with_capacity(batches.len());
    for b in &batches {
        let fp = batches_dir.join(format!("{}.txt", b.id));
        fs::write(&fp, &b.text).map_err(|e| format!("Failed to write {}: {e}", fp.display()))?;
        let abs_fp = fs::canonicalize(&fp).unwrap_or(fp);
        let out_file = abs_res_dir.join(format!("{}.json", b.id));
        batches_json_items.push(json!({
            "id": b.id,
            "inputFile": abs_fp.to_string_lossy(),
            "outputFile": out_file.to_string_lossy(),
        }));
        manifest_batches.push(json!({
            "id": b.id,
            "inputFile": abs_fp.to_string_lossy(),
            "bytes": b.bytes,
            "chunk_count": b.chunks.len(),
            "chunks": b.chunks,
        }));
    }

    let mut sorted_sources: Vec<&String> = sources.iter().collect();
    sorted_sources.sort();

    let mut entities_map = Map::new();
    for s in &sessions {
        let eb = entity_to_batches
            .get(&s.entity_id)
            .cloned()
            .unwrap_or_default();
        entities_map.insert(
            s.entity_id.clone(),
            json!({
                "source": s.source,
                "title": s.title,
                "model": s.model,
                "updated_at": s.updated_at,
                "t3_thread_id": s.t3_thread_id,
                "t3_link": s.t3_link,
                "raw_path": s.raw_path,
                "parent_entity_id": s.parent_entity_id,
                "turn_count": s.turns.len(),
                "batches": eb,
            }),
        );
    }

    let manifest = json!({
        "version": 1,
        "created_at": now_utc_iso(),
        "config": {
            "sources": sorted_sources,
            "since": since,
            "filter_regex": args.filter_regex,
            "scheduled_only": args.scheduled_only,
            "thread_ids_count": target_thread_ids.as_ref().map(HashSet::len),
            "include_subagents": !args.no_subagents,
            "target_bytes": args.target_bytes,
            "max_bytes": args.max_bytes,
            "max_sessions_per_batch": args.max_sessions_per_batch,
            "overlap_turns": args.overlap_turns,
        },
        "total_sessions": sessions.len(),
        "total_batches": batches.len(),
        "batches": manifest_batches,
        "entities": entities_map,
    });

    let manifest_path = abs_out_dir.join("manifest.json");
    let batches_json_path = abs_out_dir.join("batches.json");
    fs::write(
        &manifest_path,
        serde_json::to_string_pretty(&manifest).map_err(|e| e.to_string())?,
    )
    .map_err(|e| format!("Failed to write manifest.json: {e}"))?;
    fs::write(
        &batches_json_path,
        serde_json::to_string_pretty(&batches_json_items).map_err(|e| e.to_string())?,
    )
    .map_err(|e| format!("Failed to write batches.json: {e}"))?;

    Ok(json!({
        "total_sessions": sessions.len(),
        "total_batches": batches.len(),
        "manifest": manifest_path.to_string_lossy(),
        "batches_json": batches_json_path.to_string_lossy(),
    }))
}

pub fn run_cli() -> ExitCode {
    let args = ExportArgs::parse();
    match export_history(&args) {
        Ok(summary) => {
            println!("{}", serde_json::to_string(&summary).unwrap_or_default());
            ExitCode::SUCCESS
        }
        Err(err) => {
            eprintln!("error: {err}");
            ExitCode::from(1)
        }
    }
}
