# Benchmarks

Reproducible benchmark harness comparing raw FTS5 keyword search (`fts5_only`) against raw FTS5 + read-only SQL (`fts5_plus_sql`), inspired by [`clavia-labs/agent-memory-benchmarks`](https://github.com/clavia-labs/agent-memory-benchmarks).

Zero external dependencies: requires only the compiled release binary and Python 3 standard library.

## Quick start

```bash
cargo build --release --locked
python3 benchmarks/run_bench.py --repeats 5
```

On Windows (PowerShell):

```powershell
cargo build --release --locked
python benchmarks/run_bench.py --bin target/release/agent-memory.exe --repeats 5
```

To run against an upstream LongMemEval V1-S dataset (`longmemeval_s.json` or `longmemeval_oracle.json`):

```bash
python3 benchmarks/run_bench.py --dataset /path/to/longmemeval_s.json --limit 50 --repeats 3
```

## Included mini fixture

`benchmarks/fixtures/longmemeval_mini.json` contains 12 deterministic LongMemEval-format questions across 6 categories (2 each):

- `single-session-user` (Korean + code identifier lookup)
- `single-session-assistant` (past fix / CI command lookup)
- `knowledge-update` (chronological latest-wins override across two dates)
- `temporal-reasoning` (date-window filtering)
- `multi-session-aggregation` (`COUNT(DISTINCT ...)` and `COUNT(*)` across multiple sessions)
- `thinking-rationale` (search/filter over `event_type = 'thinking'` events)

## Methodology

- Runs against the `--release --locked` binary.
- Spawns one persistent `agent-memory mcp` stdio process per trial (no per-query spawn overhead).
- Interleaves A/B trial order (`fts5_only`/`fts5_plus_sql`, then reversed) so warmup and OS cache effects hit both modes evenly.
- Reports exact error count, work-happened counters (`Calls`, `Items`), estimated response tokens (`ceil(chars / 4)`), median trial latency with min–max range, per-query p50 latency, and per-category accuracy.
- Note: on the mini fixture, `fts5_only` fails `knowledge-update` (returns stale value alongside new value), `temporal-reasoning` (returns out-of-window events), and `multi-session-aggregation` (cannot compute exact SQL counts). Full end-to-end LLM answer grading requires an external judge model as used in upstream `clavia-labs/agent-memory-benchmarks`.
