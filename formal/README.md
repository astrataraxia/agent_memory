# Formal Verification Pipeline (`agent_memory`)

This directory holds the formal verification artifacts for `agent_memory`'s 3-tier verification pyramid:

## Tier 1: Property-Based Testing (`proptest`)
Covers pure string/query/redaction invariants (`tests/proptest_core.rs`):
```bash
cargo test --test proptest_core
```

## Tier 2: TLA+ Protocol Model Checking (`formal/tla/IngestSync.tla`)
Models `src/ingest/mod.rs` + `src/storage/writer.rs` incremental JSONL ingestion under concurrent appends, partial trailing lines, file rotation/truncation, `RACY_SYNC_WINDOW_MS`, mid-file batch commits, budget expiry, and crashes.

Run with TLC (using Docker + `tla2tools.jar`):
```bash
# Verify the fixed protocol (should pass with 0 violations)
docker run --rm \
  -v "$PWD/formal/tla:/work:ro" \
  -v /path/to/tla2tools.jar:/tla2tools.jar:ro \
  eclipse-temurin:21-jre-alpine \
  java -XX:+UseParallelGC -cp /tla2tools.jar tlc2.TLC \
    -workers auto -deadlock -metadir /tmp/tlc \
    -config /work/IngestSync.cfg /work/IngestSync.tla

# Reproduce the pre-fix fast-path skip bug counterexample
docker run --rm \
  -v "$PWD/formal/tla:/work:ro" \
  -v /path/to/tla2tools.jar:/tla2tools.jar:ro \
  eclipse-temurin:21-jre-alpine \
  java -XX:+UseParallelGC -cp /tla2tools.jar tlc2.TLC \
    -workers auto -deadlock -metadir /tmp/tlc \
    -config /work/IngestSync_buggy.cfg /work/IngestSync.tla
```

## Tier 3: Kani Bounded Model Checking (`#[cfg(kani)]`)
Verifies UTF-8 boundary safety, overflow freedom, and panic freedom in `src/ingest/truncate.rs`:
```bash
kani src/ingest/truncate.rs
```
