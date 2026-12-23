# Splitting and Combining Swarm Batches

## Splitting (Map)

- **Split on atomic units:** keep self-contained units intact (e.g., a turn with its paired tool calls and results, a function/section, a call segment).
- **Group semantically before bin-packing:** keep related items together first (same module/project, parent + subagents, same day/topic) and avoid stuffing dozens of unrelated tiny items into one batch.
- **When a single item exceeds the 35k cap (~77 KB UTF-8):**
  - Repeat a compact provenance header on every chunk (metadata plus the framing needed to avoid false positives, such as the opening request).
  - Include a 1–2 unit overlap across consecutive chunks so nothing straddling a boundary is lost.
  - Label chunks (`CHUNK 2/4 of <id>`) and let workers return `needs_context: true` instead of guessing when omitted context matters.
- **Write a `manifest.json`** mapping every input item to its batch(es) so you can verify full coverage afterward.

## Combining (Reduce)

- **Haiku extracts evidence; the lead does final ranking.** Workers emit canonical keys (`entity_id` + location), verbatim quotes, concrete facts, and a coarse flag (`clear` / `possible` / `needs_context`), not global ranks or uncalibrated scores.
- **Structural merge first (script):** verify every batch in `manifest.json` produced valid output, group/dedupe by `entity_id` (stitching multi-chunk findings together), and separate `needs_context` items for inspection.
- **Funnel judging & ranking:**
  - **Fits in one lead pass (~30–40 candidates or fewer):** skip Layer 2; the lead verifies against raw sources and produces the calibrated ranking directly.
  - **Too many candidates for one pass (needs parallel judges):** run Layer 2 on **Sonnet 5.6 / Sol 6.2** with a neutral include/exclude rubric (avoid adversarial "try to disprove" prompts). Layer 2 filters non-cases and assigns **rubric-anchored scores or coarse tiers** (concrete anchors per level, not relative ranks). For parallel Sonnet 5.6 judges, reuse `~/.agents/skills/swarm/run-swarm.py` with `--model claude-sonnet-5-6 --effort medium` (runs on the same lean ~14k / 5m-cache `SwarmClaude` instance, with the same canary and JSON validation). The lead then takes the merged survivors (or top tier) together in one context for the final global rerank.
  - **Open-ended taxonomy / totals:** define a closed rubric from a small pilot sample upfront, or cluster Layer 1 atomic observations into canonical categories before counting.
