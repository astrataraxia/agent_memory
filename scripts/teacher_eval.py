#!/usr/bin/env python3
"""Offline Teacher benchmark & soft-label exporter using OpenRouter /api/v1/decisions.

Evaluates FTS5 baseline vs. free Decisions API models on tests/fixtures/eval_corpus.json
without modifying the Rust binary or storing any API keys in the repository.
"""

import argparse
import json
import os
import subprocess
import tempfile
import time
import urllib.error
import urllib.request
from pathlib import Path

DEFAULT_MODELS = [
    "nvidia/nemotron-3.5-decision-8b:free",
    "antdigital/lingdt-decision-fast-1.0:free",
    "perplexity/pplx-decider-flash-v1.3:free",
    "perplexity/pplx-decider-v1.3:free",
    "respan/span-01-lite:free",
]

REPO_ROOT = Path(__file__).resolve().parent.parent
DEFAULT_CORPUS = REPO_ROOT / "tests" / "fixtures" / "eval_corpus.json"
DEFAULT_BIN = REPO_ROOT / "target" / "release" / "agent-memory"
DEFAULT_ENV = Path.home() / ".config" / "agent-memory" / ".env"


def load_api_key() -> str:
    env_key = os.environ.get("OPENROUTER_API_KEY", "").strip()
    if env_key:
        return env_key
    if DEFAULT_ENV.exists():
        for line in DEFAULT_ENV.read_text(encoding="utf-8").splitlines():
            s = line.strip()
            if s.startswith("OPENROUTER_API_KEY="):
                val = s.split("=", 1)[1].strip().strip('"').strip("'")
                if val:
                    return val
    raise RuntimeError(
        "OPENROUTER_API_KEY not found in environment or ~/.config/agent-memory/.env"
    )


def build_fixture(ag_home: Path, sessions: list[dict]) -> None:
    for sess in sessions:
        sid = sess["session_id"]
        path = (
            ag_home
            / "brain"
            / sid
            / ".system_generated"
            / "logs"
            / "transcript_full.jsonl"
        )
        path.parent.mkdir(parents=True, exist_ok=True)
        lines = []
        for ev in sess["events"]:
            ts = ev["timestamp"]
            kind = ev["type"]
            if kind == "user":
                obj = {
                    "step_index": ev["step_index"],
                    "source": "USER_EXPLICIT",
                    "type": "USER_INPUT",
                    "status": "DONE",
                    "created_at": ts,
                    "content": (
                        f"<USER_REQUEST>\n{ev['content']}\n</USER_REQUEST>\n"
                        f"<ADDITIONAL_METADATA>\ntime={ts}\n</ADDITIONAL_METADATA>"
                    ),
                }
            elif kind == "assistant":
                obj = {
                    "step_index": ev["step_index"],
                    "source": "MODEL",
                    "type": "PLANNER_RESPONSE",
                    "status": "DONE",
                    "created_at": ts,
                    "model": "gemini-4",
                    "content": ev["content"],
                }
                if ev.get("tool_calls"):
                    obj["tool_calls"] = ev["tool_calls"]
            elif kind == "tool_result":
                obj = {
                    "step_index": ev["step_index"],
                    "source": "MODEL",
                    "type": "GENERIC",
                    "status": "DONE",
                    "created_at": ts,
                    "content": f"Created At: {ts}\nCompleted At: {ts}\n{ev['content']}",
                }
            else:
                raise ValueError(f"Unsupported event type: {kind}")
            lines.append(json.dumps(obj, ensure_ascii=False))
        path.write_text("\n".join(lines) + "\n", encoding="utf-8")


def run_fts_search(
    bin_path: Path, db_path: Path, ag_home: Path, query: str, limit: int = 5
) -> list[dict]:
    cmd = [
        str(bin_path),
        "search",
        query,
        "--db",
        str(db_path),
        "--antigravity-home",
        str(ag_home),
        "--json",
        "--limit",
        str(limit),
        "--no-sync",
    ]
    out = subprocess.check_output(cmd, text=True)
    return json.loads(out)


def find_case_rank(hits: list[dict], case: dict) -> int | None:
    exp_sess = case["expected_session"]
    exp_sub = case["expected_substring"].lower()
    exp_role = case.get("expected_role")

    for idx, h in enumerate(hits):
        if (
            h["session_id"] == exp_sess
            and exp_sub in h["snippet"].lower()
            and (exp_role is None or h["role"] == exp_role)
        ):
            return idx
    for idx, h in enumerate(hits):
        if h["session_id"] == exp_sess and exp_sub in h["snippet"].lower():
            return idx
    for idx, h in enumerate(hits):
        if h["session_id"] == exp_sess:
            return idx
    return None


def is_hit_positive(hit: dict, case: dict) -> bool:
    if hit["session_id"] != case["expected_session"]:
        return False
    if case["expected_substring"].lower() not in hit["snippet"].lower():
        return False
    exp_role = case.get("expected_role")
    return exp_role is None or hit["role"] == exp_role


def call_decisions_api(
    api_key: str, model: str, query: str, hits: list[dict], timeout: float = 20.0
) -> tuple[list[float], float]:
    cands = "\n".join(
        f"[{i}] (session={h['session_id']}, role={h['role']}, project={h.get('project_path')}) {h['snippet']}"
        for i, h in enumerate(hits)
    )
    state = f"Query: {query}\n\nCandidates:\n{cands}"
    questions = {
        f"rel_{i}": {
            "type": "noul",
            "instructions": (
                f"Candidate [{i}] directly answers, resolves, or matches the user's query "
                "(prefer concrete solutions/answers over bare questions)."
            ),
        }
        for i in range(len(hits))
    }
    body = json.dumps({"model": model, "state": state, "questions": questions}).encode(
        "utf-8"
    )

    for attempt in range(2):
        req = urllib.request.Request(
            "https://openrouter.ai/api/v1/decisions",
            data=body,
            headers={
                "Authorization": f"Bearer {api_key}",
                "Content-Type": "application/json",
            },
            method="POST",
        )
        t0 = time.time()
        try:
            with urllib.request.urlopen(req, timeout=timeout) as resp:
                data = json.loads(resp.read().decode("utf-8"))
            dt = time.time() - t0
            answers = data.get("answers", {})
            probs = [
                float(answers.get(f"rel_{i}", {}).get("noul", 0.0))
                for i in range(len(hits))
            ]
            return probs, dt
        except urllib.error.HTTPError as e:
            if e.code == 429 and attempt == 0:
                time.sleep(2.0)
                continue
            raise


def score_metrics(ranks: list[int | None]) -> tuple[float, float, float]:
    n = len(ranks)
    r1 = sum(1 for r in ranks if r == 0) / n
    r3 = sum(1 for r in ranks if r is not None and r < 3) / n
    mrr = sum(1.0 / (r + 1) for r in ranks if r is not None) / n
    return r1, r3, mrr


def main() -> None:
    parser = argparse.ArgumentParser(
        description="Benchmark OpenRouter /api/v1/decisions models on eval_corpus.json"
    )
    parser.add_argument("--corpus", type=Path, default=DEFAULT_CORPUS)
    parser.add_argument("--bin", type=Path, default=DEFAULT_BIN)
    parser.add_argument("--models", type=str, default=",".join(DEFAULT_MODELS))
    parser.add_argument("--limit-cases", type=int, default=0)
    parser.add_argument("--export-labels", type=Path, default=None)
    args = parser.parse_args()

    if not args.bin.exists():
        raise FileNotFoundError(
            f"Binary not found at {args.bin}. Run `cargo build --release` first."
        )

    api_key = load_api_key()
    corpus = json.loads(args.corpus.read_text(encoding="utf-8"))
    cases = (
        corpus["cases"][: args.limit_cases] if args.limit_cases > 0 else corpus["cases"]
    )
    models = [m.strip() for m in args.models.split(",") if m.strip()]

    with tempfile.TemporaryDirectory() as td:
        ag_home = Path(td) / "ag"
        db_path = Path(td) / "mem.db"
        build_fixture(ag_home, corpus["sessions"])
        subprocess.check_call(
            [
                str(args.bin),
                "sync",
                "--db",
                str(db_path),
                "--antigravity-home",
                str(ag_home),
            ],
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )

        # Collect FTS5 baseline hits once per case
        fts_cache: list[tuple[dict, list[dict]]] = []
        base_ranks: list[int | None] = []
        for case in cases:
            hits = run_fts_search(args.bin, db_path, ag_home, case["query"], limit=5)
            fts_cache.append((case, hits))
            base_ranks.append(find_case_rank(hits, case))

        base_r1, base_r3, base_mrr = score_metrics(base_ranks)
        rows = [("FTS5 Baseline", base_r1, base_r3, base_mrr, 0.0, 0)]
        exported_records: list[dict] = []

        for model in models:
            model_ranks: list[int | None] = []
            latencies: list[float] = []
            errors = 0

            for case, hits in fts_cache:
                if len(hits) <= 1:
                    model_ranks.append(find_case_rank(hits, case))
                    continue
                try:
                    probs, dt = call_decisions_api(api_key, model, case["query"], hits)
                    latencies.append(dt)
                    order = sorted(
                        range(len(hits)), key=lambda i: (probs[i], -i), reverse=True
                    )
                    reordered = [hits[i] for i in order]
                    model_ranks.append(find_case_rank(reordered, case))

                    if args.export_labels is not None:
                        exported_records.append(
                            {
                                "query": case["query"],
                                "category": case["category"],
                                "model": model,
                                "candidates": [
                                    {
                                        "event_id": h["event_id"],
                                        "session_id": h["session_id"],
                                        "role": h["role"],
                                        "event_type": h["event_type"],
                                        "score": h["score"],
                                        "rank_fts": idx,
                                        "teacher_noul": probs[idx],
                                        "is_positive": is_hit_positive(h, case),
                                    }
                                    for idx, h in enumerate(hits)
                                ],
                            }
                        )
                except Exception as exc:
                    errors += 1
                    print(f"[warn] {model} on '{case['name']}': {exc}")
                    model_ranks.append(find_case_rank(hits, case))

            r1, r3, mrr = score_metrics(model_ranks)
            avg_lat = sum(latencies) / len(latencies) if latencies else 0.0
            rows.append((model, r1, r3, mrr, avg_lat, errors))

        if args.export_labels is not None:
            args.export_labels.parent.mkdir(parents=True, exist_ok=True)
            args.export_labels.write_text(
                "\n".join(json.dumps(r, ensure_ascii=False) for r in exported_records)
                + "\n",
                encoding="utf-8",
            )
            print(
                f"\nExported {len(exported_records)} label rows to {args.export_labels}"
            )

        print(f"\nBenchmark ({len(cases)} cases):")
        print("| Model | Recall@1 | Recall@3 | MRR | Avg Latency | Errors |")
        print("| --- | ---: | ---: | ---: | ---: | ---: |")
        for name, r1, r3, mrr, avg_lat, errs in rows:
            lat_str = "-" if avg_lat == 0.0 else f"{avg_lat:.2f}s"
            print(f"| {name} | {r1:.3f} | {r3:.3f} | {mrr:.3f} | {lat_str} | {errs} |")


if __name__ == "__main__":
    main()
