# Roadmap

Position: **local-first, lossless, zero-setup raw event log memory shared across multiple AI coding agents** (Antigravity, OpenCode, Codex, Claude Code, Gemini CLI, Grok, ...).

Principles
1. Raw append-only event logs are the sole source of truth; defer compression, filtering, and reasoning to query time (closed-loop) rather than pre-classifying or summarizing at ingest (open-loop).
2. No server, no API key, no ML/LLM runtime dependencies — single zero-dependency Rust binary powered by SQLite FTS5 + read-only SQL.
3. Preserve safety and integrity guardrails at ingest (secret redaction, self-memory recursion filtering, and lossless `full=true` source pointers), while keeping task/reasoning context verbatim.
4. Any optional derived record or index must remain rebuildable and point back to original `event_id`s.

## Shipped

### v0.1.0 (Released)
- SQLite FTS5 (trigram) event store with Korean, code identifier, and 1–2 char token search.
- Antigravity transcript ingest with incremental sync, secret redaction, `tool_result` truncation, subagent linking, noise filtering, and cross-process sync lock.
- CLI (`sync`, `search`, `context`, `detail`, `sessions`, `stats`, `compact`, `delete-session`) and stdio MCP server.

### v1.0.0 — Bitter Lesson Architecture (Released)
Aligns the codebase with the closed-loop raw-log philosophy described in *The bitter lesson for agent memory* (Hatchery) and validated in `clavia-labs/agent-memory-benchmarks`.
- **Removed open-loop layers:** dropped ONNX `--features decision` classifier (`ort`, `tokenizers`, `curate`, `auto_curate*`), `curated_memories` (`remember`/`recall`/`unsummarized`), ranking boost/penalty (`1.25x`/`0.65x`), and HTML report Curation/Knowledge tabs. Schema migration `v5` idempotently drops legacy tables while preserving `sessions`, `events`, and `usage_log`.
- **Lossless ingest (`thinking` & UI tool events):** stores reasoning/thinking as `event_type = 'thinking'` rows indexed by FTS5, and preserves `update_focus` / `update_steps` and `"OK"` tool results verbatim (retaining secret redaction, self-memory recursion filtering, and 16 KB truncation backed by `full=true` source pointers).
- **Query-time exploration (`query_sql` & scoped filters):** added read-only SQLite query tool (`query_sql` / `agent-memory sql`) with `SQLITE_OPEN_READ_ONLY`, `PRAGMA query_only = ON`, single read-only statement validation, row/length caps, and `progress_handler` timeout; added `from_date`/`to_date`, `session_ids`, and `offset` pagination.
- **Multi-agent & observability foundation:** added OpenCode V2 SQLite ingest (`~/.local/share/opencode/opencode.db`) with `--agent`/`source_agent` filtering, local-only `usage_log` metrics (`agent-memory usage --since 7d`), single-file HTML report (`agent-memory report`), 30-case search eval (`tests/eval_search.rs`), and 3-tier formal verification (`proptest`, TLA+, Kani).
- **Reproducible benchmarks (Phase 4):** added LongMemEval-style adapter in `benchmarks/` comparing raw FTS5 alone (`6/12`, ~3,167 tokens) vs raw FTS5 + `query_sql` (`12/12`, ~1,148 tokens).
- **Docs & skill:** updated `skills/agent-memory/SKILL.md` around raw-log search (`search_memory` → `get_session_context` → `get_event_detail` + `query_sql`) and simplified `README.md` / `CHANGELOG.md`.

### v1.0.1 — Search Correctness & Service Facade (Released)
- Added explicit uppercase `OR` query parsing (`QueryBranch`) and hybrid FTS5 + short-token `OR` execution.
- Unified CLI and MCP through `MemoryService` (`src/service.rs`) and decomposed `execute_search` around `MatchPlan`.
- Fixed BM25 score leakage in hybrid `OR` queries and applied symmetric title boost on explicit `OR` queries.

### v1.0.3 — Hardening, Correctness & Zero-Copy Ingest (Released)
- Hardened `query_sql` read-only guard with a SQLite parser-level authorizer and `SQLITE_LIMIT_ATTACHED = 0`, fixed edge bugs, unified shared contracts, and optimized storage/ingest/usage/MCP hot paths (`43c1c9a`, `2aeb267`, `38109d3`).
- Added transactional schema `v6` migration with composite `idx_events_timestamp (timestamp DESC, id DESC)` and rejection of `user_version > SCHEMA_VERSION` (`9a6f1d7`).
- Extended symmetric title boost to non-OR multi-term queries with zero `eval_search` regression (`4ca76d8`).
- Scoped `usage_log` follow-up search linking strictly to matching `caller_agent` (`5d587e8`).
- Refined secret redaction Rule 15 against a dedicated FP/FN corpus (`tests/fixtures/redact_corpus.json`) (`7ca98af`).
- Added `SUM(LENGTH(data))` fingerprinting to detect OpenCode same-millisecond in-place edits (`832b08a`).
- Chained zero-copy `Cow<'_, str>` text processing across Antigravity and OpenCode ingest adapters (`0ca45f2`).

## Next Milestones
No upcoming milestones currently scheduled.

## Non-goals
Cloud sync service, replacing raw logs with summaries, open-loop automatic fact-extraction/pre-classification pipelines, premature vector-DB/embedding layers, becoming a general agent framework.
