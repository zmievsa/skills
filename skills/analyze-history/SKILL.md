---
name: analyze-history
description: Use when the user asks why an agent did something, who supplied a value, what changed during a session, or requests a reconstruction of chat history. Covers Codex, Claude and T3 Code sessions.
---

# Analyze History

Investigate read-only unless the user explicitly requests a correction.

## Procedure

Read and follow [/swarm](../swarm/SKILL.md) for steps 1–3 before your first search, and perform steps 4–6 yourself.

For multi-session history swarms, use the tested batch exporter and structural merger in this folder instead of writing one-off extractors:

```bash
~/.agents/skills/analyze-history/export_batches.py --out-dir /abs/path/work [--since YYYY-MM-DD] [--filter-regex '...']
~/.agents/skills/swarm/run-swarm.py --title "<label>" --instructions /abs/path/instructions.md --batches-json /abs/path/work/batches.json
~/.agents/skills/analyze-history/merge_results.py --manifest /abs/path/work/manifest.json --results-dir /abs/path/work/results --out /abs/path/work/merged.json
```

`export_batches.py` deduplicates T3 SQLite, Antigravity (`transcript.jsonl`), Claude (including `subagents/` and Cowork `audit.jsonl`), and Codex (both `.jsonl` and `.jsonl.zst`) logs, packs to ~25k/35k tokens (55k/77k UTF-8 bytes) on atomic turn boundaries with provenance headers + overlap on split sessions, and writes `manifest.json` + `batches.json`. `merge_results.py` checks 100% batch coverage, stitches multi-chunk findings by `entity_id`, and separates `needs_context` items.

Swarm applies to every question about history, including totals, usage and patterns, not only tracing one value. Scripts may compute numbers, but anything that depends on what a session was about comes from swarm reading its conversation.

1. Locate the raw session log. Search for a distinctive exact phrase from the relevant user message across the transcript directories above, not only the prompt indexes
2. Search the identified JSONL. Follow parent, prior, or forked session identifiers when the conversation was branched, resumed, or compacted
3. Search referenced files and generated artifacts for the same value and its variants
4. Build a provenance chain: original source -> extraction or inference -> tool input -> saved artifact. Identify the first unsupported association, not merely the last occurrence
5. Treat memory files, rollout summaries, and compaction summaries as routing aids, not primary proof when the raw session log exists
6. Report the conclusion with the supporting turn, log record, command, or file location. Clearly distinguish user-provided facts, copied values, model inference, mapping errors, and unresolved uncertainty

## Where history lives

For raw log paths, compression (`.jsonl.zst`), Antigravity `transcript.jsonl`, and SQLite schemas when verifying specific sessions directly in steps 4–6, see [storage-locations.md](storage-locations.md).
