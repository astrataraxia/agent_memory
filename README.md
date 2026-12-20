# agent-memory

Local raw event log memory for AI coding agents, backed by Rust and SQLite FTS5. Compiles to a single binary for Linux and Windows with no external database or runtime dependencies.

## Design choices

- **Single binary**: Bundles SQLite and FTS5 statically via `rusqlite`, uses synchronous I/O, and caps the SQLite page cache at 16 MB.
- **Native Korean and code search**: Uses external-content FTS5 (`content='events'`, `tokenize='trigram'`) to avoid storing text twice and match Korean stems across particles. A hybrid query path routes 1-character and 2-character tokens through escaped `LIKE` intersected with trigram matches.
- **Multi-agent lossless conversation logs**: Ingests Antigravity JSONL transcripts and OpenCode V2 SQLite sessions (`session_v2`, `session_message`, `session_part`). Stores `user`, `assistant`, `tool_call`, and `tool_result` events verbatim. Truncates `tool_result` entries larger than 16 KB with UTF-8 safe head and tail slices (8 KB each) while keeping a source pointer for `get_event_detail(full=true)` reads from the original transcript or OpenCode database.
- **Noise filtering and secret redaction**: Drops Antigravity UI-only tool chatter (`update_focus`, `update_steps`) plus self-memory MCP calls/results, and keeps `thinking`/reasoning inside `metadata_json` outside the search index. Masks common secret formats (`sk-...`, `ghp_...`, `AKIA...`, `AIza...`, `Bearer ...`, PEM private keys) before writing to SQLite.
- **Subagent session linking**: Classifies spawned subagent logs/sessions under `session_kind = "subagent"` with their `parent_session_id`. Subagent entries stay searchable by default and stay hidden from default session listings unless requested.
- **Incremental sync**: Tracks `(byte_offset, line_number, mtime, size)` per transcript file for O(1) skips, and per-session fingerprints for store-backed sources such as OpenCode so mutable parts/text updates are re-indexed. MCP startup runs a one-shot background catch-up sync serialized against per-call lazy syncs capped at 1500 ms.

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
# Sync local Antigravity transcripts + OpenCode V2 sessions (--force clears synced rows and vacuums, keeping exclusions)
agent-memory sync
agent-memory sync --force
agent-memory search "OpenCode" --agent opencode
agent-memory sessions --agent opencode --include-subagents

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

### OpenCode integration (V2)

OpenCode V2 reads MCP servers from `mcp.servers` (not directly under `mcp`). Add this to global `~/.config/opencode/opencode.jsonc` or a project `opencode.jsonc`:

```jsonc
{
  "$schema": "https://opencode.ai/config.json",
  "mcp": {
    "servers": {
      "agent-memory": {
        "type": "local",
        "command": ["/usr/local/bin/agent-memory", "mcp"],
        // Optional: expose the four tools directly instead of through Code Mode.
        "codemode": false
      }
    }
  }
}
```

Or from the CLI:

```sh
opencode mcp add agent-memory --global -- /usr/local/bin/agent-memory mcp
```

OpenCode session data is stored in SQLite at `~/.local/share/opencode/opencode.db` (override with `OPENCODE_HOME`, `--opencode-home`, or `opencode_home` in `config.toml`). `agent-memory sync` ingests `session_v2` / `session_message` / `session_part` rows, including parent/subagent session links, reasoning metadata, tool calls, and tool results. Use `--agent opencode` with `search`/`sessions` (or `source_agent: "opencode"` in MCP tools) to filter OpenCode history.

To make the agent-memory usage workflow available to OpenCode, install the skill into its global skills directory:

```sh
mkdir -p ~/.config/opencode/skills/agent-memory
cp skills/agent-memory/SKILL.md ~/.config/opencode/skills/agent-memory/SKILL.md
```

## Configuration

Defaults require no setup:

- **Database path**: `~/.local/share/agent-memory/memory.db` on Linux, `%LOCALAPPDATA%\agent-memory\memory.db` on Windows. Override with `AGENT_MEMORY_DB` or `--db <path>`.
- **Antigravity home**: `~/.gemini/antigravity` by default. Override with `ANTIGRAVITY_HOME` or `--antigravity-home <path>`.
- **OpenCode data directory**: `~/.local/share/opencode` on Linux (`%LOCALAPPDATA%\opencode` on Windows) by default, containing `opencode.db`. Override with `OPENCODE_HOME`, `--opencode-home <path>`, or `opencode_home` in TOML. A direct path to `opencode.db` is also accepted.
- **Optional TOML config**: `~/.config/agent-memory/config.toml` on Linux, `%APPDATA%\agent-memory\config.toml` on Windows:

```toml
# antigravity_home = "/home/you/.gemini/antigravity"
# opencode_home = "/home/you/.local/share/opencode"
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

# Functional suites only (ingest, opencode, search, mcp, cli)
cargo test --test '*'

# Full suite
cargo test
```

## Roadmap

See [ROADMAP.md](ROADMAP.md).
