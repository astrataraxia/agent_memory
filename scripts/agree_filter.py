#!/usr/bin/env python3
"""Second-Teacher agreement filter for real curation labels.

Re-labels the exact same (already anonymized) events from real_labels.jsonl with a
second Decisions API model and keeps only rows where both Teachers agree on `kind`
and on `worth_saving`. Disagreements are written separately for optional review.
"""

import argparse
import json
from collections import Counter
from pathlib import Path

from label_curation_teacher import label_batch
from teacher_eval import load_api_key


def main() -> None:
    parser = argparse.ArgumentParser(
        description="Keep only labels both Teachers agree on"
    )
    parser.add_argument("--inp", type=Path, required=True)
    parser.add_argument(
        "--model", type=str, default="nvidia/nemotron-3.5-decision-8b:free"
    )
    parser.add_argument("--batch-size", type=int, default=5)
    parser.add_argument("--out", type=Path, required=True)
    parser.add_argument("--disagree-out", type=Path, required=True)
    args = parser.parse_args()

    api_key = load_api_key()
    first = [
        json.loads(l)
        for l in args.inp.read_text(encoding="utf-8").splitlines()
        if l.strip()
    ]

    second: dict[int, dict] = {}
    failed = 0
    for start in range(0, len(first), args.batch_size):
        chunk = first[start : start + args.batch_size]
        batch = [(r["event_id"], r["role"], r["event_type"], r["text"]) for r in chunk]
        try:
            res, _ = label_batch(api_key, [args.model], batch)
            for r in res:
                second[r["event_id"]] = r
        except Exception as exc:
            failed += 1
            print(f"[warn] batch {start // args.batch_size}: {exc}")

    agreed, disagreed = [], []
    for a in first:
        b = second.get(a["event_id"])
        if b is None:
            continue
        row = {
            "event_id": a["event_id"],
            "role": a["role"],
            "event_type": a["event_type"],
            "text": a["text"],
            "kind_a": a["kind"],
            "kind_b": b["kind"],
            "save_prob_a": a["worth_saving_prob"],
            "save_prob_b": b["worth_saving_prob"],
        }
        if a["kind"] == b["kind"] and a["worth_saving"] == b["worth_saving"]:
            agreed.append(
                {
                    "event_id": a["event_id"],
                    "role": a["role"],
                    "event_type": a["event_type"],
                    "text": a["text"],
                    "kind": a["kind"],
                    "worth_saving": a["worth_saving"],
                    "worth_saving_prob": round(
                        (a["worth_saving_prob"] + b["worth_saving_prob"]) / 2, 4
                    ),
                    "source": "real_teacher_agreed",
                }
            )
        else:
            disagreed.append(row)

    for path, rows in ((args.out, agreed), (args.disagree_out, disagreed)):
        path.write_text(
            "\n".join(json.dumps(r, ensure_ascii=False) for r in rows) + "\n",
            encoding="utf-8",
        )

    compared = len(agreed) + len(disagreed)
    print(
        f"Second teacher: {args.model} | batches_failed={failed} | compared={compared}"
    )
    print(f"Agreed: {len(agreed)} ({len(agreed) / max(compared, 1):.1%}) -> {args.out}")
    print(f"Agreed distribution: {dict(Counter(r['kind'] for r in agreed))}")
    print(f"Disagreed: {len(disagreed)} -> {args.disagree_out}")
    print(
        f"Disagreement pairs (A->B): {dict(Counter((r['kind_a'], r['kind_b']) for r in disagreed).most_common(8))}"
    )


if __name__ == "__main__":
    main()
