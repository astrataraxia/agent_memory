use crate::domain::{EventInput, SessionRecord};
use crate::storage::{unix_now_string, Storage};
use anyhow::Result;
use rusqlite::{params, OptionalExtension};
use std::collections::HashSet;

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
        self.write_batch_internal(session, events, cursor, false, false)
    }

    /// Atomically replaces a session's indexed events and metadata for store-backed
    /// adapters (e.g. OpenCode) whose rows can be mutated or removed in place.
    /// Updates existing matching `external_id`s, inserts new ones, and prunes any
    /// orphaned events belonging to the session that are no longer present.
    pub fn replace_session_events(
        &mut self,
        session: &SessionRecord,
        events: &[EventInput],
        cursor: &CursorRecord,
    ) -> Result<BatchWriteResult> {
        self.write_batch_internal(Some(session), events, Some(cursor), true, true)
    }

    /// Writes a batch, updating existing events when their `external_id` matches.
    pub fn write_batch_replace(
        &mut self,
        session: Option<&SessionRecord>,
        events: &[EventInput],
        cursor: Option<&CursorRecord>,
    ) -> Result<BatchWriteResult> {
        self.write_batch_internal(session, events, cursor, true, false)
    }

    fn write_batch_internal(
        &mut self,
        session: Option<&SessionRecord>,
        events: &[EventInput],
        cursor: Option<&CursorRecord>,
        replace_existing: bool,
        prune_missing_session_events: bool,
    ) -> Result<BatchWriteResult> {
        let tx = self.conn_mut().transaction()?;
        let mut result = BatchWriteResult::default();

        if let Some(sess) = session {
            let sess_sql = if replace_existing {
                "INSERT INTO sessions (session_id, source_agent, session_kind, parent_session_id, project_path, title, started_at, updated_at)
                 VALUES (?1, ?2, COALESCE(?3, 'user'), ?4, ?5, ?6, ?7, ?8)
                 ON CONFLICT(session_id) DO UPDATE SET
                     session_kind = CASE WHEN ?3 IS NOT NULL THEN ?3 ELSE sessions.session_kind END,
                     parent_session_id = COALESCE(excluded.parent_session_id, sessions.parent_session_id),
                     project_path = COALESCE(excluded.project_path, sessions.project_path),
                     title = COALESCE(excluded.title, sessions.title),
                     started_at = CASE WHEN excluded.started_at < sessions.started_at THEN excluded.started_at ELSE sessions.started_at END,
                     updated_at = CASE WHEN excluded.updated_at > sessions.updated_at THEN excluded.updated_at ELSE sessions.updated_at END"
            } else {
                "INSERT INTO sessions (session_id, source_agent, session_kind, parent_session_id, project_path, title, started_at, updated_at)
                 VALUES (?1, ?2, COALESCE(?3, 'user'), ?4, ?5, ?6, ?7, ?8)
                 ON CONFLICT(session_id) DO UPDATE SET
                     session_kind = CASE WHEN ?3 IS NOT NULL THEN ?3 ELSE sessions.session_kind END,
                     parent_session_id = COALESCE(excluded.parent_session_id, sessions.parent_session_id),
                     project_path = COALESCE(excluded.project_path, sessions.project_path),
                     title = COALESCE(excluded.title, sessions.title),
                     started_at = CASE WHEN excluded.started_at < sessions.started_at THEN excluded.started_at ELSE sessions.started_at END,
                     updated_at = CASE WHEN excluded.updated_at > sessions.updated_at THEN excluded.updated_at ELSE sessions.updated_at END"
            };
            tx.execute(
                sess_sql,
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

        if prune_missing_session_events {
            if let Some(sess) = session {
                let keep_ids: HashSet<&str> =
                    events.iter().map(|ev| ev.external_id.as_str()).collect();
                let existing: Vec<(i64, String)> = {
                    let mut stmt = tx.prepare_cached(
                        "SELECT id, external_id FROM events WHERE session_id = ?1",
                    )?;
                    let rows = stmt
                        .query_map(params![sess.session_id], |r| Ok((r.get(0)?, r.get(1)?)))?
                        .collect::<std::result::Result<Vec<_>, _>>()?;
                    rows
                };
                let mut del_stmt = tx.prepare_cached("DELETE FROM events WHERE id = ?1")?;
                for (id, ext_id) in existing {
                    if !keep_ids.contains(ext_id.as_str()) {
                        del_stmt.execute(params![id])?;
                    }
                }
            }
        }

        if !events.is_empty() {
            let sql = if replace_existing {
                "INSERT INTO events (
                    session_id, external_id, seq, timestamp, role, event_type,
                    tool_name, content, content_size, truncated, source_file,
                    source_line, source_byte_offset, metadata_json
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)
                 ON CONFLICT(external_id) DO UPDATE SET
                    seq = excluded.seq,
                    timestamp = excluded.timestamp,
                    role = excluded.role,
                    event_type = excluded.event_type,
                    tool_name = excluded.tool_name,
                    content = excluded.content,
                    content_size = excluded.content_size,
                    truncated = excluded.truncated,
                    source_file = excluded.source_file,
                    source_line = excluded.source_line,
                    source_byte_offset = excluded.source_byte_offset,
                    metadata_json = excluded.metadata_json
                 WHERE events.seq IS NOT excluded.seq
                    OR events.timestamp IS NOT excluded.timestamp
                    OR events.role IS NOT excluded.role
                    OR events.event_type IS NOT excluded.event_type
                    OR events.tool_name IS NOT excluded.tool_name
                    OR events.content IS NOT excluded.content
                    OR events.content_size IS NOT excluded.content_size
                    OR events.truncated IS NOT excluded.truncated
                    OR events.source_file IS NOT excluded.source_file
                    OR events.source_line IS NOT excluded.source_line
                    OR events.source_byte_offset IS NOT excluded.source_byte_offset
                    OR events.metadata_json IS NOT excluded.metadata_json"
            } else {
                "INSERT OR IGNORE INTO events (
                    session_id, external_id, seq, timestamp, role, event_type,
                    tool_name, content, content_size, truncated, source_file,
                    source_line, source_byte_offset, metadata_json
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)"
            };
            let mut stmt = tx.prepare_cached(sql)?;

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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::SessionKind;

    #[test]
    fn incremental_write_updates_non_null_session_metadata() {
        let mut storage = Storage::open_in_memory().unwrap();
        let initial = SessionRecord {
            session_id: "session-metadata".into(),
            source_agent: "claude".into(),
            session_kind: Some(SessionKind::User),
            parent_session_id: Some("old-parent".into()),
            project_path: Some("/old/project".into()),
            title: Some("Old title".into()),
            started_at: "2026-12-01T00:00:00Z".into(),
            updated_at: "2026-12-01T00:00:00Z".into(),
        };
        storage.write_batch(Some(&initial), &[], None).unwrap();

        let updated = SessionRecord {
            parent_session_id: Some("new-parent".into()),
            project_path: Some("/new/project".into()),
            title: Some("New title".into()),
            updated_at: "2026-12-02T00:00:00Z".into(),
            ..initial.clone()
        };
        storage.write_batch(Some(&updated), &[], None).unwrap();

        let metadata = storage
            .conn()
            .query_row(
                "SELECT parent_session_id, project_path, title FROM sessions WHERE session_id = ?1",
                params!["session-metadata"],
                |row| {
                    Ok((
                        row.get::<_, Option<String>>(0)?,
                        row.get::<_, Option<String>>(1)?,
                        row.get::<_, Option<String>>(2)?,
                    ))
                },
            )
            .unwrap();

        assert_eq!(
            metadata,
            (
                Some("new-parent".into()),
                Some("/new/project".into()),
                Some("New title".into()),
            )
        );
    }

    #[test]
    fn incremental_write_preserves_metadata_when_new_value_is_null() {
        let mut storage = Storage::open_in_memory().unwrap();
        let initial = SessionRecord {
            session_id: "session-metadata-null".into(),
            source_agent: "claude".into(),
            session_kind: Some(SessionKind::User),
            parent_session_id: Some("parent".into()),
            project_path: Some("/project".into()),
            title: Some("Title".into()),
            started_at: "2026-12-01T00:00:00Z".into(),
            updated_at: "2026-12-01T00:00:00Z".into(),
        };
        storage.write_batch(Some(&initial), &[], None).unwrap();

        let updated = SessionRecord {
            parent_session_id: None,
            project_path: None,
            title: None,
            updated_at: "2026-12-02T00:00:00Z".into(),
            ..initial.clone()
        };
        storage.write_batch(Some(&updated), &[], None).unwrap();

        let metadata = storage
            .conn()
            .query_row(
                "SELECT parent_session_id, project_path, title FROM sessions WHERE session_id = ?1",
                params!["session-metadata-null"],
                |row| {
                    Ok((
                        row.get::<_, Option<String>>(0)?,
                        row.get::<_, Option<String>>(1)?,
                        row.get::<_, Option<String>>(2)?,
                    ))
                },
            )
            .unwrap();

        assert_eq!(
            metadata,
            (
                Some("parent".into()),
                Some("/project".into()),
                Some("Title".into()),
            )
        );
    }
}
