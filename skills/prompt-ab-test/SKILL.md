---
name: prompt-ab-test
description: Use when A/B testing models, prompts, skills, rules, or hooks by replaying a real conversation turn with matched prior context (only when the user asks for it).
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
4. **Test 3–5 B wordings from cheapest to most expensive** within a family (the user usually sets the upper intelligence boundary; medium effort unless specified otherwise). Run all of them on the cheapest model, then move only the passing variants up to the next model. If every variant fails, write the next round from their failure traces, up to 3 rounds.
   - **Hooks:** test `PreToolUse` / `Stop` hooks directly by passing Variant A vs. Variant B `--settings <hooks.json>` with `--output-format stream-json --include-hook-events`.
   - **Multi-agent cascades:** replay both stages when a failure spans parent and child (capture the parent's generated brief/prompt, then feed it to the child).
5. **Run A and B in fresh, isolated runs** on the same model and effort as production (or lower if the user asked). When results vary, run multiple trials of each; keep the user updated if token usage climbs.
6. **Report** as a scannable HTML view using the format below.

Very important:
- **Check false positives and overfitting.** The change must stay a general rule. Pair the failure replay with at least one control case where the new rule or hook should *not* fire (and unrelated cases when feasible); a B that fixes one case by triggering false positives elsewhere loses.
- **Don't give the test away.** The tested runs must not learn they are being tested, what is being compared, or what the expected outcome is. Present the situation exactly as the real agent saw it—no hints, no mention of the prior failure, and no paths or tool errors that expose the harness.
- **Review each round's variants for overfitting before running them.** Run one Sonnet subagent at medium effort with the prompt in [overfit-reviewer.md](overfit-reviewer.md), every variant's diff against A, and the cases they will be tested on; revise or drop the variants it flags.

## Report format

Render the report as a clean, scannable HTML view (using the harness's inline HTML renderer such as `html_render`, or a saved self-contained `.html` file if none exists). Keep the HTML free of prose essays or long caveats—put any brief takeaway or next-step question in the text reply below it.

Structure:
1. **Compact top header:**
   - **Changed words only** as an inline `<del>`/`<ins>` word diff (`~~removed~~ **added**` in Markdown fallback)—don't dump unchanged surrounding paragraphs.
   - **One-row metric strip:** model/effort, trials, and target and control pass/fail per case and per variant.
2. **One card per case (controls included)** with a short title and a top-right status pill (e.g. `FIXED`, `UNCHANGED`, `CAUGHT → REWRITTEN`, `MISSED`, `CLEAN · ALLOWED`), containing only color-coded stacked blocks (blue for Ask, red/muted for Old/OG bad, amber for Hook message, green for New/Final/clean) in readable body font—no explanatory commentary inside cards:
   - **Prompt, skill, or rule edit (A vs. B):**
     1. **ASK** *(triggering user request; include prior context or starting text only if needed)*
     2. **OLD (A)** — actual draft, reply, or concise tool/action trace
     3. **NEW (B)** — actual draft, reply, or concise tool/action trace, one block per variant (B1, B2, …) *(if identical to A, write `unchanged` rather than duplicating)*
     - *Multi-agent cascades:* show **Parent brief** → **Child outcome** under Old (A) and New (B).
   - **Hook (critic, nudge, `Stop`, or allow/block gate):**
     1. **ASK**
     2. **OG DRAFT** *(or attempted tool call / handback)*
     3. **MESSAGE TO AGENT** *(omit completely if hook didn't fire)*
     4. **FINAL DRAFT** *(omit completely if hook didn't fire or had no rewrite loop)*
     - *Hook edit (A vs. B):* show A and B for steps 3–4.
   - **Diverging trials:** when trials of a variant differ, label each distinct outcome with its count (e.g. `2/3`, `1/3`).
