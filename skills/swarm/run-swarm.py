#!/usr/bin/env -S uv run --no-project python
"""Start the `haiku-swarm` T3 workflow, poll until completion, and print results.

Exits:
  0  all batches completed cleanly
  1  preflight/guardrail stopped the run, or workflow failed/paused/cancelled
  2  workflow completed, but one or more individual batches failed
"""

from __future__ import annotations

import argparse
import json
import os
import shutil
import sqlite3
import subprocess
import sys
import time
import uuid
from pathlib import Path


def t3_home() -> Path:
    return Path(os.environ.get("T3CODE_HOME") or Path.home() / ".t3")


def find_t3_bin() -> str:
    state_file = t3_home() / "runtime" / "service-state.json"
    if state_file.is_file():
        try:
            ver = json.loads(state_file.read_text(encoding="utf-8")).get("activeVersion")
            if ver:
                rt = t3_home() / "runtime" / "versions" / str(ver) / "t3"
                if rt.is_file() and os.access(rt, os.X_OK):
                    return str(rt)
        except Exception:
            pass
    found = shutil.which("t3")
    if found:
        return found
    candidate = t3_home() / "bin" / "t3"
    if candidate.is_file() and os.access(candidate, os.X_OK):
        return str(candidate)
    raise SystemExit(f"Could not find `t3` CLI at {candidate} or on PATH.")


def default_scratch_project() -> str:
    db_path = t3_home() / "userdata" / "statev2.sqlite"
    if not db_path.is_file():
        raise SystemExit(f"Pass --project explicitly (SQLite DB not found at {db_path}).")
    conn = sqlite3.connect(f"file:{db_path}?mode=ro", uri=True)
    try:
        row = conn.execute(
            "SELECT project_id FROM projection_projects "
            "WHERE deleted_at IS NULL AND (title = 'No project' OR workspace_root LIKE '%/.t3/scratch') "
            "ORDER BY CASE WHEN title = 'No project' THEN 0 ELSE 1 END LIMIT 1"
        ).fetchone()
    finally:
        conn.close()
    if not row or not row[0]:
        raise SystemExit("Could not find default 'No project' scratch project; pass --project explicitly.")
    return str(row[0])


def run_t3(t3_bin: str, args: list[str]) -> dict:
    proc = subprocess.run([t3_bin, *args], capture_output=True, text=True)
    if proc.returncode != 0:
        msg = (proc.stderr or proc.stdout).strip()
        raise SystemExit(f"`t3 {' '.join(args[:3])}` failed (exit {proc.returncode}):\n{msg}")
    try:
        return json.loads(proc.stdout)
    except json.JSONDecodeError as exc:
        raise SystemExit(f"Could not parse JSON from `t3`: {exc}\n{proc.stdout[:1000]}") from exc


def resolve_environment(t3_bin: str, env_arg: str) -> str:
    envs = run_t3(t3_bin, ["environment", "list", "--json"])
    if not isinstance(envs, list):
        raise SystemExit(f"Unexpected output from `t3 environment list --json`: {envs}")
    for e in envs:
        if e.get("environmentId") == env_arg or str(e.get("label", "")).lower() == env_arg.lower():
            if e.get("status") != "reachable":
                raise SystemExit(f"Linked environment {env_arg!r} is not reachable (status={e.get('status')}).")
            return str(e["environmentId"])
    avail = ", ".join(f"{e.get('label')} ({e.get('environmentId')})" for e in envs)
    raise SystemExit(f"Unknown linked environment {env_arg!r}. Available: {avail or 'none'}")


def load_batches(args: argparse.Namespace) -> list[dict]:
    is_remote = bool(args.environment)
    if args.batches_json:
        raw = json.loads(Path(args.batches_json).read_text(encoding="utf-8"))
        if not isinstance(raw, list):
            raise SystemExit("--batches-json must contain a JSON array.")
        batches = []
        for item in raw:
            in_path = str(item["inputFile"])
            entry = {
                "id": str(item["id"]),
                "inputFile": in_path if is_remote else str(Path(in_path).resolve()),
            }
            if item.get("outputFile"):
                out_path = str(item["outputFile"])
                entry["outputFile"] = out_path if is_remote else str(Path(out_path).resolve())
            if item.get("extraContext"):
                entry["extraContext"] = str(item["extraContext"])
            batches.append(entry)
        return batches

    if is_remote:
        raise SystemExit("With --environment, pass --batches-json containing remote paths (not --batches-dir).")

    bdir = Path(args.batches_dir).resolve()
    if not bdir.is_dir():
        raise SystemExit(f"--batches-dir is not a directory: {bdir}")
    files = sorted(p for p in bdir.glob(args.glob) if p.is_file())
    if not files:
        raise SystemExit(f"No files matching {args.glob!r} in {bdir}")
    out_dir = Path(args.output_dir).resolve() if args.output_dir else None
    if out_dir:
        out_dir.mkdir(parents=True, exist_ok=True)
    batches = []
    for f in files:
        entry: dict[str, str] = {"id": f.stem, "inputFile": str(f)}
        if out_dir:
            entry["outputFile"] = str(out_dir / f"{f.stem}{args.output_ext}")
        batches.append(entry)
    return batches


def main() -> int:
    ap = argparse.ArgumentParser(description="Run the haiku-swarm T3 workflow and wait for completion.")
    ap.add_argument("--title", required=True, help="Short label for this swarm run.")
    ap.add_argument("--instructions", required=True, help="Path to shared instructions file for every Haiku.")
    src = ap.add_mutually_exclusive_group(required=True)
    src.add_argument("--batches-dir", help="Directory of batch input files.")
    src.add_argument("--batches-json", help="JSON file listing [{id, inputFile, outputFile?, extraContext?}].")
    ap.add_argument("--glob", default="*", help="Filename glob when using --batches-dir (default: '*').")
    ap.add_argument("--output-dir", help="Directory where each batch writes <batch_id><output-ext>.")
    ap.add_argument("--output-ext", default=".json", help="Output filename extension (default: .json).")
    ap.add_argument("--project", help="T3 project ID or workspace path (defaults to local 'No project'; required with --environment).")
    ap.add_argument("--environment", help="Linked environment label (e.g. desktop, laptop) or environmentId to run workers on.")
    ap.add_argument("--model", default="claude-haiku-5-5", help="Worker model (default: claude-haiku-5-5).")
    ap.add_argument("--effort", default="high", help="Worker effort (default: high).")
    ap.add_argument("--concurrency", type=int, default=20, help="Parallel workers (default: 20).")
    ap.add_argument("--max-batch-tokens", type=int, default=35_000, help="Hard est. token cap per batch (default: 35000).")
    ap.add_argument("--max-startup-tokens", type=int, default=22_000, help="Canary startup token ceiling (default: 22000).")
    ap.add_argument("--no-require-5m-cache", action="store_true", help="Disable the 0 1h-cache-token guardrail.")
    ap.add_argument("--skip-canary", action="store_true", help="Skip preflight canary (debugging only).")
    ap.add_argument("--key", help="Idempotency key (auto-generated if omitted).")
    ap.add_argument("--poll-seconds", type=float, default=5.0, help="Polling interval in seconds (default: 5).")
    args = ap.parse_args()

    diag_doc = Path(__file__).resolve().parent / "swarmclaude-diagnostics.md"
    settings_path = t3_home() / "userdata" / "settings.json"
    if settings_path.is_file():
        try:
            settings = json.loads(settings_path.read_text(encoding="utf-8"))
        except ValueError as exc:
            print(f"GUARDRAIL FAILED — could not parse {settings_path}: {exc}\nSee: {diag_doc}", file=sys.stderr)
            return 1
        problems: list[str] = []
        if not args.environment:
            inst = (settings.get("providerInstances") or {}).get("SwarmClaude")
            if not inst or inst.get("enabled") is False:
                problems.append("providerInstances.SwarmClaude is missing or disabled in settings.json.")
        if settings.get("workflowsEnabled") is not True:
            problems.append("workflowsEnabled is not true in settings.json.")
        if problems:
            print(
                "GUARDRAIL FAILED — SwarmClaude / T3 workflows are not ready on this machine "
                "(do NOT fall back to regular Claude/Haiku):\n"
                + "\n".join(f"- {p}" for p in problems)
                + f"\nFigure out why and fix it first. Read the diagnostic and repair guide:\n{diag_doc}",
                file=sys.stderr,
            )
            return 1

    wf_link = t3_home() / "workflows" / "haiku-swarm.ts"
    src_wf = Path(__file__).resolve().parent / "haiku-swarm.ts"
    if not wf_link.exists():
        print(
            f"GUARDRAIL FAILED — haiku-swarm workflow is not installed at {wf_link} "
            "(do NOT fall back to regular Claude/Haiku).\n"
            f"Install it with: ln -sf {src_wf} {wf_link}\n"
            f"Full setup and repair guide:\n{diag_doc}",
            file=sys.stderr,
        )
        return 1
    # T3 watches ~/.t3/workflows/ directory entries, not symlink targets: refresh the symlink if source is newer.
    if wf_link.is_symlink() and src_wf.is_file() and src_wf.stat().st_mtime > wf_link.lstat().st_mtime:
        tmp_link = wf_link.with_suffix(".ts.relink")
        tmp_link.unlink(missing_ok=True)
        tmp_link.symlink_to(src_wf)
        tmp_link.replace(wf_link)
        time.sleep(2.0)

    t3_bin = find_t3_bin()
    env_id = resolve_environment(t3_bin, args.environment) if args.environment else None
    if env_id and not args.project:
        raise SystemExit("With --environment, pass --project <remoteProjectId or remote workspace path> (e.g. from t3_project_list).")
    project = args.project or default_scratch_project()
    instructions = args.instructions if env_id else str(Path(args.instructions).resolve())
    batches = load_batches(args)

    payload: dict = {
        "title": args.title,
        "project": project,
        "instructionsFile": instructions,
        "batches": batches,
        "model": args.model,
        "effort": args.effort,
        "concurrency": args.concurrency,
        "maxBatchTokens": args.max_batch_tokens,
        "maxStartupTokens": args.max_startup_tokens,
        "require5mCache": not args.no_require_5m_cache,
        "skipCanary": args.skip_canary,
    }
    if env_id:
        payload["environment"] = env_id
    key = args.key or f"{args.title.replace(' ', '-')[:40]}-{int(time.time())}-{uuid.uuid4().hex[:6]}"
    started = run_t3(t3_bin, ["workflow", "start", "haiku-swarm", "--key", key, "--input", json.dumps(payload), "--json"])
    run_id = started["run"]["runId"]
    print(f"Started haiku-swarm run {run_id} ({len(batches)} batches, concurrency={args.concurrency})", file=sys.stderr, flush=True)

    while True:
        state = run_t3(t3_bin, ["workflow", "show", run_id, "--json"])
        run = state["run"]
        status = run["status"]
        if status not in ("running", "waiting", "queued"):
            break
        time.sleep(args.poll_seconds)

    if status != "completed":
        detail = run.get("detail") or f"Workflow ended with status={status}"
        print(f"\n[haiku-swarm {run_id}] status={status}\n{detail}", file=sys.stderr)
        return 1

    result = run.get("result") or {}
    out = {"runId": run_id, "status": status, **result}
    print(json.dumps(out, indent=2))
    return 2 if result.get("failedCount", 0) > 0 else 0


if __name__ == "__main__":
    raise SystemExit(main())
