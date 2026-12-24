# Roadmap

Position: **local-first, lossless, zero-setup raw event log memory shared across multiple AI coding agents** (Antigravity, OpenCode, Codex, Claude Code, Gemini CLI, Grok, ...).

Principles
1. Raw append-only event logs are the sole source of truth; defer compression, filtering, and reasoning to query time (closed-loop) rather than pre-classifying or summarizing at ingest (open-loop).
2. No server, no API key, no ML/LLM runtime dependencies — single zero-dependency Rust binary powered by SQLite FTS5 + read-only SQL.
3. Preserve safety and integrity guardrails at ingest (secret redaction, self-memory recursion filtering, and lossless `full=true` source pointers), while keeping task/reasoning context verbatim.
4. Any optional derived record (e.g., explicit `curated_memories`) must remain rebuildable and point back to original `event_id`s.

## v1.0: Bitter Lesson Architecture (Implemented — v1.0.0)

Aligns the codebase with the closed-loop raw-log philosophy described in *The bitter lesson for agent memory* (Hatchery) and validated in `clavia-labs/agent-memory-benchmarks`.

### Phase 1 — Subtract open-loop biases & pre-classification (Implemented)
- **Remove `recall`-first bias:** rewrite `skills/agent-memory/SKILL.md` around raw-log search (`search_memory` → `get_session_context` → `get_event_detail`).
- **Remove pre-classification ML (`--features decision`):** drop the local INT8 ONNX classifier (`ort`, `tokenizers`), `event_curation`, ranking boost/penalty (`1.25x`/`0.65x`), `auto_curate`, model download docs, training notebook, and labeling scripts.
- **Remove `curated_memories` (`remember`/`recall`/`unsummarized`):** drop derived summary/note tables, MCP tools, CLI commands, and HTML report Curation/Knowledge tabs.
- **Schema migration `v5`:** idempotently drop legacy `event_curation`, `curated_memories`, `curated_memories_fts`, and triggers from pre-existing databases while keeping `sessions`, `events`, and `usage_log` intact.
- **Retained guardrails (Keep):** secret redaction (`sk-...`, `ghp_...`, `AKIA...`, `AIza...`, `Bearer ...`, PEM keys), self-memory recursion filtering, and 16 KB `tool_result` truncation backed by `full=true` source pointers.

### Phase 2 — Lossless ingest (`thinking` & UI tool events) (Implemented)
- **Make `thinking`/reasoning searchable:** store reasoning/thinking as dedicated `event_type = 'thinking'` rows indexed by FTS5 instead of hiding it inside `metadata_json`.
- **Preserve UI tool events verbatim:** store `update_focus` / `update_steps` (and trivial `"OK"` tool results) in `events` instead of dropping them at ingest; filter at query time when needed.

### Phase 3 — Query-time exploration primitives (`query_sql` & scoped filters) (Implemented)
- Add a first-class read-only SQLite query tool (`query_sql`, MCP + CLI `sql`) guarded by `SQLITE_OPEN_READ_ONLY`, `PRAGMA query_only = ON`, single read-only statement validation, row limit (`max_rows`), query length cap, and execution timeout (`progress_handler`).
- Add `from_date`, `to_date`, `session_ids` filters, and `offset` pagination to `search_memory` and `list_recent_sessions`.

### Phase 4 — Reproducible benchmark verification (Implemented)
- Added a lightweight LongMemEval-style benchmark adapter in `benchmarks/` inspired by `clavia-labs/agent-memory-benchmarks`.
- Measured accuracy, estimated tokens, errors, and interleaved A/B latency comparing raw FTS5 alone (`6/12`, ~3,167 tokens) vs raw FTS5 + `query_sql` (`12/12`, ~1,148 tokens).

### Phase 5 — Release & docs simplification (`v1.0.0`) (Implemented)
- Simplified `README.md`, `CHANGELOG.md`, and `Cargo.toml` around the zero-ML raw-log + FTS5 + read-only SQL architecture and bumped crate version to `1.0.0`.

## Historical / Prior Milestones (v0.2–v0.5)

### v0.2: Usage metrics and adoption (Implemented)
- `usage_log` table: tool/CLI call, query, result count, latency, caller agent, timestamp (no result bodies). — implemented
- `agent-memory usage [--since 7d]`: calls per tool/agent, zero-result rate, repeated-query rate, and "follow-up rate" (search followed by context/detail = result was used). — implemented
- Metrics are local only and can be disabled (`usage_metrics = false`). — implemented
- Agent usage skill (`skills/agent-memory/SKILL.md`) guiding agents to call `recall` / `search_memory` first. — implemented (**superseded in `v1.0`**: shifts to raw-log search first)
- Expanded `tests/eval_search.rs` (30-case shared corpus in `tests/fixtures/eval_corpus.json`) to track `Recall@1` and `MRR`. — implemented

### v0.3: Multi-agent ingest (In Progress)
- Extract a `Source` trait (discover files, parse incrementally, normalize to `Event`); Antigravity becomes one implementation, with a store-backed sync hook for database sources (implemented for OpenCode V2 SQLite).
- Add `agent` (source) column and `--agent` filter on search/sessions/MCP tools; cross-agent search stays the default.
- Parsers, in order of how stable/documented the log format is:
  0. OpenCode V2 (`~/.local/share/opencode/opencode.db`) — implemented
  1. Codex CLI (`~/.codex/sessions/**/*.jsonl`)
  2. Claude Code (`~/.claude/projects/**/*.jsonl`)
  3. Gemini CLI
  4. Grok (format must be confirmed from real logs first)
- Parser rule: each new parser ships with anonymized fixture logs and a functional test. Unknown record types are skipped and counted, never fatal.
- Project identity across agents: normalize `cwd`/repo root so the same project links up across tools.
- `agent-memory sources` to list detected agents and their sync state.

### v0.4: Semantic search (Deferred / On Hold)
- Explicitly deferred unless Phase 3 benchmark data proves FTS5 + `query_sql` has an insurmountable bottleneck.
- If ever revisited: opt-in Cargo feature (`semantic`) with local multilingual embeddings + `sqlite-vec`, merged with FTS5 via RRF, rebuildable from raw events via `reindex --embeddings`, keeping the default binary dependency-free.

### v0.5: Curated memory layer (Removed in `v1.0`)
- Previously added `remember` / `recall` MCP tools, CLI commands, and `curated_memories` table; removed in `v1.0` Phase 1 to eliminate open-loop derived note layers in favor of raw-log FTS5 + read-only SQL.

## Post-v1.0: Hardening
- Better secret detection (gitleaks-grade rules), retroactive re-scan command.
- Retention policy (per project/agent), auto-prune derived data.
- Optional DB encryption (SQLCipher) and explicit export/import for moving between machines.

### Next Milestone Backlog (Deferred from v1.0.1 Audit)
Items intentionally deferred to dedicated follow-up milestones due to schema versioning, ranking evaluation, product policy, or corpus validation requirements:

1. **Schema `v6` migration bundle (`src/storage/mod.rs`)**
   - Wrap any future non-idempotent migrations in explicit transactions (`BEGIN ... PRAGMA user_version = N; COMMIT`).
   - Extend `idx_events_timestamp` to `(timestamp DESC, id DESC)` so recent-sort queries avoid temp B-tree tie-break sorting.
   - Reject databases with `user_version > SCHEMA_VERSION` instead of silently skipping migrations.
2. **Search ranking evaluation — symmetric title boost (`src/storage/query.rs`)**
   - Evaluate extending title boost on non-OR multi-term queries from the first token only to up to `MAX_TITLE_BOOST_TERMS` tokens (matching explicit OR), gated on `tests/eval_search.rs` Recall@1 / MRR benchmarks.
3. **Secret redaction Rule 15 tuning with dedicated corpus (`src/ingest/redact.rs`)**
   - Build a false-positive / false-negative corpus before refining generic assignment redaction (reducing code false positives such as `let password = config.password;` while supporting quoted values containing `()` or leading `$` without introducing secret leaks).
4. **Usage follow-up cross-agent linking policy (`src/storage/usage.rs`)**
   - Decide product policy on whether `find_recent_matching_search` should link follow-ups across different `caller_agent` values (e.g., MCP search followed by CLI detail) or scope strictly to matching `caller_agent`.
5. **OpenCode same-millisecond in-place edit detection (`src/ingest/opencode.rs`)**
   - If same-ms in-place part content mutations are observed in practice, include `SUM(LENGTH(data))` in the OpenCode cursor's `file_size` fingerprint (triggers a one-time idempotent resync of existing OpenCode cursors).
6. **Zero-copy `Cow<'_, str>` ingest text pipeline (`src/text.rs`, `src/ingest/truncate.rs`, `src/ingest/mod.rs`)**
   - Chain `normalize_newlines` → `strip_base64_noise` → `maybe_redact` via `Cow<'_, str>` to eliminate remaining intermediate `String` copies on clean events if ingest profiling justifies the API churn.

## Non-goals
Cloud sync service, replacing raw logs with summaries, open-loop automatic fact-extraction/pre-classification pipelines, premature vector-DB/embedding layers, becoming a general agent framework.
