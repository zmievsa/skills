---
name: prompt-ab-test
description: A/B test a change to a prompt, skill, rule, or hook by replaying a real situation with the old and new versions.
disable-model-invocation: true
---

# Prompt A/B test

1. **Replay the real situation, not a summary.** When a real session transcript exists, slice it right before the failure turn with [scripts/slice_session.py](scripts/slice_session.py) so the agent inherits the exact prior turns, tool results, and momentum:
   - **Claude:** keep the real `~/.claude` for OAuth (a separate `CLAUDE_CONFIG_DIR` breaks macOS Keychain auth), stage a sliced UUID under `~/.claude/projects/<encoded-cwd>/` via `slice_session.py claude`, and run with `--resume <id> --fork-session --no-session-persistence --system-prompt-snapshot off` (the snapshot flag defaults to `on` and would silently reuse A's cached system prompt). Pipe the replay prompt on stdin when using `--mcp-config` (which is variadic), and clean up the staged file afterward via `slice_session.py cleanup`.
   - **Codex:** stage an isolated `CODEX_HOME` with a symlinked `auth.json` and variant `AGENTS.md` / `skills/` / `config.toml` via `slice_session.py codex`, then run `codex exec fork <id>`.
2. **Sandbox side effects invisibly.** Keep the exact tool names, paths, and realistic responses so the agent never notices a mock or changes behavior:
   - **Repos and files:** run in a detached git worktree or temp clone at the pre-incident commit (or inside a container mounting temp copies at the real paths when absolute paths appear in the transcript).
   - **MCP tools:** pass `--strict-mcp-config --mcp-config <config.json>` pointing at [scripts/mock_mcp.py](scripts/mock_mcp.py) with a fixture that exposes the exact real tool names, serves historical read outputs, and logs every write call to JSONL.
   - **Side-effecting CLIs** (pushes, deploys, external CLIs): prepend a temp `bin/` directory to `PATH` with tiny shims that log the command and exit 0 with realistic output.
3. **Reproduce the original failure with A first** on every model you will test. If A doesn't fail on a model, testing B there proves nothing: drop that model, or make the replay closer to the original.
4. **Test B from cheapest to most expensive** within a family (the user usually sets the upper intelligence boundary; medium effort unless specified otherwise). Move a variant up to the next model only once it passes on the cheaper one.
   - **Hooks:** test `PreToolUse` / `Stop` hooks directly by passing Variant A vs. Variant B `--settings <hooks.json>` with `--output-format stream-json --include-hook-events`.
   - **Multi-agent cascades:** replay both stages when a failure spans parent and child (capture the parent's generated brief/prompt, then feed it to the child).
5. **Run A and B in fresh, isolated runs** on the same model and effort as production (or lower if the user asked). When results vary, run multiple trials of each; keep the user updated if token usage climbs.
6. **Report** using the HTML format below: open with the A vs. B inline word diff, model/effort, trial counts per variant, control results, and verdict, then present every case verbatim.

Very important:
- **Check false positives and overfitting.** The change must stay a general rule. Pair the failure replay with at least one control case where the new rule or hook should *not* fire (and unrelated cases when feasible); a B that fixes one case by triggering false positives elsewhere loses.
- **Don't give the test away.** The tested runs must not learn they are being tested, what is being compared, or what the expected outcome is. Present the situation exactly as the real agent saw it—no hints, no mention of the prior failure, and no paths or tool errors that expose the harness.

## Report format

Render the report as an HTML view (using the harness's inline HTML renderer such as `html_render`, or a saved self-contained `.html` file if none exists), with `<del>`/`<ins>` inline word diffs for prose edits (`~~removed~~ **added**` in Markdown fallback).

Present every test case (including controls) in causal order with verbatim artifacts—actual drafts, replies, hook messages, or tool/command calls rather than summaries—and drop empty or unchanged blocks so passes, misses, and regressions stand out at a glance:

- **Prompt, skill, or rule edit (A vs. B):**
  1. **Ask** *(triggering user request; include key prior context if sliced mid-session, or the starting text if the task edits a file)*
  2. **Old (A)** — actual draft, reply, or tool/command trace
  3. **New (B)** — actual draft, reply, or tool/command trace *(or inline word diff against A for prose edits; if identical to A, write `unchanged` rather than duplicating the text)*
  - *Multi-agent cascades:* show **Parent brief** → **Child outcome** under Old (A) and New (B).
- **Hook (critic, nudge, `Stop`, or allow/block gate):**
  1. **Ask**
  2. **OG draft** *(or attempted tool call / handback)*
  3. **Message to agent from critic / hook** *(omit completely if none / allowed)*
  4. **Final draft / action** *(omit completely if hook didn't fire or had no rewrite loop)*
  - *Hook edit (A vs. B):* show A and B for steps 3–4.

Cross-cutting conventions:
- **Controls:** use the same per-case layout, labeled as a control, so `unchanged` B output or omitted hook stages make passes obvious and regressions or false positives impossible to miss.
- **Multiple trials:** when trials diverge, show each distinct outcome with its count (e.g., `2/3`, `1/3`).
