import { existsSync, mkdirSync, readdirSync, readFileSync, statSync } from "node:fs";
import { homedir } from "node:os";
import { dirname, join } from "node:path";
import { DatabaseSync } from "node:sqlite";

const INSTANCE_ID = "SwarmClaude";
const DEFAULT_MODEL = "claude-haiku-5-5";
const DEFAULT_EFFORT = "high";
const DEFAULT_MAX_BATCH_TOKENS = 35_000;
const DEFAULT_MAX_STARTUP_TOKENS = 22_000;
const DEFAULT_CONCURRENCY = 20;
// Real agent transcripts (JSON, URLs, non-ASCII, Read line prefixes) measured ~2.2 UTF-8 bytes/token.
const CONSERVATIVE_BYTES_PER_TOKEN = 2.2;
const DIAGNOSTICS_DOC = join(homedir(), ".agents", "skills", "swarm", "swarmclaude-diagnostics.md");

const BatchItem = Schema.Struct({
  id: Schema.String,
  inputFile: Schema.String,
  outputFile: Schema.optional(Schema.String),
  extraContext: Schema.optional(Schema.String),
});

const SwarmPayload = Schema.Struct({
  title: Schema.String,
  project: Schema.String,
  instructionsFile: Schema.String,
  batches: Schema.Array(BatchItem),
  environment: Schema.optional(Schema.String),
  model: Schema.optional(Schema.String),
  effort: Schema.optional(Schema.String),
  maxBatchTokens: Schema.optional(Schema.Number),
  maxStartupTokens: Schema.optional(Schema.Number),
  require5mCache: Schema.optional(Schema.Boolean),
  concurrency: Schema.optional(Schema.Number),
  skipCanary: Schema.optional(Schema.Boolean),
});

const CanaryReply = Schema.Struct({
  ok: Schema.Boolean,
});

const WorkerReply = Schema.Struct({
  batchId: Schema.String,
  summary: Schema.String,
  outputFile: Schema.optional(Schema.String),
  flaggedCount: Schema.optional(Schema.Number),
});

const BatchValidation = Schema.Struct({
  ok: Schema.Boolean,
  problems: Schema.Array(Schema.String),
  instructionsTokensEst: Schema.Number,
  instructionsText: Schema.NullOr(Schema.String),
  batchEstimates: Schema.Array(
    Schema.Struct({
      id: Schema.String,
      chars: Schema.Number,
      estTokens: Schema.Number,
    }),
  ),
});

const SessionUsage = Schema.Struct({
  found: Schema.Boolean,
  sessionPath: Schema.NullOr(Schema.String),
  turns: Schema.Number,
  startupTokens: Schema.Number,
  peakPromptTokens: Schema.Number,
  cache5mTokens: Schema.Number,
  cache1hTokens: Schema.Number,
  error: Schema.NullOr(Schema.String),
});

const RemotePreflightReply = Schema.Struct({
  canaryFound: Schema.Boolean,
  sessionPath: Schema.NullOr(Schema.String),
  startupTokens: Schema.Number,
  cache5mTokens: Schema.Number,
  cache1hTokens: Schema.Number,
  canaryError: Schema.NullOr(Schema.String),
  batchProblems: Schema.Array(Schema.String),
});

const StatsSchema = Schema.Struct({
  workerCount: Schema.Number,
  measuredCount: Schema.Number,
  medianPeakTokens: Schema.Number,
  avgPeakTokens: Schema.Number,
  maxPeakTokens: Schema.Number,
  minPeakTokens: Schema.Number,
  over80kCount: Schema.Number,
  over100kCount: Schema.Number,
  totalCache5mTokens: Schema.Number,
  totalCache1hTokens: Schema.Number,
  perWorker: Schema.Array(
    Schema.Struct({
      batchId: Schema.String,
      threadId: Schema.NullOr(Schema.String),
      turns: Schema.Number,
      startupTokens: Schema.Number,
      peakPromptTokens: Schema.Number,
      cache5mTokens: Schema.Number,
      cache1hTokens: Schema.Number,
    }),
  ),
});

const RemoteFinalizeReply = Schema.Struct({
  outputErrors: Schema.Array(Schema.Struct({ batchId: Schema.String, error: Schema.String })),
  stats: StatsSchema,
});

function t3Home(): string {
  return process.env.T3CODE_HOME ?? join(homedir(), ".t3");
}

function findClaudeSessionForThread(threadId: string): { sessionId: string | null; sessionPath: string | null; error: string | null } {
  const dbPath = join(t3Home(), "userdata", "statev2.sqlite");
  if (!existsSync(dbPath)) {
    return { sessionId: null, sessionPath: null, error: `T3 SQLite DB not found at ${dbPath}` };
  }
  let sessionId: string | null = null;
  let cwd: string | null = null;
  const db = new DatabaseSync(dbPath, { readOnly: true });
  try {
    const pt = db
      .prepare("SELECT payload_json FROM orchestration_v2_projection_provider_threads WHERE thread_id = ? ORDER BY rowid DESC LIMIT 1")
      .get(threadId) as { payload_json?: string } | undefined;
    if (pt?.payload_json) {
      const parsed = JSON.parse(pt.payload_json) as { nativeThreadRef?: { nativeId?: string } };
      sessionId = parsed.nativeThreadRef?.nativeId ?? null;
    }
    const ps = db
      .prepare("SELECT payload_json FROM orchestration_v2_projection_provider_sessions WHERE thread_id = ? ORDER BY rowid DESC LIMIT 1")
      .get(threadId) as { payload_json?: string } | undefined;
    if (ps?.payload_json) {
      const parsed = JSON.parse(ps.payload_json) as { cwd?: string };
      cwd = parsed.cwd ?? null;
    }
  } finally {
    db.close();
  }

  if (!sessionId) {
    return { sessionId: null, sessionPath: null, error: `No native Claude session ID found in statev2.sqlite for ${threadId}` };
  }

  const projectsDir = join(homedir(), ".claude", "projects");
  if (cwd) {
    const encoded = cwd.replace(/[/.]/g, "-");
    const direct = join(projectsDir, encoded, `${sessionId}.jsonl`);
    if (existsSync(direct)) {
      return { sessionId, sessionPath: direct, error: null };
    }
  }

  if (existsSync(projectsDir)) {
    for (const entry of readdirSync(projectsDir)) {
      const candidate = join(projectsDir, entry, `${sessionId}.jsonl`);
      if (existsSync(candidate)) {
        return { sessionId, sessionPath: candidate, error: null };
      }
    }
  }

  return { sessionId, sessionPath: null, error: `Claude session file ${sessionId}.jsonl not found under ${projectsDir}` };
}

function readUsageFromJsonl(sessionPath: string): {
  turns: number;
  startupTokens: number;
  peakPromptTokens: number;
  cache5mTokens: number;
  cache1hTokens: number;
} {
  const byMsgId = new Map<string, { prompt: number; c5m: number; c1h: number }>();
  const order: string[] = [];
  const raw = readFileSync(sessionPath, "utf8");
  for (const line of raw.split("\n")) {
    if (!line || !line.includes('"assistant"')) continue;
    let rec: {
      type?: string;
      uuid?: string;
      message?: {
        id?: string;
        usage?: {
          input_tokens?: number;
          cache_read_input_tokens?: number;
          cache_creation_input_tokens?: number;
          cache_creation?: {
            ephemeral_5m_input_tokens?: number;
            ephemeral_1h_input_tokens?: number;
          };
        };
      };
    };
    try {
      rec = JSON.parse(line);
    } catch {
      continue;
    }
    if (rec.type !== "assistant" || !rec.message?.usage) continue;
    const u = rec.message.usage;
    const prompt = (u.input_tokens ?? 0) + (u.cache_read_input_tokens ?? 0) + (u.cache_creation_input_tokens ?? 0);
    const c5m = u.cache_creation?.ephemeral_5m_input_tokens ?? 0;
    const c1h = u.cache_creation?.ephemeral_1h_input_tokens ?? 0;
    const key = rec.message.id ?? rec.uuid ?? `line-${order.length}`;
    if (!byMsgId.has(key)) order.push(key);
    byMsgId.set(key, { prompt, c5m, c1h });
  }

  let startupTokens = 0;
  let peakPromptTokens = 0;
  let cache5mTokens = 0;
  let cache1hTokens = 0;
  for (let i = 0; i < order.length; i++) {
    const item = byMsgId.get(order[i]!)!;
    if (i === 0) startupTokens = item.prompt;
    if (item.prompt > peakPromptTokens) peakPromptTokens = item.prompt;
    cache5mTokens += item.c5m;
    cache1hTokens += item.c1h;
  }

  return {
    turns: order.length,
    startupTokens,
    peakPromptTokens,
    cache5mTokens,
    cache1hTokens,
  };
}

async function readThreadUsageWithRetry(threadId: string) {
  let lastError: string | null = null;
  for (let attempt = 0; attempt < 10; attempt++) {
    const found = findClaudeSessionForThread(threadId);
    if (found.sessionPath) {
      const usage = readUsageFromJsonl(found.sessionPath);
      if (usage.turns > 0) {
        return {
          found: true,
          sessionPath: found.sessionPath,
          ...usage,
          error: null,
        };
      }
      lastError = `Session JSONL ${found.sessionPath} has no assistant usage records yet`;
    } else {
      lastError = found.error;
    }
    await new Promise((r) => setTimeout(r, 300));
  }
  return {
    found: false,
    sessionPath: null,
    turns: 0,
    startupTokens: 0,
    peakPromptTokens: 0,
    cache5mTokens: 0,
    cache1hTokens: 0,
    error: lastError ?? "Unknown error reading session usage",
  };
}

function median(values: number[]): number {
  if (values.length === 0) return 0;
  const sorted = [...values].sort((a, b) => a - b);
  const mid = Math.floor(sorted.length / 2);
  return sorted.length % 2 === 1 ? sorted[mid]! : Math.round((sorted[mid - 1]! + sorted[mid]!) / 2);
}

function buildWorkerBrief(
  instructionsFile: string,
  instructionsText: string | null,
  batch: { id: string; inputFile: string; outputFile?: string; extraContext?: string },
): string {
  // Keep all worker-invariant text at the very start so Anthropic prompt caching shares
  // the system prompt + tools + shared instructions prefix across every worker in the swarm.
  const lines: string[] = [
    "You are a classification/reading worker in a parallel batch swarm.",
    "Do not start subagents or run unnecessary shell commands. Do NOT read any batch files other than your single assigned input file. If Read truncates the batch file, read the remaining lines in chunks using offset and limit until you reach the end — never skip the tail. If a tool fails, retry once; if permanently blocked, report the exact error in your summary.",
  ];
  if (instructionsText !== null) {
    lines.push(
      "",
      "=== SHARED INSTRUCTIONS ===",
      instructionsText.trimEnd(),
      "=== END SHARED INSTRUCTIONS ===",
      "",
      `Your assigned batch is "${batch.id}".`,
      "Follow these steps in order:",
      `1. Read ALL of your single assigned batch file: ${batch.inputFile}`,
    );
  } else {
    lines.push(
      "",
      `Your assigned batch is "${batch.id}".`,
      "Follow these steps in order:",
      `1. Read the shared instructions file: ${instructionsFile}`,
      `2. Read ALL of your single assigned batch file: ${batch.inputFile}`,
    );
  }
  const nextStep = instructionsText !== null ? 2 : 3;
  if (batch.extraContext) {
    lines.push(`   - Extra context for this batch: ${batch.extraContext}`);
  }
  if (batch.outputFile) {
    lines.push(
      `${nextStep}. Write your full structured output directly to: ${batch.outputFile} using \`Write\` (never \`Edit\` — \`Edit\` is disabled in SwarmClaude; to revise the file, overwrite it with \`Write\`). Its parent directory already exists; no mkdir needed. Make sure JSON is strictly valid.`,
      `${nextStep + 1}. Call \`mcp__t3-code__t3_submit_output\` (exact lowercase name) with a single tool argument \`json\` whose string value is \`{"batchId":"${batch.id}","summary":"<1-2 line summary>","outputFile":"${batch.outputFile}","flaggedCount":0}\` (do not nest another \`{"json":...}\` wrapper and do not pass batchId/summary/outputFile/flaggedCount as separate tool arguments).`,
    );
  } else {
    lines.push(
      `${nextStep}. Call \`mcp__t3-code__t3_submit_output\` (exact lowercase name) with a single tool argument \`json\` whose string value is \`{"batchId":"${batch.id}","summary":"<concise summary>","flaggedCount":0}\` (do not nest another \`{"json":...}\` wrapper and do not pass batchId/summary/flaggedCount as separate tool arguments).`,
    );
  }
  return lines.join("\n");
}

function buildRemotePreflightBrief(params: {
  canaryThreadId: string | null;
  instructionsFile: string;
  batches: ReadonlyArray<{ id: string; inputFile: string; outputFile?: string }>;
  maxBatchTokens: number;
}): string {
  const spec = JSON.stringify({
    canaryThreadId: params.canaryThreadId,
    instructionsFile: params.instructionsFile,
    batches: params.batches.map((b) => ({ id: b.id, inputFile: b.inputFile, outputFile: b.outputFile ?? null })),
    maxBatchTokens: params.maxBatchTokens,
    bytesPerToken: CONSERVATIVE_BYTES_PER_TOKEN,
  });
  const py = [
    "import json, math, os, sqlite3, time",
    "from pathlib import Path",
    `spec = json.loads(${JSON.stringify(spec)})`,
    "t3 = Path(os.environ.get('T3CODE_HOME') or Path.home() / '.t3')",
    "db_path = t3 / 'userdata' / 'statev2.sqlite'",
    "def read_usage(tid):",
    "  if not tid or not db_path.is_file(): return False, None, 0, 0, 0, f'missing db or tid ({tid})'",
    "  for _ in range(10):",
    "    conn = sqlite3.connect(f'file:{db_path}?mode=ro', uri=True)",
    "    try:",
    "      row = conn.execute('SELECT payload_json FROM orchestration_v2_projection_provider_threads WHERE thread_id=? ORDER BY rowid DESC LIMIT 1', (tid,)).fetchone()",
    "    finally: conn.close()",
    "    sid = (json.loads(row[0]).get('nativeThreadRef') or {}).get('nativeId') if row else None",
    "    if sid:",
    "      hits = list((Path.home() / '.claude' / 'projects').glob(f'*/{sid}.jsonl'))",
    "      if hits:",
    "        by_id, order = {}, []",
    "        for line in hits[0].read_text(encoding='utf-8', errors='replace').splitlines():",
    "          if '\"assistant\"' not in line: continue",
    "          try: rec = json.loads(line)",
    "          except Exception: continue",
    "          u = (rec.get('message') or {}).get('usage')",
    "          if rec.get('type') != 'assistant' or not u: continue",
    "          k = rec['message'].get('id') or rec.get('uuid') or str(len(order))",
    "          if k not in by_id: order.append(k)",
    "          cc = u.get('cache_creation') or {}",
    "          by_id[k] = (u.get('input_tokens',0)+u.get('cache_read_input_tokens',0)+u.get('cache_creation_input_tokens',0), cc.get('ephemeral_5m_input_tokens',0), cc.get('ephemeral_1h_input_tokens',0))",
    "        if order:",
    "          return True, str(hits[0]), by_id[order[0]][0], sum(v[1] for v in by_id.values()), sum(v[2] for v in by_id.values()), None",
    "    time.sleep(0.3)",
    "  return False, None, 0, 0, 0, f'no usage found for {tid}'",
    "cf, sp, st, c5, c1, ce = read_usage(spec['canaryThreadId'])",
    "probs = []",
    "inst = Path(spec['instructionsFile'])",
    "if not inst.is_file(): probs.append(f'Missing instructionsFile: {inst}')",
    "elif math.ceil(inst.stat().st_size / spec['bytesPerToken']) > 8000: probs.append(f'instructionsFile too large: {inst}')",
    "seen = set()",
    "for b in spec['batches']:",
    "  if b['id'] in seen: probs.append(f\"Duplicate batch id: {b['id']}\"); continue",
    "  seen.add(b['id'])",
    "  p = Path(b['inputFile'])",
    "  if not p.is_file(): probs.append(f\"Missing batch file ({b['id']}): {p}\"); continue",
    "  est = math.ceil(p.stat().st_size / spec['bytesPerToken'])",
    "  if est > spec['maxBatchTokens']: probs.append(f\"Batch {b['id']} exceeds maxBatchTokens (~{est} > {spec['maxBatchTokens']}): {p}\")",
    "  if b['outputFile']: Path(b['outputFile']).parent.mkdir(parents=True, exist_ok=True)",
    "print(json.dumps({'canaryFound': cf, 'sessionPath': sp, 'startupTokens': st, 'cache5mTokens': c5, 'cache1hTokens': c1, 'canaryError': ce, 'batchProblems': probs}))",
  ].join("\n");
  return [
    "Preflight check on this machine. Run this exact command once via Bash, then submit its exact JSON stdout via `t3_submit_output`:",
    "",
    "```bash",
    "uv run --no-project python - <<'PYEOF'",
    py,
    "PYEOF",
    "```",
  ].join("\n");
}

function buildRemoteFinalizeBrief(
  workers: ReadonlyArray<{ batchId: string; threadId: string | null; outputFile: string | null; done: boolean }>,
): string {
  const spec = JSON.stringify(workers);
  const py = [
    "import json, os, sqlite3, time",
    "from pathlib import Path",
    `workers = json.loads(${JSON.stringify(spec)})`,
    "t3 = Path(os.environ.get('T3CODE_HOME') or Path.home() / '.t3')",
    "db_path = t3 / 'userdata' / 'statev2.sqlite'",
    "def usage_for(tid):",
    "  if not tid or not db_path.is_file(): return (0,0,0,0,0)",
    "  for _ in range(5):",
    "    conn = sqlite3.connect(f'file:{db_path}?mode=ro', uri=True)",
    "    try:",
    "      row = conn.execute('SELECT payload_json FROM orchestration_v2_projection_provider_threads WHERE thread_id=? ORDER BY rowid DESC LIMIT 1', (tid,)).fetchone()",
    "    finally: conn.close()",
    "    sid = (json.loads(row[0]).get('nativeThreadRef') or {}).get('nativeId') if row else None",
    "    if sid:",
    "      hits = list((Path.home() / '.claude' / 'projects').glob(f'*/{sid}.jsonl'))",
    "      if hits:",
    "        by_id, order = {}, []",
    "        for line in hits[0].read_text(encoding='utf-8', errors='replace').splitlines():",
    "          if '\"assistant\"' not in line: continue",
    "          try: rec = json.loads(line)",
    "          except Exception: continue",
    "          u = (rec.get('message') or {}).get('usage')",
    "          if rec.get('type') != 'assistant' or not u: continue",
    "          k = rec['message'].get('id') or rec.get('uuid') or str(len(order))",
    "          if k not in by_id: order.append(k)",
    "          cc = u.get('cache_creation') or {}",
    "          by_id[k] = (u.get('input_tokens',0)+u.get('cache_read_input_tokens',0)+u.get('cache_creation_input_tokens',0), cc.get('ephemeral_5m_input_tokens',0), cc.get('ephemeral_1h_input_tokens',0))",
    "        if order:",
    "          ps = [by_id[k][0] for k in order]",
    "          return (len(order), ps[0], max(ps), sum(v[1] for v in by_id.values()), sum(v[2] for v in by_id.values()))",
    "    time.sleep(0.2)",
    "  return (0,0,0,0,0)",
    "out_errs, per = [], []",
    "for w in workers:",
    "  if w['done'] and w['outputFile']:",
    "    p = Path(w['outputFile'])",
    "    if not p.is_file(): out_errs.append({'batchId': w['batchId'], 'error': f'Missing outputFile: {p}'})",
    "    elif str(p).endswith('.json'):",
    "      try: json.loads(p.read_text(encoding='utf-8'))",
    "      except Exception as e: out_errs.append({'batchId': w['batchId'], 'error': f'Invalid JSON in {p}: {e}'})",
    "  turns, st, pk, c5, c1 = usage_for(w['threadId'])",
    "  per.append({'batchId': w['batchId'], 'threadId': w['threadId'], 'turns': turns, 'startupTokens': st, 'peakPromptTokens': pk, 'cache5mTokens': c5, 'cache1hTokens': c1})",
    "peaks = sorted(w['peakPromptTokens'] for w in per if w['peakPromptTokens'] > 0)",
    "med = (peaks[len(peaks)//2] if len(peaks)%2==1 else round((peaks[len(peaks)//2-1]+peaks[len(peaks)//2])/2)) if peaks else 0",
    "stats = {'workerCount': len(per), 'measuredCount': len(peaks), 'medianPeakTokens': med, 'avgPeakTokens': round(sum(peaks)/len(peaks)) if peaks else 0, 'maxPeakTokens': max(peaks) if peaks else 0, 'minPeakTokens': min(peaks) if peaks else 0, 'over80kCount': sum(p>=80000 for p in peaks), 'over100kCount': sum(p>100000 for p in peaks), 'totalCache5mTokens': sum(w['cache5mTokens'] for w in per), 'totalCache1hTokens': sum(w['cache1hTokens'] for w in per), 'perWorker': per}",
    "print(json.dumps({'outputErrors': out_errs, 'stats': stats}))",
  ].join("\n");
  return [
    "Finalize swarm stats on this machine. Run this exact command once via Bash, then submit its exact JSON stdout via `t3_submit_output`:",
    "",
    "```bash",
    "uv run --no-project python - <<'PYEOF'",
    py,
    "PYEOF",
    "```",
  ].join("\n");
}

export default T3.workflow(
  "haiku-swarm",
  {
    version: 1,
    payload: SwarmPayload,
  },
  (payload) =>
    Effect.gen(function* () {
      const instanceId = INSTANCE_ID;
      const model = payload.model ?? DEFAULT_MODEL;
      const effort = payload.effort ?? DEFAULT_EFFORT;
      const maxBatchTokens = payload.maxBatchTokens ?? DEFAULT_MAX_BATCH_TOKENS;
      const maxStartupTokens = payload.maxStartupTokens ?? DEFAULT_MAX_STARTUP_TOKENS;
      const require5mCache = payload.require5mCache ?? true;
      const concurrency = payload.concurrency ?? DEFAULT_CONCURRENCY;
      const remoteEnv = payload.environment;
      const envOpt = remoteEnv ? { environment: remoteEnv } : {};

      if (payload.batches.length === 0) {
        return yield* T3.stop("haiku-swarm received 0 batches; nothing to run.");
      }

      let canarySummary: {
        skipped: boolean;
        threadId: string | null;
        sessionPath: string | null;
        startupTokens: number;
        cache5mTokens: number;
        cache1hTokens: number;
      } = {
        skipped: true,
        threadId: null,
        sessionPath: null,
        startupTokens: 0,
        cache5mTokens: 0,
        cache1hTokens: 0,
      };

      let instructionsText: string | null = null;

      if (!remoteEnv) {
        // LOCAL MODE: Step 0 checks settings.json, Step 1 validates batches, Step 2 runs canary + local JSONL check.
        const instanceCheck = yield* T3.step(
          "check-swarmclaude-config",
          { returns: Schema.Struct({ ok: Schema.Boolean, reason: Schema.NullOr(Schema.String) }) },
          Effect.sync(() => {
            const settingsPath = join(t3Home(), "userdata", "settings.json");
            if (!existsSync(settingsPath)) {
              return { ok: false, reason: `T3 settings.json not found at ${settingsPath}` };
            }
            try {
              const parsed = JSON.parse(readFileSync(settingsPath, "utf8")) as {
                providerInstances?: Record<string, { enabled?: boolean }>;
              };
              const inst = parsed.providerInstances?.[instanceId];
              if (!inst) {
                return { ok: false, reason: `providerInstances.${instanceId} is missing in ${settingsPath}` };
              }
              if (inst.enabled === false) {
                return { ok: false, reason: `providerInstances.${instanceId} is disabled in ${settingsPath}` };
              }
              return { ok: true, reason: null };
            } catch (e) {
              return {
                ok: false,
                reason: `Could not parse ${settingsPath}: ${e instanceof Error ? e.message : String(e)}`,
              };
            }
          }),
        );

        if (!instanceCheck.ok) {
          return yield* T3.stop(
            [
              `GUARDRAIL FAILED — ${instanceId} is not available on this machine (do NOT fall back to regular Claude/Haiku):`,
              `- ${instanceCheck.reason}`,
              `Fix ${instanceId} first before running the swarm. Read the diagnostic and repair guide:`,
              DIAGNOSTICS_DOC,
            ].join("\n"),
          );
        }

        const validation = yield* T3.step(
          "validate-batches",
          { returns: BatchValidation },
          Effect.sync(() => {
            const problems: string[] = [];
            let instructionsTokensEst = 0;
            let loadedInstructions: string | null = null;
            if (!existsSync(payload.instructionsFile)) {
              problems.push(`Missing instructionsFile: ${payload.instructionsFile}`);
            } else {
              const instBytes = statSync(payload.instructionsFile).size;
              instructionsTokensEst = Math.ceil(instBytes / CONSERVATIVE_BYTES_PER_TOKEN);
              if (instructionsTokensEst > 8_000) {
                problems.push(
                  `instructionsFile is too large (~${instructionsTokensEst} est. tokens > 8000): ${payload.instructionsFile}`,
                );
              } else {
                loadedInstructions = readFileSync(payload.instructionsFile, "utf-8");
              }
            }

            const seenIds = new Set<string>();
            const batchEstimates: Array<{ id: string; chars: number; estTokens: number }> = [];
            for (const b of payload.batches) {
              if (seenIds.has(b.id)) {
                problems.push(`Duplicate batch id: ${b.id}`);
                continue;
              }
              seenIds.add(b.id);
              if (!existsSync(b.inputFile)) {
                problems.push(`Missing batch file (${b.id}): ${b.inputFile}`);
                continue;
              }
              const st = statSync(b.inputFile);
              if (!st.isFile()) {
                problems.push(`Batch input is not a file (${b.id}): ${b.inputFile}`);
                continue;
              }
              const bytes = st.size;
              const estTokens = Math.ceil(bytes / CONSERVATIVE_BYTES_PER_TOKEN);
              batchEstimates.push({ id: b.id, chars: bytes, estTokens });
              if (estTokens > maxBatchTokens) {
                problems.push(
                  `Batch ${b.id} exceeds maxBatchTokens (~${estTokens} est. tokens from ${bytes} bytes > ${maxBatchTokens}): ${b.inputFile}`,
                );
              }
              if (b.outputFile) {
                mkdirSync(dirname(b.outputFile), { recursive: true });
              }
            }
            return {
              ok: problems.length === 0,
              problems,
              instructionsTokensEst,
              instructionsText: problems.length === 0 ? loadedInstructions : null,
              batchEstimates,
            };
          }),
        );

        if (!validation.ok) {
          return yield* T3.stop(
            [
              `PREFLIGHT FAILED — rejected before spawning ${payload.batches.length} workers:`,
              ...validation.problems.slice(0, 20).map((p) => `- ${p}`),
              validation.problems.length > 20 ? `- ...and ${validation.problems.length - 20} more` : "",
              `Re-pack oversized batches to <= ${maxBatchTokens} est. tokens (target ~25k / ~55 KB) and re-run.`,
            ]
              .filter(Boolean)
              .join("\n"),
          );
        }

        instructionsText = validation.instructionsText;

        if (!payload.skipCanary) {
          const canary = yield* T3.agent.try("canary", {
            title: `${payload.title}: preflight canary`,
            project: payload.project,
            model: { instanceId, model, options: [{ id: "effort", value: "low" }] },
            brief: 'Preflight canary. Use no tools. Submit {"ok": true} via t3_submit_output and stop.',
            returns: CanaryReply,
          });

          if (canary.outcome !== "done") {
            return yield* T3.stop(
              [
                `GUARDRAIL FAILED — ${instanceId} preflight canary did not complete before spawning ${payload.batches.length} workers (do NOT fall back to regular Claude/Haiku).`,
                `- Reason: ${canary.reason}`,
                `Figure out why ${instanceId} failed and fix it first before re-running. Read the diagnostic guide:`,
                DIAGNOSTICS_DOC,
              ].join("\n"),
            );
          }

          const canaryUsage = yield* T3.step(
            "verify-canary",
            { returns: SessionUsage },
            Effect.promise(() => readThreadUsageWithRetry(canary.thread.threadId)),
          );

          const guardrailIssues: string[] = [];
          if (!canaryUsage.found) {
            guardrailIssues.push(`Could not read canary token usage: ${canaryUsage.error ?? "unknown error"}`);
          } else {
            if (canaryUsage.startupTokens > maxStartupTokens) {
              guardrailIssues.push(
                `Startup tokens drifted too high: ${canaryUsage.startupTokens} > ceiling ${maxStartupTokens} (expected ~14k).`,
              );
            }
            if (require5mCache && canaryUsage.cache1hTokens > 0) {
              guardrailIssues.push(
                `1-hour prompt cache was written (${canaryUsage.cache1hTokens} tokens; expected 0 — 5m TTL is broken or overridden).`,
              );
            }
          }

          if (guardrailIssues.length > 0) {
            return yield* T3.stop(
              [
                `GUARDRAIL FAILED — ${instanceId} preflight check rejected this run before spawning ${payload.batches.length} workers:`,
                ...guardrailIssues.map((i) => `- ${i}`),
                `- Canary thread: ${canary.thread.threadId}`,
                canaryUsage.sessionPath ? `- Canary session JSONL: ${canaryUsage.sessionPath}` : "",
                `Do NOT fall back to regular Claude/Haiku or proceed with the swarm until ${instanceId} is fixed. Read the diagnostic and repair guide:`,
                DIAGNOSTICS_DOC,
              ]
                .filter(Boolean)
                .join("\n"),
            );
          }

          canarySummary = {
            skipped: false,
            threadId: canary.thread.threadId,
            sessionPath: canaryUsage.sessionPath,
            startupTokens: canaryUsage.startupTokens,
            cache5mTokens: canaryUsage.cache5mTokens,
            cache1hTokens: canaryUsage.cache1hTokens,
          };
        }
      } else {
        // REMOTE MODE: run canary + 1-turn remote preflight check on the linked environment.
        let canaryThreadId: string | null = null;
        if (!payload.skipCanary) {
          const canary = yield* T3.agent.try("canary", {
            title: `${payload.title}: preflight canary (${remoteEnv})`,
            ...envOpt,
            project: payload.project,
            model: { instanceId, model, options: [{ id: "effort", value: "low" }] },
            brief: 'Preflight canary. Use no tools. Submit {"ok": true} via t3_submit_output and stop.',
            returns: CanaryReply,
          });
          if (canary.outcome !== "done") {
            return yield* T3.stop(
              [
                `GUARDRAIL FAILED — ${instanceId} is not available or failed on environment ${remoteEnv} before spawning ${payload.batches.length} workers (do NOT fall back to regular Claude/Haiku).`,
                `- Reason: ${canary.reason}`,
                `Fix ${instanceId} on environment ${remoteEnv} first. Read the diagnostic guide:`,
                DIAGNOSTICS_DOC,
              ].join("\n"),
            );
          }
          canaryThreadId = canary.thread.threadId;
        }

        const preflight = yield* T3.agent.try("remote-preflight", {
          title: `${payload.title}: remote preflight (${remoteEnv})`,
          ...envOpt,
          project: payload.project,
          model: { instanceId, model, options: [{ id: "effort", value: "low" }] },
          brief: buildRemotePreflightBrief({
            canaryThreadId,
            instructionsFile: payload.instructionsFile,
            batches: payload.batches,
            maxBatchTokens,
          }),
          returns: RemotePreflightReply,
        });

        if (preflight.outcome !== "done") {
          return yield* T3.stop(
            `GUARDRAIL FAILED — remote preflight check failed on ${remoteEnv}: ${preflight.reason}\nSee: ${DIAGNOSTICS_DOC}`,
          );
        }

        const pf = preflight.value;
        if (pf.batchProblems.length > 0) {
          return yield* T3.stop(
            [
              `PREFLIGHT FAILED on ${remoteEnv} — rejected before spawning ${payload.batches.length} workers:`,
              ...pf.batchProblems.slice(0, 20).map((p) => `- ${p}`),
              `Re-pack oversized batches to <= ${maxBatchTokens} est. tokens (target ~25k / ~55 KB) and re-run.`,
            ].join("\n"),
          );
        }

        if (!payload.skipCanary) {
          const guardrailIssues: string[] = [];
          if (!pf.canaryFound) {
            guardrailIssues.push(`Could not read remote canary token usage: ${pf.canaryError ?? "unknown error"}`);
          } else {
            if (pf.startupTokens > maxStartupTokens) {
              guardrailIssues.push(
                `Remote startup tokens drifted too high on ${remoteEnv}: ${pf.startupTokens} > ceiling ${maxStartupTokens} (expected ~14k).`,
              );
            }
            if (require5mCache && pf.cache1hTokens > 0) {
              guardrailIssues.push(
                `1-hour prompt cache was written on ${remoteEnv} (${pf.cache1hTokens} tokens; expected 0 — 5m TTL is broken or overridden).`,
              );
            }
          }
          if (guardrailIssues.length > 0) {
            return yield* T3.stop(
              [
                `GUARDRAIL FAILED — ${instanceId} on ${remoteEnv} rejected before spawning ${payload.batches.length} workers:`,
                ...guardrailIssues.map((i) => `- ${i}`),
                canaryThreadId ? `- Canary thread: ${canaryThreadId}` : "",
                pf.sessionPath ? `- Canary session JSONL: ${pf.sessionPath}` : "",
                `Do NOT fall back to regular Claude/Haiku. Fix ${instanceId} on ${remoteEnv} using:`,
                DIAGNOSTICS_DOC,
              ]
                .filter(Boolean)
                .join("\n"),
            );
          }
          canarySummary = {
            skipped: false,
            threadId: canaryThreadId,
            sessionPath: pf.sessionPath,
            startupTokens: pf.startupTokens,
            cache5mTokens: pf.cache5mTokens,
            cache1hTokens: pf.cache1hTokens,
          };
        }
      }

      // Fan out all batch workers in parallel on SwarmClaude (local or remote).
      const outcomes = yield* Effect.all(
        payload.batches.map((b) =>
          T3.agent.try(`batch-${b.id}`, {
            title: `${payload.title}: ${b.id}`,
            ...envOpt,
            project: payload.project,
            model: {
              instanceId,
              model,
              options: [{ id: "effort", value: effort }],
            },
            brief: buildWorkerBrief(payload.instructionsFile, instructionsText, b),
            returns: WorkerReply,
          }).pipe(Effect.map((outcome) => ({ batch: b, outcome }))),
        ),
        { concurrency },
      );

      // Collect per-worker peak prompt tokens and validate JSON outputs.
      let stats: typeof StatsSchema.Type;
      let outputErrById = new Map<string, string>();

      if (!remoteEnv) {
        const workerThreads = outcomes.map(({ batch, outcome }) => ({
          batchId: batch.id,
          threadId: outcome.thread?.threadId ?? null,
        }));

        stats = yield* T3.step(
          "collect-stats",
          { returns: StatsSchema },
          Effect.promise(async () => {
            const perWorker: Array<{
              batchId: string;
              threadId: string | null;
              turns: number;
              startupTokens: number;
              peakPromptTokens: number;
              cache5mTokens: number;
              cache1hTokens: number;
            }> = [];
            for (const w of workerThreads) {
              if (!w.threadId) {
                perWorker.push({
                  batchId: w.batchId,
                  threadId: null,
                  turns: 0,
                  startupTokens: 0,
                  peakPromptTokens: 0,
                  cache5mTokens: 0,
                  cache1hTokens: 0,
                });
                continue;
              }
              const u = await readThreadUsageWithRetry(w.threadId);
              perWorker.push({
                batchId: w.batchId,
                threadId: w.threadId,
                turns: u.turns,
                startupTokens: u.startupTokens,
                peakPromptTokens: u.peakPromptTokens,
                cache5mTokens: u.cache5mTokens,
                cache1hTokens: u.cache1hTokens,
              });
            }
            const peaks = perWorker.map((w) => w.peakPromptTokens).filter((p) => p > 0);
            const sum = peaks.reduce((a, b) => a + b, 0);
            return {
              workerCount: perWorker.length,
              measuredCount: peaks.length,
              medianPeakTokens: median(peaks),
              avgPeakTokens: peaks.length > 0 ? Math.round(sum / peaks.length) : 0,
              maxPeakTokens: peaks.length > 0 ? Math.max(...peaks) : 0,
              minPeakTokens: peaks.length > 0 ? Math.min(...peaks) : 0,
              over80kCount: peaks.filter((p) => p >= 80_000).length,
              over100kCount: peaks.filter((p) => p > 100_000).length,
              totalCache5mTokens: perWorker.reduce((a, w) => a + w.cache5mTokens, 0),
              totalCache1hTokens: perWorker.reduce((a, w) => a + w.cache1hTokens, 0),
              perWorker,
            };
          }),
        );

        const outputValidation = yield* T3.step(
          "validate-outputs",
          {
            returns: Schema.Array(Schema.Struct({ batchId: Schema.String, error: Schema.String })),
          },
          Effect.sync(() => {
            const errs: Array<{ batchId: string; error: string }> = [];
            for (const { batch, outcome } of outcomes) {
              if (outcome.outcome !== "done" || !batch.outputFile) continue;
              if (!existsSync(batch.outputFile)) {
                errs.push({ batchId: batch.id, error: `Missing expected outputFile: ${batch.outputFile}` });
                continue;
              }
              if (batch.outputFile.endsWith(".json")) {
                try {
                  JSON.parse(readFileSync(batch.outputFile, "utf8"));
                } catch (e) {
                  errs.push({
                    batchId: batch.id,
                    error: `Invalid JSON in ${batch.outputFile}: ${e instanceof Error ? e.message : String(e)}`,
                  });
                }
              }
            }
            return errs;
          }),
        );
        outputErrById = new Map(outputValidation.map((e) => [e.batchId, e.error]));
      } else {
        const fin = yield* T3.agent.try("remote-finalize", {
          title: `${payload.title}: remote stats & output check (${remoteEnv})`,
          ...envOpt,
          project: payload.project,
          model: { instanceId, model, options: [{ id: "effort", value: "low" }] },
          brief: buildRemoteFinalizeBrief(
            outcomes.map(({ batch, outcome }) => ({
              batchId: batch.id,
              threadId: outcome.thread?.threadId ?? null,
              outputFile: batch.outputFile ?? null,
              done: outcome.outcome === "done",
            })),
          ),
          returns: RemoteFinalizeReply,
        });
        if (fin.outcome === "done") {
          stats = fin.value.stats;
          outputErrById = new Map(fin.value.outputErrors.map((e) => [e.batchId, e.error]));
        } else {
          stats = {
            workerCount: outcomes.length,
            measuredCount: 0,
            medianPeakTokens: 0,
            avgPeakTokens: 0,
            maxPeakTokens: 0,
            minPeakTokens: 0,
            over80kCount: 0,
            over100kCount: 0,
            totalCache5mTokens: 0,
            totalCache1hTokens: 0,
            perWorker: [],
          };
        }
      }

      const results = outcomes
        .filter((o) => o.outcome.outcome === "done" && !outputErrById.has(o.batch.id))
        .map((o) => ({
          batchId: o.batch.id,
          threadId: o.outcome.thread?.threadId ?? null,
          ...(o.outcome.outcome === "done" ? o.outcome.value : {}),
        }));

      const failed = outcomes
        .filter((o) => o.outcome.outcome !== "done" || outputErrById.has(o.batch.id))
        .map((o) => ({
          batchId: o.batch.id,
          threadId: o.outcome.thread?.threadId ?? null,
          reason:
            outputErrById.get(o.batch.id) ?? (o.outcome.outcome === "failed" ? o.outcome.reason : "unknown"),
        }));

      return {
        title: payload.title,
        environment: remoteEnv ?? "local",
        canary: canarySummary,
        stats,
        succeededCount: results.length,
        failedCount: failed.length,
        results,
        failed,
      };
    }),
);
