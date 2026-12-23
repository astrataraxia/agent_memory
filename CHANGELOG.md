# Changelog

All notable changes to this project are documented here.
Format: [Keep a Changelog](https://keepachangelog.com/en/1.1.0/); versioning: [SemVer](https://semver.org/).

## [1.0.1] - 2026-12-23

Search correctness and architectural cleanup release driven by real `usage_log` failure patterns and `ripwire` / `pstack` review.

### Added
- **Explicit uppercase `OR` query support**: Added `OR` branch parsing (`QueryBranch`) and hybrid FTS5 + 1–2 char short-token `OR` execution in `search_memory` and `agent-memory search`, resolving zero-hit and fallback latency issues observed in `usage_log` (`skill OR 스킬`, grouped phrase/AND `OR` queries, and multi-term FTS `OR` queries).
- **`MemoryService` application facade (`src/service.rs`)**: Unified lazy sync locking/budgeting, `merge_session_filters`, `usage_metrics` timing/recording, and raw-source recovery callbacks shared across CLI and MCP, with dedicated unit tests.

### Changed
- Decomposed `Storage::execute_search` around `MatchPlan` (`FtsOnly`, `HybridAnd`, `HybridOr`, `ShortOnly`), avoiding redundant FTS5 execution on hybrid `OR` queries and reducing `execute_search` complexity (`59 → 16`) and `parse_query` complexity (`56 → 24`).
- Decomposed `src/main.rs` (`main` complexity `135 → 1`) with `clap::Args` structs and per-command handlers, and decomposed `src/mcp/tools.rs` (`execute_tool` complexity `60 → 1`) into focused per-tool handlers.
- Moved `BatchDetailItem` to `src/domain.rs` (re-exported from `src/mcp/format.rs` for compatibility).
- Updated `search_memory` MCP schema description, `README.md`, and `skills/agent-memory/SKILL.md` to document explicit uppercase `OR` syntax.

### Fixed
- Prevented BM25 score leakage from failed multi-term FTS branches into hybrid `OR` hits (e.g. `skill nonmatch_xyz OR 스킬`).
- Applied symmetric session-title boost across up to 8 unique positive tokens on explicit `OR` queries instead of checking only the first token.

## [1.0.0] - 2026-12-22

Major architectural release aligning `agent-memory` with the closed-loop raw-log philosophy (*The bitter lesson for agent memory*): zero ML runtime dependencies, lossless verbatim event logging, SQLite FTS5, and guarded read-only SQL exploration.

### Breaking Changes
- Removed `--features decision` (local INT8 ONNX classifier, `ort`, `tokenizers`, `agent-memory curate`, `--curated-only`, `--kind`, `auto_curate*` config, training notebook, labeling scripts, and `docs/decision-architecture.md`).
- Removed the `curated_memories` layer (`remember`, `recall`, `unsummarized` MCP tools and CLI commands, plus HTML report Curation and Knowledge tabs).
- SQLite schema migration `v5` idempotently drops legacy `event_curation`, `curated_memories`, `curated_memories_fts`, and related triggers from pre-existing databases while preserving `sessions`, `events`, and `usage_log`.

### Added
- **Read-only SQL tool (`query_sql` / `agent-memory sql`)**: Isolated `SQLITE_OPEN_READ_ONLY` connection on file DBs, `PRAGMA query_only = ON`, single read-only statement validation (`SELECT`, `WITH`, `EXPLAIN SELECT`), `stmt.readonly()`, 8,192-char query cap, `max_rows` (up to 500), cell truncation, and `progress_handler` timeout (`50..=10000 ms`) via `rusqlite`'s `hooks` feature.
- **Searchable `thinking` events**: Added `EventType::Thinking` (`thinking`) so Antigravity `thinking` and OpenCode `reasoning` blocks are indexed as separate FTS5-searchable events instead of hidden in `metadata_json`.
- **Scoped filters & pagination**: Added `session_ids`, `date_from`/`date_to` (aliases `from_date`/`to_date`), and `offset` pagination to `search_memory`, `list_recent_sessions`, and CLI `search` / `sessions`.
- **OpenCode V2 SQLite ingest**: Ingests `~/.local/share/opencode/opencode.db` (`session_v2`, `session_message`, `session_part`) with parent/subagent linking, tool calls/results, and `--agent` / `source_agent` filtering.
- **Usage telemetry**: Local-only `usage_log` metrics (`agent-memory usage --since 7d`) tracking search latency, zero-result rate, and implicit follow-up MRR.
- **Self-contained HTML report**: `agent-memory report` generating a single-file dashboard covering events, usage, search gaps, sessions, and storage.
- **3-tier formal verification**: Property-based tests (`tests/proptest_core.rs`), TLA+ protocol model (`formal/tla/IngestSync.tla`), and Kani bounded proofs (`src/ingest/truncate.rs`).
- **Benchmark harness**: Added `benchmarks/run_bench.py` and `benchmarks/fixtures/longmemeval_mini.json` comparing `fts5_only` vs `fts5_plus_sql` over a persistent MCP release binary with interleaved A/B trials.
- **Agent skill guide**: `skills/agent-memory/SKILL.md` for raw-log-first + `query_sql` workflows in Antigravity and OpenCode.

### Changed
- Antigravity and OpenCode ingest now preserve UI tool events (`update_focus`, `update_steps`) and `"OK"` tool results verbatim while retaining secret redaction, self-memory recursion filtering (including `query_sql`), and 16 KB truncation backed by `full=true` source pointers.
- Removed open-loop ranking bias (`1.25x` / `0.65x` curation multipliers) from `src/storage/query.rs`.
- Collapsed identical `replace_existing` session upsert branches in `src/storage/writer.rs`.

## [0.1.0] - 2026-12-08

### Added
- SQLite FTS5 (trigram) event store with Korean, code identifier and 1-2 char token search.
- Antigravity transcript ingest with incremental sync, secret redaction and tool_result truncation.
- Subagent session linking, noise filtering, cross-process sync lock.
- CLI: `sync`, `search`, `context`, `detail`, `sessions`, `stats`, `compact`, `delete-session`.
- Stdio MCP server (`agent-memory mcp`) with `search_memory`, `get_session_context`, `get_event_detail`, `list_recent_sessions`.

[1.0.1]: https://github.com/astrataraxia/agent_memory/compare/v1.0.0...v1.0.1
[1.0.0]: https://github.com/astrataraxia/agent_memory/compare/v0.1.0...v1.0.0
[0.1.0]: https://github.com/astrataraxia/agent_memory/releases/tag/v0.1.0
