use crate::domain::{EventInput, SessionRecord};
use crate::storage::{unix_now_string, Storage, SQLITE_IN_CHUNK_SIZE};
use anyhow::Result;
use rusqlite::{params, params_from_iter, OptionalExtension, Row};
use std::collections::{HashMap, HashSet};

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

fn map_cursor_row(r: &Row<'_>) -> rusqlite::Result<CursorRecord> {
    Ok(CursorRecord {
        file_path: r.get(0)?,
        source_agent: r.get(1)?,
        session_id: r.get(2)?,
        byte_offset: u64::try_from(r.get::<_, i64>(3)?).unwrap_or(0),
        line_number: u64::try_from(r.get::<_, i64>(4)?).unwrap_or(0),
        file_mtime_ms: r.get(5)?,
        file_size: u64::try_from(r.get::<_, i64>(6)?).unwrap_or(0),
        head_sha: r.get(7)?,
        tail_sha: r.get(8)?,
    })
}

impl Storage {
    pub fn is_session_excluded(&self, session_id: &str) -> Result<bool> {
        let mut stmt = self
            .conn()
            .prepare_cached("SELECT 1 FROM excluded_sessions WHERE session_id = ?1")?;
        Ok(stmt.exists(params![session_id])?)
    }

    pub fn get_excluded_sessions(&self) -> Result<HashSet<String>> {
        let mut stmt = self
            .conn()
            .prepare_cached("SELECT session_id FROM excluded_sessions")?;
        let mut rows = stmt.query([])?;
        let mut excluded = HashSet::new();
        while let Some(row) = rows.next()? {
            excluded.insert(row.get(0)?);
        }
        Ok(excluded)
    }

    pub fn get_cursor(&self, file_path: &str) -> Result<Option<CursorRecord>> {
        let mut stmt = self.conn().prepare_cached(
            "SELECT file_path, source_agent, session_id, byte_offset, line_number, file_mtime_ms, file_size, head_sha, tail_sha
             FROM ingest_cursors
             WHERE file_path = ?1",
        )?;
        let row = stmt
            .query_row(params![file_path], map_cursor_row)
            .optional()?;
        Ok(row)
    }

    pub fn get_cursors_by_paths(&self, paths: &[&str]) -> Result<HashMap<String, CursorRecord>> {
        if paths.is_empty() {
            return Ok(HashMap::new());
        }
        let mut unique: Vec<&str> = Vec::with_capacity(paths.len());
        let mut seen: HashSet<&str> = HashSet::with_capacity(paths.len());
        for &path in paths {
            if seen.insert(path) {
                unique.push(path);
            }
        }

        let mut out = HashMap::with_capacity(unique.len());
        for chunk in unique.chunks(SQLITE_IN_CHUNK_SIZE) {
            let mut sql = String::from(
                "SELECT file_path, source_agent, session_id, byte_offset, line_number, file_mtime_ms, file_size, head_sha, tail_sha
                 FROM ingest_cursors
                 WHERE file_path IN (",
            );
            for i in 0..chunk.len() {
                if i > 0 {
                    sql.push(',');
                }
                sql.push('?');
            }
            sql.push(')');
            let mut stmt = self.conn().prepare(&sql)?;
            let mut rows = stmt.query(params_from_iter(chunk.iter().copied()))?;
            while let Some(row) = rows.next()? {
                let rec = map_cursor_row(row)?;
                out.insert(rec.file_path.clone(), rec);
            }
        }
        Ok(out)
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

    fn write_batch_internal(
        &mut self,
        session: Option<&SessionRecord>,
        events: &[EventInput],
        cursor: Option<&CursorRecord>,
        replace_existing: bool,
        prune_missing_session_events: bool,
    ) -> Result<BatchWriteResult> {
        if session.is_none() && events.is_empty() && cursor.is_none() {
            return Ok(BatchWriteResult::default());
        }

        let tx = self.conn_mut().transaction()?;
        let mut result = BatchWriteResult::default();

        if let Some(sess) = session {
            // Check ?3 directly instead of excluded.session_kind so NULL incoming kind
            // does not overwrite an existing non-default kind with the COALESCE fallback.
            let mut stmt = tx.prepare_cached(
                "INSERT INTO sessions (session_id, source_agent, session_kind, parent_session_id, project_path, title, started_at, updated_at)
                 VALUES (?1, ?2, COALESCE(?3, 'user'), ?4, ?5, ?6, ?7, ?8)
                 ON CONFLICT(session_id) DO UPDATE SET
                     session_kind = CASE WHEN ?3 IS NOT NULL THEN ?3 ELSE sessions.session_kind END,
                     parent_session_id = COALESCE(excluded.parent_session_id, sessions.parent_session_id),
                     project_path = COALESCE(excluded.project_path, sessions.project_path),
                     title = COALESCE(excluded.title, sessions.title),
                     started_at = CASE WHEN excluded.started_at < sessions.started_at THEN excluded.started_at ELSE sessions.started_at END,
                     updated_at = CASE WHEN excluded.updated_at > sessions.updated_at THEN excluded.updated_at ELSE sessions.updated_at END",
            )?;
            stmt.execute(params![
                sess.session_id,
                sess.source_agent,
                sess.session_kind.map(|k| k.as_str()),
                sess.parent_session_id,
                sess.project_path,
                sess.title,
                sess.started_at,
                sess.updated_at
            ])?;
        }

        if prune_missing_session_events {
            if let Some(sess) = session {
                if events.is_empty() {
                    tx.prepare_cached("DELETE FROM events WHERE session_id = ?1")?
                        .execute(params![sess.session_id])?;
                } else {
                    let keep_ids: HashSet<&str> =
                        events.iter().map(|ev| ev.external_id.as_str()).collect();
                    let mut orphan_ids: Vec<i64> = Vec::new();
                    {
                        let mut stmt = tx.prepare_cached(
                            "SELECT id, external_id FROM events WHERE session_id = ?1",
                        )?;
                        let mut rows = stmt.query(params![sess.session_id])?;
                        while let Some(row) = rows.next()? {
                            let ext_id = row.get_ref(1)?.as_str()?;
                            if !keep_ids.contains(ext_id) {
                                orphan_ids.push(row.get(0)?);
                            }
                        }
                    }
                    if !orphan_ids.is_empty() {
                        let mut del_stmt = tx.prepare_cached("DELETE FROM events WHERE id = ?1")?;
                        for id in orphan_ids {
                            del_stmt.execute(params![id])?;
                        }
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
                // Scope conflict handling to external_id (rather than INSERT OR IGNORE) so
                // FK or other constraint violations surface instead of being silently dropped.
                "INSERT INTO events (
                    session_id, external_id, seq, timestamp, role, event_type,
                    tool_name, content, content_size, truncated, source_file,
                    source_line, source_byte_offset, metadata_json
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)
                 ON CONFLICT(external_id) DO NOTHING"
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
                    i64::from(ev.truncated),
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
            let mut stmt = tx.prepare_cached(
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
            )?;
            stmt.execute(params![
                cur.file_path,
                cur.source_agent,
                cur.session_id,
                i64::try_from(cur.byte_offset).unwrap_or(i64::MAX),
                i64::try_from(cur.line_number).unwrap_or(i64::MAX),
                cur.file_mtime_ms,
                i64::try_from(cur.file_size).unwrap_or(i64::MAX),
                cur.head_sha,
                cur.tail_sha,
                now,
            ])?;
        }

        tx.commit()?;
        Ok(result)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::{EventType, Role, SessionKind};

    fn sample_event(session_id: &str, external_id: &str, seq: i64, content: &str) -> EventInput {
        EventInput {
            session_id: session_id.into(),
            external_id: external_id.into(),
            seq,
            timestamp: "2026-12-01T00:00:00Z".into(),
            role: Role::User,
            event_type: EventType::Message,
            tool_name: None,
            content: content.into(),
            content_size: content.len() as i64,
            truncated: false,
            source_file: None,
            source_line: None,
            source_byte_offset: None,
            metadata_json: None,
        }
    }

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

    #[test]
    fn write_batch_dedups_external_id_and_rejects_missing_session_fk() {
        let mut storage = Storage::open_in_memory().unwrap();
        let sess = SessionRecord {
            session_id: "sess-fk".into(),
            source_agent: "antigravity".into(),
            session_kind: Some(SessionKind::User),
            parent_session_id: None,
            project_path: None,
            title: None,
            started_at: "2026-12-01T00:00:00Z".into(),
            updated_at: "2026-12-01T00:00:00Z".into(),
        };
        let ev = sample_event("sess-fk", "ext-1", 0, "hello");
        let first = storage
            .write_batch(Some(&sess), std::slice::from_ref(&ev), None)
            .unwrap();
        assert_eq!(first.inserted, 1);
        assert_eq!(first.skipped, 0);

        let dup = storage.write_batch(Some(&sess), &[ev], None).unwrap();
        assert_eq!(dup.inserted, 0);
        assert_eq!(dup.skipped, 1);

        let orphan = sample_event("missing-session", "ext-orphan", 0, "orphan");
        assert!(storage.write_batch(None, &[orphan], None).is_err());
    }

    #[test]
    fn replace_session_events_updates_prunes_orphans_and_clears_when_empty() {
        let mut storage = Storage::open_in_memory().unwrap();
        let sess = SessionRecord {
            session_id: "sess-replace".into(),
            source_agent: "opencode".into(),
            session_kind: Some(SessionKind::User),
            parent_session_id: None,
            project_path: None,
            title: None,
            started_at: "2026-12-01T00:00:00Z".into(),
            updated_at: "2026-12-01T00:00:00Z".into(),
        };
        let cursor = CursorRecord {
            file_path: "opencode:sess-replace".into(),
            source_agent: "opencode".into(),
            session_id: Some("sess-replace".into()),
            byte_offset: 2,
            line_number: 2,
            file_mtime_ms: 100,
            file_size: 0,
            head_sha: None,
            tail_sha: None,
        };

        let r1 = storage
            .replace_session_events(
                &sess,
                &[
                    sample_event("sess-replace", "ext-a", 0, "first"),
                    sample_event("sess-replace", "ext-b", 1, "second"),
                ],
                &cursor,
            )
            .unwrap();
        assert_eq!((r1.inserted, r1.skipped), (2, 0));

        let r2 = storage
            .replace_session_events(
                &sess,
                &[
                    sample_event("sess-replace", "ext-a", 0, "first"),
                    sample_event("sess-replace", "ext-c", 2, "third"),
                ],
                &cursor,
            )
            .unwrap();
        assert_eq!((r2.inserted, r2.skipped), (1, 1));
        assert_eq!(storage.stats().unwrap().event_count, 2);

        let r3 = storage.replace_session_events(&sess, &[], &cursor).unwrap();
        assert_eq!((r3.inserted, r3.skipped), (0, 0));
        assert_eq!(storage.stats().unwrap().event_count, 0);
    }

    #[test]
    fn bulk_excluded_and_cursors_support_chunking_and_dedup() {
        let mut storage = Storage::open_in_memory().unwrap();
        storage.delete_session("ex-1", true, None).unwrap();
        storage
            .delete_session("ex-2", true, Some("privacy"))
            .unwrap();
        let excluded = storage.get_excluded_sessions().unwrap();
        assert_eq!(excluded.len(), 2);
        assert!(excluded.contains("ex-1"));
        assert!(excluded.contains("ex-2"));

        let mut paths = Vec::with_capacity(505);
        for i in 0..505 {
            let p = format!("/tmp/file-{i}.jsonl");
            if i == 0 || i == 504 {
                let c = CursorRecord {
                    file_path: p.clone(),
                    source_agent: "antigravity".into(),
                    session_id: Some(format!("s-{i}")),
                    byte_offset: i as u64,
                    line_number: 1,
                    file_mtime_ms: 1000,
                    file_size: i as u64,
                    head_sha: None,
                    tail_sha: None,
                };
                storage.write_batch(None, &[], Some(&c)).unwrap();
            }
            paths.push(p);
        }
        let mut refs: Vec<&str> = paths.iter().map(String::as_str).collect();
        refs.push(paths[0].as_str());
        let found = storage.get_cursors_by_paths(&refs).unwrap();
        assert_eq!(found.len(), 2);
        assert_eq!(found[&paths[0]].byte_offset, 0);
        assert_eq!(found[&paths[504]].byte_offset, 504);
        assert!(storage.get_cursors_by_paths(&[]).unwrap().is_empty());
    }
}
