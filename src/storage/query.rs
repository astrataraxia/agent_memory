use crate::domain::{
    ContextEvent, EventDetailResult, EventRow, SearchHit, SearchQuery, SessionContextResult,
    SessionKind, SessionSummary, SortOrder,
};
use crate::ingest::normalize::{normalize_cross_os_path, sanitize_single_line};
use crate::storage::Storage;
use anyhow::{anyhow, Result};
use rusqlite::types::Value;
use rusqlite::{params, params_from_iter, OptionalExtension};
use std::collections::HashMap;

const DEFAULT_SEARCH_LIMIT: usize = 10;
const MAX_SEARCH_LIMIT: usize = 50;

impl Storage {
    pub fn search(&self, q: &SearchQuery) -> Result<Vec<SearchHit>> {
        let limit = if q.limit == 0 {
            DEFAULT_SEARCH_LIMIT
        } else {
            q.limit.min(MAX_SEARCH_LIMIT)
        };

        let tokens = tokenize_query(&q.query);
        let mut fts_tokens = Vec::new();
        let mut short_tokens = Vec::new();

        let mut all_tokens = Vec::new();

        for tok in tokens {
            if tok.chars().count() >= 3 {
                all_tokens.push(tok.clone());
                fts_tokens.push(tok);
            } else if !tok.is_empty() {
                all_tokens.push(tok.clone());
                short_tokens.push(tok);
            }
        }

        let mut sql = String::new();
        let mut bind_values: Vec<Value> = Vec::new();
        let use_fts = !fts_tokens.is_empty();

        if use_fts {
            let fts_match = fts_tokens
                .iter()
                .map(|t| format!("\"{}\"", t.replace('"', "\"\"")))
                .collect::<Vec<_>>()
                .join(" ");

            sql.push_str(
                "SELECT e.id, e.session_id, s.source_agent, s.session_kind, s.parent_session_id,
                        s.title, s.project_path,
                        e.timestamp, e.role, e.event_type, e.tool_name,
                        e.content AS raw_content,
                        e.truncated,
                        (bm25(events_fts) * CASE WHEN e.event_type = 'message' AND e.role IN ('user', 'assistant') THEN 1.35 ELSE 1.0 END) AS score
                 FROM events_fts
                 JOIN events e ON e.id = events_fts.rowid
                 JOIN sessions s ON s.session_id = e.session_id
                 WHERE events_fts MATCH ?",
            );
            bind_values.push(Value::Text(fts_match));
        } else {
            sql.push_str(
                "SELECT e.id, e.session_id, s.source_agent, s.session_kind, s.parent_session_id,
                        s.title, s.project_path,
                        e.timestamp, e.role, e.event_type, e.tool_name,
                        e.content AS raw_content,
                        e.truncated,
                        0.0 AS score
                 FROM events e
                 JOIN sessions s ON s.session_id = e.session_id
                 WHERE 1=1",
            );
        }

        for short_tok in &short_tokens {
            sql.push_str(" AND LOWER(e.content) LIKE LOWER(?) ESCAPE '\\'");
            bind_values.push(Value::Text(format!("%{}%", escape_like(short_tok))));
        }

        if let Some(agent) = q.source_agent.as_deref().filter(|s| !s.is_empty()) {
            sql.push_str(" AND s.source_agent = ?");
            bind_values.push(Value::Text(agent.to_string()));
        }

        if let Some(project) = q.project.as_deref().filter(|s| !s.is_empty()) {
            let norm_proj = normalize_cross_os_path(project);
            if !norm_proj.is_empty() {
                sql.push_str(" AND LOWER(COALESCE(s.project_path, '')) LIKE LOWER(?) ESCAPE '\\'");
                bind_values.push(Value::Text(format!("%{}%", escape_like(&norm_proj))));
            }
        }

        if !q.include_subagents {
            sql.push_str(" AND s.session_kind = 'user'");
        }

        if let Some(session_id) = q.session_id.as_deref().filter(|s| !s.is_empty()) {
            sql.push_str(" AND e.session_id = ?");
            bind_values.push(Value::Text(session_id.to_string()));
        }

        if let Some(role) = q.role {
            sql.push_str(" AND e.role = ?");
            bind_values.push(Value::Text(role.as_str().to_string()));
        }

        if let Some(event_type) = q.event_type {
            sql.push_str(" AND e.event_type = ?");
            bind_values.push(Value::Text(event_type.as_str().to_string()));
        }

        if let Some(date_from) = q.date_from.as_deref().filter(|s| !s.is_empty()) {
            sql.push_str(" AND e.timestamp >= ?");
            bind_values.push(Value::Text(date_from.to_string()));
        }

        if let Some(date_to) = q.date_to.as_deref().filter(|s| !s.is_empty()) {
            sql.push_str(" AND e.timestamp <= ?");
            bind_values.push(Value::Text(inclusive_date_upper_bound(date_to)));
        }

        match (use_fts, q.sort) {
            (true, SortOrder::Relevance) => {
                sql.push_str(" ORDER BY score ASC, e.timestamp DESC, e.id DESC");
            }
            _ => {
                sql.push_str(" ORDER BY e.timestamp DESC, e.id DESC");
            }
        }

        let per_session_cap = if q.session_id.as_deref().is_some_and(|s| !s.is_empty()) {
            None
        } else {
            q.max_per_session.filter(|&n| n > 0)
        };
        let fetch_limit = if per_session_cap.is_some() {
            (limit * 6).clamp(60, 250)
        } else {
            limit
        };

        sql.push_str(" LIMIT ?");
        bind_values.push(Value::Integer(fetch_limit as i64));

        let mut stmt = self.conn().prepare(&sql)?;
        let raw_rows = stmt
            .query_map(params_from_iter(bind_values.iter()), |row| {
                let raw_content: String = row.get(11)?;
                let kind_str: String = row.get(3)?;
                let snippet = build_excerpt(&raw_content, &all_tokens, 260);
                Ok(SearchHit {
                    event_id: row.get(0)?,
                    session_id: row.get(1)?,
                    source_agent: row.get(2)?,
                    session_kind: kind_str.parse().unwrap_or(SessionKind::User),
                    parent_session_id: row.get(4)?,
                    session_title: row.get(5)?,
                    project_path: row.get(6)?,
                    timestamp: row.get(7)?,
                    role: row.get(8)?,
                    event_type: row.get(9)?,
                    tool_name: row.get(10)?,
                    snippet,
                    truncated: row.get::<_, i64>(12)? != 0,
                    score: row.get(13)?,
                })
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?;

        let rows = if let Some(cap) = per_session_cap {
            let mut per_session: HashMap<String, usize> = HashMap::new();
            let mut filtered = Vec::with_capacity(limit);
            for hit in raw_rows {
                let count = per_session.entry(hit.session_id.clone()).or_insert(0);
                if *count < cap {
                    *count += 1;
                    filtered.push(hit);
                    if filtered.len() >= limit {
                        break;
                    }
                }
            }
            filtered
        } else {
            raw_rows
        };

        Ok(rows)
    }

    pub fn get_event(&self, event_id: i64) -> Result<Option<EventRow>> {
        let row = self
            .conn()
            .query_row(
                "SELECT e.id, e.session_id, s.source_agent, e.external_id, e.seq, e.timestamp,
                        e.role, e.event_type, e.tool_name, e.content, e.content_size,
                        e.truncated, e.source_file, e.source_line, e.metadata_json
                 FROM events e
                 JOIN sessions s ON s.session_id = e.session_id
                 WHERE e.id = ?1",
                params![event_id],
                |r| {
                    Ok(EventRow {
                        id: r.get(0)?,
                        session_id: r.get(1)?,
                        source_agent: r.get(2)?,
                        external_id: r.get(3)?,
                        seq: r.get(4)?,
                        timestamp: r.get(5)?,
                        role: r.get(6)?,
                        event_type: r.get(7)?,
                        tool_name: r.get(8)?,
                        content: r.get(9)?,
                        content_size: r.get(10)?,
                        truncated: r.get::<_, i64>(11)? != 0,
                        source_file: r.get(12)?,
                        source_line: r.get(13)?,
                        metadata_json: r.get(14)?,
                    })
                },
            )
            .optional()?;
        Ok(row)
    }

    pub fn get_session_context(
        &self,
        event_id: i64,
        before: usize,
        after: usize,
        max_chars: usize,
    ) -> Result<SessionContextResult> {
        let anchor = self
            .get_event(event_id)?
            .ok_or_else(|| anyhow!("event_id {} not found", event_id))?;

        let session = self.get_session_summary(&anchor.session_id)?;

        let mut before_events = if before > 0 {
            let mut stmt = self.conn().prepare(
                "SELECT id, seq, timestamp, role, event_type, tool_name, content, truncated
                 FROM events
                 WHERE session_id = ?1 AND (seq < ?2 OR (seq = ?2 AND id < ?3))
                 ORDER BY seq DESC, id DESC
                 LIMIT ?4",
            )?;
            let mut rows = stmt
                .query_map(
                    params![anchor.session_id, anchor.seq, anchor.id, before as i64],
                    map_context_event,
                )?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            rows.reverse();
            rows
        } else {
            Vec::new()
        };

        let anchor_event = ContextEvent {
            id: anchor.id,
            seq: anchor.seq,
            timestamp: anchor.timestamp,
            role: anchor.role,
            event_type: anchor.event_type,
            tool_name: anchor.tool_name,
            content: anchor.content,
            is_anchor: true,
            truncated: anchor.truncated,
        };

        let after_events = if after > 0 {
            let mut stmt = self.conn().prepare(
                "SELECT id, seq, timestamp, role, event_type, tool_name, content, truncated
                 FROM events
                 WHERE session_id = ?1 AND (seq > ?2 OR (seq = ?2 AND id > ?3))
                 ORDER BY seq ASC, id ASC
                 LIMIT ?4",
            )?;
            let rows = stmt
                .query_map(
                    params![anchor.session_id, anchor.seq, anchor.id, after as i64],
                    map_context_event,
                )?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            rows
        } else {
            Vec::new()
        };

        let mut raw_events =
            Vec::with_capacity(before_events.len() + 1 + after_events.len());
        raw_events.append(&mut before_events);
        raw_events.push(anchor_event);
        raw_events.extend(after_events);

        let budget = if max_chars == 0 { 8000 } else { max_chars };
        let per_non_anchor_cap = (budget / raw_events.len().max(1)).clamp(400, 2500);
        let mut used_chars = 0usize;
        let mut truncated_by_budget = false;
        let mut events = Vec::with_capacity(raw_events.len());

        for mut ev in raw_events {
            ev.is_anchor = ev.id == anchor.id;
            let char_len = ev.content.chars().count();
            let remaining = budget.saturating_sub(used_chars);

            if remaining == 0 {
                truncated_by_budget = true;
                break;
            }

            let cap = if ev.is_anchor {
                remaining
            } else {
                remaining.min(per_non_anchor_cap)
            };

            if char_len > cap {
                ev.content = format!(
                    "{}… [clipped; call get_event_detail({}) for full content]",
                    ev.content.chars().take(cap).collect::<String>(),
                    ev.id
                );
                ev.truncated = true;
                truncated_by_budget = true;
                used_chars += cap;
            } else {
                used_chars += char_len;
            }

            events.push(ev);
        }

        Ok(SessionContextResult {
            anchor_event_id: event_id,
            session,
            events,
            truncated_by_budget,
        })
    }

    pub fn get_event_detail<F>(
        &self,
        event_id: i64,
        offset: usize,
        limit: usize,
        load_full_from_source: bool,
        source_loader: F,
    ) -> Result<EventDetailResult>
    where
        F: FnOnce(&str, i64) -> Option<String>,
    {
        let row = self
            .get_event(event_id)?
            .ok_or_else(|| anyhow!("event_id {} not found", event_id))?;

        let mut loaded_from_source = false;
        let full_content = if load_full_from_source && row.truncated {
            if let (Some(file), Some(line)) = (row.source_file.as_deref(), row.source_line) {
                if let Some(raw) = source_loader(file, line) {
                    loaded_from_source = true;
                    raw
                } else {
                    row.content
                }
            } else {
                row.content
            }
        } else {
            row.content
        };

        let slice_limit = if limit == 0 { 8000 } else { limit.min(64_000) };
        let total_chars = full_content.chars().count();
        let content: String = full_content
            .chars()
            .skip(offset)
            .take(slice_limit)
            .collect();
        let returned_chars = content.chars().count();
        let has_more = offset.saturating_add(returned_chars) < total_chars;

        Ok(EventDetailResult {
            id: row.id,
            session_id: row.session_id,
            source_agent: row.source_agent,
            seq: row.seq,
            timestamp: row.timestamp,
            role: row.role,
            event_type: row.event_type,
            tool_name: row.tool_name,
            content,
            total_chars,
            offset,
            returned_chars,
            has_more,
            truncated_in_db: row.truncated,
            loaded_from_source,
            source_file: row.source_file,
            source_line: row.source_line,
            metadata_json: row.metadata_json,
        })
    }

    pub fn list_recent_sessions(
        &self,
        project: Option<&str>,
        source_agent: Option<&str>,
        include_subagents: bool,
        limit: usize,
    ) -> Result<Vec<SessionSummary>> {
        let cap = if limit == 0 { 10 } else { limit.min(100) };
        let mut sql = String::from(
            "SELECT s.session_id, s.source_agent, s.session_kind, s.parent_session_id,
                    s.project_path, s.title,
                    s.started_at, s.updated_at, COUNT(e.id) AS event_count
             FROM sessions s
             LEFT JOIN events e ON e.session_id = s.session_id
             WHERE 1=1",
        );
        let mut bind_values: Vec<Value> = Vec::new();

        if let Some(agent) = source_agent.filter(|s| !s.is_empty()) {
            sql.push_str(" AND s.source_agent = ?");
            bind_values.push(Value::Text(agent.to_string()));
        }
        if let Some(proj) = project.filter(|s| !s.is_empty()) {
            let norm_proj = normalize_cross_os_path(proj);
            if !norm_proj.is_empty() {
                sql.push_str(" AND LOWER(COALESCE(s.project_path, '')) LIKE LOWER(?) ESCAPE '\\'");
                bind_values.push(Value::Text(format!("%{}%", escape_like(&norm_proj))));
            }
        }
        if !include_subagents {
            sql.push_str(" AND s.session_kind = 'user'");
        }

        sql.push_str(" GROUP BY s.session_id ORDER BY s.updated_at DESC LIMIT ?");
        bind_values.push(Value::Integer(cap as i64));

        let mut stmt = self.conn().prepare(&sql)?;
        let rows = stmt
            .query_map(params_from_iter(bind_values.iter()), |r| {
                let kind_str: String = r.get(2)?;
                Ok(SessionSummary {
                    session_id: r.get(0)?,
                    source_agent: r.get(1)?,
                    session_kind: kind_str.parse().unwrap_or(SessionKind::User),
                    parent_session_id: r.get(3)?,
                    project_path: r.get(4)?,
                    title: r.get(5)?,
                    started_at: r.get(6)?,
                    updated_at: r.get(7)?,
                    event_count: r.get(8)?,
                })
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?;

        Ok(rows)
    }

    fn get_session_summary(&self, session_id: &str) -> Result<SessionSummary> {
        let summary = self.conn().query_row(
            "SELECT s.session_id, s.source_agent, s.session_kind, s.parent_session_id,
                    s.project_path, s.title,
                    s.started_at, s.updated_at, COUNT(e.id) AS event_count
             FROM sessions s
             LEFT JOIN events e ON e.session_id = s.session_id
             WHERE s.session_id = ?1
             GROUP BY s.session_id",
            params![session_id],
            |r| {
                let kind_str: String = r.get(2)?;
                Ok(SessionSummary {
                    session_id: r.get(0)?,
                    source_agent: r.get(1)?,
                    session_kind: kind_str.parse().unwrap_or(SessionKind::User),
                    parent_session_id: r.get(3)?,
                    project_path: r.get(4)?,
                    title: r.get(5)?,
                    started_at: r.get(6)?,
                    updated_at: r.get(7)?,
                    event_count: r.get(8)?,
                })
            },
        )?;
        Ok(summary)
    }
}

fn inclusive_date_upper_bound(date_to: &str) -> String {
    let b = date_to.as_bytes();
    let is_date_only = b.len() == 10
        && b[4] == b'-'
        && b[7] == b'-'
        && b[..4].iter().all(u8::is_ascii_digit)
        && b[5..7].iter().all(u8::is_ascii_digit)
        && b[8..10].iter().all(u8::is_ascii_digit);
    if is_date_only {
        format!("{}T23:59:59Z", date_to)
    } else {
        date_to.to_string()
    }
}

fn map_context_event(r: &rusqlite::Row<'_>) -> rusqlite::Result<ContextEvent> {
    Ok(ContextEvent {
        id: r.get(0)?,
        seq: r.get(1)?,
        timestamp: r.get(2)?,
        role: r.get(3)?,
        event_type: r.get(4)?,
        tool_name: r.get(5)?,
        content: r.get(6)?,
        is_anchor: false,
        truncated: r.get::<_, i64>(7)? != 0,
    })
}

pub fn tokenize_query(input: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut current = String::new();
    let mut in_quotes = false;

    for ch in input.chars() {
        match ch {
            '"' => {
                in_quotes = !in_quotes;
                if !in_quotes && !current.trim().is_empty() {
                    tokens.push(current.trim().to_string());
                    current.clear();
                }
            }
            c if c.is_whitespace() && !in_quotes => {
                if !current.trim().is_empty() {
                    tokens.push(current.trim().to_string());
                    current.clear();
                }
            }
            _ => current.push(ch),
        }
    }

    if !current.trim().is_empty() {
        tokens.push(current.trim().to_string());
    }

    tokens
}

fn escape_like(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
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

fn build_excerpt(content: &str, terms: &[String], max_chars: usize) -> String {
    let collapsed = sanitize_single_line(content);
    let chars: Vec<char> = collapsed.chars().collect();
    let base = if chars.len() <= max_chars {
        collapsed
    } else {
        let lower_collapsed = collapsed.to_lowercase();
        let match_char_idx = terms.iter().find_map(|term| {
            let lower_term = term.to_lowercase();
            lower_collapsed
                .find(&lower_term)
                .map(|byte_idx| lower_collapsed[..byte_idx].chars().count())
        });

        if let Some(pos) = match_char_idx {
            let half = max_chars / 2;
            let start = pos.saturating_sub(half);
            let end = (start + max_chars).min(chars.len());
            let prefix = if start > 0 { "…" } else { "" };
            let suffix = if end < chars.len() { "…" } else { "" };
            let body: String = chars[start..end].iter().collect();
            format!("{}{}{}", prefix, body, suffix)
        } else {
            format!("{}…", chars[..max_chars].iter().collect::<String>())
        }
    };

    highlight_first_term(&base, terms)
}

fn highlight_first_term(text: &str, terms: &[String]) -> String {
    let lower = text.to_lowercase();
    for term in terms {
        if term.is_empty() {
            continue;
        }
        let lower_term = term.to_lowercase();
        if let Some(byte_idx) = lower.find(&lower_term) {
            let start_char = lower[..byte_idx].chars().count();
            let term_chars = term.chars().count();
            let orig_chars: Vec<char> = text.chars().collect();
            if start_char + term_chars <= orig_chars.len() {
                let before: String = orig_chars[..start_char].iter().collect();
                let matched: String = orig_chars[start_char..start_char + term_chars]
                    .iter()
                    .collect();
                let after: String = orig_chars[start_char + term_chars..].iter().collect();
                return format!("{}«{}»{}", before, matched, after);
            }
        }
    }
    text.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::{EventInput, EventType, Role, SessionRecord};

    #[test]
    fn korean_trigram_and_short_token_search_works() {
        let mut storage = Storage::open_in_memory().unwrap();
        let session = SessionRecord {
            session_id: "sess-1".into(),
            source_agent: "antigravity".into(),
            session_kind: Some(SessionKind::User),
            parent_session_id: None,
            project_path: Some("C:/source/agent_memory".into()),
            title: Some("SQLite 한국어 메모리 테스트".into()),
            started_at: "2026-12-07T04:00:00Z".into(),
            updated_at: "2026-12-07T04:10:00Z".into(),
        };
        let events = vec![
            EventInput {
                session_id: "sess-1".into(),
                external_id: "ag:sess-1:0".into(),
                seq: 0,
                timestamp: "2026-12-07T04:00:00Z".into(),
                role: Role::User,
                event_type: EventType::Message,
                tool_name: None,
                content: "에이전트 메모리를 SQLite WAL 모드로 구현하면 락 충돌이 없나요?".into(),
                content_size: 90,
                truncated: false,
                source_file: None,
                source_line: None,
                metadata_json: None,
            },
            EventInput {
                session_id: "sess-1".into(),
                external_id: "ag:sess-1:1".into(),
                seq: 1,
                timestamp: "2026-12-07T04:01:00Z".into(),
                role: Role::Assistant,
                event_type: EventType::Message,
                tool_name: None,
                content: "네, WAL 모드와 busy_timeout 설정으로 동시 읽기/쓰기 시 락 문제를 방지합니다.".into(),
                content_size: 100,
                truncated: false,
                source_file: None,
                source_line: None,
                metadata_json: None,
            },
        ];

        storage.write_batch(Some(&session), &events, None).unwrap();

        let hits = storage
            .search(&SearchQuery {
                query: "메모리".into(),
                limit: 10,
                ..Default::default()
            })
            .unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].event_id, 1);

        let hits_short = storage
            .search(&SearchQuery {
                query: "락".into(),
                limit: 10,
                ..Default::default()
            })
            .unwrap();
        assert_eq!(hits_short.len(), 2);

        let hits_hybrid = storage
            .search(&SearchQuery {
                query: "SQLite 락".into(),
                limit: 10,
                ..Default::default()
            })
            .unwrap();
        assert_eq!(hits_hybrid.len(), 1);
        assert_eq!(hits_hybrid[0].event_id, 1);

        let hits_punct = storage
            .search(&SearchQuery {
                query: "busy_timeout".into(),
                limit: 10,
                ..Default::default()
            })
            .unwrap();
        assert_eq!(hits_punct.len(), 1);
    }

    #[test]
    fn tokenize_query_handles_quotes_and_whitespace() {
        let toks = tokenize_query("  \"SQLite WAL\"   락  \"\"  에러 ");
        assert_eq!(toks, vec!["SQLite WAL", "락", "에러"]);
    }

    #[test]
    fn fts5_special_syntax_and_wildcards_never_error() {
        let mut storage = Storage::open_in_memory().unwrap();
        let session = SessionRecord {
            session_id: "s-edge".into(),
            source_agent: "antigravity".into(),
            session_kind: None,
            parent_session_id: None,
            project_path: None,
            title: None,
            started_at: "2026-12-07T00:00:00Z".into(),
            updated_at: "2026-12-07T00:00:00Z".into(),
        };
        let events = vec![EventInput {
            session_id: "s-edge".into(),
            external_id: "edge:0".into(),
            seq: 0,
            timestamp: "2026-12-07T00:00:00Z".into(),
            role: Role::Tool,
            event_type: EventType::ToolResult,
            tool_name: None,
            content: "진행률 100% 완료 — C++ error: std::io::Error (AND OR NOT) max_tool_result_bytes".into(),
            content_size: 90,
            truncated: false,
            source_file: None,
            source_line: None,
            metadata_json: None,
        }];
        storage.write_batch(Some(&session), &events, None).unwrap();

        for tricky in [
            "AND OR NOT",
            "C++",
            "std::io::Error",
            "\"unclosed quote",
            "***",
            "100%",
            "%",
            "_",
            "",
        ] {
            let res = storage.search(&SearchQuery {
                query: tricky.into(),
                limit: 10,
                ..Default::default()
            });
            assert!(res.is_ok(), "query '{}' should not fail: {:?}", tricky, res.err());
        }

        let pct_hits = storage
            .search(&SearchQuery {
                query: "%".into(),
                limit: 10,
                ..Default::default()
            })
            .unwrap();
        assert_eq!(pct_hits.len(), 1);
    }

    #[test]
    fn event_detail_paginates_korean_utf8_cleanly() {
        let mut storage = Storage::open_in_memory().unwrap();
        let session = SessionRecord {
            session_id: "s-page".into(),
            source_agent: "antigravity".into(),
            session_kind: None,
            parent_session_id: None,
            project_path: None,
            title: None,
            started_at: "2026-12-07T00:00:00Z".into(),
            updated_at: "2026-12-07T00:00:00Z".into(),
        };
        let body = "가나다라마바사아자차카타파하".repeat(20);
        let events = vec![EventInput {
            session_id: "s-page".into(),
            external_id: "page:0".into(),
            seq: 0,
            timestamp: "2026-12-07T00:00:00Z".into(),
            role: Role::Assistant,
            event_type: EventType::Message,
            tool_name: None,
            content: body.clone(),
            content_size: body.len() as i64,
            truncated: false,
            source_file: None,
            source_line: None,
            metadata_json: None,
        }];
        storage.write_batch(Some(&session), &events, None).unwrap();

        let p1 = storage.get_event_detail(1, 0, 100, false, |_, _| None).unwrap();
        let p2 = storage.get_event_detail(1, 100, 100, false, |_, _| None).unwrap();
        let p3 = storage.get_event_detail(1, 200, 100, false, |_, _| None).unwrap();

        assert!(p1.has_more);
        assert!(p2.has_more);
        assert!(!p3.has_more);
        assert_eq!(format!("{}{}{}", p1.content, p2.content, p3.content), body);
    }

    #[test]
    fn session_context_respects_char_budget_and_marks_anchor() {
        let mut storage = Storage::open_in_memory().unwrap();
        let session = SessionRecord {
            session_id: "s-ctx".into(),
            source_agent: "antigravity".into(),
            session_kind: None,
            parent_session_id: None,
            project_path: None,
            title: Some("컨텍스트 테스트".into()),
            started_at: "2026-12-07T00:00:00Z".into(),
            updated_at: "2026-12-07T00:05:00Z".into(),
        };
        let events: Vec<EventInput> = (0..5)
            .map(|i| EventInput {
                session_id: "s-ctx".into(),
                external_id: format!("ctx:{}", i),
                seq: i * 100,
                timestamp: format!("2026-12-07T00:0{}:00Z", i),
                role: if i % 2 == 0 { Role::User } else { Role::Assistant },
                event_type: EventType::Message,
                tool_name: None,
                content: format!("메시지{} {}", i, "내용".repeat(500)),
                content_size: 3000,
                truncated: false,
                source_file: None,
                source_line: None,
                metadata_json: None,
            })
            .collect();
        storage.write_batch(Some(&session), &events, None).unwrap();

        let ctx = storage.get_session_context(3, 2, 2, 1500).unwrap();
        assert!(ctx.truncated_by_budget);
        assert!(ctx.events.iter().any(|e| e.id == 3 && e.is_anchor));
        assert!(ctx.events.iter().filter(|e| e.is_anchor).count() == 1);

        let exact = storage.get_session_context(3, 1, 1, 32000).unwrap();
        assert_eq!(exact.events.len(), 3);
        assert_eq!(
            exact.events.iter().map(|e| e.id).collect::<Vec<_>>(),
            vec![2, 3, 4]
        );
    }
}
