# agent-memory

Local-first, lossless raw event log memory for AI coding agents, backed by Rust, SQLite FTS5, and read-only SQL. Compiles to a single zero-ML binary for Linux and Windows with no external database or runtime dependencies.

Built on the closed-loop raw-log philosophy described in *The bitter lesson for agent memory* (Hatchery): keep raw logs verbatim and defer filtering, aggregation, and reasoning to query time instead of pre-classifying or summarizing at ingest.

## Design choices

- **Single binary**: Bundles SQLite and FTS5 statically via `rusqlite` (`bundled`, `hooks`), uses synchronous I/O, and caps the SQLite page cache at 16 MB.
- **Native Korean and code search**: Uses external-content FTS5 (`content='events'`, `tokenize='trigram'`) to avoid storing text twice and match Korean stems across particles. A hybrid query path routes 1-character and 2-character tokens through escaped `LIKE` intersected with trigram matches, with quoted phrases, explicit uppercase `OR` branches, `-term` negation, and automatic OR fallback.
- **Lossless multi-agent event logs**: Ingests Antigravity JSONL transcripts and OpenCode V2 SQLite sessions (`session_v2`, `session_message`, `session_part`). Stores `message`, `thinking`, `tool_call`, and `tool_result` events verbatim — including UI tool calls (`update_focus`, `update_steps`) and `"OK"` results. Truncates `tool_result` entries larger than 16 KB with UTF-8 safe head and tail slices (8 KB each) while keeping a source pointer for `get_event_detail(full=true)` reads from the original transcript or OpenCode database.
- **Read-only SQL exploration (`query_sql` / `sql`)**: Lets agents run single read-only `SELECT`, `WITH`, or `EXPLAIN SELECT` queries directly over `sessions`, `events`, `events_fts`, and `usage_log`. Enforces an isolated `SQLITE_OPEN_READ_ONLY` connection on file DBs, `PRAGMA query_only = ON`, lexer validation rejecting writes/DDL/PRAGMAs/multi-statements, `stmt.readonly()`, query length cap (8,192 chars), row cap (`max_rows <= 500`), cell clipping, and `progress_handler` execution timeout (`50..=10000 ms`).
- **Safety guardrails**: Masks common secret formats (`sk-...`, `ghp_...`, `AKIA...`, `AIza...`, `Bearer ...`, PEM private keys) before writing to SQLite and filters self-memory MCP calls/results to prevent recursive log pollution.
- **Subagent session linking**: Classifies spawned subagent logs/sessions under `session_kind = "subagent"` with their `parent_session_id`. Subagent entries stay searchable by default and stay hidden from default session listings unless requested.
- **Incremental sync**: Tracks `(byte_offset, line_number, mtime, size)` per transcript file for O(1) skips, and per-session fingerprints for store-backed sources such as OpenCode so mutable updates are re-indexed. MCP startup runs a one-shot background catch-up sync serialized against per-call lazy syncs capped at 1,500 ms.

## Build

On Linux:

```bash
cargo build --release --locked
cp target/release/agent-memory ~/.local/bin/agent-memory
```

On Windows (PowerShell):

```powershell
cargo build --release --locked
```

## CLI usage

```bash
# Sync local Antigravity transcripts + OpenCode V2 sessions (--force clears synced rows and vacuums, keeping exclusions)
agent-memory sync
agent-memory sync --force

# Search across Korean, English, code identifiers, 1-2 char tokens, and thinking events
agent-memory search "SQLite 락"
agent-memory search "trigram" --role assistant --limit 5 --recent
agent-memory search "설계" --type thinking --limit 5
agent-memory search "OpenCode" --agent opencode --from 2026-12-01 --to 2026-12-22
agent-memory search "bug" --session-id sess-a --session-id sess-b --offset 0 --limit 10
agent-memory search "버그" --no-subagents

# Run a single read-only SQL query over the raw event log database
agent-memory sql "SELECT event_type, COUNT(*) AS cnt FROM events GROUP BY event_type"
agent-memory sql "SELECT COUNT(DISTINCT session_id) FROM events WHERE content LIKE '%WAL%'" --max-rows 50

# Read surrounding conversation context or full event detail
agent-memory context 42 --before 3 --after 3
agent-memory detail 42 --full

# List recent user sessions (supports --from, --to, --session-id, --offset, --include-subagents)
agent-memory sessions --limit 10
agent-memory sessions --agent opencode --include-subagents --limit 15

# Local usage metrics, HTML report, stats, compaction, and deletion
agent-memory usage --since 7d
agent-memory report --out report.html --since 30d
agent-memory stats
agent-memory compact
agent-memory delete-session <session_id> --exclude
```

## MCP configuration

Exposes five tools (`search_memory`, `get_session_context`, `get_event_detail`, `list_recent_sessions`, `query_sql`) over stdio JSON-RPC 2.0:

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

OpenCode V2 reads MCP servers from `mcp.servers`:

```jsonc
{
  "$schema": "https://opencode.ai/config.json",
  "mcp": {
    "servers": {
      "agent-memory": {
        "type": "local",
        "command": ["/usr/local/bin/agent-memory", "mcp"],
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

OpenCode session data is stored in SQLite at `~/.local/share/opencode/opencode.db` (override with `OPENCODE_HOME`, `--opencode-home`, or `opencode_home` in `config.toml`). Install the skill into OpenCode's global skills directory:

```sh
mkdir -p ~/.config/opencode/skills/agent-memory
cp skills/agent-memory/SKILL.md ~/.config/opencode/skills/agent-memory/SKILL.md
```

## Configuration

Defaults require no setup:

- **Database path**: `~/.local/share/agent-memory/memory.db` on Linux, `%LOCALAPPDATA%\agent-memory\memory.db` on Windows. Override with `AGENT_MEMORY_DB` or `--db <path>`.
- **Antigravity home**: `~/.gemini/antigravity` by default. Override with `ANTIGRAVITY_HOME` or `--antigravity-home <path>`.
- **OpenCode data directory**: `~/.local/share/opencode` on Linux (`%LOCALAPPDATA%\opencode` on Windows) by default, containing `opencode.db`. Override with `OPENCODE_HOME`, `--opencode-home <path>`, or `opencode_home` in TOML.
- **Optional TOML config**: `~/.config/agent-memory/config.toml` on Linux, `%APPDATA%\agent-memory\config.toml` on Windows:

```toml
# antigravity_home = "/home/you/.gemini/antigravity"
# opencode_home = "/home/you/.local/share/opencode"
max_tool_result_bytes = 16384
lazy_sync_budget_ms = 1500
redact_secrets = true
usage_metrics = true
exclude_sessions = []
```

## Benchmarks & Testing

```bash
# Full test suite (unit, eval_search, functional_*, proptest_core)
cargo test --locked

# Retrieval quality eval (30-case corpus, Recall@1/3/5 & MRR)
cargo test --locked --test eval_search -- --nocapture

# Reproducible FTS5-only vs FTS5 + query_sql benchmark (release binary)
cargo build --release --locked
python3 benchmarks/run_bench.py --repeats 5
```

See [benchmarks/README.md](benchmarks/README.md) for methodology and upstream LongMemEval V1-S usage, and [formal/README.md](formal/README.md) for TLA+ (`IngestSync.tla`) and Kani (`truncate.rs`) verification.

## Documentation

- [ROADMAP.md](ROADMAP.md) — `v1.0` architecture milestones and non-goals
- [CHANGELOG.md](CHANGELOG.md) — notable changes per release
- [benchmarks/README.md](benchmarks/README.md) — LongMemEval-style benchmark harness
- [formal/README.md](formal/README.md) — 3-tier formal verification (`proptest`, TLA+, Kani)
