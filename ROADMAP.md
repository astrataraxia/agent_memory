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

### Unreleased (`main`, post-`v1.0.1`)
- Hardened read-only SQL authorizer, fixed edge bugs across search/ingest/MCP, and unified shared contracts (`38109d3`).
- Optimized storage queries, ingest pipeline, usage metrics, and MCP hot paths (`43c1c9a`, `2aeb267`).

## Next Milestones

### v1.0.2 — Storage & Search Correctness (Audit Backlog)
1. **Schema `v6` migration bundle (`src/storage/mod.rs`)**
   - Wrap any future non-idempotent migrations in explicit transactions (`BEGIN ... PRAGMA user_version = N; COMMIT`).
   - Extend `idx_events_timestamp` to `(timestamp DESC, id DESC)` so recent-sort queries avoid temp B-tree tie-break sorting.
   - Reject databases with `user_version > SCHEMA_VERSION` instead of silently skipping migrations.
2. **Search ranking evaluation — symmetric title boost (`src/storage/query.rs`)**
   - Evaluate extending title boost on non-OR multi-term queries from the first token only to up to `MAX_TITLE_BOOST_TERMS` tokens (matching explicit OR), gated on `tests/eval_search.rs` Recall@1 / MRR benchmarks.
3. **Usage follow-up cross-agent linking policy (`src/storage/usage.rs`)**
   - Decide product policy on whether `find_recent_matching_search` should link follow-ups across different `caller_agent` values (e.g., MCP search followed by CLI detail) or scope strictly to matching `caller_agent`.

### v1.0.3 — Ingest Safety, Accuracy & Performance (Audit Backlog)
1. **Secret redaction Rule 15 tuning with dedicated corpus (`src/ingest/redact.rs`)**
   - Build a false-positive / false-negative corpus before refining generic assignment redaction (reducing code false positives such as `let password = config.password;` while supporting quoted values containing `()` or leading `$` without introducing secret leaks).
2. **OpenCode same-millisecond in-place edit detection (`src/ingest/opencode.rs`)**
   - If same-ms in-place part content mutations are observed in practice, include `SUM(LENGTH(data))` in the OpenCode cursor's `file_size` fingerprint (triggers a one-time idempotent resync of existing OpenCode cursors).
3. **Zero-copy `Cow<'_, str>` ingest text pipeline (`src/text.rs`, `src/ingest/truncate.rs`, `src/ingest/mod.rs`)**
   - Chain `normalize_newlines` → `strip_base64_noise` → `maybe_redact` via `Cow<'_, str>` to eliminate remaining intermediate `String` copies on clean events if ingest profiling justifies the API churn.

### v1.1.0 — Multi-agent Ingest Expansion (Planned)
- Extract a `Source` trait in `src/ingest/` (discover, parse incrementally, normalize to `Event`) with a store-backed sync hook for database sources (Antigravity and OpenCode V2 become implementations).
- Add parsers in order of log-format stability (each with anonymized fixture logs and functional tests; unknown record types are skipped and counted, never fatal):
  1. Codex CLI (`~/.codex/sessions/**/*.jsonl`)
  2. Claude Code (`~/.claude/projects/**/*.jsonl`)
  3. Gemini CLI
  4. Grok (format must be confirmed from real logs first)
- Project identity across agents: normalize `cwd`/repo root so the same project links up across tools.
- Add `agent-memory sources` CLI command to list detected agents and their sync state.

## Later Hardening Backlog
- Better secret detection (gitleaks-grade rules), retroactive re-scan command.
- Retention policy (per project/agent), auto-prune derived data.
- Optional DB encryption (SQLCipher) and explicit export/import for moving between machines.

## On Hold
- **Semantic search:** explicitly deferred unless `v1.0.0` Phase 4 benchmark data proves FTS5 + `query_sql` has an insurmountable bottleneck. If revisited: opt-in Cargo feature (`semantic`) with local multilingual embeddings + `sqlite-vec`, merged with FTS5 via RRF, rebuildable from raw events via `reindex --embeddings`, keeping the default binary dependency-free.

## Non-goals
Cloud sync service, replacing raw logs with summaries, open-loop automatic fact-extraction/pre-classification pipelines, premature vector-DB/embedding layers, becoming a general agent framework.
