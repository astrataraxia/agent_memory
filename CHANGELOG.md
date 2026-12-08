# Changelog

All notable changes to this project are documented here.
Format: [Keep a Changelog](https://keepachangelog.com/en/1.1.0/); versioning: [SemVer](https://semver.org/).

## [0.1.0] - 2026-12-08

### Added
- SQLite FTS5 (trigram) event store with Korean, code identifier and 1-2 char token search.
- Antigravity transcript ingest with incremental sync, secret redaction and tool_result truncation.
- Subagent session linking, noise filtering, cross-process sync lock.
- CLI: `sync`, `search`, `context`, `detail`, `sessions`, `stats`, `compact`, `delete-session`.
- Stdio MCP server (`agent-memory mcp`) with `search_memory`, `get_session_context`, `get_event_detail`, `list_recent_sessions`.

[0.1.0]: https://github.com/astrataraxia/agent_memory/releases/tag/v0.1.0
