# agent-memory

Local raw event log memory for AI coding agents, backed by Rust and SQLite FTS5. Compiles to a single binary for Linux and Windows with no external database or runtime dependencies.

## Design choices

- **Single binary**: Bundles SQLite and FTS5 statically via `rusqlite`, uses synchronous I/O, and caps the SQLite page cache at 16 MB.
- **Native Korean and code search**: Uses external-content FTS5 (`content='events'`, `tokenize='trigram'`) to avoid storing text twice and match Korean stems across particles. A hybrid query path routes 1-character and 2-character tokens through escaped `LIKE` intersected with trigram matches.
- **Multi-agent lossless conversation logs**: Ingests Antigravity JSONL transcripts and OpenCode V2 SQLite sessions (`session_v2`, `session_message`, `session_part`). Stores `user`, `assistant`, `tool_call`, and `tool_result` events verbatim. Truncates `tool_result` entries larger than 16 KB with UTF-8 safe head and tail slices (8 KB each) while keeping a source pointer for `get_event_detail(full=true)` reads from the original transcript or OpenCode database.
- **Noise filtering and secret redaction**: Drops Antigravity UI-only tool chatter (`update_focus`, `update_steps`) plus self-memory MCP calls/results, and keeps `thinking`/reasoning inside `metadata_json` outside the search index. Masks common secret formats (`sk-...`, `ghp_...`, `AKIA...`, `AIza...`, `Bearer ...`, PEM private keys) before writing to SQLite.
- **Subagent session linking**: Classifies spawned subagent logs/sessions under `session_kind = "subagent"` with their `parent_session_id`. Subagent entries stay searchable by default and stay hidden from default session listings unless requested.
- **Incremental sync**: Tracks `(byte_offset, line_number, mtime, size)` per transcript file for O(1) skips, and per-session fingerprints for store-backed sources such as OpenCode so mutable parts/text updates are re-indexed. MCP startup runs a one-shot background catch-up sync serialized against per-call lazy syncs capped at 1500 ms.
- **Curated memory layer**: Provides `remember` and `recall` (MCP tools & CLI) to store distilled `pattern`, `troubleshooting`, `preference`, and `session_summary` entries with `topic_key` supersede history and links back to `source_event_ids`.
- **Optional local ONNX curation**: Behind `--features decision`, classifies conversation messages locally with an INT8 ONNX model (`model_int8.onnx` + `tokenizer.json`) to boost decisions/preferences/resolutions and down-rank noise, with silent no-op fallback when the model is not installed.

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

### Optional: Local ONNX curation model (`--features decision`)

The default binary (`cargo build --release`) requires **no ML model** — FTS5 search, `remember`/`recall`, HTML reports, and the MCP server all work out of the box.

If you build with `--features decision`, download the pre-built INT8 ONNX model (`curation-mmbert-int8.tar.gz`, 230 MB compressed / 328 MB unpacked) from the [`models-v1` release](https://github.com/astrataraxia/agent_memory/releases/tag/models-v1):

On Linux:

```bash
mkdir -p ~/.local/share/agent-memory/models/curation
curl -fL https://github.com/astrataraxia/agent_memory/releases/download/models-v1/curation-mmbert-int8.tar.gz \
  | tar -xz -C ~/.local/share/agent-memory/models/curation
```

On Windows (PowerShell):

```powershell
$dir = "$env:LOCALAPPDATA\agent-memory\models\curation"
New-Item -ItemType Directory -Force -Path $dir | Out-Null
curl.exe -fL https://github.com/astrataraxia/agent_memory/releases/download/models-v1/curation-mmbert-int8.tar.gz -o "$env:TEMP\curation-mmbert-int8.tar.gz"
tar -xzf "$env:TEMP\curation-mmbert-int8.tar.gz" -C $dir
```

`agent-memory` looks for `model_int8.onnx` and `tokenizer.json` in the default paths above (or a custom directory via `curation_model_dir` in `config.toml` / `--model-dir <path>`). Checksums are published in `SHA256SUMS` alongside the release asset.

If the model files are not present, background `auto_curate` silently skips without error. To train and export your own INT8 ONNX model, see [notebooks/mmbert_curation_train_onnx.ipynb](notebooks/mmbert_curation_train_onnx.ipynb) and [docs/decision-architecture.md](docs/decision-architecture.md).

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

# Save and recall curated memories (pattern, troubleshooting, preference, session_summary)
agent-memory remember --kind preference --title "Python package manager" --summary "Use uv for Python dependencies" --topic-key "python-pkg"
agent-memory recall "uv" --kind preference
agent-memory recall --list-topics

# List sessions that do not yet have a session_summary
agent-memory unsummarized --min-messages 10 --limit 20
```

## MCP configuration

Exposes six tools (`search_memory`, `get_session_context`, `get_event_detail`, `list_recent_sessions`, `remember`, `recall`) over stdio JSON-RPC 2.0:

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
        // Optional: expose the six tools directly instead of through Code Mode.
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

# Property-based tests (Tier 1 of the 3-tier verification pipeline)
cargo test --test proptest_core

# Full suite
cargo test
```

For TLA+ protocol model checking (`IngestSync.tla`) and Kani bounded model checking (`truncate.rs`), see [formal/README.md](formal/README.md).

## Documentation

- [ROADMAP.md](ROADMAP.md) — planned milestones and non-goals
- [CHANGELOG.md](CHANGELOG.md) — notable changes per release
- [docs/decision-architecture.md](docs/decision-architecture.md) — usage telemetry and local ONNX curation architecture
- [formal/README.md](formal/README.md) — 3-tier formal verification (`proptest`, TLA+, Kani)
