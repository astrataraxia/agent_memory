# Decision Model & Telemetry Architecture

`agent-memory` is a local-first, lossless, single-binary event log memory powered by Rust and SQLite FTS5.
To improve search ranking and event curation without sacrificing single-binary simplicity, Decision model integration follows a single-track **Jev-style (System 1) non-autoregressive decision model** architecture across four phases.

---

## Phase 1: Usage Telemetry & Implicit Feedback (`v0.2` — Implemented)

Before embedding any model, `agent-memory` collects local-only usage signals in SQLite (`usage_log`, schema v2):

- **Privacy-first logging**: `usage_log` stores `query`, `result_count`, `latency_ms`, `relaxed_or`, `caller_agent`, and compact candidate feature snapshots (`event_id`, `rank`, `score`, `bm25`, `role`, `event_type`, `age_days`, `project_match`) in `candidates_json`. **Result bodies and snippets are never stored.**
- **Implicit feedback linking**: When `get_session_context`, `get_event_detail`, `cli_context`, or `cli_detail` is called within 10 minutes of a search, `linked_search_id` links back to the most recent matching search row containing that `event_id`. This yields real-world `follow_up_rate` and `follow_up_mrr` labels.
- **Controls**:
  - CLI inspection: `agent-memory usage [--since 7d|24h|30m|all] [--json]`
  - Opt-out: `usage_metrics = false` in `config.toml` or `AGENT_MEMORY_USAGE_METRICS=false`.

---

## Phase 2: Expanded Evaluation Corpus & Teacher Benchmark (Implemented)

- **Shared 30-case evaluation corpus (`tests/fixtures/eval_corpus.json`)**: Used by both `tests/eval_search.rs` and offline Python benchmarks, covering `exact_code`, `korean_hybrid`, `user_vs_assistant`, `negation`, `decision_recency`, `paraphrase_or_fallback`, and `project_boost`.
- **Offline Teacher benchmark (`scripts/teacher_eval.py`)**:
  - Evaluated 5 free OpenRouter `/api/v1/decisions` models against the 30-case FTS5 baseline (`Recall@1 = 0.767`, `MRR = 0.872`):
    - `nvidia/nemotron-3.5-decision-8b:free`: `Recall@1 = 0.900`, `MRR = 0.944` (`0.44s`)
    - `perplexity/pplx-decider-v1.3:free`: `Recall@1 = 0.900`, `MRR = 0.939` (`0.23s`)
  - Supports `--export-labels <path>` to export `noul` probability soft-labels (`train.jsonl`) for Colab calibration/adaptation.

---

## Phase 3: Open-Weight Jev-Style Model Benchmark & Colab Adaptation (In Progress)

Rather than using traditional tabular ML or legacy BERT encoders, Phase 3 evaluates compact **native single-pass Jev-style decision models** that accept the exact same `(state, questions)` schema (`noul` / `choice` / `score`) with zero text generation:

1. **`convaiinnovations/laya-multilingual`** (322M, `mmBERT-base`, **Apache 2.0**, ONNX INT4 ~278 MB / INT8 ~320–420 MB, 100+ languages including Korean, pure text).
2. **`LiquidAI/d1-omni-600M`** (587M, `LFM2.5-Encoder-350M` trunk + vision/audio, `system_one` single-pass API).

- **Colab one-click benchmark**: `notebooks/decision_model_benchmark.ipynb` (with `notebooks/eval_fts_candidates.json` embedded) runs both models head-to-head on the 30-case corpus in Colab without requiring Rust.
- **Adaptation**: Once the winner is selected, calibrate/adapt it using `usage_log` implicit feedback + Teacher `noul` labels.

---

## Phase 4: Local Opt-in Integration (`--features decision` — Implemented)

- **Default binary**: Stays single-file, zero-ML-dependency, sub-10ms FTS5 search.
- **Opt-in (`--features decision`)**:
  - Uses `ort` + `tokenizers` to load the local fine-tuned `mmBERT-base` INT8 ONNX model (`~/.local/share/agent-memory/models/curation/model_int8.onnx`, 295 MB, ~11–48 ms/event on CPU).
  - Stores derived classifications in `event_curation` (schema v3, pointing back to `event_id`; raw `events` remain lossless).
  - `agent-memory curate` defaults to conversation messages (`event_type = 'message'`, pass `--all-events` to include tool chatter) to avoid wasting inference on raw tool logs.
  - `search_memory` (MCP) and `agent-memory search` (CLI) automatically apply a gentle score multiplier (`1.25x` for `decision`/`preference`/`resolution`, `0.65x` for `noise`) and expose `curated_only` / `curation_kind` (`--curated-only` / `--kind`) filters.
