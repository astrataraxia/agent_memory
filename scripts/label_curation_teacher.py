#!/usr/bin/env python3
"""Label local agent-memory events for curation (decision/preference/resolution/noise)
using OpenRouter's free /api/v1/decisions Teacher API.

Features:
- Stratified sampling across user, assistant, and tool_result turns
- Extra anonymization/masking (home paths, emails, secret tokens) before API calls
- Batches 5 turns per single /api/v1/decisions request (200 turns = only 40 requests)
- Automatic fallback across free Teacher models on HTTP 429
"""

import argparse
import json
import re
import sqlite3
import time
import urllib.error
import urllib.request
from collections import Counter
from pathlib import Path

from teacher_eval import load_api_key

TEACHER_MODELS = [
    "perplexity/pplx-decider-v1.3:free",
    "nvidia/nemotron-3.5-decision-8b:free",
    "perplexity/pplx-decider-flash-v1.3:free",
]

EMAIL_RE = re.compile(r"[A-Za-z0-9._%+-]+@[A-Za-z0-9.-]+\.[A-Za-z]{2,}")
HOME_UNIX_RE = re.compile(r"/home/[A-Za-z0-9._-]+")
HOME_WIN_RE = re.compile(r"[A-Za-z]:\\Users\\[A-Za-z0-9._-]+", re.IGNORECASE)
SECRET_RE = re.compile(
    r"(sk-[A-Za-z0-9_-]{16,}|ghp_[A-Za-z0-9]{20,}|AIza[0-9A-Za-z_-]{20,}|Bearer\s+[A-Za-z0-9._-]{16,})"
)


def anonymize_text(text: str) -> str:
    s = HOME_UNIX_RE.sub("/home/<user>", text)
    s = HOME_WIN_RE.sub(r"C:\\Users\\<user>", s)
    s = EMAIL_RE.sub("<email>", s)
    s = SECRET_RE.sub("<redacted>", s)
    return " ".join(s.split())


def sample_stratified_events(
    db_path: Path, limit: int
) -> list[tuple[int, str, str, str]]:
    conn = sqlite3.connect(f"file:{db_path}?mode=ro", uri=True)
    # Stratified quotas: 45% assistant, 35% user, 20% tool_result
    n_assistant = int(limit * 0.45)
    n_user = int(limit * 0.35)
    n_tool = limit - n_assistant - n_user

    def fetch_role(
        role: str, ev_type: str, count: int
    ) -> list[tuple[int, str, str, str]]:
        return conn.execute(
            """
            SELECT id, role, event_type, content
            FROM events
            WHERE role = ?1 AND event_type = ?2
              AND LENGTH(TRIM(content)) BETWEEN 15 AND 4000
            ORDER BY RANDOM()
            LIMIT ?3
            """,
            (role, ev_type, count),
        ).fetchall()

    rows = (
        fetch_role("assistant", "message", n_assistant)
        + fetch_role("user", "message", n_user)
        + fetch_role("tool", "tool_result", n_tool)
    )
    conn.close()
    return rows


def label_batch(
    api_key: str, models: list[str], batch: list[tuple[int, str, str, str]]
) -> tuple[list[dict], str]:
    state_lines = []
    questions = {}
    for i, (_, role, ev_type, clean_text) in enumerate(batch):
        state_lines.append(f"[{i}] ({role}/{ev_type}) {clean_text[:500]}")
        questions[f"kind_{i}"] = {
            "type": "choice",
            "instructions": f"Classify item [{i}] into one coding-agent memory category.",
            "criteria": {
                "decision": "Explicit technical/architectural choice, design decision, or migration",
                "preference": "Persistent user rule, workflow preference, or coding constraint",
                "resolution": "Root-cause diagnosis and concrete bug/error fix",
                "noise": "Transient chatter, progress log, raw tool output, or low-value status",
            },
        }
        questions[f"save_{i}"] = {
            "type": "noul",
            "instructions": f"Is item [{i}] worth saving as a curated long-term memory?",
        }

    state = "\n\n".join(state_lines)

    last_err: Exception | None = None
    for model in models:
        body = json.dumps(
            {"model": model, "state": state, "questions": questions}
        ).encode("utf-8")
        req = urllib.request.Request(
            "https://openrouter.ai/api/v1/decisions",
            data=body,
            headers={
                "Authorization": f"Bearer {api_key}",
                "Content-Type": "application/json",
            },
            method="POST",
        )
        try:
            with urllib.request.urlopen(req, timeout=25) as resp:
                data = json.loads(resp.read().decode("utf-8"))
            ans = data.get("answers", {})
            results = []
            for i, (ev_id, role, ev_type, clean_text) in enumerate(batch):
                kind = ans.get(f"kind_{i}", {}).get("choice", "noise")
                save_prob = float(ans.get(f"save_{i}", {}).get("noul", 0.0))
                results.append(
                    {
                        "event_id": ev_id,
                        "role": role,
                        "event_type": ev_type,
                        "text": clean_text[:600],
                        "kind": kind,
                        "worth_saving": save_prob >= 0.5,
                        "worth_saving_prob": round(save_prob, 4),
                        "teacher": model,
                    }
                )
            return results, model
        except urllib.error.HTTPError as e:
            last_err = e
            if e.code == 429:
                time.sleep(1.5)
                continue
            continue
        except Exception as e:
            last_err = e
            continue

    raise RuntimeError(f"All teacher models failed: {last_err}")


def main() -> None:
    parser = argparse.ArgumentParser(
        description="Auto-label local agent-memory events in batches via OpenRouter /api/v1/decisions"
    )
    parser.add_argument(
        "--db",
        type=Path,
        default=Path.home() / ".local" / "share" / "agent-memory" / "memory.db",
    )
    parser.add_argument("--limit", type=int, default=200)
    parser.add_argument("--batch-size", type=int, default=5)
    parser.add_argument("--out", type=Path, required=True)
    args = parser.parse_args()

    api_key = load_api_key()
    raw_rows = sample_stratified_events(args.db, args.limit)
    cleaned = [
        (ev_id, role, ev_type, anonymize_text(content))
        for ev_id, role, ev_type, content in raw_rows
    ]

    labeled = []
    errors = 0
    for start in range(0, len(cleaned), args.batch_size):
        batch = cleaned[start : start + args.batch_size]
        try:
            res, used_model = label_batch(api_key, TEACHER_MODELS, batch)
            labeled.extend(res)
        except Exception as exc:
            errors += 1
            print(f"[warn] batch {start // args.batch_size}: {exc}")

    args.out.parent.mkdir(parents=True, exist_ok=True)
    args.out.write_text(
        "\n".join(json.dumps(r, ensure_ascii=False) for r in labeled) + "\n",
        encoding="utf-8",
    )
    dist = Counter(r["kind"] for r in labeled)
    print(
        f"Labeled {len(labeled)}/{len(cleaned)} real events "
        f"(batches_failed={errors}) -> {args.out}"
    )
    print(f"Class distribution: {dict(dist)}")


if __name__ == "__main__":
    main()
