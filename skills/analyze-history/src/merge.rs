use clap::Parser;
use serde_json::{Map, Value, json};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

#[derive(Parser, Debug)]
#[command(about = "Merge and verify analyze-history swarm worker JSON outputs.")]
pub struct MergeArgs {
    /// Path to manifest.json produced by export_batches.
    #[arg(long)]
    pub manifest: PathBuf,

    /// Directory containing batch_NNN.json worker results.
    #[arg(long = "results-dir")]
    pub results_dir: PathBuf,

    /// Path to write merged JSON.
    #[arg(long)]
    pub out: PathBuf,
}

fn extract_entity_id(item: &Map<String, Value>) -> String {
    for key in [
        "entity_id",
        "thread_id",
        "session_id",
        "thread_or_session_id",
        "id",
    ] {
        if let Some(val) = item.get(key).and_then(Value::as_str) {
            let trimmed = val.trim();
            if !trimmed.is_empty() {
                return trimmed.to_string();
            }
        }
    }
    "__unknown__".to_string()
}

fn is_needs_context(item: &Map<String, Value>) -> bool {
    if item.get("needs_context") == Some(&Value::Bool(true)) {
        return true;
    }
    if let Some(conf) = item.get("confidence") {
        let s = match conf {
            Value::String(v) => v.to_lowercase(),
            Value::Null => String::new(),
            other => other.to_string().to_lowercase(),
        };
        let t = s.trim();
        return matches!(t, "needs_context" | "uncertain" | "incomplete");
    }
    false
}

fn canonicalize_value(val: &Value) -> Value {
    match val {
        Value::Object(map) => {
            let mut sorted: BTreeMap<String, Value> = BTreeMap::new();
            for (k, v) in map {
                sorted.insert(k.clone(), canonicalize_value(v));
            }
            let mut out = Map::new();
            for (k, v) in sorted {
                out.insert(k, v);
            }
            Value::Object(out)
        }
        Value::Array(arr) => Value::Array(arr.iter().map(canonicalize_value).collect()),
        other => other.clone(),
    }
}

fn dedupe_signature(item: &Map<String, Value>, entity_id: &str) -> String {
    const STRIP_KEYS: &[&str] = &[
        "batch",
        "batch_id",
        "chunk",
        "source_batch",
        "entity_id",
        "thread_id",
        "session_id",
        "thread_or_session_id",
        "id",
    ];
    let mut sorted: BTreeMap<String, Value> = BTreeMap::new();
    for (k, v) in item {
        if !STRIP_KEYS.contains(&k.as_str()) {
            sorted.insert(k.clone(), canonicalize_value(v));
        }
    }
    sorted.insert("entity_id".to_string(), Value::String(entity_id.to_string()));
    serde_json::to_string(&sorted).unwrap_or_default()
}

fn parse_batch_output(path: &Path) -> Result<(Vec<Map<String, Value>>, Option<i64>), String> {
    let raw_str = fs::read_to_string(path).map_err(|e| e.to_string())?;
    let raw: Value = serde_json::from_str(&raw_str).map_err(|e| e.to_string())?;
    match raw {
        Value::Array(arr) => {
            let items = arr
                .into_iter()
                .filter_map(|v| match v {
                    Value::Object(m) => Some(m),
                    _ => None,
                })
                .collect();
            Ok((items, None))
        }
        Value::Object(map) => {
            let mut reviewed = None;
            for rk in ["sessions_reviewed", "sessions_read", "items_reviewed"] {
                if let Some(n) = map.get(rk).and_then(Value::as_i64) {
                    reviewed = Some(n);
                    break;
                }
            }
            for ck in ["candidates", "findings", "items", "results"] {
                if let Some(Value::Array(arr)) = map.get(ck) {
                    let items = arr
                        .iter()
                        .filter_map(|v| v.as_object().cloned())
                        .collect();
                    return Ok((items, reviewed));
                }
            }
            Ok((Vec::new(), reviewed))
        }
        other => {
            let ty = match other {
                Value::Null => "NoneType",
                Value::Bool(_) => "bool",
                Value::Number(_) => "number",
                Value::String(_) => "str",
                Value::Array(_) | Value::Object(_) => unreachable!(),
            };
            Err(format!("Expected JSON object or array, got {ty}"))
        }
    }
}

struct EntityEntry {
    entity_id: String,
    metadata: Value,
    batches: Vec<String>,
    needs_context: bool,
    reports: Vec<Value>,
}

impl EntityEntry {
    fn to_value(&self) -> Value {
        json!({
            "entity_id": self.entity_id,
            "metadata": self.metadata,
            "batches": self.batches,
            "needs_context": self.needs_context,
            "reports": self.reports,
        })
    }
}

pub fn merge_results(
    manifest_path: &Path,
    results_dir: &Path,
    out_path: &Path,
) -> Result<(Value, bool), String> {
    let manifest_text = fs::read_to_string(manifest_path)
        .map_err(|e| format!("Failed to read manifest {}: {e}", manifest_path.display()))?;
    let manifest: Value = serde_json::from_str(&manifest_text)
        .map_err(|e| format!("Failed to parse manifest {}: {e}", manifest_path.display()))?;

    let batches_arr = manifest
        .get("batches")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let expected_batches: Vec<String> = batches_arr
        .iter()
        .filter_map(|b| b.get("id").and_then(Value::as_str).map(String::from))
        .collect();
    let entities_meta = manifest
        .get("entities")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let expected_chunks_total: usize = batches_arr
        .iter()
        .map(|b| {
            if let Some(c) = b.get("chunk_count").and_then(Value::as_u64) {
                c as usize
            } else {
                b.get("chunks")
                    .and_then(Value::as_array)
                    .map(Vec::len)
                    .unwrap_or(0)
            }
        })
        .sum();

    let mut valid_batches: Vec<String> = Vec::new();
    let mut missing_batches: Vec<String> = Vec::new();
    let mut malformed_batches: Vec<Value> = Vec::new();
    let mut reported_reviewed: i64 = 0;
    let mut reviewed_counted_batches: usize = 0;

    let mut grouped: HashMap<String, EntityEntry> = HashMap::new();
    let mut seen_sigs: HashMap<String, HashSet<String>> = HashMap::new();
    let mut duplicate_reports_dropped: usize = 0;

    for bid in &expected_batches {
        let rf = results_dir.join(format!("{bid}.json"));
        if !rf.is_file() {
            missing_batches.push(bid.clone());
            continue;
        }
        let (items, reviewed) = match parse_batch_output(&rf) {
            Ok(v) => v,
            Err(err) => {
                malformed_batches.push(json!({
                    "batch_id": bid,
                    "file": rf.to_string_lossy(),
                    "error": err,
                }));
                continue;
            }
        };
        valid_batches.push(bid.clone());
        if let Some(r) = reviewed {
            reported_reviewed += r;
            reviewed_counted_batches += 1;
        }

        for item in items {
            let eid = extract_entity_id(&item);
            let sig = dedupe_signature(&item, &eid);
            let sigs = seen_sigs.entry(eid.clone()).or_default();
            let entry = grouped.entry(eid.clone()).or_insert_with(|| EntityEntry {
                entity_id: eid.clone(),
                metadata: entities_meta.get(&eid).cloned().unwrap_or(Value::Null),
                batches: Vec::new(),
                needs_context: false,
                reports: Vec::new(),
            });
            if !entry.batches.contains(bid) {
                entry.batches.push(bid.clone());
            }
            if is_needs_context(&item) {
                entry.needs_context = true;
            }
            if !sigs.insert(sig) {
                duplicate_reports_dropped += 1;
                continue;
            }
            let mut report = Map::new();
            report.insert("source_batch".to_string(), Value::String(bid.clone()));
            for (k, v) in item {
                report.insert(k, v);
            }
            entry.reports.push(Value::Object(report));
        }
    }

    let mut entities_entries: Vec<EntityEntry> = grouped.into_values().collect();
    entities_entries.sort_by(|a, b| {
        b.reports
            .len()
            .cmp(&a.reports.len())
            .then_with(|| a.entity_id.cmp(&b.entity_id))
    });

    let total_unique_reports: usize = entities_entries.iter().map(|e| e.reports.len()).sum();
    let entities_list: Vec<Value> = entities_entries.iter().map(EntityEntry::to_value).collect();
    let needs_context_list: Vec<Value> = entities_entries
        .iter()
        .filter(|e| e.needs_context)
        .map(EntityEntry::to_value)
        .collect();
    let complete = missing_batches.is_empty() && malformed_batches.is_empty();

    let expected_sessions = manifest
        .get("total_sessions")
        .and_then(Value::as_u64)
        .map(|n| n as usize)
        .unwrap_or(entities_meta.len());

    let merged = json!({
        "coverage": {
            "complete": complete,
            "expected_batches": expected_batches.len(),
            "valid_batches": valid_batches.len(),
            "missing_batches": missing_batches,
            "malformed_batches": malformed_batches,
            "expected_sessions": expected_sessions,
            "expected_chunks": expected_chunks_total,
            "reported_sessions_reviewed": if reviewed_counted_batches > 0 { json!(reported_reviewed) } else { Value::Null },
            "duplicate_reports_dropped": duplicate_reports_dropped,
        },
        "summary": {
            "unique_entities_flagged": entities_list.len(),
            "total_unique_reports": total_unique_reports,
            "needs_context_entities": needs_context_list.len(),
        },
        "needs_context": needs_context_list,
        "entities": entities_list,
    });

    if let Some(parent) = out_path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent)
                .map_err(|e| format!("Failed to create output dir {}: {e}", parent.display()))?;
        }
    }
    let pretty = serde_json::to_string_pretty(&merged).map_err(|e| e.to_string())?;
    fs::write(out_path, pretty)
        .map_err(|e| format!("Failed to write {}: {e}", out_path.display()))?;
    Ok((merged, complete))
}

pub fn run_cli() -> ExitCode {
    let args = MergeArgs::parse();
    match merge_results(&args.manifest, &args.results_dir, &args.out) {
        Ok((merged, complete)) => {
            let resolved = fs::canonicalize(&args.out).unwrap_or_else(|_| args.out.clone());
            let summary = json!({
                "coverage": merged["coverage"],
                "summary": merged["summary"],
                "out": resolved.to_string_lossy(),
            });
            eprintln!("{}", serde_json::to_string(&summary).unwrap_or_default());
            if complete {
                ExitCode::SUCCESS
            } else {
                ExitCode::from(2)
            }
        }
        Err(err) => {
            eprintln!("error: {err}");
            ExitCode::from(1)
        }
    }
}
