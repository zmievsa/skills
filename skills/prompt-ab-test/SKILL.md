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
6. **Report** using the format below: open with the A vs. B diff (inline word diff for prose), model/effort, trial counts per variant, control results, and verdict, then present each case verbatim.

Very important:
- **Check false positives and overfitting.** The change must stay a general rule. Pair the failure replay with at least one control case where the new rule or hook should *not* fire (and unrelated cases when feasible); a B that fixes one case by triggering false positives elsewhere loses.
- **Don't give the test away.** The tested runs must not learn they are being tested, what is being compared, or what the expected outcome is. Present the situation exactly as the real agent saw it—no hints, no mention of the prior failure, and no paths or tool errors that expose the harness.

## Report format

Present every test case (including controls) in causal order with verbatim artifacts—actual drafts, hook messages, or tool/command traces rather than summaries—and omit empty or unchanged stages so misses and passes stand out immediately:

- **Nudge / critic / `Stop` hook** (hook fires and the agent reacts):
  1. **Ask** *(triggering user request, plus key prior context if mid-session)*
  2. **OG draft** *(or proposed edit / intercepted action / handback)*
  3. **Message to agent from critic / hook** *(skip if none)*
  4. **Final draft** *(skip if missed by hook; when A/B-ing two hook versions, show A and B for steps 3–4)*
- **Prompt, skill, or rule edit** (A vs. B, no hook):
  1. **Ask** *(plus the existing text if the task edits a file)*
  2. **Variant A (old)** — actual draft, reply, or tool/command calls
  3. **Variant B (new)** — actual draft, reply, or tool/command calls *(or inline word diff against A; skip if identical)*
- **Allow / block hook** (deterministic gate, no rewrite step):
  1. **Ask**
  2. **Attempted action** *(tool call, command, or edit diff)*
  3. **Hook verdict** *(allow / block + exact message; show A vs. B when editing the hook)*
- **Multi-agent cascade** (parent brief → child execution):
  1. **Ask**
  2. **Parent brief** *(A vs. B, or inline word diff)*
  3. **Child outcome** *(A vs. B — actual tool calls or output)*

Cross-cutting conventions:
- **Controls:** use the same per-case layout labeled as a control; skipped hook messages or unchanged outputs make passes obvious and false positives impossible to miss.
- **Multiple trials:** when trials diverge, show each distinct outcome with its count (e.g., `2/3`, `1/3`).
- **Rendering:** prefer inline word diffs for prose edits; render an HTML page when the harness supports it (otherwise Markdown) for multi-case or side-by-side comparisons.
