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
6. **Report** what differed, recorded tool/hook events, trial counts per variant, and the verdict.

Very important:
- **Check false positives and overfitting.** The change must stay a general rule. Pair the failure replay with at least one control case where the new rule or hook should *not* fire (and unrelated cases when feasible); a B that fixes one case by triggering false positives elsewhere loses.
- **Don't give the test away.** The tested runs must not learn they are being tested, what is being compared, or what the expected outcome is. Present the situation exactly as the real agent saw it—no hints, no mention of the prior failure, and no paths or tool errors that expose the harness.
