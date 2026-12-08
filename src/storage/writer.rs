use crate::domain::{EventInput, SessionRecord};
use crate::storage::{unix_now_string, Storage};
use anyhow::Result;
use rusqlite::{params, OptionalExtension};

#[derive(Debug, Clone)]
pub struct CursorRecord {
    pub file_path: String,
    pub source_agent: String,
    pub session_id: Option<String>,
    pub byte_offset: u64,
    pub line_number: u64,
    pub file_mtime_ms: i64,
    pub file_size: u64,
    pub head_sha: Option<String>,
    pub tail_sha: Option<String>,
}

#[derive(Debug, Clone, Default)]
pub struct BatchWriteResult {
    pub inserted: usize,
    pub skipped: usize,
}

impl Storage {
    pub fn is_session_excluded(&self, session_id: &str) -> Result<bool> {
        let exists: Option<i64> = self
            .conn()
            .query_row(
                "SELECT 1 FROM excluded_sessions WHERE session_id = ?1",
                params![session_id],
                |r| r.get(0),
            )
            .optional()?;
        Ok(exists.is_some())
    }

    pub fn get_cursor(&self, file_path: &str) -> Result<Option<CursorRecord>> {
        let row = self
            .conn()
            .query_row(
                "SELECT file_path, source_agent, session_id, byte_offset, line_number, file_mtime_ms, file_size, head_sha, tail_sha
                 FROM ingest_cursors
                 WHERE file_path = ?1",
                params![file_path],
                |r| {
                    Ok(CursorRecord {
                        file_path: r.get(0)?,
                        source_agent: r.get(1)?,
                        session_id: r.get(2)?,
                        byte_offset: r.get::<_, i64>(3)? as u64,
                        line_number: r.get::<_, i64>(4)? as u64,
                        file_mtime_ms: r.get(5)?,
                        file_size: r.get::<_, i64>(6)? as u64,
                        head_sha: r.get(7)?,
                        tail_sha: r.get(8)?,
                    })
                },
            )
            .optional()?;
        Ok(row)
    }

    pub fn write_batch(
        &mut self,
        session: Option<&SessionRecord>,
        events: &[EventInput],
        cursor: Option<&CursorRecord>,
    ) -> Result<BatchWriteResult> {
        let tx = self.conn_mut().transaction()?;
        let mut result = BatchWriteResult::default();

        if let Some(sess) = session {
            tx.execute(
                "INSERT INTO sessions (session_id, source_agent, session_kind, parent_session_id, project_path, title, started_at, updated_at)
                 VALUES (?1, ?2, COALESCE(?3, 'user'), ?4, ?5, ?6, ?7, ?8)
                 ON CONFLICT(session_id) DO UPDATE SET
                     session_kind = CASE WHEN ?3 IS NOT NULL THEN ?3 ELSE sessions.session_kind END,
                     parent_session_id = COALESCE(sessions.parent_session_id, excluded.parent_session_id),
                     project_path = COALESCE(sessions.project_path, excluded.project_path),
                     title = COALESCE(sessions.title, excluded.title),
                     started_at = CASE WHEN excluded.started_at < sessions.started_at THEN excluded.started_at ELSE sessions.started_at END,
                     updated_at = CASE WHEN excluded.updated_at > sessions.updated_at THEN excluded.updated_at ELSE sessions.updated_at END",
                params![
                    sess.session_id,
                    sess.source_agent,
                    sess.session_kind.map(|k| k.as_str()),
                    sess.parent_session_id,
                    sess.project_path,
                    sess.title,
                    sess.started_at,
                    sess.updated_at
                ],
            )?;
        }

        if !events.is_empty() {
            let mut stmt = tx.prepare_cached(
                "INSERT OR IGNORE INTO events (
                    session_id, external_id, seq, timestamp, role, event_type,
                    tool_name, content, content_size, truncated, source_file,
                    source_line, source_byte_offset, metadata_json
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)",
            )?;

            for ev in events {
                let changed = stmt.execute(params![
                    ev.session_id,
                    ev.external_id,
                    ev.seq,
                    ev.timestamp,
                    ev.role.as_str(),
                    ev.event_type.as_str(),
                    ev.tool_name,
                    ev.content,
                    ev.content_size,
                    if ev.truncated { 1i64 } else { 0i64 },
                    ev.source_file,
                    ev.source_line,
                    ev.source_byte_offset,
                    ev.metadata_json,
                ])?;
                if changed > 0 {
                    result.inserted += 1;
                } else {
                    result.skipped += 1;
                }
            }
        }

        if let Some(cur) = cursor {
            let now = unix_now_string();
            tx.execute(
                "INSERT INTO ingest_cursors (
                    file_path, source_agent, session_id, byte_offset, line_number,
                    file_mtime_ms, file_size, head_sha, tail_sha, updated_at
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
                 ON CONFLICT(file_path) DO UPDATE SET
                    source_agent = excluded.source_agent,
                    session_id = COALESCE(excluded.session_id, ingest_cursors.session_id),
                    byte_offset = excluded.byte_offset,
                    line_number = excluded.line_number,
                    file_mtime_ms = excluded.file_mtime_ms,
                    file_size = excluded.file_size,
                    head_sha = excluded.head_sha,
                    tail_sha = excluded.tail_sha,
                    updated_at = excluded.updated_at",
                params![
                    cur.file_path,
                    cur.source_agent,
                    cur.session_id,
                    cur.byte_offset as i64,
                    cur.line_number as i64,
                    cur.file_mtime_ms,
                    cur.file_size as i64,
                    cur.head_sha,
                    cur.tail_sha,
                    now,
                ],
            )?;
        }

        tx.commit()?;
        Ok(result)
    }
}
