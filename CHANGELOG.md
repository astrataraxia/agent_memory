# Changelog

All notable changes to this project are documented here.
Format: [Keep a Changelog](https://keepachangelog.com/en/1.1.0/); versioning: [SemVer](https://semver.org/).

## [Unreleased]

### Added
- **OpenCode V2 SQLite ingest**: Ingests `~/.local/share/opencode/opencode.db` (`session_v2`, `session_message`, `session_part`) with parent/subagent linking, reasoning metadata, tool calls/results, and `--agent` / `source_agent` filtering.
- **Curated memory layer (`remember` / `recall`)**: New MCP tools and CLI subcommands (`remember`, `recall`, `unsummarized`) storing distilled `pattern`, `troubleshooting`, `preference`, and `session_summary` entries with `topic_key` supersede semantics and `source_event_ids` links.
- **Optional local ONNX curation (`--features decision`)**: Local `mmBERT-base` INT8 ONNX classifier (`agent-memory curate`), non-blocking background `auto_curate`, and `--curated-only` / `--kind` search filters with graceful no-op fallback when no model is installed.
- **Usage telemetry**: Local-only `usage_log` metrics (`agent-memory usage --since 7d`) tracking search latency, zero-result rate, and implicit follow-up MRR.
- **Self-contained HTML report**: `agent-memory report` generating a single-file dashboard covering usage, curation, curated knowledge, sessions, and storage.
- **3-tier formal verification**: Property-based tests (`tests/proptest_core.rs`), TLA+ protocol model (`formal/tla/IngestSync.tla`), and Kani bounded proofs (`src/ingest/truncate.rs`), plus fixes for bugs uncovered during verification.
- **Agent skill guide**: Added `skills/agent-memory/SKILL.md` for Antigravity and OpenCode workflows.

## [0.1.0] - 2026-12-08

### Added
- SQLite FTS5 (trigram) event store with Korean, code identifier and 1-2 char token search.
- Antigravity transcript ingest with incremental sync, secret redaction and tool_result truncation.
- Subagent session linking, noise filtering, cross-process sync lock.
- CLI: `sync`, `search`, `context`, `detail`, `sessions`, `stats`, `compact`, `delete-session`.
- Stdio MCP server (`agent-memory mcp`) with `search_memory`, `get_session_context`, `get_event_detail`, `list_recent_sessions`.

[0.1.0]: https://github.com/astrataraxia/agent_memory/releases/tag/v0.1.0
