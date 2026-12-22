#!/usr/bin/env python3
"""Reproducible benchmark harness comparing FTS5-only vs FTS5 + query_sql.

Inspired by clavia-labs/agent-memory-benchmarks and vetted against pstack's
benchmark-checklist:
  - Drives a release binary over a persistent stdio MCP session.
  - Alternates A/B trials (fts5_only, fts5_plus_sql, ...) across repeats.
  - Explicitly tracks error counts, work-happened counters, estimated tokens,
    median + min-max latency, and per-category accuracy.

Uses only Python 3 standard library modules (cross-platform Windows & Linux).
"""

from __future__ import annotations

import argparse
import json
import math
import os
import re
import shutil
import statistics
import subprocess
import sys
import tempfile
import time
from collections import defaultdict
from pathlib import Path
from typing import Any


DATE_RE = re.compile(r"(\d{4})[/-](\d{2})[/-](\d{2})(?:.*?(\d{2}):(\d{2}))?")


def default_binary() -> Path:
    exe = "agent-memory.exe" if os.name == "nt" else "agent-memory"
    return Path(__file__).resolve().parent.parent / "target" / "release" / exe


def default_dataset() -> Path:
    return Path(__file__).resolve().parent / "fixtures" / "longmemeval_mini.json"


def parse_lme_date(raw: str, offset_secs: int) -> str:
    m = DATE_RE.search(raw or "")
    if m:
        year, month, day = int(m.group(1)), int(m.group(2)), int(m.group(3))
        hour = int(m.group(4)) if m.group(4) else 0
        minute = int(m.group(5)) if m.group(5) else 0
    else:
        year, month, day, hour, minute = 2026, 12, 1, 0, 0
    total_secs = hour * 3600 + minute * 60 + offset_secs
    extra_days, rem = divmod(total_secs, 86_400)
    hh, rem = divmod(rem, 3600)
    mm, ss = divmod(rem, 60)
    # Keep deterministic monotonic timestamps for turns within a session.
    return f"{year:04d}-{month:02d}-{day + extra_days:02d}T{hh:02d}:{mm:02d}:{ss:02d}Z"


def est_tokens(text: str) -> int:
    return max(1, math.ceil(len(text) / 4)) if text else 0


def extract_keywords(question: str) -> str:
    stop = {
        "what", "which", "when", "where", "who", "how", "many", "did", "does",
        "the", "and", "for", "with", "that", "this", "from", "are", "was", "were",
        "have", "has", "been", "into", "over", "after", "before", "between",
    }
    words = [w for w in re.findall(r"[A-Za-z0-9가-힣_-]+", question) if len(w) >= 3]
    kept = [w for w in words if w.lower() not in stop]
    return " ".join((kept or words)[:4])


def build_antigravity_fixtures(dataset: list[dict[str, Any]], ag_home: Path) -> int:
    seen_sessions: set[str] = set()
    brain_dir = ag_home / "brain"
    for item in dataset:
        sids = item.get("haystack_session_ids", [])
        dates = item.get("haystack_dates", [])
        sessions = item.get("haystack_sessions", [])
        for idx, sid in enumerate(sids):
            if sid in seen_sessions or idx >= len(sessions):
                continue
            seen_sessions.add(sid)
            raw_date = dates[idx] if idx < len(dates) else "2026/12/01 00:00"
            log_dir = brain_dir / sid / ".system_generated" / "logs"
            log_dir.mkdir(parents=True, exist_ok=True)
            lines: list[str] = []
            for step_idx, turn in enumerate(sessions[idx]):
                ts = parse_lme_date(raw_date, step_idx * 5)
                role = str(turn.get("role", "user")).lower()
                content = str(turn.get("content", ""))
                if role == "user":
                    rec: dict[str, Any] = {
                        "step_index": step_idx,
                        "source": "USER_EXPLICIT",
                        "type": "USER_INPUT",
                        "created_at": ts,
                        "content": f"<USER_REQUEST>\n{content}\n</USER_REQUEST>",
                    }
                else:
                    rec = {
                        "step_index": step_idx,
                        "source": "MODEL",
                        "type": "PLANNER_RESPONSE",
                        "created_at": ts,
                        "content": content,
                    }
                    thinking = turn.get("thinking")
                    if thinking:
                        rec["thinking"] = str(thinking)
                lines.append(json.dumps(rec, ensure_ascii=False))
            (log_dir / "transcript_full.jsonl").write_text(
                "\n".join(lines) + "\n", encoding="utf-8"
            )
    return len(seen_sessions)


class McpClient:
    def __init__(self, binary: Path, db: Path, ag_home: Path, oc_home: Path) -> None:
        self._next_id = 1
        self.proc = subprocess.Popen(
            [
                str(binary),
                "--db", str(db),
                "--antigravity-home", str(ag_home),
                "--opencode-home", str(oc_home),
                "mcp",
            ],
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
            encoding="utf-8",
            bufsize=1,
        )
        init_resp = self._rpc(
            "initialize",
            {"protocolVersion": "2024-11-05", "capabilities": {}, "clientInfo": {"name": "bench", "version": "1.0"}},
        )
        if "error" in init_resp:
            raise RuntimeError(f"MCP initialize failed: {init_resp['error']}")

    def _rpc(self, method: str, params: dict[str, Any]) -> dict[str, Any]:
        req_id = self._next_id
        self._next_id += 1
        payload = json.dumps({"jsonrpc": "2.0", "id": req_id, "method": method, "params": params})
        assert self.proc.stdin is not None and self.proc.stdout is not None
        self.proc.stdin.write(payload + "\n")
        self.proc.stdin.flush()
        line = self.proc.stdout.readline()
        if not line:
            stderr = self.proc.stderr.read() if self.proc.stderr else ""
            raise RuntimeError(f"MCP process exited unexpectedly. stderr={stderr}")
        return json.loads(line)

    def call_tool(self, name: str, arguments: dict[str, Any]) -> tuple[bool, str, float]:
        t0 = time.perf_counter()
        resp = self._rpc("tools/call", {"name": name, "arguments": arguments})
        elapsed_ms = (time.perf_counter() - t0) * 1000.0
        if "error" in resp:
            return True, json.dumps(resp["error"]), elapsed_ms
        result = resp.get("result", {})
        is_error = bool(result.get("isError", False))
        content = result.get("content", [])
        text = content[0].get("text", "") if content else ""
        return is_error, text, elapsed_ms

    def close(self) -> None:
        if self.proc.stdin:
            try:
                self.proc.stdin.close()
            except OSError:
                pass
        try:
            self.proc.wait(timeout=5)
        except subprocess.TimeoutExpired:
            self.proc.kill()
            self.proc.wait(timeout=5)


def evaluate_fts_hits(item: dict[str, Any], payload: dict[str, Any]) -> bool:
    hits = payload.get("hits", [])
    probe = item.get("probe") or {}
    # Pure FTS5 search returns matching events, never an aggregated count.
    if "expected_aggregate" in probe:
        return False
    expected_subs = [str(s) for s in probe.get("expected_substrings", [])]
    forbidden_subs = [str(s) for s in probe.get("forbidden_substrings", [])]
    expected_sids = set(probe.get("expected_session_ids", item.get("answer_session_ids", [])))

    if expected_subs:
        joined = "\n".join(
            str(h.get("snippet", "")).replace("«", "").replace("»", "") for h in hits
        )
        if not all(sub in joined for sub in expected_subs):
            return False
        if any(bad in joined for bad in forbidden_subs):
            return False
        if expected_sids and not any(h.get("session_id") in expected_sids for h in hits):
            return False
        return True

    # Fallback for external LongMemEval V1-S files without explicit probe specs.
    if expected_sids:
        return any(h.get("session_id") in expected_sids for h in hits)
    ans = str(item.get("answer", "")).strip().lower()
    if ans:
        return any(ans in str(h.get("snippet", "")).lower() for h in hits)
    return False


def evaluate_sql_rows(item: dict[str, Any], payload: dict[str, Any]) -> bool:
    rows = payload.get("rows", [])
    probe = item.get("probe") or {}
    if "expected_aggregate" in probe:
        target = probe["expected_aggregate"]
        return any(cell == target or str(cell) == str(target) for row in rows for cell in row)

    expected_subs = [str(s) for s in probe.get("expected_substrings", [])]
    forbidden_subs = [str(s) for s in probe.get("forbidden_substrings", [])]
    expected_sids = set(probe.get("expected_session_ids", item.get("answer_session_ids", [])))

    flat = "\n".join(str(cell) for row in rows for cell in row if cell is not None)
    if expected_subs:
        if not all(sub in flat for sub in expected_subs):
            return False
        if any(bad in flat for bad in forbidden_subs):
            return False
        if expected_sids and not any(sid in flat for sid in expected_sids):
            return False
        return True
    if expected_sids:
        return any(sid in flat for sid in expected_sids)
    return False


def run_trial(
    mode: str,
    dataset: list[dict[str, Any]],
    binary: Path,
    db: Path,
    ag_home: Path,
    oc_home: Path,
) -> dict[str, Any]:
    client = McpClient(binary, db, ag_home, oc_home)
    passed = 0
    errors = 0
    calls = 0
    evidence_items = 0
    tokens = 0
    query_ms: list[float] = []
    by_cat: dict[str, list[bool]] = defaultdict(list)

    t_trial = time.perf_counter()
    try:
        for item in dataset:
            qtype = str(item.get("question_type", "unknown"))
            probe = item.get("probe") or {}
            fts_q = str(probe.get("fts_query") or extract_keywords(str(item.get("question", ""))))
            sql_q = probe.get("sql_query")

            if mode == "fts5_plus_sql" and sql_q:
                calls += 1
                is_err, text, ms = client.call_tool(
                    "query_sql",
                    {"sql": str(sql_q), "max_rows": 100, "response_format": "json"},
                )
                query_ms.append(ms)
                tokens += est_tokens(text)
                if is_err:
                    errors += 1
                    ok = False
                else:
                    payload = json.loads(text)
                    evidence_items += int(payload.get("row_count", 0))
                    ok = evaluate_sql_rows(item, payload)
            else:
                calls += 1
                is_err, text, ms = client.call_tool(
                    "search_memory",
                    {"query": fts_q, "limit": 10, "response_format": "json"},
                )
                query_ms.append(ms)
                tokens += est_tokens(text)
                if is_err:
                    errors += 1
                    ok = False
                else:
                    payload = json.loads(text)
                    evidence_items += len(payload.get("hits", []))
                    ok = evaluate_fts_hits(item, payload)

            if ok:
                passed += 1
            by_cat[qtype].append(ok)
    finally:
        client.close()

    total_ms = (time.perf_counter() - t_trial) * 1000.0
    return {
        "mode": mode,
        "total": len(dataset),
        "passed": passed,
        "accuracy": passed / len(dataset) if dataset else 0.0,
        "errors": errors,
        "calls": calls,
        "evidence_items": evidence_items,
        "est_tokens": tokens,
        "trial_ms": total_ms,
        "query_p50_ms": statistics.median(query_ms) if query_ms else 0.0,
        "by_category": {
            cat: {"passed": sum(vals), "total": len(vals)} for cat, vals in sorted(by_cat.items())
        },
    }


def summarize_mode(trials: list[dict[str, Any]]) -> dict[str, Any]:
    trial_times = [t["trial_ms"] for t in trials]
    query_p50s = [t["query_p50_ms"] for t in trials]
    last = trials[-1]
    return {
        "passed": last["passed"],
        "total": last["total"],
        "accuracy": last["accuracy"],
        "errors": sum(t["errors"] for t in trials),
        "calls_per_trial": last["calls"],
        "evidence_items_per_trial": last["evidence_items"],
        "est_tokens_per_trial": last["est_tokens"],
        "trial_ms_median": statistics.median(trial_times),
        "trial_ms_min": min(trial_times),
        "trial_ms_max": max(trial_times),
        "query_p50_ms_median": statistics.median(query_p50s),
        "by_category": last["by_category"],
    }


def main() -> int:
    parser = argparse.ArgumentParser(description="Benchmark FTS5-only vs FTS5 + query_sql.")
    parser.add_argument("--bin", type=Path, default=default_binary())
    parser.add_argument("--dataset", type=Path, default=default_dataset())
    parser.add_argument("--repeats", type=int, default=5)
    parser.add_argument("--limit", type=int, default=0)
    parser.add_argument("--out-json", type=Path, default=None)
    args = parser.parse_args()

    if not args.bin.is_file():
        print(f"error: binary not found: {args.bin} (build with: cargo build --release --locked)", file=sys.stderr)
        return 1
    if not args.dataset.is_file():
        print(f"error: dataset not found: {args.dataset}", file=sys.stderr)
        return 1

    raw = json.loads(args.dataset.read_text(encoding="utf-8"))
    dataset = raw[: args.limit] if args.limit > 0 else raw
    repeats = max(1, args.repeats)

    tmp_root = Path(tempfile.mkdtemp(prefix="agent_memory_bench_"))
    try:
        db = tmp_root / "memory.db"
        ag_home = tmp_root / "ag"
        oc_home = tmp_root / "oc"
        oc_home.mkdir(parents=True, exist_ok=True)

        sessions_written = build_antigravity_fixtures(dataset, ag_home)
        t_sync = time.perf_counter()
        sync_proc = subprocess.run(
            [
                str(args.bin),
                "--db", str(db),
                "--antigravity-home", str(ag_home),
                "--opencode-home", str(oc_home),
                "--json",
                "sync",
            ],
            capture_output=True,
            text=True,
            encoding="utf-8",
            check=True,
        )
        sync_wall_ms = (time.perf_counter() - t_sync) * 1000.0
        sync_report = json.loads(sync_proc.stdout)
        db_bytes = db.stat().st_size if db.exists() else 0

        # Interleaved A/B trials so warmup, caches, and host noise hit both modes evenly.
        by_mode: dict[str, list[dict[str, Any]]] = {"fts5_only": [], "fts5_plus_sql": []}
        for r in range(repeats):
            order = ("fts5_only", "fts5_plus_sql") if r % 2 == 0 else ("fts5_plus_sql", "fts5_only")
            for mode in order:
                by_mode[mode].append(run_trial(mode, dataset, args.bin, db, ag_home, oc_home))

        summary = {
            "binary": str(args.bin),
            "dataset": str(args.dataset),
            "questions": len(dataset),
            "sessions_written": sessions_written,
            "events_inserted": sync_report.get("events_inserted", 0),
            "sync_wall_ms": round(sync_wall_ms, 2),
            "db_size_bytes": db_bytes,
            "repeats": repeats,
            "modes": {m: summarize_mode(trials) for m, trials in by_mode.items()},
        }

        if args.out_json:
            args.out_json.parent.mkdir(parents=True, exist_ok=True)
            args.out_json.write_text(json.dumps(summary, indent=2, ensure_ascii=False) + "\n", encoding="utf-8")

        print(f"Dataset : {args.dataset.name} ({len(dataset)} questions, {sessions_written} sessions, {summary['events_inserted']} events)")
        print(f"Binary  : {args.bin}")
        print(f"Ingest  : {sync_wall_ms:.1f} ms | DB size: {db_bytes} bytes | Repeats: {repeats} (interleaved A/B)")
        print()
        print(f"{'Mode':<15} {'Accuracy':>12} {'Errors':>7} {'Calls':>6} {'Items':>7} {'~Tokens':>9} {'Trial med (min-max)':>24} {'Query p50':>11}")
        print("-" * 99)
        for mode in ("fts5_only", "fts5_plus_sql"):
            s = summary["modes"][mode]
            acc = f"{s['passed']}/{s['total']} ({s['accuracy']*100:5.1f}%)"
            t_range = f"{s['trial_ms_median']:.1f} ({s['trial_ms_min']:.1f}-{s['trial_ms_max']:.1f}) ms"
            print(
                f"{mode:<15} {acc:>12} {s['errors']:>7} {s['calls_per_trial']:>6} "
                f"{s['evidence_items_per_trial']:>7} {s['est_tokens_per_trial']:>9} "
                f"{t_range:>24} {s['query_p50_ms_median']:>8.2f} ms"
            )
        print()
        print("Per-category accuracy:")
        cats = sorted(summary["modes"]["fts5_only"]["by_category"].keys())
        for cat in cats:
            a = summary["modes"]["fts5_only"]["by_category"][cat]
            b = summary["modes"]["fts5_plus_sql"]["by_category"][cat]
            print(f"  - {cat:<28} fts5_only={a['passed']}/{a['total']}  fts5_plus_sql={b['passed']}/{b['total']}")

        total_errors = sum(summary["modes"][m]["errors"] for m in by_mode)
        zero_work = any(summary["modes"][m]["calls_per_trial"] == 0 for m in by_mode)
        return 1 if (total_errors > 0 or zero_work) else 0
    finally:
        shutil.rmtree(tmp_root, ignore_errors=True)


if __name__ == "__main__":
    raise SystemExit(main())
