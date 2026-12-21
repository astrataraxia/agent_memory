# Roadmap

Position: **local-first, lossless, zero-setup memory ledger shared across multiple AI coding agents** (Antigravity, Codex, Grok, Claude Code, Gemini CLI, ...).

Principles
1. Raw logs are the source of truth; summaries/embeddings/facts are derived and rebuildable.
2. No server, no API key, single binary by default; heavy features are opt-in (feature flags).
3. Every derived item points back to an original `event_id`.

## v0.2: Usage metrics and adoption (Implemented)
- `usage_log` table: tool/CLI call, query, result count, latency, caller agent, timestamp (no result bodies). — implemented
- `agent-memory usage [--since 7d]`: calls per tool/agent, zero-result rate, repeated-query rate, and "follow-up rate" (search followed by context/detail = result was used). — implemented
- Metrics are local only and can be disabled (`usage_metrics = false`). — implemented
- Agent usage skill (`skills/agent-memory/SKILL.md`) guiding agents to call `recall` / `search_memory` first. — implemented
- Expanded `tests/eval_search.rs` (30-case shared corpus in `tests/fixtures/eval_corpus.json`) to track `Recall@1` and `MRR`. — implemented

## v0.3: Multi-agent ingest (In Progress)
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

## v0.4: Semantic search (opt-in)
- Cargo feature `semantic`: local multilingual embeddings + `sqlite-vec`, merged with FTS5 via RRF.
- `reindex --embeddings` rebuilds from raw events. Default binary stays dependency-free.
- Decide with v0.2 data: ship only if the zero-result rate shows keyword search is the bottleneck.

## v0.5: Curated memory layer (Implemented)
- `remember` / `recall` MCP tools and CLI (`remember`, `recall`, `unsummarized`); `curated_memories` table for `pattern`, `troubleshooting`, `preference`, and `session_summary`, each with `source_event_ids`. — implemented
- `topic_key` supersede/archive semantics (latest active wins, history kept). — implemented
- Summaries are written by the calling agent; the default binary stays LLM-free. — implemented

## v0.6+: Hardening
- Better secret detection (gitleaks-grade rules), retroactive re-scan command.
- Retention policy (per project/agent), auto-prune derived data.
- Optional DB encryption (SQLCipher) and explicit export/import for moving between machines.

## Non-goals
Cloud sync service, replacing raw logs with summaries, becoming a general agent framework.
