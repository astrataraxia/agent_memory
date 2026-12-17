#!/usr/bin/env python3
"""Export top-5 FTS5 search candidates for all cases in tests/fixtures/eval_corpus.json.

Produces notebooks/eval_fts_candidates.json so Colab notebooks can benchmark
local/open-weight decision models (laya-multilingual, d1-omni-600M, etc.)
without needing Rust/Cargo installed in Colab.
"""

import json
import subprocess
import tempfile
from pathlib import Path

from teacher_eval import (
    DEFAULT_BIN,
    DEFAULT_CORPUS,
    build_fixture,
    find_case_rank,
    run_fts_search,
    score_metrics,
)

REPO_ROOT = Path(__file__).resolve().parent.parent
OUT_PATH = REPO_ROOT / "notebooks" / "eval_fts_candidates.json"


def main() -> None:
    corpus = json.loads(DEFAULT_CORPUS.read_text(encoding="utf-8"))
    cases = corpus["cases"]

    with tempfile.TemporaryDirectory() as td:
        ag_home = Path(td) / "ag"
        db_path = Path(td) / "mem.db"
        build_fixture(ag_home, corpus["sessions"])
        subprocess.check_call(
            [
                str(DEFAULT_BIN),
                "sync",
                "--db",
                str(db_path),
                "--antigravity-home",
                str(ag_home),
            ],
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )

        records = []
        ranks = []
        for case in cases:
            hits = run_fts_search(DEFAULT_BIN, db_path, ag_home, case["query"], limit=5)
            ranks.append(find_case_rank(hits, case))
            records.append(
                {
                    "name": case["name"],
                    "category": case["category"],
                    "query": case["query"],
                    "boost_project": case.get("boost_project"),
                    "expected_session": case["expected_session"],
                    "expected_substring": case["expected_substring"],
                    "expected_role": case.get("expected_role"),
                    "hits": [
                        {
                            "event_id": h["event_id"],
                            "session_id": h["session_id"],
                            "role": h["role"],
                            "event_type": h["event_type"],
                            "timestamp": h.get("timestamp"),
                            "project_path": h.get("project_path"),
                            "snippet": h["snippet"],
                            "score": h["score"],
                        }
                        for h in hits
                    ],
                }
            )

        r1, r3, mrr = score_metrics(ranks)
        OUT_PATH.parent.mkdir(parents=True, exist_ok=True)
        OUT_PATH.write_text(
            json.dumps(
                {
                    "baseline": {
                        "cases": len(cases),
                        "recall_at_1": r1,
                        "recall_at_3": r3,
                        "mrr": mrr,
                    },
                    "records": records,
                },
                ensure_ascii=False,
                indent=2,
            )
            + "\n",
            encoding="utf-8",
        )
        print(
            f"Exported {len(records)} cases to {OUT_PATH} | "
            f"FTS5 Baseline: Recall@1={r1:.3f}, Recall@3={r3:.3f}, MRR={mrr:.3f}"
        )


if __name__ == "__main__":
    main()
