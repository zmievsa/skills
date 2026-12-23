#!/usr/bin/env -S uv run --no-project python
"""Structural merger for analyze-history swarm worker outputs.

Verifies 100% batch coverage against manifest.json, groups and stitches multi-chunk
reports by canonical entity_id, deduplicates identical overlap reports, and
separates needs_context items for lead inspection.

Exits:
  0  all expected batches present and valid JSON
  2  one or more batches missing or malformed (partial merged output still written)
"""

from __future__ import annotations

import argparse
import json
import sys
from pathlib import Path
from typing import Any


def extract_entity_id(item: dict[str, Any]) -> str:
    for key in ("entity_id", "thread_id", "session_id", "thread_or_session_id", "id"):
        val = item.get(key)
        if isinstance(val, str) and val.strip():
            return val.strip()
    return "__unknown__"


def is_needs_context(item: dict[str, Any]) -> bool:
    if item.get("needs_context") is True:
        return True
    conf = str(item.get("confidence", "")).lower().strip()
    return conf in ("needs_context", "uncertain", "incomplete")


def dedupe_signature(item: dict[str, Any], entity_id: str) -> str:
    # Normalize entity-id alias keys and strip batch/chunk bookkeeping so overlap reports collapse cleanly.
    stripped = {
        k: v
        for k, v in item.items()
        if k not in ("batch", "batch_id", "chunk", "source_batch", "entity_id", "thread_id", "session_id", "thread_or_session_id", "id")
    }
    stripped["entity_id"] = entity_id
    return json.dumps(stripped, sort_keys=True, ensure_ascii=False)


def parse_batch_output(path: Path) -> tuple[list[dict[str, Any]], int | None]:
    raw = json.loads(path.read_text(encoding="utf-8"))
    if isinstance(raw, list):
        return [x for x in raw if isinstance(x, dict)], None
    if isinstance(raw, dict):
        reviewed = None
        for rk in ("sessions_reviewed", "sessions_read", "items_reviewed"):
            if isinstance(raw.get(rk), int):
                reviewed = raw[rk]
                break
        for ck in ("candidates", "findings", "items", "results"):
            if isinstance(raw.get(ck), list):
                return [x for x in raw[ck] if isinstance(x, dict)], reviewed
        return [], reviewed
    raise ValueError(f"Expected JSON object or array, got {type(raw).__name__}")


def merge_results(manifest_path: Path, results_dir: Path, out_path: Path) -> tuple[dict[str, Any], bool]:
    manifest = json.loads(manifest_path.read_text(encoding="utf-8"))
    expected_batches: list[str] = [b["id"] for b in manifest.get("batches", [])]
    entities_meta: dict[str, Any] = manifest.get("entities", {})
    expected_chunks_total = sum(b.get("chunk_count", len(b.get("chunks", []))) for b in manifest.get("batches", []))

    valid_batches: list[str] = []
    missing_batches: list[str] = []
    malformed_batches: list[dict[str, str]] = []
    reported_reviewed = 0
    reviewed_counted_batches = 0

    grouped: dict[str, dict[str, Any]] = {}
    seen_sigs: dict[str, set[str]] = {}
    duplicate_reports_dropped = 0

    for bid in expected_batches:
        rf = results_dir / f"{bid}.json"
        if not rf.is_file():
            missing_batches.append(bid)
            continue
        try:
            items, reviewed = parse_batch_output(rf)
        except Exception as exc:
            malformed_batches.append({"batch_id": bid, "file": str(rf), "error": str(exc)})
            continue
        valid_batches.append(bid)
        if reviewed is not None:
            reported_reviewed += reviewed
            reviewed_counted_batches += 1

        for item in items:
            eid = extract_entity_id(item)
            sig = dedupe_signature(item, eid)
            sigs = seen_sigs.setdefault(eid, set())
            entry = grouped.setdefault(
                eid,
                {
                    "entity_id": eid,
                    "metadata": entities_meta.get(eid),
                    "batches": [],
                    "needs_context": False,
                    "reports": [],
                },
            )
            if bid not in entry["batches"]:
                entry["batches"].append(bid)
            if is_needs_context(item):
                entry["needs_context"] = True
            if sig in sigs:
                duplicate_reports_dropped += 1
                continue
            sigs.add(sig)
            entry["reports"].append({"source_batch": bid, **item})

    entities_list = sorted(grouped.values(), key=lambda e: (-len(e["reports"]), e["entity_id"]))
    needs_context_list = [e for e in entities_list if e["needs_context"]]
    complete = len(missing_batches) == 0 and len(malformed_batches) == 0

    merged = {
        "coverage": {
            "complete": complete,
            "expected_batches": len(expected_batches),
            "valid_batches": len(valid_batches),
            "missing_batches": missing_batches,
            "malformed_batches": malformed_batches,
            "expected_sessions": manifest.get("total_sessions", len(entities_meta)),
            "expected_chunks": expected_chunks_total,
            "reported_sessions_reviewed": reported_reviewed if reviewed_counted_batches else None,
            "duplicate_reports_dropped": duplicate_reports_dropped,
        },
        "summary": {
            "unique_entities_flagged": len(entities_list),
            "total_unique_reports": sum(len(e["reports"]) for e in entities_list),
            "needs_context_entities": len(needs_context_list),
        },
        "needs_context": needs_context_list,
        "entities": entities_list,
    }

    out_path.parent.mkdir(parents=True, exist_ok=True)
    out_path.write_text(json.dumps(merged, indent=2, ensure_ascii=False), encoding="utf-8")
    return merged, complete


def main() -> int:
    ap = argparse.ArgumentParser(description="Merge and verify analyze-history swarm worker JSON outputs.")
    ap.add_argument("--manifest", required=True, help="Path to manifest.json produced by export_batches.py.")
    ap.add_argument("--results-dir", required=True, help="Directory containing batch_NNN.json worker results.")
    ap.add_argument("--out", required=True, help="Path to write merged JSON.")
    args = ap.parse_args()

    merged, complete = merge_results(Path(args.manifest), Path(args.results_dir), Path(args.out))
    print(json.dumps({"coverage": merged["coverage"], "summary": merged["summary"], "out": str(Path(args.out).resolve())}), file=sys.stderr)
    return 0 if complete else 2


if __name__ == "__main__":
    raise SystemExit(main())
