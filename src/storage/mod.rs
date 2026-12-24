pub mod query;
pub mod report;
pub mod sql;
pub mod usage;
pub mod writer;

use crate::domain::{AgentStat, DbStats};
use anyhow::{Context, Result};
use rusqlite::{params, Connection};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

const SCHEMA_VERSION: i32 = 6;
const DEFAULT_EXCLUDE_REASON: &str = "user_deleted";
pub const IN_MEMORY_DB_PATH: &str = ":memory:";
pub(crate) const SQLITE_IN_CHUNK_SIZE: usize = 500;

enum DbBacking {
    InMemory,
    File(PathBuf),
}

pub struct Storage {
    conn: Connection,
    backing: DbBacking,
}

impl Storage {
    pub fn open(db_path: &Path) -> Result<Self> {
        if let Some(parent) = db_path.parent() {
            if !parent.as_os_str().is_empty() {
                fs::create_dir_all(parent).with_context(|| {
                    format!("failed to create database directory {}", parent.display())
                })?;
            }
        }

        let mut conn = Connection::open(db_path)
            .with_context(|| format!("failed to open SQLite database {}", db_path.display()))?;

        configure_connection(&conn)?;
        migrate(&mut conn)?;

        Ok(Self {
            conn,
            backing: DbBacking::File(db_path.to_path_buf()),
        })
    }

    pub fn open_in_memory() -> Result<Self> {
        let mut conn =
            Connection::open_in_memory().context("failed to open in-memory SQLite DB")?;
        configure_connection(&conn)?;
        migrate(&mut conn)?;
        Ok(Self {
            conn,
            backing: DbBacking::InMemory,
        })
    }

    pub fn conn(&self) -> &Connection {
        &self.conn
    }

    pub(crate) fn conn_mut(&mut self) -> &mut Connection {
        &mut self.conn
    }

    pub(crate) fn is_in_memory(&self) -> bool {
        matches!(self.backing, DbBacking::InMemory)
    }

    pub fn db_path(&self) -> &Path {
        match &self.backing {
            DbBacking::InMemory => Path::new(IN_MEMORY_DB_PATH),
            DbBacking::File(path) => path.as_path(),
        }
    }

    pub fn delete_session(
        &mut self,
        session_id: &str,
        exclude: bool,
        reason: Option<&str>,
    ) -> Result<usize> {
        let tx = self.conn.transaction()?;
        let deleted_events = tx.execute(
            "DELETE FROM events WHERE session_id = ?1",
            params![session_id],
        )?;
        tx.execute(
            "DELETE FROM sessions WHERE session_id = ?1",
            params![session_id],
        )?;
        tx.execute(
            "DELETE FROM ingest_cursors WHERE session_id = ?1",
            params![session_id],
        )?;
        if exclude {
            let now = unix_now_string();
            tx.execute(
                "INSERT OR REPLACE INTO excluded_sessions (session_id, reason, excluded_at)
                 VALUES (?1, ?2, ?3)",
                params![session_id, reason.unwrap_or(DEFAULT_EXCLUDE_REASON), now],
            )?;
        }
        tx.commit()?;
        Ok(deleted_events)
    }

    pub fn unexclude_session(&mut self, session_id: &str) -> Result<bool> {
        let changed = self.conn.execute(
            "DELETE FROM excluded_sessions WHERE session_id = ?1",
            params![session_id],
        )?;
        Ok(changed > 0)
    }

    pub fn clear_synced_data(&mut self) -> Result<()> {
        let tx = self.conn.transaction()?;
        tx.execute("DELETE FROM events", [])?;
        tx.execute("DELETE FROM sessions", [])?;
        tx.execute("DELETE FROM ingest_cursors", [])?;
        tx.commit()?;
        Ok(())
    }

    pub fn optimize_fts(&mut self, vacuum: bool) -> Result<()> {
        self.conn
            .execute("INSERT INTO events_fts(events_fts) VALUES('optimize')", [])
            .context("failed to optimize FTS5 index")?;
        if vacuum {
            self.conn
                .execute_batch("PRAGMA wal_checkpoint(TRUNCATE); VACUUM;")
                .context("failed to checkpoint WAL and vacuum database")?;
        }
        Ok(())
    }

    pub fn stats(&self) -> Result<DbStats> {
        let (session_count, event_count, excluded_session_count, cursor_count): (
            i64,
            i64,
            i64,
            i64,
        ) = self.conn.query_row(
            "SELECT
                (SELECT COUNT(*) FROM sessions),
                (SELECT COUNT(*) FROM events),
                (SELECT COUNT(*) FROM excluded_sessions),
                (SELECT COUNT(*) FROM ingest_cursors)",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )?;

        // Count events per session via idx_events_session_seq before grouping by agent
        // to avoid COUNT(DISTINCT session_id) across every event row.
        let mut stmt = self.conn.prepare(
            "SELECT source_agent,
                    COUNT(*) AS sessions,
                    COALESCE(SUM(event_cnt), 0) AS events
             FROM (
                 SELECT s.source_agent,
                        (SELECT COUNT(*) FROM events e WHERE e.session_id = s.session_id) AS event_cnt
                 FROM sessions s
             )
             GROUP BY source_agent
             ORDER BY events DESC",
        )?;

        let agents = stmt
            .query_map([], |row| {
                Ok(AgentStat {
                    source_agent: row.get(0)?,
                    sessions: row.get(1)?,
                    events: row.get(2)?,
                })
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?;

        let db_path = self.db_path();
        let db_size_bytes = match &self.backing {
            DbBacking::InMemory => 0,
            DbBacking::File(path) => fs::metadata(path).map(|m| m.len()).unwrap_or(0),
        };

        Ok(DbStats {
            db_path: db_path.display().to_string(),
            db_size_bytes,
            session_count,
            event_count,
            excluded_session_count,
            cursor_count,
            agents,
        })
    }
}

fn configure_connection(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "
        PRAGMA journal_mode = WAL;
        PRAGMA synchronous = NORMAL;
        PRAGMA busy_timeout = 5000;
        PRAGMA cache_size = -16000;
        PRAGMA temp_store = MEMORY;
        PRAGMA foreign_keys = ON;
        ",
    )
    .context("failed to apply SQLite PRAGMA settings")?;
    Ok(())
}

const SCHEMA_V1_SQL: &str = "
CREATE TABLE IF NOT EXISTS sessions (
    session_id        TEXT PRIMARY KEY,
    source_agent      TEXT NOT NULL,
    session_kind      TEXT NOT NULL DEFAULT 'user',
    parent_session_id TEXT,
    project_path      TEXT,
    title             TEXT,
    started_at        TEXT NOT NULL,
    updated_at        TEXT NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_sessions_updated ON sessions(updated_at DESC);
CREATE INDEX IF NOT EXISTS idx_sessions_agent ON sessions(source_agent, updated_at DESC);
CREATE INDEX IF NOT EXISTS idx_sessions_kind ON sessions(session_kind, updated_at DESC);
CREATE INDEX IF NOT EXISTS idx_sessions_parent ON sessions(parent_session_id);

CREATE TABLE IF NOT EXISTS events (
    id                 INTEGER PRIMARY KEY AUTOINCREMENT,
    session_id         TEXT NOT NULL REFERENCES sessions(session_id) ON DELETE CASCADE,
    external_id        TEXT NOT NULL UNIQUE,
    seq                INTEGER NOT NULL,
    timestamp          TEXT NOT NULL,
    role               TEXT NOT NULL,
    event_type         TEXT NOT NULL,
    tool_name          TEXT,
    content            TEXT NOT NULL,
    content_size       INTEGER NOT NULL,
    truncated          INTEGER NOT NULL DEFAULT 0,
    source_file        TEXT,
    source_line        INTEGER,
    source_byte_offset INTEGER,
    metadata_json      TEXT
);

CREATE INDEX IF NOT EXISTS idx_events_session_seq ON events(session_id, seq);
CREATE INDEX IF NOT EXISTS idx_events_timestamp ON events(timestamp DESC, id DESC);
CREATE INDEX IF NOT EXISTS idx_events_role_type ON events(role, event_type);

CREATE VIRTUAL TABLE IF NOT EXISTS events_fts USING fts5(
    content,
    content='events',
    content_rowid='id',
    tokenize='trigram'
);

CREATE TRIGGER IF NOT EXISTS events_ai AFTER INSERT ON events BEGIN
    INSERT INTO events_fts(rowid, content) VALUES (new.id, new.content);
END;

CREATE TRIGGER IF NOT EXISTS events_ad AFTER DELETE ON events BEGIN
    INSERT INTO events_fts(events_fts, rowid, content) VALUES ('delete', old.id, old.content);
END;

CREATE TRIGGER IF NOT EXISTS events_au AFTER UPDATE OF content ON events BEGIN
    INSERT INTO events_fts(events_fts, rowid, content) VALUES ('delete', old.id, old.content);
    INSERT INTO events_fts(rowid, content) VALUES (new.id, new.content);
END;

CREATE TABLE IF NOT EXISTS ingest_cursors (
    file_path     TEXT PRIMARY KEY,
    source_agent  TEXT NOT NULL,
    session_id    TEXT,
    byte_offset   INTEGER NOT NULL,
    line_number   INTEGER NOT NULL,
    file_mtime_ms INTEGER NOT NULL,
    file_size     INTEGER NOT NULL,
    head_sha      TEXT,
    tail_sha      TEXT,
    updated_at    TEXT NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_cursors_session ON ingest_cursors(session_id);

CREATE TABLE IF NOT EXISTS excluded_sessions (
    session_id    TEXT PRIMARY KEY,
    reason        TEXT,
    excluded_at   TEXT NOT NULL
);
";

const SCHEMA_V2_SQL: &str = "
CREATE TABLE IF NOT EXISTS usage_log (
    id               INTEGER PRIMARY KEY AUTOINCREMENT,
    ts               TEXT NOT NULL,
    caller_agent     TEXT NOT NULL,
    tool_name        TEXT NOT NULL,
    query            TEXT,
    result_count     INTEGER NOT NULL DEFAULT 0,
    latency_ms       INTEGER NOT NULL DEFAULT 0,
    relaxed_or       INTEGER NOT NULL DEFAULT 0,
    candidates_json  TEXT,
    target_event_ids TEXT,
    linked_search_id INTEGER REFERENCES usage_log(id) ON DELETE SET NULL
);

CREATE INDEX IF NOT EXISTS idx_usage_log_ts ON usage_log(ts DESC);
CREATE INDEX IF NOT EXISTS idx_usage_log_tool_ts ON usage_log(tool_name, ts DESC);
CREATE INDEX IF NOT EXISTS idx_usage_log_linked ON usage_log(linked_search_id);
";

const SCHEMA_V5_SQL: &str = "
DROP TRIGGER IF EXISTS curated_memories_ai;
DROP TRIGGER IF EXISTS curated_memories_ad;
DROP TRIGGER IF EXISTS curated_memories_au;
DROP TABLE IF EXISTS curated_memories_fts;
DROP TABLE IF EXISTS curated_memories;
DROP TABLE IF EXISTS event_curation;
";

const SCHEMA_V6_SQL: &str = "
DROP INDEX IF EXISTS idx_events_timestamp;
CREATE INDEX idx_events_timestamp ON events(timestamp DESC, id DESC);
";

fn run_migration_sql(
    conn: &mut Connection,
    target_version: i32,
    sql: &str,
    context: &'static str,
) -> Result<()> {
    let tx = conn.transaction().context(context)?;
    tx.execute_batch(sql).context(context)?;
    tx.execute(&format!("PRAGMA user_version = {}", target_version), [])
        .context(context)?;
    tx.commit().context(context)?;
    Ok(())
}

fn migrate(conn: &mut Connection) -> Result<()> {
    let version: i32 = conn.query_row("PRAGMA user_version", [], |r| r.get(0))?;
    if version > SCHEMA_VERSION {
        anyhow::bail!(
            "database schema version {} is newer than supported version {}; upgrade agent-memory",
            version,
            SCHEMA_VERSION
        );
    }
    if version < 1 {
        run_migration_sql(
            conn,
            1,
            SCHEMA_V1_SQL,
            "failed to execute initial SQLite schema migration",
        )?;
    } else if version == 1 {
        let tx = conn.transaction()?;
        ensure_column(&tx, "events", "source_byte_offset", "INTEGER")?;
        ensure_column(&tx, "ingest_cursors", "head_sha", "TEXT")?;
        ensure_column(&tx, "ingest_cursors", "tail_sha", "TEXT")?;
        tx.commit()?;
    }
    if version < 2 {
        run_migration_sql(
            conn,
            2,
            SCHEMA_V2_SQL,
            "failed to execute v2 usage_log schema migration",
        )?;
    }
    if version < 5 {
        run_migration_sql(
            conn,
            5,
            SCHEMA_V5_SQL,
            "failed to execute v5 legacy table cleanup migration",
        )?;
    }
    if version < 6 {
        run_migration_sql(
            conn,
            SCHEMA_VERSION,
            SCHEMA_V6_SQL,
            "failed to execute v6 events timestamp index migration",
        )?;
    }
    Ok(())
}

fn ensure_column(conn: &Connection, table: &str, column: &str, col_def: &str) -> Result<()> {
    let mut stmt = conn.prepare(&format!("PRAGMA table_info({})", table))?;
    let mut rows = stmt.query([])?;
    while let Some(row) = rows.next()? {
        if row.get_ref(1)?.as_str()? == column {
            return Ok(());
        }
    }
    conn.execute(
        &format!("ALTER TABLE {} ADD COLUMN {} {}", table, column, col_def),
        [],
    )
    .with_context(|| format!("failed to add column {}.{}", table, column))?;
    Ok(())
}

pub(crate) fn parse_db_enum<T>(raw: &str, col_idx: usize) -> rusqlite::Result<T>
where
    T: std::str::FromStr,
    T::Err: std::fmt::Display,
{
    raw.parse::<T>().map_err(|e| {
        rusqlite::Error::FromSqlConversionFailure(
            col_idx,
            rusqlite::types::Type::Text,
            Box::new(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                e.to_string(),
            )),
        )
    })
}

pub fn unix_now_string() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    secs.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reopen_after_sql(setup_sql: &str) -> (tempfile::NamedTempFile, Storage) {
        let tmp = tempfile::NamedTempFile::new().unwrap();
        {
            let mut conn = Connection::open(tmp.path()).unwrap();
            configure_connection(&conn).unwrap();
            migrate(&mut conn).unwrap();
            conn.execute_batch(setup_sql).unwrap();
        }
        let storage = Storage::open(tmp.path()).unwrap();
        (tmp, storage)
    }

    fn user_version(storage: &Storage) -> i32 {
        storage
            .conn()
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .unwrap()
    }

    #[test]
    fn v4_db_migrates_to_v5_dropping_legacy_tables_and_preserving_core_data() {
        let (_tmp, storage) = reopen_after_sql(
            "
            INSERT INTO sessions (session_id, source_agent, started_at, updated_at)
            VALUES ('sess-v4', 'antigravity', '2026-12-01T00:00:00Z', '2026-12-01T00:01:00Z');
            INSERT INTO events (session_id, external_id, seq, timestamp, role, event_type, content, content_size)
            VALUES ('sess-v4', 'ext-v4-1', 0, '2026-12-01T00:00:30Z', 'user', 'message', 'keep me verbatim', 16);
            INSERT INTO usage_log (ts, caller_agent, tool_name, query, result_count, latency_ms)
            VALUES ('2026-12-01T00:01:00Z', 'cli', 'cli_search', 'keep', 1, 5);
            CREATE TABLE event_curation (event_id INTEGER PRIMARY KEY REFERENCES events(id) ON DELETE CASCADE, kind TEXT NOT NULL);
            INSERT INTO event_curation VALUES (1, 'decision');
            CREATE TABLE curated_memories (id INTEGER PRIMARY KEY AUTOINCREMENT, kind TEXT NOT NULL, title TEXT NOT NULL, summary TEXT NOT NULL);
            CREATE VIRTUAL TABLE curated_memories_fts USING fts5(title, summary, content='curated_memories', content_rowid='id', tokenize='trigram');
            CREATE TRIGGER curated_memories_ai AFTER INSERT ON curated_memories BEGIN
                INSERT INTO curated_memories_fts(rowid, title, summary) VALUES (new.id, new.title, new.summary);
            END;
            CREATE TRIGGER curated_memories_ad AFTER DELETE ON curated_memories BEGIN
                INSERT INTO curated_memories_fts(curated_memories_fts, rowid, title, summary) VALUES ('delete', old.id, old.title, old.summary);
            END;
            CREATE TRIGGER curated_memories_au AFTER UPDATE OF title, summary ON curated_memories BEGIN
                INSERT INTO curated_memories_fts(curated_memories_fts, rowid, title, summary) VALUES ('delete', old.id, old.title, old.summary);
                INSERT INTO curated_memories_fts(rowid, title, summary) VALUES (new.id, new.title, new.summary);
            END;
            INSERT INTO curated_memories (kind, title, summary) VALUES ('pattern', 'old', 'legacy');
            PRAGMA user_version = 4;
            ",
        );
        assert_eq!(user_version(&storage), SCHEMA_VERSION);
        let legacy: i64 = storage
            .conn()
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE name IN ('event_curation','curated_memories','curated_memories_fts','curated_memories_ai','curated_memories_ad','curated_memories_au')",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(legacy, 0);
        let stats = storage.stats().unwrap();
        assert_eq!((stats.session_count, stats.event_count), (1, 1));
        let usage_count: i64 = storage
            .conn()
            .query_row("SELECT COUNT(*) FROM usage_log", [], |r| r.get(0))
            .unwrap();
        assert_eq!(usage_count, 1);
    }

    #[test]
    fn v5_db_migrates_to_v6_upgrading_timestamp_index() {
        let (_tmp, storage) = reopen_after_sql(
            "DROP INDEX idx_events_timestamp; CREATE INDEX idx_events_timestamp ON events(timestamp DESC); PRAGMA user_version = 5;",
        );
        assert_eq!(user_version(&storage), 6);
        let idx_sql: String = storage
            .conn()
            .query_row("SELECT sql FROM sqlite_master WHERE type = 'index' AND name = 'idx_events_timestamp'", [], |r| r.get(0))
            .unwrap();
        assert!(idx_sql.contains("timestamp DESC, id DESC"), "{idx_sql}");
        let mut stmt = storage
            .conn()
            .prepare(
                "EXPLAIN QUERY PLAN SELECT id FROM events ORDER BY timestamp DESC, id DESC LIMIT 10",
            )
            .unwrap();
        let plan = stmt
            .query_map([], |row| row.get::<_, String>(3))
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap()
            .join(" | ");
        assert!(
            plan.contains("idx_events_timestamp") && !plan.contains("TEMP B-TREE"),
            "{plan}"
        );
    }

    #[test]
    fn rejects_database_with_newer_schema_version() {
        let tmp = tempfile::NamedTempFile::new().unwrap();
        Connection::open(tmp.path())
            .unwrap()
            .execute("PRAGMA user_version = 99", [])
            .unwrap();
        let msg = Storage::open(tmp.path()).err().unwrap().to_string();
        assert!(msg.contains("99") && msg.contains("6"), "{msg}");
    }

    #[test]
    fn stats_aggregates_agents_including_empty_sessions() {
        let storage = Storage::open_in_memory().unwrap();
        storage
            .conn()
            .execute_batch(
                "
                INSERT INTO sessions (session_id, source_agent, started_at, updated_at)
                VALUES
                    ('s-ag-1', 'antigravity', '2026-12-01T00:00:00Z', '2026-12-01T00:01:00Z'),
                    ('s-ag-2', 'antigravity', '2026-12-01T00:02:00Z', '2026-12-01T00:03:00Z'),
                    ('s-oc-1', 'opencode',    '2026-12-01T00:04:00Z', '2026-12-01T00:05:00Z');
                INSERT INTO events (session_id, external_id, seq, timestamp, role, event_type, content, content_size)
                VALUES
                    ('s-ag-1', 'e1', 0, '2026-12-01T00:00:10Z', 'user', 'message', 'hi', 2),
                    ('s-ag-1', 'e2', 1, '2026-12-01T00:00:20Z', 'assistant', 'message', 'ok', 2);
                INSERT INTO excluded_sessions (session_id, reason, excluded_at)
                VALUES ('s-ex', 'user_deleted', '1');
                ",
            )
            .unwrap();

        let stats = storage.stats().unwrap();
        assert_eq!(stats.session_count, 3);
        assert_eq!(stats.event_count, 2);
        assert_eq!(stats.excluded_session_count, 1);
        assert_eq!(stats.cursor_count, 0);
        assert_eq!(stats.agents.len(), 2);
        assert_eq!(stats.agents[0].source_agent, "antigravity");
        assert_eq!(stats.agents[0].sessions, 2);
        assert_eq!(stats.agents[0].events, 2);
        assert_eq!(stats.agents[1].source_agent, "opencode");
        assert_eq!(stats.agents[1].sessions, 1);
        assert_eq!(stats.agents[1].events, 0);
    }
}
