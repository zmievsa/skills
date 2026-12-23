# SwarmClaude Pre-Workflow Guardrail Diagnostics

`haiku-swarm` checks that `SwarmClaude` and T3 workflows are configured, then runs a 1-turn canary on `SwarmClaude` before spawning any swarm workers. It stops the run if:
- `SwarmClaude` is missing, disabled, or fails to start, or T3 workflows aren't enabled/linked, or
- First-turn startup tokens exceed the ceiling (default **22k**; expected baseline is **~14k**), or
- Any 1-hour cache writes occur (`ephemeral_1h_input_tokens > 0`; expected **0** because `SwarmClaude` uses 5-minute caching).

**Never fall back to regular Claude/Haiku.** Figure out what's missing or changed and fix it first, then re-run.

**Why this matters:** Claude Haiku 5.5 bills an entire request at **5x** (including cache reads and writes) once total prompt tokens exceed **100k**. A bloated startup baseline (~45k untrimmed) eats nearly half the 100k budget before a worker reads a single line, and 1-hour caching wastes money on short-lived swarm workers.

## Step 1: Check `SwarmClaude` and Workflows in `~/.t3/userdata/settings.json`

Verify `providerInstances.SwarmClaude` exists and is enabled, `workflowsEnabled` is `true`, and `~/.t3/workflows/haiku-swarm.ts` is symlinked:

```bash
jq '{workflowsEnabled, SwarmClaude: .providerInstances.SwarmClaude}' ~/.t3/userdata/settings.json
ls -la ~/.t3/workflows/haiku-swarm.ts
```

- If `haiku-swarm.ts` is missing in `~/.t3/workflows/`:
  ```bash
  mkdir -p ~/.t3/workflows && ln -sf ~/.agents/skills/swarm/haiku-swarm.ts ~/.t3/workflows/haiku-swarm.ts
  ```
- If `workflowsEnabled` is not `true`: enable **Settings → Labs → Workflows** (or set `"workflowsEnabled": true` in `~/.t3/userdata/settings.json` and check that `t3 workflow list` succeeds).
- If `providerInstances.SwarmClaude` is missing or disabled: back up `~/.t3/userdata/settings.json` and add the entry below (T3 reloads `settings.json` live, without a restart; verify with `orchestrator_capabilities(search: "SwarmClaude")`).

Expected `providerInstances.SwarmClaude` entry (with `claude-haiku-5-5`, `claude-sonnet-5-6`, and `claude-opus-5-6` unhidden in `providerModelPreferences.SwarmClaude.hiddenModels`):

```json
{
  "driver": "claudeAgent",
  "displayName": "SwarmClaude",
  "enabled": true,
  "usageAccess": "allowed",
  "config": {
    "customModels": [],
    "launchArgs": "--no-chrome --strict-mcp-config --mcp-config '{\"mcpServers\":{}}' --disable-slash-commands --tools Read,Write,Bash,ToolSearch,WebFetch,WebSearch --settings '{\"skillOverrides\":{\"anthropic-skills:chrome-browser\":\"off\",\"anthropic-skills:computer-use\":\"off\",\"anthropic-skills:built-in-browser\":\"off\",\"claude-in-chrome\":\"off\"},\"promptCacheTtl\":\"5m\",\"env\":{\"ENABLE_CLAUDEAI_MCP_SERVERS\":\"false\"}}'"
  }
}
```

Key flags to check:
- `--tools` **must** include `ToolSearch`. Omitting `ToolSearch` causes Claude Code to load every deferred tool upfront (~190k tokens).
- `--strict-mcp-config` plus `env.ENABLE_CLAUDEAI_MCP_SERVERS="false"` drop all claude.ai connectors and local MCP servers (add only lightweight MCP servers you specifically need inside `mcpServers`, or leave it `{}` for minimum startup tokens).
- `--disable-slash-commands` drops the skill list (~6–7k tokens).
- `promptCacheTtl: "5m"` prevents 1-hour cache writes.

## Step 2: Diagnose what grew (if `settings.json` looks intact)

1. **Inspect the canary's Claude session JSONL** (path printed by the guardrail):
   ```bash
   jq -c 'select(.type=="assistant" and .message.usage) | .message.usage | {in:.input_tokens, cc:.cache_creation_input_tokens, cr:.cache_read_input_tokens, c5m:.cache_creation.ephemeral_5m_input_tokens, c1h:.cache_creation.ephemeral_1h_input_tokens}' <CANARY_JSONL>
   ```
2. **Break down Claude Code's startup context** using `SwarmClaude`'s exact launch args:
   ```bash
   claude -p "/context" --model claude-haiku-5-5 <launchArgs from settings.json>
   ```
   Look at which category jumped:
   - **MCP tools / MCP server instructions:** a Claude Code update may have renamed `ENABLE_CLAUDEAI_MCP_SERVERS` or `--strict-mcp-config`, or T3 injected new MCP servers.
   - **Skills:** `--disable-slash-commands` stopped suppressing synced/built-in skills.
   - **Memory files:** `~/.claude/CLAUDE.md` or `~/.codex/AGENTS.md` grew significantly.
   - **System prompt / T3 overhead:** compare CLI `/context` total (~7–8k) against the canary's billed tokens (~14k in T3). If the gap grew sharply, T3 Code added larger orchestration instructions or more eager tools.
   - **1h cache writes > 0:** Claude Code may have changed `promptCacheTtl`; check `FORCE_PROMPT_CACHING_5M=1` or `CLAUDE_CODE_PROMPT_CACHE_TTL=5m` in `settings.env`.

## Step 3: Fix and re-run

1. Back up `~/.t3/userdata/settings.json` next to itself before editing, then update `providerInstances.SwarmClaude` atomically (`jq ... > tmp && mv tmp settings.json`). T3 reloads `settings.json` live without a restart.
2. If the startup increase is irreducible (e.g. T3 itself grew permanently), adjust `maxStartupTokens` in `haiku-swarm.ts` and lower the batch token target/cap in `SKILL.md` by the same amount so workers stay comfortably below 80k median/average and never cross 100k.
3. Re-run the swarm command. The pre-workflow guardrail will verify the fix automatically before spawning any workers.
