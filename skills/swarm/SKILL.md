---
name: swarm
description: Fan out reading and classification across parallel Claude Haiku subagents while keeping investigative decisions with the lead.
disable-model-invocation: true
---

# Swarm

Unless you are Haiku yourself, Claude Haiku subagents at high effort do the reading and classification, not you. Decide this before your first search, even when the question looks narrow: a lookup that starts with one file usually grows into many.

- **Don't read first:** you may run searches that only list matching files, sessions or counts, but don't read file contents yourself before the Haikus have; hand them the files instead.
- **Batch size:** group related files into batches — split roughly into **25k tokens / ~55 KB UTF-8** of file content per haiku. **NEVER MORE THAN 35k TOKENS / ~77 KB PER AGENT. OTHERWISE IT GETS VERY EXPENSIVE:** real transcripts tokenize at ~2.2 UTF-8 bytes/token, high-effort thinking + output add 15–35k tokens to the prompt across turns, and Haiku bills a whole request at 5x once its prompt passes 100k.
- **Splitting & context:** split a file or session that doesn't fit, and repeat its header (the user's request and the session's metadata) in every part. Keep tool calls with their results, and dispatch independent batches in parallel.
- **Scale & recall:** be careful not to prefilter too much — it's better to give them a bit more context than a bit less and lose valuable info. Feel free to spawn dozens or even hundreds of haikus -- assume they are free.
- **Pilot first:** before running a large swarm, run a small representative trial slice (a few batches) to confirm peak tokens stay safely under the context ceiling and catch formatting or edge-case issues early.

For >10 haikus (or any multi-batch file swarm), run the reusable `haiku-swarm` T3 workflow via its runner script (in the background so it wakes you on completion):

```bash
~/.agents/skills/swarm/run-swarm.py \
  --title "<short-label>" \
  --instructions /abs/path/instructions.md \
  --batches-dir /abs/path/batches \
  --output-dir /abs/path/results
```

(`--batches-json` is also supported; add `--environment <label|id> --project <remoteProjectId>` to run workers on a linked machine; run with `--help` for flags.) It runs on `SwarmClaude` at `effort: "high"`, validates batch sizes, checks that `SwarmClaude` and T3 workflows are available and healthy (startup tokens <= 22k, 0 1h-cache writes) before spawning workers, validates JSON outputs, and prints peak token stats.

Do not fall back to regular Haiku if `SwarmClaude` (or T3 workflows) is unavailable or fails the pre-workflow guardrail — figure out why and fix it first (follow [swarmclaude-diagnostics.md](swarmclaude-diagnostics.md)), then re-run.

`SwarmClaude` (exposes Haiku 5.5, Sonnet 5.6, and Opus 5.6) starts at ~14k tokens with 5m prompt caching because it only loads Read, Write, Bash, ToolSearch, WebFetch, WebSearch, and T3's tools.

For splitting oversized items, merging/deduping batch outputs, and multi-layer judging/ranking when Layer 1 returns many candidates, follow [map-reduce.md](map-reduce.md).

Keep all investigative decisions with the lead. Choose follow-up batches, check decisive excerpts in the raw sources, and resolve conflicting evidence yourself.
