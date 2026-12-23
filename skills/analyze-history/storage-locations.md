# Where Agent History Lives

Search Codex, Claude, Antigravity, and T3 Code history unless the user names one. A task often starts in one agent and continues in another.

## Codex

- Transcripts: `~/.codex/sessions/YYYY/MM/DD/rollout-<timestamp>-<thread-id>.jsonl` and `~/.codex/archived_sessions/` — **most older/archived rollouts are Zstandard-compressed (`.jsonl.zst`)**, not plain `.jsonl` (Python 3.14+ has `from compression import zstd`, or use `zstd -dc`).
- Session ID: authoritative in `session_meta.payload.id` (matches T3 `nativeThreadRef.nativeId`), with the UUID in the filename as fallback.
- Record types: `response_item` (`message`, `function_call`/`function_call_output`, `custom_tool_call`/`custom_tool_call_output`, `mcp_tool_call`, `web_search_call`) and `event_msg` `item_completed` (`UserMessage`, `AgentMessage`, `Extension`, `WebSearch`, `McpToolCall`, `CommandExecution`).
- Prompt index: `~/.codex/history.jsonl` (`session_id`, `ts`, `text`).
- Thread titles: `~/.codex/session_index.jsonl` (`id`, `thread_name`).

## Claude

- Transcripts: `~/.claude/projects/<encoded-cwd>/<session-id>.jsonl`. `<encoded-cwd>` is the working directory with `/` and `.` replaced by `-`, e.g. `/Users/me/.agents` -> `-Users-me--agents`.
- Records are linked by `uuid` -> `parentUuid`. Useful fields: `type` (`user`, `assistant`, `system`, `attachment`, `custom-title`, ...), `timestamp`, `cwd`, `gitBranch`, `entrypoint` (`cli`, `claude-desktop`). Tool calls are `tool_use` blocks in `assistant` messages; their outputs are `tool_result` blocks in the next `user` record, with the structured result in `toolUseResult`.
- Subagents: `<session-id>/subagents/agent-<id>.jsonl` with `agent-<id>.meta.json` (`agentType`, `description`, `toolUseId` of the spawning call). Subagent records have `isSidechain: true`.
- Session title: `custom-title` records or `<session-id>/custom-title.json`. A fork is a new session id whose title usually ends in `(fork N)`.
- Prompt index: `~/.claude/history.jsonl` (`display`, `timestamp`, `project`, `sessionId`). Covers terminal sessions only.
- Desktop app Code tab sessions are missing from that index. Their metadata lives in `~/Library/Application Support/Claude/claude-code-sessions/<account>/<org>/local_<id>.json` (macOS): `title`, `cwd`, `cliSessionId` (the transcript id under `~/.claude/projects/`), and `priorCliSessionIds` when resumed into a new transcript.
- Cowork sessions run in a VM and are stored in `~/Library/Application Support/Claude/local-agent-mode-sessions/<account>/<org>/local_<id>/` (macOS): `audit.jsonl` holds the conversation (same `user`/`assistant` record shape as Claude Code), `.claude/projects/` the CLI transcript, and `uploads/` and `outputs/` the files. Metadata is in the sibling `local_<id>.json`.
- Edited-file snapshots: `~/.claude/file-history/<session-id>/`. Plans: `~/.claude/plans/`.

## Antigravity

- Transcripts: `transcript.jsonl` (compact) and `transcript_full.jsonl` under `~/.t3/userdata/providers/antigravity/**/brain/<conv-id>/.system_generated/logs/` (T3-hosted) and `~/.gemini/antigravity*/**/brain/<conv-id>/.system_generated/logs/` (standalone).
- **Important:** T3's `statev2.sqlite` does **not** record Antigravity's native `search_web` calls in `orchestration_v2_projection_turn_items`. Always prefer `transcript.jsonl` over T3 SQLite for Antigravity threads.
- Mapping to T3: `<conv-id>` matches `orchestration_v2_projection_provider_threads.payload_json` -> `nativeThreadRef.nativeId` (where `provider='antigravity'`).
- Record types: `USER_INPUT` (when hosted in T3, user text is inside `<user_request>...</user_request>`), `PLANNER_RESPONSE` (`model`, `content`, `tool_calls`), and `GENERIC` (tool results). Older standalone conversations without `transcript.jsonl` may only exist as `.pb` protobuf files.

## T3 Code

- T3 Code runs the normal Codex, Claude, and Antigravity agents, so their raw transcripts live in the locations above. Codex rollouts have `"originator":"T3 Code"` in `session_meta`. Claude transcripts have `"entrypoint":"sdk-ts"`.
- Thread titles, projects and the link to transcripts are in `~/.t3/userdata/statev2.sqlite`. Open it read-only. `orchestration_v2_projection_threads` has `thread_id`, `title` and `project_id`. `orchestration_v2_projection_provider_threads.payload_json` has `nativeThreadRef.nativeId`, which is the Claude session id, Codex thread id, or Antigravity conversation id. `projection_projects` maps `project_id` to `title` and `workspace_root`.
- Scratch threads run in `~/.t3/scratch/<date>-<slug>-<last 8 chars of thread_id>/`. Worktree threads run in `~/.t3/worktrees/<repo>/`.
