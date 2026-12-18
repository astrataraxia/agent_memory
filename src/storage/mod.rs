pub mod curated_memory;
pub mod curation;
pub mod query;
pub mod usage;
pub mod writer;

use crate::domain::{AgentStat, DbStats};
use anyhow::{Context, Result};
use rusqlite::{params, Connection};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

const SCHEMA_VERSION: i32 = 4;

pub struct Storage {
    conn: Connection,
    db_path: PathBuf,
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

        let conn = Connection::open(db_path)
            .with_context(|| format!("failed to open SQLite database {}", db_path.display()))?;

        configure_connection(&conn)?;
        migrate(&conn)?;

        Ok(Self {
            conn,
            db_path: db_path.to_path_buf(),
        })
    }

    pub fn open_in_memory() -> Result<Self> {
        let conn = Connection::open_in_memory().context("failed to open in-memory SQLite DB")?;
        configure_connection(&conn)?;
        migrate(&conn)?;
        Ok(Self {
            conn,
            db_path: PathBuf::from(":memory:"),
        })
    }

    pub fn conn(&self) -> &Connection {
        &self.conn
    }

    pub fn conn_mut(&mut self) -> &mut Connection {
        &mut self.conn
    }

    pub fn db_path(&self) -> &Path {
        &self.db_path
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
                params![session_id, reason.unwrap_or("user_deleted"), now],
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
        let session_count: i64 = self
            .conn
            .query_row("SELECT COUNT(*) FROM sessions", [], |r| r.get(0))?;
        let event_count: i64 = self
            .conn
            .query_row("SELECT COUNT(*) FROM events", [], |r| r.get(0))?;
        let excluded_session_count: i64 =
            self.conn
                .query_row("SELECT COUNT(*) FROM excluded_sessions", [], |r| r.get(0))?;
        let cursor_count: i64 =
            self.conn
                .query_row("SELECT COUNT(*) FROM ingest_cursors", [], |r| r.get(0))?;

        let mut stmt = self.conn.prepare(
            "SELECT s.source_agent,
                    COUNT(DISTINCT s.session_id) AS sessions,
                    COUNT(e.id) AS events
             FROM sessions s
             LEFT JOIN events e ON e.session_id = s.session_id
             GROUP BY s.source_agent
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

        let db_size_bytes = fs::metadata(&self.db_path).map(|m| m.len()).unwrap_or(0);

        Ok(DbStats {
            db_path: self.db_path.display().to_string(),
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

fn migrate(conn: &Connection) -> Result<()> {
    let version: i32 = conn.query_row("PRAGMA user_version", [], |r| r.get(0))?;
    if version < 1 {
        conn.execute_batch(
            "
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
            CREATE INDEX IF NOT EXISTS idx_events_timestamp ON events(timestamp DESC);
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
            ",
        )
        .context("failed to execute initial SQLite schema migration")?;
        conn.execute("PRAGMA user_version = 1", [])?;
    } else if version == 1 {
        // Idempotently ensure newer optional columns exist on pre-existing local DBs.
        ensure_column(conn, "events", "source_byte_offset", "INTEGER")?;
        ensure_column(conn, "ingest_cursors", "head_sha", "TEXT")?;
        ensure_column(conn, "ingest_cursors", "tail_sha", "TEXT")?;
    }

    if version < 2 {
        conn.execute_batch(
            "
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
            ",
        )
        .context("failed to execute v2 usage_log schema migration")?;
        conn.execute("PRAGMA user_version = 2", [])?;
    }

    if version < 3 {
        conn.execute_batch(
            "
            CREATE TABLE IF NOT EXISTS event_curation (
                event_id          INTEGER PRIMARY KEY REFERENCES events(id) ON DELETE CASCADE,
                kind              TEXT NOT NULL,
                confidence        REAL NOT NULL,
                worth_saving_prob REAL NOT NULL,
                model_name        TEXT NOT NULL,
                classified_at     TEXT NOT NULL
            );

            CREATE INDEX IF NOT EXISTS idx_event_curation_kind
                ON event_curation(kind, worth_saving_prob DESC);
            ",
        )
        .context("failed to execute v3 event_curation schema migration")?;
        conn.execute("PRAGMA user_version = 3", [])?;
    }

    if version < 4 {
        conn.execute_batch(
            "
            CREATE TABLE IF NOT EXISTS curated_memories (
                id                INTEGER PRIMARY KEY AUTOINCREMENT,
                kind              TEXT NOT NULL,
                project_path      TEXT,
                topic_key         TEXT,
                title             TEXT NOT NULL,
                summary           TEXT NOT NULL,
                details           TEXT,
                tags              TEXT NOT NULL DEFAULT '[]',
                source_session_id TEXT,
                source_event_ids  TEXT NOT NULL DEFAULT '[]',
                status            TEXT NOT NULL DEFAULT 'active',
                superseded_by     INTEGER REFERENCES curated_memories(id) ON DELETE SET NULL,
                recall_count      INTEGER NOT NULL DEFAULT 0,
                last_recalled_at  TEXT,
                created_at        TEXT NOT NULL,
                updated_at        TEXT NOT NULL
            );

            CREATE INDEX IF NOT EXISTS idx_curated_memories_status_kind
                ON curated_memories(status, kind, updated_at DESC);
            CREATE INDEX IF NOT EXISTS idx_curated_memories_topic
                ON curated_memories(topic_key, status);
            CREATE INDEX IF NOT EXISTS idx_curated_memories_project
                ON curated_memories(project_path, status, updated_at DESC);
            CREATE INDEX IF NOT EXISTS idx_curated_memories_session
                ON curated_memories(source_session_id);

            CREATE VIRTUAL TABLE IF NOT EXISTS curated_memories_fts USING fts5(
                title,
                summary,
                details,
                tags,
                content='curated_memories',
                content_rowid='id',
                tokenize='trigram'
            );

            CREATE TRIGGER IF NOT EXISTS curated_memories_ai AFTER INSERT ON curated_memories BEGIN
                INSERT INTO curated_memories_fts(rowid, title, summary, details, tags)
                VALUES (new.id, new.title, new.summary, COALESCE(new.details, ''), new.tags);
            END;

            CREATE TRIGGER IF NOT EXISTS curated_memories_ad AFTER DELETE ON curated_memories BEGIN
                INSERT INTO curated_memories_fts(curated_memories_fts, rowid, title, summary, details, tags)
                VALUES ('delete', old.id, old.title, old.summary, COALESCE(old.details, ''), old.tags);
            END;

            CREATE TRIGGER IF NOT EXISTS curated_memories_au AFTER UPDATE OF title, summary, details, tags ON curated_memories BEGIN
                INSERT INTO curated_memories_fts(curated_memories_fts, rowid, title, summary, details, tags)
                VALUES ('delete', old.id, old.title, old.summary, COALESCE(old.details, ''), old.tags);
                INSERT INTO curated_memories_fts(rowid, title, summary, details, tags)
                VALUES (new.id, new.title, new.summary, COALESCE(new.details, ''), new.tags);
            END;
            ",
        )
        .context("failed to execute v4 curated_memories schema migration")?;
        conn.execute(&format!("PRAGMA user_version = {}", SCHEMA_VERSION), [])?;
    }

    Ok(())
}

fn ensure_column(conn: &Connection, table: &str, column: &str, col_def: &str) -> Result<()> {
    let mut stmt = conn.prepare(&format!("PRAGMA table_info({})", table))?;
    let mut rows = stmt.query([])?;
    while let Some(row) = rows.next()? {
        let name: String = row.get(1)?;
        if name == column {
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

pub fn unix_now_string() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    secs.to_string()
}
