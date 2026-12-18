use crate::domain::{
    CuratedMemoryInput, CuratedMemoryKind, CuratedMemoryRecord, CuratedMemoryStatus, RecallQuery,
    RememberResult, UnsummarizedSession,
};
use crate::ingest::normalize::normalize_cross_os_path;
use crate::storage::Storage;
use anyhow::{anyhow, Result};
use rusqlite::types::Value;
use rusqlite::{params, OptionalExtension};

impl Storage {
    /// Stores a curated memory entry. If `topic_key` is provided and an active entry with the
    /// same `(topic_key, project_path)` already exists, the older entry is marked `superseded`
    /// and linked via `superseded_by`.
    pub fn remember_memory(&mut self, input: &CuratedMemoryInput) -> Result<RememberResult> {
        let title = input.title.trim();
        let summary = input.summary.trim();
        if title.is_empty() {
            return Err(anyhow!("curated memory title must not be empty"));
        }
        if summary.is_empty() {
            return Err(anyhow!("curated memory summary must not be empty"));
        }

        let project_path = normalize_opt_project_path(input.project_path.as_deref());
        let topic_key = normalize_topic_key(input.topic_key.as_deref());
        let details = input
            .details
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string);
        let source_session_id = input
            .source_session_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string);

        let clean_tags: Vec<String> = input
            .tags
            .iter()
            .map(|t| t.trim().to_ascii_lowercase())
            .filter(|t| !t.is_empty())
            .collect();
        let tags_json = serde_json::to_string(&clean_tags)?;
        let event_ids_json = serde_json::to_string(&input.source_event_ids)?;

        let tx = self.conn.transaction()?;

        let prev_id: Option<i64> = if let Some(ref key) = topic_key {
            tx.query_row(
                "SELECT id FROM curated_memories
                 WHERE topic_key = ?1
                   AND COALESCE(project_path, '') = COALESCE(?2, '')
                   AND status = 'active'
                 ORDER BY id DESC
                 LIMIT 1",
                params![key, project_path],
                |row| row.get(0),
            )
            .optional()?
        } else {
            None
        };

        tx.execute(
            "INSERT INTO curated_memories (
                kind, project_path, topic_key, title, summary, details, tags,
                source_session_id, source_event_ids, status,
                created_at, updated_at
             ) VALUES (
                ?1, ?2, ?3, ?4, ?5, ?6, ?7,
                ?8, ?9, 'active',
                strftime('%Y-%m-%dT%H:%M:%SZ', 'now'),
                strftime('%Y-%m-%dT%H:%M:%SZ', 'now')
             )",
            params![
                input.kind.as_str(),
                project_path,
                topic_key,
                title,
                summary,
                details,
                tags_json,
                source_session_id,
                event_ids_json,
            ],
        )?;
        let new_id = tx.last_insert_rowid();

        if let Some(ref key) = topic_key {
            if prev_id.is_some() {
                tx.execute(
                    "UPDATE curated_memories
                     SET status = 'superseded',
                         superseded_by = ?1,
                         updated_at = strftime('%Y-%m-%dT%H:%M:%SZ', 'now')
                     WHERE topic_key = ?2
                       AND COALESCE(project_path, '') = COALESCE(?3, '')
                       AND status = 'active'
                       AND id != ?1",
                    params![new_id, key, project_path],
                )?;
            }
        }

        tx.commit()?;

        Ok(RememberResult {
            id: new_id,
            kind: input.kind,
            topic_key,
            superseded_id: prev_id,
        })
    }

    /// Queries curated memories with optional FTS5/LIKE filtering, kind, project scope, and topic_key.
    pub fn recall_memories(&self, q: &RecallQuery) -> Result<Vec<CuratedMemoryRecord>> {
        let limit = if q.limit == 0 { 20 } else { q.limit.min(100) };
        let status = q.status.unwrap_or(CuratedMemoryStatus::Active);

        let raw_query = q.query.as_deref().map(str::trim).unwrap_or("");
        let tokens: Vec<String> = raw_query
            .split_whitespace()
            .map(|t| t.trim_matches('"').to_string())
            .filter(|t| !t.is_empty())
            .collect();

        let can_use_fts = !tokens.is_empty() && tokens.iter().all(|t| t.chars().count() >= 3);

        let mut records = if can_use_fts {
            let fts_expr = tokens
                .iter()
                .map(|t| format!("\"{}\"", t.replace('"', "\"\"")))
                .collect::<Vec<_>>()
                .join(" ");
            let fts_hits = self.query_curated_inner(q, status, Some(&fts_expr), &[], limit)?;
            if fts_hits.is_empty() && tokens.len() > 1 {
                // Relax to LIKE OR fallback if multi-term FTS AND returned 0 hits
                self.query_curated_inner(q, status, None, &tokens, limit)?
            } else {
                fts_hits
            }
        } else {
            self.query_curated_inner(q, status, None, &tokens, limit)?
        };

        if q.record_recall && !q.list_topics && !records.is_empty() {
            for rec in &mut records {
                let _ = self.conn.execute(
                    "UPDATE curated_memories
                     SET recall_count = recall_count + 1,
                         last_recalled_at = strftime('%Y-%m-%dT%H:%M:%SZ', 'now')
                     WHERE id = ?1",
                    [rec.id],
                );
                rec.recall_count += 1;
            }
        }

        Ok(records)
    }

    fn query_curated_inner(
        &self,
        q: &RecallQuery,
        status: CuratedMemoryStatus,
        fts_expr: Option<&str>,
        like_tokens: &[String],
        limit: usize,
    ) -> Result<Vec<CuratedMemoryRecord>> {
        let mut sql = String::new();
        let mut bind_values: Vec<Value> = Vec::new();

        let norm_proj = normalize_opt_project_path(q.project_path.as_deref());

        if let Some(expr) = fts_expr {
            sql.push_str(
                "SELECT cm.id, cm.kind, cm.project_path, cm.topic_key, cm.title, cm.summary,
                        cm.details, cm.tags, cm.source_session_id, cm.source_event_ids,
                        cm.status, cm.superseded_by, cm.recall_count, cm.last_recalled_at,
                        cm.created_at, cm.updated_at
                 FROM curated_memories_fts fts
                 JOIN curated_memories cm ON cm.id = fts.rowid
                 WHERE curated_memories_fts MATCH ?",
            );
            bind_values.push(Value::Text(expr.to_string()));
        } else {
            sql.push_str(
                "SELECT cm.id, cm.kind, cm.project_path, cm.topic_key, cm.title, cm.summary,
                        cm.details, cm.tags, cm.source_session_id, cm.source_event_ids,
                        cm.status, cm.superseded_by, cm.recall_count, cm.last_recalled_at,
                        cm.created_at, cm.updated_at
                 FROM curated_memories cm
                 WHERE 1=1",
            );
        }

        sql.push_str(" AND cm.status = ?");
        bind_values.push(Value::Text(status.as_str().to_string()));

        if let Some(kind) = q.kind {
            sql.push_str(" AND cm.kind = ?");
            bind_values.push(Value::Text(kind.as_str().to_string()));
        }

        if let Some(topic) = normalize_topic_key(q.topic_key.as_deref()) {
            sql.push_str(" AND cm.topic_key = ?");
            bind_values.push(Value::Text(topic));
        }

        if let Some(ref proj) = norm_proj {
            let escaped = escape_like(proj);
            if q.include_global {
                sql.push_str(
                    " AND (LOWER(COALESCE(cm.project_path, '')) LIKE LOWER(?) ESCAPE '\\' OR cm.project_path IS NULL)",
                );
            } else {
                sql.push_str(" AND LOWER(COALESCE(cm.project_path, '')) LIKE LOWER(?) ESCAPE '\\'");
            }
            bind_values.push(Value::Text(format!("%{}%", escaped)));
        }

        if !like_tokens.is_empty() {
            sql.push_str(" AND (");
            for (idx, tok) in like_tokens.iter().enumerate() {
                if idx > 0 {
                    sql.push_str(" OR ");
                }
                let pat = format!("%{}%", escape_like(tok));
                sql.push_str(
                    "(LOWER(cm.title) LIKE LOWER(?) ESCAPE '\\'
                      OR LOWER(cm.summary) LIKE LOWER(?) ESCAPE '\\'
                      OR LOWER(COALESCE(cm.details, '')) LIKE LOWER(?) ESCAPE '\\'
                      OR LOWER(cm.tags) LIKE LOWER(?) ESCAPE '\\'
                      OR LOWER(COALESCE(cm.topic_key, '')) LIKE LOWER(?) ESCAPE '\\')",
                );
                for _ in 0..5 {
                    bind_values.push(Value::Text(pat.clone()));
                }
            }
            sql.push(')');
        }

        if let Some(ref proj) = norm_proj {
            sql.push_str(
                " ORDER BY CASE WHEN LOWER(COALESCE(cm.project_path, '')) LIKE LOWER(?) ESCAPE '\\' THEN 0 ELSE 1 END,",
            );
            bind_values.push(Value::Text(format!("%{}%", escape_like(proj))));
        } else {
            sql.push_str(" ORDER BY");
        }

        if fts_expr.is_some() {
            sql.push_str(
                " fts.rank ASC, cm.recall_count DESC, cm.updated_at DESC, cm.id DESC LIMIT ?",
            );
        } else {
            sql.push_str(" cm.recall_count DESC, cm.updated_at DESC, cm.id DESC LIMIT ?");
        }
        bind_values.push(Value::Integer(limit as i64));

        let mut stmt = self.conn.prepare(&sql)?;
        let rows = stmt
            .query_map(rusqlite::params_from_iter(bind_values), |row| {
                let kind_str: String = row.get(1)?;
                let status_str: String = row.get(10)?;
                let tags_str: String = row.get(7)?;
                let event_ids_str: String = row.get(9)?;
                let kind = kind_str
                    .parse::<CuratedMemoryKind>()
                    .unwrap_or(CuratedMemoryKind::Pattern);
                let status = status_str
                    .parse::<CuratedMemoryStatus>()
                    .unwrap_or(CuratedMemoryStatus::Active);
                let tags: Vec<String> = serde_json::from_str(&tags_str).unwrap_or_default();
                let source_event_ids: Vec<i64> =
                    serde_json::from_str(&event_ids_str).unwrap_or_default();

                Ok(CuratedMemoryRecord {
                    id: row.get(0)?,
                    kind,
                    project_path: row.get(2)?,
                    topic_key: row.get(3)?,
                    title: row.get(4)?,
                    summary: row.get(5)?,
                    details: row.get(6)?,
                    tags,
                    source_session_id: row.get(8)?,
                    source_event_ids,
                    status,
                    superseded_by: row.get(11)?,
                    recall_count: row.get(12)?,
                    last_recalled_at: row.get(13)?,
                    created_at: row.get(14)?,
                    updated_at: row.get(15)?,
                })
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?;

        Ok(rows)
    }

    /// Updates the lifecycle status of a curated memory (e.g., `archived`).
    pub fn update_curated_memory_status(
        &mut self,
        id: i64,
        status: CuratedMemoryStatus,
    ) -> Result<bool> {
        let changed = self.conn.execute(
            "UPDATE curated_memories
             SET status = ?1,
                 updated_at = strftime('%Y-%m-%dT%H:%M:%SZ', 'now')
             WHERE id = ?2",
            params![status.as_str(), id],
        )?;
        Ok(changed > 0)
    }

    /// Lists user sessions with at least `min_messages` conversation messages that do not yet have
    /// an active `session_summary` in `curated_memories`.
    pub fn list_unsummarized_sessions(
        &self,
        min_messages: usize,
        limit: usize,
    ) -> Result<Vec<UnsummarizedSession>> {
        let min_msgs = min_messages.max(1) as i64;
        let lim = if limit == 0 { 20 } else { limit.min(100) } as i64;

        let mut stmt = self.conn.prepare(
            "SELECT s.session_id, s.source_agent, s.project_path, s.title,
                    COUNT(e.id) AS msg_count, s.updated_at
             FROM sessions s
             JOIN events e ON e.session_id = s.session_id AND e.event_type = 'message'
             WHERE s.session_kind = 'user'
               AND NOT EXISTS (
                   SELECT 1 FROM curated_memories cm
                   WHERE cm.source_session_id = s.session_id
                     AND cm.kind = 'session_summary'
                     AND cm.status = 'active'
               )
             GROUP BY s.session_id
             HAVING COUNT(e.id) >= ?1
             ORDER BY msg_count DESC, s.updated_at DESC
             LIMIT ?2",
        )?;

        let rows = stmt
            .query_map(params![min_msgs, lim], |row| {
                Ok(UnsummarizedSession {
                    session_id: row.get(0)?,
                    source_agent: row.get(1)?,
                    project_path: row.get(2)?,
                    title: row.get(3)?,
                    message_count: row.get(4)?,
                    updated_at: row.get(5)?,
                })
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(rows)
    }
}

fn normalize_opt_project_path(raw: Option<&str>) -> Option<String> {
    raw.map(normalize_cross_os_path).filter(|s| !s.is_empty())
}

fn normalize_topic_key(raw: Option<&str>) -> Option<String> {
    raw.map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty())
}

fn escape_like(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '\\' | '%' | '_' => {
                out.push('\\');
                out.push(ch);
            }
            _ => out.push(ch),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::{EventInput, EventType, Role, SessionKind, SessionRecord};

    #[test]
    fn remember_supersedes_same_topic_key_and_preserves_different_project() {
        let mut storage = Storage::open_in_memory().unwrap();

        let first = storage
            .remember_memory(&CuratedMemoryInput {
                kind: CuratedMemoryKind::Troubleshooting,
                project_path: None,
                topic_key: Some("infra/nfs-mount".into()),
                title: "NFS mount fails".into(),
                summary: "Check /etc/exports".into(),
                details: None,
                tags: vec!["nfs".into()],
                source_session_id: None,
                source_event_ids: vec![101],
            })
            .unwrap();
        assert_eq!(first.superseded_id, None);

        let second = storage
            .remember_memory(&CuratedMemoryInput {
                kind: CuratedMemoryKind::Troubleshooting,
                project_path: None,
                topic_key: Some("INFRA/NFS-MOUNT".into()),
                title: "NFS mount fails on fstab".into(),
                summary: "Remove fatal_neterrors=all from /etc/fstab and check /etc/exports".into(),
                details: Some("sudo mount -a".into()),
                tags: vec!["nfs".into(), "fstab".into()],
                source_session_id: None,
                source_event_ids: vec![101, 202],
            })
            .unwrap();
        assert_eq!(second.superseded_id, Some(first.id));

        // Different project_path with same topic_key does not supersede global entry
        let proj_entry = storage
            .remember_memory(&CuratedMemoryInput {
                kind: CuratedMemoryKind::Pattern,
                project_path: Some("/home/sykim92/source/agent_memory/".into()),
                topic_key: Some("infra/nfs-mount".into()),
                title: "Project-specific note".into(),
                summary: "Scoped to agent_memory".into(),
                details: None,
                tags: vec![],
                source_session_id: None,
                source_event_ids: vec![],
            })
            .unwrap();
        assert_eq!(proj_entry.superseded_id, None);

        let active = storage
            .recall_memories(&RecallQuery {
                include_global: true,
                limit: 10,
                ..Default::default()
            })
            .unwrap();
        assert_eq!(active.len(), 2);
        assert!(active.iter().any(|r| r.id == second.id));
        assert!(active.iter().any(|r| r.id == proj_entry.id));

        let superseded = storage
            .recall_memories(&RecallQuery {
                status: Some(CuratedMemoryStatus::Superseded),
                include_global: true,
                limit: 10,
                ..Default::default()
            })
            .unwrap();
        assert_eq!(superseded.len(), 1);
        assert_eq!(superseded[0].id, first.id);
        assert_eq!(superseded[0].superseded_by, Some(second.id));
    }

    #[test]
    fn recall_supports_korean_short_tokens_project_priority_and_recall_count() {
        let mut storage = Storage::open_in_memory().unwrap();

        storage
            .remember_memory(&CuratedMemoryInput {
                kind: CuratedMemoryKind::Preference,
                project_path: None,
                topic_key: Some("style/code-over-docs".into()),
                title: "비정형 문서보다 타입/린트 강제 선호".into(),
                summary: "AGENTS.md 대신 컴파일러 타입과 테스트로 강제한다.".into(),
                details: None,
                tags: vec!["rust".into()],
                source_session_id: None,
                source_event_ids: vec![],
            })
            .unwrap();

        storage
            .remember_memory(&CuratedMemoryInput {
                kind: CuratedMemoryKind::Pattern,
                project_path: Some("/home/sykim92/source/agent_memory".into()),
                topic_key: Some("workflow/quarkify-first".into()),
                title: "리팩터링 전 quarkify 점검".into(),
                summary: "호출 그래프 먼저 확인 후 수정".into(),
                details: Some("cargo test 실행".into()),
                tags: vec!["rust".into(), "quarkify".into()],
                source_session_id: None,
                source_event_ids: vec![12],
            })
            .unwrap();

        // 2-char Korean token fallback ("타입")
        let hits = storage
            .recall_memories(&RecallQuery {
                query: Some("타입".into()),
                include_global: true,
                record_recall: true,
                limit: 10,
                ..Default::default()
            })
            .unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].recall_count, 1);

        // Project-scoped query prioritizes project match over global
        let scoped = storage
            .recall_memories(&RecallQuery {
                query: Some("rust".into()),
                project_path: Some("/home/sykim92/source/agent_memory".into()),
                include_global: true,
                limit: 10,
                ..Default::default()
            })
            .unwrap();
        assert_eq!(scoped.len(), 2);
        assert_eq!(
            scoped[0].project_path.as_deref(),
            Some("/home/sykim92/source/agent_memory")
        );
    }

    #[test]
    fn list_unsummarized_sessions_filters_already_summarized_and_subagents() {
        let mut storage = Storage::open_in_memory().unwrap();
        for (sid, kind) in [("s1", SessionKind::User), ("s2", SessionKind::Subagent)] {
            let session = SessionRecord {
                session_id: sid.into(),
                source_agent: "antigravity".into(),
                session_kind: Some(kind),
                parent_session_id: None,
                project_path: Some("/repo".into()),
                title: Some(format!("Title {}", sid)),
                started_at: "2026-12-10T00:00:00Z".into(),
                updated_at: "2026-12-10T00:05:00Z".into(),
            };
            let events = [EventInput {
                session_id: sid.into(),
                external_id: format!("{}-1", sid),
                seq: 0,
                timestamp: "2026-12-10T00:00:00Z".into(),
                role: Role::User,
                event_type: EventType::Message,
                tool_name: None,
                content: "hello world".into(),
                content_size: 11,
                truncated: false,
                source_file: None,
                source_line: None,
                source_byte_offset: None,
                metadata_json: None,
            }];
            storage.write_batch(Some(&session), &events, None).unwrap();
        }

        let pending = storage.list_unsummarized_sessions(1, 10).unwrap();
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].session_id, "s1");

        storage
            .remember_memory(&CuratedMemoryInput {
                kind: CuratedMemoryKind::SessionSummary,
                project_path: Some("/repo".into()),
                topic_key: Some("session/s1".into()),
                title: "s1 summary".into(),
                summary: "Did something".into(),
                details: None,
                tags: vec![],
                source_session_id: Some("s1".into()),
                source_event_ids: vec![],
            })
            .unwrap();

        let pending_after = storage.list_unsummarized_sessions(1, 10).unwrap();
        assert!(pending_after.is_empty());
    }
}
