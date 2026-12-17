# agent-memory

Local raw event log memory for AI coding agents, backed by Rust and SQLite FTS5. Compiles to a single binary for Linux and Windows with no external database or runtime dependencies.

## Design choices

- **Single binary**: Bundles SQLite and FTS5 statically via `rusqlite`, uses synchronous I/O, and caps the SQLite page cache at 16 MB.
- **Native Korean and code search**: Uses external-content FTS5 (`content='events'`, `tokenize='trigram'`) to avoid storing text twice and match Korean stems across particles. A hybrid query path routes 1-character and 2-character tokens through escaped `LIKE` intersected with trigram matches.
- **Lossless conversation logs**: Stores `user`, `assistant`, and `tool_call` events verbatim. Truncates `tool_result` entries larger than 16 KB with UTF-8 safe head and tail slices (8 KB each) while keeping a `(source_file, source_line)` pointer for `get_event_detail(full=true)` reads from the original transcript.
- **Noise filtering and secret redaction**: Drops Antigravity UI-only tool chatter (`update_focus`, `update_steps`) and keeps `thinking` inside `metadata_json` outside the search index. Masks common secret formats (`sk-...`, `ghp_...`, `AKIA...`, `AIza...`, `Bearer ...`, PEM private keys) before writing to SQLite.
- **Subagent session linking**: Classifies spawned subagent logs under `session_kind = "subagent"` with their `parent_session_id`. Subagent entries stay searchable by default and stay hidden from default session listings unless requested.
- **Incremental sync**: Tracks `(byte_offset, line_number, mtime, size)` per file for O(1) skips. MCP startup runs a one-shot background catch-up sync serialized against per-call lazy syncs capped at 1500 ms.

## Build

On Linux:

```bash
# Default zero-dependency single binary
cargo build --release

# Optional local ONNX INT8 decision/curation support
cargo build --release --features decision

cp target/release/agent-memory ~/.local/bin/agent-memory
```

On Windows:

```powershell
cargo build --release
```

## CLI usage

```bash
# Sync local Antigravity transcripts (--force clears synced rows and vacuums, keeping exclusions)
agent-memory sync
agent-memory sync --force

# Inspect database size and indexed counts
agent-memory stats

# Merge FTS5 index segments and vacuum freed pages
agent-memory compact

# Search across Korean, English, code identifiers, and 1-2 char tokens
agent-memory search "SQLite 락"
agent-memory search "trigram" --role assistant --limit 5 --recent
agent-memory search "버그" --no-subagents
agent-memory search "SQLite" --curated-only
agent-memory search "아키텍처" --kind decision

# Local usage metrics & implicit follow-up MRR
agent-memory usage --since 7d

# Generate a self-contained single-file HTML report (usage, curation, sessions, storage)
agent-memory report --out report.html --since 30d

# Curate conversation messages locally with ONNX INT8 (requires --features decision)
agent-memory curate --limit 200
agent-memory curate --text "앞으로 Python 패키지는 uv로 통일해줘."

# Read surrounding conversation context or full event detail
agent-memory context 42 --before 3 --after 3
agent-memory detail 42 --full

# List recent user sessions (add --include-subagents to include linked subagent sessions)
agent-memory sessions --limit 10
agent-memory sessions --include-subagents --limit 15

# Delete a session and exclude it from future syncs
agent-memory delete-session <session_id> --exclude
```

## MCP configuration

Exposes four tools (`search_memory`, `get_session_context`, `get_event_detail`, `list_recent_sessions`) over stdio JSON-RPC 2.0:

```json
{
  "mcpServers": {
    "agent-memory": {
      "command": "/usr/local/bin/agent-memory",
      "args": ["mcp"]
    }
  }
}
```

On Windows, point `"command"` to `agent-memory.exe`.

## Configuration

Defaults require no setup:

- **Database path**: `~/.local/share/agent-memory/memory.db` on Linux, `%LOCALAPPDATA%\agent-memory\memory.db` on Windows. Override with `AGENT_MEMORY_DB` or `--db <path>`.
- **Antigravity home**: `~/.gemini/antigravity` by default. Override with `ANTIGRAVITY_HOME` or `--antigravity-home <path>`.
- **Optional TOML config**: `~/.config/agent-memory/config.toml` on Linux, `%APPDATA%\agent-memory\config.toml` on Windows:

```toml
max_tool_result_bytes = 16384
lazy_sync_budget_ms = 1500
redact_secrets = true
usage_metrics = true
auto_curate = true
auto_curate_limit = 50
# curation_model_dir = "/path/to/models/curation"
exclude_sessions = []
```

## Testing

Unit tests live inside `src/**/*.rs`, and functional test suites live under `tests/functional_*.rs`:

```bash
# Unit tests only
cargo test --lib

# Functional suites only (ingest, search, mcp, cli)
cargo test --test '*'

# Full suite
cargo test
```

## Roadmap

See [ROADMAP.md](ROADMAP.md).
