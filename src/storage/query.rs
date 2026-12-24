use crate::domain::{
    ContextEvent, EventDetailResult, EventRow, EventType, ListSessionsQuery, Role, SearchHit,
    SearchQuery, SearchResult, SessionContextResult, SessionKind, SessionSummary, SortOrder,
    UsageCandidateFeature, DEFAULT_CONTEXT_MAX_CHARS, DEFAULT_DETAIL_LIMIT, DEFAULT_SEARCH_LIMIT,
    DEFAULT_SESSIONS_LIMIT, MAX_CONTEXT_CHARS, MAX_CONTEXT_WINDOW, MAX_DETAIL_LIMIT,
    MAX_SEARCH_LIMIT, MAX_SESSIONS_LIMIT, MIN_CONTEXT_CHARS, TOOL_GET_EVENT_DETAIL,
};
use crate::storage::{parse_db_enum, Storage, SQLITE_IN_CHUNK_SIZE};
use crate::text::{normalize_cross_os_path, sanitize_single_line};
use anyhow::{anyhow, Result};
use rusqlite::types::Value;
use rusqlite::{params, params_from_iter, OptionalExtension};
use std::borrow::Cow;
use std::collections::HashMap;
use std::str::FromStr;

const MIN_CONTEXT_NON_ANCHOR_CHARS: usize = 80;
const MAX_CONTEXT_NON_ANCHOR_CHARS: usize = 2_500;
const SNIPPET_MAX_CHARS: usize = 260;
const FTS_TRIGRAM_MIN_CHARS: usize = 3;
const MAX_TITLE_BOOST_TERMS: usize = 8;

const EVENT_SELECT_COLUMNS: &str = "e.id, e.session_id, s.source_agent, e.external_id, e.seq, e.timestamp,
                        e.role, e.event_type, e.tool_name, e.content, e.content_size,
                        e.truncated, e.source_file, e.source_line, e.source_byte_offset, e.metadata_json";

const SEARCH_SELECT_PREFIX: &str =
    "SELECT e.id, e.session_id, s.source_agent, s.session_kind, s.parent_session_id,
                        s.title, s.project_path,
                        e.timestamp, e.role, e.event_type, e.tool_name,
                        e.content AS raw_content,
                        e.content_size,
                        e.truncated,";

const LIKE_CONTENT_CLAUSE: &str = "LOWER(e.content) LIKE LOWER(?) ESCAPE '\\'";
const LIKE_PROJECT_CLAUSE: &str = "LOWER(COALESCE(s.project_path, '')) LIKE LOWER(?) ESCAPE '\\'";

fn map_event_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<EventRow> {
    Ok(EventRow {
        id: r.get(0)?,
        session_id: r.get(1)?,
        source_agent: r.get(2)?,
        external_id: r.get(3)?,
        seq: r.get(4)?,
        timestamp: r.get(5)?,
        role: get_db_enum(r, 6)?,
        event_type: get_db_enum(r, 7)?,
        tool_name: r.get(8)?,
        content: r.get(9)?,
        content_size: r.get(10)?,
        truncated: r.get::<_, i64>(11)? != 0,
        source_file: r.get(12)?,
        source_line: r.get(13)?,
        source_byte_offset: r.get(14)?,
        metadata_json: r.get(15)?,
    })
}

fn slice_chars_one_pass(text: &str, offset: usize, limit: usize) -> (String, usize, usize) {
    let end_char = offset.saturating_add(limit);
    let mut start_byte = text.len();
    let mut end_byte = text.len();
    let mut total_chars = 0usize;

    for (idx, (byte_idx, _)) in text.char_indices().enumerate() {
        if idx == offset {
            start_byte = byte_idx;
        }
        if idx == end_char {
            end_byte = byte_idx;
        }
        total_chars = idx + 1;
    }

    let returned_chars = total_chars.saturating_sub(offset).min(limit);
    (
        text[start_byte..end_byte].to_string(),
        returned_chars,
        total_chars,
    )
}

pub fn build_event_detail<F>(
    row: &EventRow,
    offset: usize,
    limit: usize,
    load_full_from_source: bool,
    source_loader: F,
) -> EventDetailResult
where
    F: FnOnce(&str, Option<i64>, Option<i64>) -> Option<String>,
{
    let mut loaded_from_source = false;
    let full_content: Cow<'_, str> = if load_full_from_source && row.truncated {
        match row
            .source_file
            .as_deref()
            .and_then(|file| source_loader(file, row.source_byte_offset, row.source_line))
        {
            Some(raw) => {
                loaded_from_source = true;
                Cow::Owned(raw)
            }
            None => Cow::Borrowed(&row.content),
        }
    } else {
        Cow::Borrowed(&row.content)
    };

    let slice_limit = if limit == 0 {
        DEFAULT_DETAIL_LIMIT
    } else {
        limit.min(MAX_DETAIL_LIMIT)
    };
    let (content, returned_chars, total_chars) =
        slice_chars_one_pass(&full_content, offset, slice_limit);
    let has_more = offset.saturating_add(returned_chars) < total_chars;

    EventDetailResult {
        id: row.id,
        session_id: row.session_id.clone(),
        source_agent: row.source_agent.clone(),
        seq: row.seq,
        timestamp: row.timestamp.clone(),
        role: row.role,
        event_type: row.event_type,
        tool_name: row.tool_name.clone(),
        content,
        total_chars,
        offset,
        returned_chars,
        has_more,
        truncated_in_db: row.truncated,
        loaded_from_source,
        source_file: row.source_file.clone(),
        source_line: row.source_line,
        metadata_json: row.metadata_json.clone(),
    }
}

fn get_str_ref<'a>(row: &'a rusqlite::Row<'_>, col_idx: usize) -> rusqlite::Result<&'a str> {
    let val = row.get_ref(col_idx)?;
    val.as_str().map_err(|err| {
        rusqlite::Error::FromSqlConversionFailure(col_idx, val.data_type(), Box::new(err))
    })
}

fn get_db_enum<T: FromStr>(row: &rusqlite::Row<'_>, col_idx: usize) -> rusqlite::Result<T>
where
    T::Err: std::fmt::Display,
{
    parse_db_enum(get_str_ref(row, col_idx)?, col_idx)
}

impl Storage {
    pub fn search(&self, q: &SearchQuery) -> Result<Vec<SearchHit>> {
        self.search_with_meta(q).map(|res| res.hits)
    }

    pub fn search_with_meta(&self, q: &SearchQuery) -> Result<SearchResult> {
        let filtered_session_ids = normalize_session_ids(q.session_ids.as_deref());
        if filtered_session_ids
            .as_deref()
            .is_some_and(|s| s.is_empty())
        {
            return Ok(SearchResult {
                hits: Vec::new(),
                relaxed_or: false,
                candidates: Vec::new(),
            });
        }
        let session_id_filter = filtered_session_ids.as_deref().unwrap_or(&[]);

        let parsed = parse_query(&q.query);
        let (hits, candidates) = self.execute_search(q, &parsed, false, session_id_filter)?;

        let total_positive = parsed.positive_fts.len() + parsed.positive_short.len();
        let can_relax = q.offset == 0
            && parsed.or_branches.is_empty()
            && ((parsed.positive_fts.len() >= 2 && parsed.positive_short.is_empty())
                || total_positive >= 3);

        if hits.is_empty() && can_relax {
            let (mut fallback_hits, mut fallback_cands) =
                self.execute_search(q, &parsed, true, session_id_filter)?;
            if fallback_hits.is_empty()
                && !parsed.positive_fts.is_empty()
                && !parsed.positive_short.is_empty()
            {
                let short_only = ParsedQuery {
                    positive_fts: Vec::new(),
                    positive_short: parsed.positive_short.clone(),
                    negatives: parsed.negatives.clone(),
                    all_positive: parsed.all_positive.clone(),
                    or_branches: Vec::new(),
                };
                (fallback_hits, fallback_cands) =
                    self.execute_search(q, &short_only, true, session_id_filter)?;
            }
            let relaxed_or = !fallback_hits.is_empty();
            return Ok(SearchResult {
                hits: fallback_hits,
                relaxed_or,
                candidates: fallback_cands,
            });
        }

        Ok(SearchResult {
            hits,
            relaxed_or: false,
            candidates,
        })
    }

    fn execute_search(
        &self,
        q: &SearchQuery,
        parsed: &ParsedQuery,
        relax_or: bool,
        filtered_session_ids: &[&str],
    ) -> Result<(Vec<SearchHit>, Vec<UsageCandidateFeature>)> {
        let limit = if q.limit == 0 {
            DEFAULT_SEARCH_LIMIT
        } else {
            q.limit.min(MAX_SEARCH_LIMIT)
        };
        let offset_i64 = i64::try_from(q.offset).unwrap_or(i64::MAX);

        let plan = MatchPlan::from_parsed(parsed, relax_or);
        let use_fts = plan.fts_match().is_some();
        let mut cte_prefix = String::new();
        let mut base_sql = String::new();
        let mut bind_values: Vec<Value> = Vec::new();

        if use_fts {
            append_fts_matches_cte(&mut cte_prefix, &mut bind_values, &plan);
            base_sql.push_str(SEARCH_SELECT_PREFIX);
            base_sql.push_str(
                "
                        ((COALESCE(ABS(fts_matches.raw_bm25), 0.0) / (1.0 + COALESCE(ABS(fts_matches.raw_bm25), 0.0)) + 0.05)
                         * CASE WHEN e.event_type = 'message' AND e.role IN ('user', 'assistant') THEN 1.35 ELSE 1.0 END
                         * (1.0 + 0.35 / (1.0 + MAX(0.0, COALESCE(julianday('now') - julianday(e.timestamp), 30.0)) / 30.0))",
            );
            append_title_boost(&mut base_sql, &mut bind_values, parsed);
            append_project_boost(&mut base_sql, &mut bind_values, q);
            if relax_or {
                base_sql.push_str(" * 0.5");
            }
            // Only LEFT JOIN when at least one OR branch has no FTS terms and must match via LIKE.
            let needs_left_join = matches!(
                plan,
                MatchPlan::HybridOr { branches, .. } if branches.iter().any(|b| b.fts.is_empty())
            );
            let join_clause = if needs_left_join {
                "FROM events e
                 LEFT JOIN fts_matches ON fts_matches.rowid = e.id"
            } else {
                "FROM fts_matches
                 JOIN events e ON e.id = fts_matches.rowid"
            };
            base_sql.push_str(
                ") AS score,
                 ABS(fts_matches.raw_bm25) AS raw_bm25,
                 MAX(0.0, COALESCE(julianday('now') - julianday(e.timestamp), 30.0)) AS age_days
                 ",
            );
            base_sql.push_str(join_clause);
            base_sql.push_str(
                "
                 JOIN sessions s ON s.session_id = e.session_id
                 WHERE 1=1",
            );
        } else {
            base_sql.push_str(SEARCH_SELECT_PREFIX);
            base_sql.push_str(
                "
                        0.0 AS score,
                        NULL AS raw_bm25,
                        MAX(0.0, COALESCE(julianday('now') - julianday(e.timestamp), 30.0)) AS age_days
                 FROM events e
                 JOIN sessions s ON s.session_id = e.session_id
                 WHERE 1=1",
            );
        }

        append_plan_filters(
            &mut base_sql,
            &mut bind_values,
            &plan,
            &parsed.positive_short,
        );

        append_common_filters(
            &mut base_sql,
            &mut bind_values,
            q,
            &parsed.negatives,
            filtered_session_ids,
        );

        let order_clause = match (use_fts, q.sort) {
            (true, SortOrder::Relevance) => "score DESC, timestamp DESC, id DESC",
            _ => "timestamp DESC, id DESC",
        };
        let per_session_cap = if filtered_session_ids.len() == 1 {
            None
        } else {
            q.max_per_session.filter(|&n| n > 0)
        };
        let sql = wrap_with_window_and_paging(
            &cte_prefix,
            &base_sql,
            order_clause,
            per_session_cap,
            limit,
            offset_i64,
            &mut bind_values,
        );

        let target_project = q
            .project
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .or_else(|| q.boost_project.as_deref().filter(|s| !s.trim().is_empty()))
            .map(normalize_cross_os_path)
            .filter(|s| !s.is_empty())
            .map(|s| s.to_ascii_lowercase());

        let lower_terms: Vec<(String, usize)> = parsed
            .all_positive
            .iter()
            .filter(|t| !t.is_empty())
            .map(|t| (t.to_lowercase(), t.chars().count()))
            .collect();

        let mut stmt = self.conn().prepare(&sql)?;
        let mut hits = Vec::with_capacity(limit);
        let mut candidates = Vec::with_capacity(limit);
        let rows = stmt.query_map(params_from_iter(bind_values.iter()), |row| {
            map_search_row(row, &lower_terms, target_project.as_deref())
        })?;
        for row in rows {
            let (hit, mut cand) = row?;
            cand.rank = candidates.len();
            hits.push(hit);
            candidates.push(cand);
        }

        Ok((hits, candidates))
    }

    pub fn get_event(&self, event_id: i64) -> Result<Option<EventRow>> {
        let mut stmt = self.conn().prepare_cached(&format!(
            "SELECT {EVENT_SELECT_COLUMNS}
             FROM events e
             JOIN sessions s ON s.session_id = e.session_id
             WHERE e.id = ?1"
        ))?;
        let row = stmt
            .query_row(params![event_id], map_event_row)
            .optional()?;
        Ok(row)
    }

    pub fn get_events_by_ids(&self, ids: &[i64]) -> Result<HashMap<i64, EventRow>> {
        if ids.is_empty() {
            return Ok(HashMap::new());
        }

        let mut unique_ids = ids.to_vec();
        unique_ids.sort_unstable();
        unique_ids.dedup();

        let mut out = HashMap::with_capacity(unique_ids.len());
        for chunk in unique_ids.chunks(SQLITE_IN_CHUNK_SIZE) {
            let placeholders = vec!["?"; chunk.len()].join(", ");
            let sql = format!(
                "SELECT {EVENT_SELECT_COLUMNS}
                 FROM events e
                 JOIN sessions s ON s.session_id = e.session_id
                 WHERE e.id IN ({placeholders})"
            );
            let mut stmt = self.conn().prepare(&sql)?;
            let rows = stmt.query_map(params_from_iter(chunk.iter().copied()), map_event_row)?;
            for row in rows {
                let ev = row?;
                out.insert(ev.id, ev);
            }
        }

        Ok(out)
    }

    pub fn get_session_context(
        &self,
        event_id: i64,
        before: usize,
        after: usize,
        max_chars: usize,
    ) -> Result<SessionContextResult> {
        let before = before.min(MAX_CONTEXT_WINDOW);
        let after = after.min(MAX_CONTEXT_WINDOW);
        let anchor = self
            .get_event(event_id)?
            .ok_or_else(|| anyhow!("event_id {} not found", event_id))?;

        let session = self.get_session_summary(&anchor.session_id)?;

        let mut before_events = if before > 0 {
            // Row-value comparison lets SQLite seek idx_events_session_seq directly at (session_id, seq).
            let mut stmt = self.conn().prepare_cached(
                "SELECT id, seq, timestamp, role, event_type, tool_name, content, truncated
                 FROM events
                 WHERE session_id = ?1 AND (seq, id) < (?2, ?3)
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

        let anchor_len = anchor.content.chars().count();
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
            let mut stmt = self.conn().prepare_cached(
                "SELECT id, seq, timestamp, role, event_type, tool_name, content, truncated
                 FROM events
                 WHERE session_id = ?1 AND (seq, id) > (?2, ?3)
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

        let has_after = !after_events.is_empty();
        let mut raw_events = Vec::with_capacity(before_events.len() + 1 + after_events.len());
        raw_events.append(&mut before_events);
        raw_events.push(anchor_event);
        raw_events.extend(after_events);

        let budget = if max_chars == 0 {
            DEFAULT_CONTEXT_MAX_CHARS
        } else {
            max_chars.clamp(MIN_CONTEXT_CHARS, MAX_CONTEXT_CHARS)
        };
        let non_anchor_count = raw_events.len().saturating_sub(1);
        let anchor_reserve = if non_anchor_count == 0 {
            budget
        } else {
            (budget / 3).min(anchor_len)
        };
        let per_non_anchor_cap = budget
            .saturating_sub(anchor_reserve)
            .checked_div(non_anchor_count)
            .map(|per| per.clamp(MIN_CONTEXT_NON_ANCHOR_CHARS, MAX_CONTEXT_NON_ANCHOR_CHARS))
            .unwrap_or(0);

        let mut used_chars = 0usize;
        let mut seen_anchor = false;
        let mut truncated_by_budget = false;
        let mut events = Vec::with_capacity(raw_events.len());

        for mut ev in raw_events {
            let remaining = budget.saturating_sub(used_chars);

            if ev.is_anchor {
                seen_anchor = true;
                let cap = if has_after {
                    remaining.min((budget / 2).max(anchor_reserve))
                } else {
                    remaining
                };
                let (final_chars, did_clip) = clip_content_to_budget(&mut ev.content, ev.id, cap);
                if did_clip {
                    ev.truncated = true;
                    truncated_by_budget = true;
                }
                used_chars += final_chars;
                events.push(ev);
                continue;
            }

            let avail = if !seen_anchor {
                remaining.saturating_sub(anchor_reserve)
            } else {
                remaining
            };

            if avail == 0 {
                truncated_by_budget = true;
                if seen_anchor {
                    break;
                }
                continue;
            }

            let cap = avail.min(per_non_anchor_cap);
            let (final_chars, did_clip) = clip_content_to_budget(&mut ev.content, ev.id, cap);
            if did_clip {
                ev.truncated = true;
                truncated_by_budget = true;
            }
            used_chars += final_chars;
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
        F: FnOnce(&str, Option<i64>, Option<i64>) -> Option<String>,
    {
        let row = self
            .get_event(event_id)?
            .ok_or_else(|| anyhow!("event_id {} not found", event_id))?;

        Ok(build_event_detail(
            &row,
            offset,
            limit,
            load_full_from_source,
            source_loader,
        ))
    }

    pub fn list_sessions(&self, q: &ListSessionsQuery) -> Result<Vec<SessionSummary>> {
        let filtered_session_ids = normalize_session_ids(q.session_ids.as_deref());
        if filtered_session_ids
            .as_deref()
            .is_some_and(|s| s.is_empty())
        {
            return Ok(Vec::new());
        }
        let session_id_filter = filtered_session_ids.as_deref().unwrap_or(&[]);

        let cap = if q.limit == 0 {
            DEFAULT_SESSIONS_LIMIT
        } else {
            q.limit.min(MAX_SESSIONS_LIMIT)
        };
        // Paginate sessions first so SQLite uses idx_sessions_* and counts events only for the returned page.
        let mut sql = String::from(
            "SELECT p.session_id, p.source_agent, p.session_kind, p.parent_session_id,
                    p.project_path, p.title,
                    p.started_at, p.updated_at,
                    (SELECT COUNT(*) FROM events e WHERE e.session_id = p.session_id) AS event_count
             FROM (
                 SELECT s.session_id, s.source_agent, s.session_kind, s.parent_session_id,
                        s.project_path, s.title, s.started_at, s.updated_at
                 FROM sessions s
                 WHERE 1=1",
        );
        let mut bind_values: Vec<Value> = Vec::new();

        if let Some(agent) = q.source_agent.as_deref().filter(|s| !s.is_empty()) {
            sql.push_str(" AND s.source_agent = ?");
            bind_values.push(Value::Text(agent.to_string()));
        }
        if let Some(proj) = q.project.as_deref().filter(|s| !s.is_empty()) {
            let norm_proj = normalize_cross_os_path(proj);
            if !norm_proj.is_empty() {
                sql.push_str(" AND ");
                sql.push_str(LIKE_PROJECT_CLAUSE);
                bind_values.push(Value::Text(like_contains_pattern(&norm_proj)));
            }
        }
        append_session_id_in_filter(
            &mut sql,
            &mut bind_values,
            "s.session_id",
            session_id_filter,
        );
        if let Some(date_from) = q.date_from.as_deref().filter(|s| !s.is_empty()) {
            sql.push_str(" AND s.updated_at >= ?");
            bind_values.push(Value::Text(date_from.to_string()));
        }
        if let Some(date_to) = q.date_to.as_deref().filter(|s| !s.is_empty()) {
            sql.push_str(" AND s.updated_at <= ?");
            bind_values.push(Value::Text(inclusive_date_upper_bound(date_to)));
        }
        if !q.include_subagents {
            sql.push_str(" AND s.session_kind = 'user'");
        }

        sql.push_str(" ORDER BY s.updated_at DESC LIMIT ? OFFSET ?) p");
        bind_values.push(Value::Integer(cap as i64));
        bind_values.push(Value::Integer(i64::try_from(q.offset).unwrap_or(i64::MAX)));

        let mut stmt = self.conn().prepare(&sql)?;
        let rows = stmt
            .query_map(params_from_iter(bind_values.iter()), map_session_summary)?
            .collect::<std::result::Result<Vec<_>, _>>()?;

        Ok(rows)
    }

    fn get_session_summary(&self, session_id: &str) -> Result<SessionSummary> {
        let mut stmt = self.conn().prepare_cached(
            "SELECT s.session_id, s.source_agent, s.session_kind, s.parent_session_id,
                    s.project_path, s.title,
                    s.started_at, s.updated_at,
                    (SELECT COUNT(*) FROM events e WHERE e.session_id = s.session_id) AS event_count
             FROM sessions s
             WHERE s.session_id = ?1",
        )?;
        let summary = stmt.query_row(params![session_id], map_session_summary)?;
        Ok(summary)
    }
}

fn map_session_summary(r: &rusqlite::Row<'_>) -> rusqlite::Result<SessionSummary> {
    let session_kind = get_str_ref(r, 2)?.parse().unwrap_or(SessionKind::User);
    Ok(SessionSummary {
        session_id: r.get(0)?,
        source_agent: r.get(1)?,
        session_kind,
        parent_session_id: r.get(3)?,
        project_path: r.get(4)?,
        title: r.get(5)?,
        started_at: r.get(6)?,
        updated_at: r.get(7)?,
        event_count: r.get(8)?,
    })
}

fn normalize_session_ids(session_ids: Option<&[String]>) -> Option<Vec<&str>> {
    let raw = session_ids?;
    let mut ids: Vec<&str> = raw
        .iter()
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .collect();
    ids.sort_unstable();
    ids.dedup();
    Some(ids)
}

fn append_session_id_in_filter(
    sql: &mut String,
    bind_values: &mut Vec<Value>,
    column: &str,
    session_ids: &[&str],
) {
    if session_ids.is_empty() {
        return;
    }
    sql.push_str(" AND ");
    sql.push_str(column);
    if session_ids.len() <= SQLITE_IN_CHUNK_SIZE {
        sql.push_str(" IN (");
        for (idx, sid) in session_ids.iter().enumerate() {
            if idx > 0 {
                sql.push_str(", ");
            }
            sql.push('?');
            bind_values.push(Value::Text((*sid).to_string()));
        }
        sql.push(')');
    } else {
        // Avoid SQLITE_MAX_VARIABLE_NUMBER when callers supply very large session_id lists.
        let json_array = serde_json::to_string(session_ids).unwrap_or_else(|_| "[]".to_string());
        sql.push_str(" IN (SELECT value FROM json_each(?))");
        bind_values.push(Value::Text(json_array));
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

fn char_byte_index(s: &str, char_idx: usize) -> usize {
    s.char_indices()
        .nth(char_idx)
        .map(|(byte_idx, _)| byte_idx)
        .unwrap_or(s.len())
}

fn clip_content_to_budget(content: &mut String, event_id: i64, cap: usize) -> (usize, bool) {
    let char_count = content.chars().count();
    if char_count <= cap {
        return (char_count, false);
    }
    let suffix = format!(
        "… [clipped; call {}({}) for full content]",
        TOOL_GET_EVENT_DETAIL, event_id
    );
    let suffix_len = suffix.chars().count();
    if cap <= suffix_len {
        let byte_end = char_byte_index(content, cap);
        content.truncate(byte_end);
        return (cap, true);
    }
    let byte_end = char_byte_index(content, cap - suffix_len);
    content.truncate(byte_end);
    content.push_str(&suffix);
    (cap, true)
}

fn map_context_event(r: &rusqlite::Row<'_>) -> rusqlite::Result<ContextEvent> {
    Ok(ContextEvent {
        id: r.get(0)?,
        seq: r.get(1)?,
        timestamp: r.get(2)?,
        role: get_db_enum(r, 3)?,
        event_type: get_db_enum(r, 4)?,
        tool_name: r.get(5)?,
        content: r.get(6)?,
        is_anchor: false,
        truncated: r.get::<_, i64>(7)? != 0,
    })
}

#[derive(Debug, Default, Clone)]
struct QueryBranch {
    fts: Vec<String>,
    short: Vec<String>,
}

impl QueryBranch {
    fn is_empty(&self) -> bool {
        self.fts.is_empty() && self.short.is_empty()
    }
}

#[derive(Debug, Default)]
struct ParsedQuery {
    positive_fts: Vec<String>,
    positive_short: Vec<String>,
    negatives: Vec<String>,
    all_positive: Vec<String>,
    or_branches: Vec<QueryBranch>,
}

struct RawToken {
    val: String,
    is_neg: bool,
    is_quoted: bool,
}

fn push_raw_token(
    raw_tokens: &mut Vec<RawToken>,
    current: &mut String,
    token_quoted: &mut bool,
    token_negated: &mut bool,
) {
    let trimmed = current.trim();
    if !trimmed.is_empty() {
        if !*token_quoted && !*token_negated && trimmed.starts_with('-') && trimmed.len() > 1 {
            raw_tokens.push(RawToken {
                val: trimmed[1..].to_string(),
                is_neg: true,
                is_quoted: false,
            });
        } else {
            raw_tokens.push(RawToken {
                val: trimmed.to_string(),
                is_neg: *token_negated,
                is_quoted: *token_quoted,
            });
        }
    }
    current.clear();
    *token_quoted = false;
    *token_negated = false;
}

fn parse_query(input: &str) -> ParsedQuery {
    let mut raw_tokens: Vec<RawToken> = Vec::new();
    let mut current = String::new();
    let mut in_quotes = false;
    let mut token_quoted = false;
    let mut token_negated = false;

    for ch in input.chars() {
        if ch == '\0' {
            continue;
        }
        match ch {
            '"' => {
                if !in_quotes {
                    if current == "-" {
                        token_negated = true;
                        current.clear();
                    }
                    in_quotes = true;
                    token_quoted = true;
                } else {
                    in_quotes = false;
                    push_raw_token(
                        &mut raw_tokens,
                        &mut current,
                        &mut token_quoted,
                        &mut token_negated,
                    );
                }
            }
            c if c.is_whitespace() && !in_quotes => {
                push_raw_token(
                    &mut raw_tokens,
                    &mut current,
                    &mut token_quoted,
                    &mut token_negated,
                );
            }
            _ => current.push(ch),
        }
    }

    push_raw_token(
        &mut raw_tokens,
        &mut current,
        &mut token_quoted,
        &mut token_negated,
    );

    build_parsed_query(raw_tokens)
}

fn build_parsed_query(raw_tokens: Vec<RawToken>) -> ParsedQuery {
    let mut parsed = ParsedQuery::default();
    let mut branches: Vec<QueryBranch> = vec![QueryBranch::default()];
    let mut saw_or = false;

    for tok in raw_tokens {
        if tok.is_neg {
            parsed.negatives.push(tok.val);
            continue;
        }
        if !tok.is_quoted && tok.val == "OR" {
            saw_or = true;
            if branches.last().is_some_and(|b| !b.is_empty()) {
                branches.push(QueryBranch::default());
            }
            continue;
        }
        if let Some(branch) = branches.last_mut() {
            push_positive_token(&mut parsed, branch, tok.val);
        }
    }

    if parsed.positive_fts.is_empty() && parsed.positive_short.is_empty() {
        if !parsed.negatives.is_empty() {
            let negatives = std::mem::take(&mut parsed.negatives);
            let mut single = QueryBranch::default();
            for neg in negatives {
                push_positive_token(&mut parsed, &mut single, format!("-{}", neg));
            }
        } else if saw_or {
            let mut single = QueryBranch::default();
            push_positive_token(&mut parsed, &mut single, "OR".to_string());
        }
        return parsed;
    }

    branches.retain(|b| !b.is_empty());
    if saw_or && branches.len() >= 2 {
        parsed.or_branches = branches;
    }

    parsed
}

enum MatchPlan<'a> {
    FtsOnly {
        fts_match: String,
    },
    HybridAnd {
        fts_match: String,
        shorts: &'a [String],
    },
    HybridOr {
        fts_match: String,
        branches: &'a [QueryBranch],
    },
    ShortOnly {
        branches: &'a [QueryBranch],
        relax_or: bool,
    },
}

impl<'a> MatchPlan<'a> {
    fn from_parsed(parsed: &'a ParsedQuery, relax_or: bool) -> Self {
        if parsed.positive_fts.is_empty() {
            return Self::ShortOnly {
                branches: &parsed.or_branches,
                relax_or,
            };
        }
        if !parsed.or_branches.is_empty() {
            let fts_match = build_fts_or_match(&parsed.or_branches);
            if parsed.positive_short.is_empty() {
                return Self::FtsOnly { fts_match };
            }
            return Self::HybridOr {
                fts_match,
                branches: &parsed.or_branches,
            };
        }
        let joiner = if relax_or { " OR " } else { " " };
        let fts_match = parsed
            .positive_fts
            .iter()
            .map(|t| format_fts_phrase(t))
            .collect::<Vec<_>>()
            .join(joiner);
        if relax_or || parsed.positive_short.is_empty() {
            Self::FtsOnly { fts_match }
        } else {
            Self::HybridAnd {
                fts_match,
                shorts: &parsed.positive_short,
            }
        }
    }

    fn fts_match(&self) -> Option<&str> {
        match self {
            Self::FtsOnly { fts_match }
            | Self::HybridAnd { fts_match, .. }
            | Self::HybridOr { fts_match, .. } => Some(fts_match.as_str()),
            Self::ShortOnly { .. } => None,
        }
    }
}

fn append_title_boost(base_sql: &mut String, bind_values: &mut Vec<Value>, parsed: &ParsedQuery) {
    if parsed.or_branches.is_empty() {
        if let Some(first_tok) = parsed.all_positive.first() {
            base_sql.push_str(
                " * CASE WHEN INSTR(LOWER(COALESCE(s.title, '')), LOWER(?)) > 0 THEN 1.2 ELSE 1.0 END",
            );
            bind_values.push(Value::Text(first_tok.clone()));
        }
        return;
    }

    let mut seen: Vec<&str> = Vec::with_capacity(MAX_TITLE_BOOST_TERMS);
    for tok in &parsed.all_positive {
        if !seen.iter().any(|prev| prev.eq_ignore_ascii_case(tok)) {
            seen.push(tok.as_str());
            if seen.len() == MAX_TITLE_BOOST_TERMS {
                break;
            }
        }
    }
    if seen.is_empty() {
        return;
    }
    base_sql.push_str(" * CASE WHEN (");
    for (idx, tok) in seen.iter().enumerate() {
        if idx > 0 {
            base_sql.push_str(" OR ");
        }
        base_sql.push_str("INSTR(LOWER(COALESCE(s.title, '')), LOWER(?)) > 0");
        bind_values.push(Value::Text((*tok).to_string()));
    }
    base_sql.push_str(") THEN 1.2 ELSE 1.0 END");
}

fn append_project_boost(base_sql: &mut String, bind_values: &mut Vec<Value>, q: &SearchQuery) {
    if q.project.as_deref().is_some_and(|p| !p.trim().is_empty()) {
        return;
    }
    if let Some(boost_proj) = q.boost_project.as_deref().filter(|s| !s.trim().is_empty()) {
        let norm_boost = normalize_cross_os_path(boost_proj);
        if !norm_boost.is_empty() {
            base_sql.push_str(" * CASE WHEN ");
            base_sql.push_str(LIKE_PROJECT_CLAUSE);
            base_sql.push_str(" THEN 1.5 ELSE 1.0 END");
            bind_values.push(Value::Text(like_contains_pattern(&norm_boost)));
        }
    }
}

fn append_plan_filters(
    base_sql: &mut String,
    bind_values: &mut Vec<Value>,
    plan: &MatchPlan<'_>,
    positive_short: &[String],
) {
    match plan {
        MatchPlan::FtsOnly { .. } => {}
        MatchPlan::HybridAnd { shorts, .. } => {
            for short_tok in *shorts {
                base_sql.push_str(" AND ");
                base_sql.push_str(LIKE_CONTENT_CLAUSE);
                bind_values.push(Value::Text(like_contains_pattern(short_tok)));
            }
        }
        MatchPlan::HybridOr { branches, .. } => {
            append_or_branch_filters(base_sql, bind_values, branches, true);
        }
        MatchPlan::ShortOnly { branches, relax_or } => {
            if !branches.is_empty() {
                append_or_branch_filters(base_sql, bind_values, branches, false);
            } else if !relax_or {
                for short_tok in positive_short {
                    base_sql.push_str(" AND ");
                    base_sql.push_str(LIKE_CONTENT_CLAUSE);
                    bind_values.push(Value::Text(like_contains_pattern(short_tok)));
                }
            } else if !positive_short.is_empty() {
                base_sql.push_str(" AND (");
                for (idx, short_tok) in positive_short.iter().enumerate() {
                    if idx > 0 {
                        base_sql.push_str(" OR ");
                    }
                    base_sql.push_str(LIKE_CONTENT_CLAUSE);
                    bind_values.push(Value::Text(like_contains_pattern(short_tok)));
                }
                base_sql.push(')');
            }
        }
    }
}

fn append_common_filters(
    base_sql: &mut String,
    bind_values: &mut Vec<Value>,
    q: &SearchQuery,
    negatives: &[String],
    filtered_session_ids: &[&str],
) {
    for neg_tok in negatives {
        base_sql.push_str(" AND LOWER(e.content) NOT LIKE LOWER(?) ESCAPE '\\'");
        bind_values.push(Value::Text(like_contains_pattern(neg_tok)));
    }
    if let Some(agent) = q.source_agent.as_deref().filter(|s| !s.is_empty()) {
        base_sql.push_str(" AND s.source_agent = ?");
        bind_values.push(Value::Text(agent.to_string()));
    }
    if let Some(project) = q.project.as_deref().filter(|s| !s.is_empty()) {
        let norm_proj = normalize_cross_os_path(project);
        if !norm_proj.is_empty() {
            base_sql.push_str(" AND ");
            base_sql.push_str(LIKE_PROJECT_CLAUSE);
            bind_values.push(Value::Text(like_contains_pattern(&norm_proj)));
        }
    }
    if !q.include_subagents {
        base_sql.push_str(" AND s.session_kind = 'user'");
    }
    append_session_id_in_filter(base_sql, bind_values, "e.session_id", filtered_session_ids);
    if let Some(role) = q.role {
        base_sql.push_str(" AND e.role = ?");
        bind_values.push(Value::Text(role.as_str().to_string()));
    }
    if let Some(event_type) = q.event_type {
        base_sql.push_str(" AND e.event_type = ?");
        bind_values.push(Value::Text(event_type.as_str().to_string()));
    }
    if let Some(date_from) = q.date_from.as_deref().filter(|s| !s.is_empty()) {
        base_sql.push_str(" AND e.timestamp >= ?");
        bind_values.push(Value::Text(date_from.to_string()));
    }
    if let Some(date_to) = q.date_to.as_deref().filter(|s| !s.is_empty()) {
        base_sql.push_str(" AND e.timestamp <= ?");
        bind_values.push(Value::Text(inclusive_date_upper_bound(date_to)));
    }
}

fn wrap_with_window_and_paging(
    cte_prefix: &str,
    base_sql: &str,
    order_clause: &str,
    per_session_cap: Option<usize>,
    limit: usize,
    offset_i64: i64,
    bind_values: &mut Vec<Value>,
) -> String {
    let mut s = String::new();
    if !cte_prefix.is_empty() {
        s.push_str("WITH ");
        s.push_str(cte_prefix);
        s.push_str(if per_session_cap.is_some() { ", " } else { " " });
    } else if per_session_cap.is_some() {
        s.push_str("WITH ");
    }

    if let Some(cap) = per_session_cap {
        s.push_str("base AS (");
        s.push_str(base_sql);
        s.push_str("), ranked AS (SELECT *, ROW_NUMBER() OVER (PARTITION BY session_id ORDER BY ");
        s.push_str(order_clause);
        s.push_str(
            ") AS rn FROM base) SELECT id, session_id, source_agent, session_kind, parent_session_id,
             title, project_path, timestamp, role, event_type, tool_name, raw_content,
             content_size, truncated, score, raw_bm25, age_days
             FROM ranked WHERE rn <= ? ORDER BY ",
        );
        s.push_str(order_clause);
        s.push_str(" LIMIT ? OFFSET ?");
        bind_values.push(Value::Integer(i64::try_from(cap).unwrap_or(i64::MAX)));
    } else {
        s.push_str(base_sql);
        s.push_str(" ORDER BY ");
        s.push_str(order_clause);
        s.push_str(" LIMIT ? OFFSET ?");
    }
    bind_values.push(Value::Integer(limit as i64));
    bind_values.push(Value::Integer(offset_i64));
    s
}

fn map_search_row(
    row: &rusqlite::Row<'_>,
    lower_terms: &[(String, usize)],
    target_project: Option<&str>,
) -> rusqlite::Result<(SearchHit, UsageCandidateFeature)> {
    let raw_content = get_str_ref(row, 11)?;
    let session_kind = get_str_ref(row, 3)?.parse().unwrap_or(SessionKind::User);
    let project_path: Option<String> = row.get(6)?;
    let project_match =
        target_project
            .zip(project_path.as_deref())
            .is_some_and(|(target, actual)| {
                normalize_cross_os_path(actual)
                    .to_ascii_lowercase()
                    .contains(target)
            });
    let snippet = build_excerpt(raw_content, lower_terms, SNIPPET_MAX_CHARS);
    let event_id: i64 = row.get(0)?;
    let role: Role = get_db_enum(row, 8)?;
    let event_type: EventType = get_db_enum(row, 9)?;
    let score: f64 = row.get(14)?;
    let bm25: Option<f64> = row.get(15)?;
    let age_days: Option<f64> = row.get(16)?;

    let hit = SearchHit {
        event_id,
        session_id: row.get(1)?,
        source_agent: row.get(2)?,
        session_kind,
        parent_session_id: row.get(4)?,
        session_title: row.get(5)?,
        project_path,
        timestamp: row.get(7)?,
        role,
        event_type,
        tool_name: row.get(10)?,
        snippet,
        content_size: row.get(12)?,
        truncated: row.get::<_, i64>(13)? != 0,
        score,
    };
    let candidate = UsageCandidateFeature {
        event_id,
        rank: 0,
        score,
        bm25,
        role,
        event_type,
        age_days,
        project_match,
    };
    Ok((hit, candidate))
}

fn push_positive_token(parsed: &mut ParsedQuery, branch: &mut QueryBranch, tok: String) {
    if tok.chars().count() >= FTS_TRIGRAM_MIN_CHARS {
        parsed.all_positive.push(tok.clone());
        parsed.positive_fts.push(tok.clone());
        branch.fts.push(tok);
    } else if !tok.is_empty() {
        parsed.all_positive.push(tok.clone());
        parsed.positive_short.push(tok.clone());
        branch.short.push(tok);
    }
}

fn format_fts_phrase(term: &str) -> String {
    format!("\"{}\"", term.replace('"', "\"\""))
}

fn build_fts_or_match(branches: &[QueryBranch]) -> String {
    branches
        .iter()
        .filter(|b| !b.fts.is_empty())
        .map(|b| {
            if b.fts.len() == 1 {
                format_fts_phrase(&b.fts[0])
            } else {
                let inner = b
                    .fts
                    .iter()
                    .map(|t| format_fts_phrase(t))
                    .collect::<Vec<_>>()
                    .join(" ");
                format!("({})", inner)
            }
        })
        .collect::<Vec<_>>()
        .join(" OR ")
}

fn append_fts_matches_cte(
    cte_prefix: &mut String,
    bind_values: &mut Vec<Value>,
    plan: &MatchPlan<'_>,
) {
    let Some(fts_match) = plan.fts_match() else {
        return;
    };
    bind_values.push(Value::Text(fts_match.to_string()));

    if let MatchPlan::HybridOr { branches, .. } = plan {
        let has_mixed_branch = branches
            .iter()
            .any(|b| !b.fts.is_empty() && !b.short.is_empty());
        if has_mixed_branch {
            // Restrict fts_matches to rows that satisfy at least one FTS-bearing branch
            // (both its FTS terms and paired short tokens) so a failed mixed branch cannot
            // leak BM25 score into rows matched only by a short-only OR branch.
            cte_prefix.push_str(
                "fts_matches AS MATERIALIZED (
                    SELECT events_fts.rowid, bm25(events_fts) AS raw_bm25
                    FROM events_fts
                    CROSS JOIN events e ON e.id = events_fts.rowid
                    WHERE events_fts MATCH ?
                      AND (",
            );
            let fts_branch_count = branches.iter().filter(|b| !b.fts.is_empty()).count();
            if fts_branch_count == 1 {
                if let Some(branch) = branches.iter().find(|b| !b.fts.is_empty()) {
                    for (idx, short_tok) in branch.short.iter().enumerate() {
                        if idx > 0 {
                            cte_prefix.push_str(" AND ");
                        }
                        cte_prefix.push_str(LIKE_CONTENT_CLAUSE);
                        bind_values.push(Value::Text(like_contains_pattern(short_tok)));
                    }
                }
            } else {
                for (b_idx, branch) in branches.iter().filter(|b| !b.fts.is_empty()).enumerate() {
                    if b_idx > 0 {
                        cte_prefix.push_str(" OR ");
                    }
                    cte_prefix.push('(');
                    let branch_match = branch
                        .fts
                        .iter()
                        .map(|t| format_fts_phrase(t))
                        .collect::<Vec<_>>()
                        .join(" ");
                    cte_prefix.push_str(
                        "e.id IN (SELECT rowid FROM events_fts WHERE events_fts MATCH ?)",
                    );
                    bind_values.push(Value::Text(branch_match));
                    for short_tok in &branch.short {
                        cte_prefix.push_str(" AND ");
                        cte_prefix.push_str(LIKE_CONTENT_CLAUSE);
                        bind_values.push(Value::Text(like_contains_pattern(short_tok)));
                    }
                    cte_prefix.push(')');
                }
            }
            cte_prefix.push_str("))");
            return;
        }
    }

    cte_prefix.push_str(
        "fts_matches AS MATERIALIZED (
            SELECT rowid, bm25(events_fts) AS raw_bm25
            FROM events_fts
            WHERE events_fts MATCH ?
         )",
    );
}

fn append_or_branch_filters(
    base_sql: &mut String,
    bind_values: &mut Vec<Value>,
    branches: &[QueryBranch],
    has_fts_cte: bool,
) {
    let has_short_only = branches.iter().any(|b| b.fts.is_empty());
    if has_fts_cte && !has_short_only {
        // INNER JOIN fts_matches already enforced every FTS-bearing branch (including mixed ones).
        return;
    }

    base_sql.push_str(" AND (");
    let mut emitted_any = false;
    if has_fts_cte {
        base_sql.push_str("fts_matches.rowid IS NOT NULL");
        emitted_any = true;
    }
    for branch in branches.iter().filter(|b| b.fts.is_empty()) {
        if emitted_any {
            base_sql.push_str(" OR ");
        }
        base_sql.push('(');
        for (s_idx, short_tok) in branch.short.iter().enumerate() {
            if s_idx > 0 {
                base_sql.push_str(" AND ");
            }
            base_sql.push_str(LIKE_CONTENT_CLAUSE);
            bind_values.push(Value::Text(like_contains_pattern(short_tok)));
        }
        base_sql.push(')');
        emitted_any = true;
    }
    base_sql.push(')');
}

fn like_contains_pattern(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('%');
    for ch in s.chars() {
        if matches!(ch, '\\' | '%' | '_') {
            out.push('\\');
        }
        out.push(ch);
    }
    out.push('%');
    out
}

fn char_range_bytes(text: &str, start_char: usize, end_char: usize) -> Option<(usize, usize)> {
    if start_char > end_char {
        return None;
    }
    let mut start_byte = None;
    let mut end_byte = None;
    let mut char_count = 0usize;
    for (idx, (byte_idx, _)) in text.char_indices().enumerate() {
        if idx == start_char {
            start_byte = Some(byte_idx);
        }
        if idx == end_char {
            end_byte = Some(byte_idx);
            break;
        }
        char_count = idx + 1;
    }
    if start_byte.is_none() && start_char == char_count {
        start_byte = Some(text.len());
    }
    if end_byte.is_none() && end_char == char_count {
        end_byte = Some(text.len());
    }
    Some((start_byte?, end_byte?))
}

fn build_excerpt(content: &str, lower_terms: &[(String, usize)], max_chars: usize) -> String {
    let collapsed = sanitize_single_line(content);
    let total_chars = collapsed.chars().count();
    let base = if total_chars <= max_chars {
        collapsed
    } else {
        let match_char_idx = if lower_terms.is_empty() {
            None
        } else {
            let lower_collapsed = collapsed.to_lowercase();
            lower_terms.iter().find_map(|(lower_term, _)| {
                lower_collapsed
                    .find(lower_term.as_str())
                    .map(|byte_idx| lower_collapsed[..byte_idx].chars().count())
            })
        };

        let (start, end) = if let Some(pos) = match_char_idx {
            let half = max_chars / 2;
            let clamped_pos = pos.min(total_chars);
            let start = clamped_pos.saturating_sub(half);
            let end = start.saturating_add(max_chars).min(total_chars);
            (start, end)
        } else {
            (0, max_chars)
        };

        let (start_byte, end_byte) =
            char_range_bytes(&collapsed, start, end).unwrap_or((0, collapsed.len()));
        let slice = &collapsed[start_byte..end_byte];
        let mut out = String::with_capacity(slice.len() + 6);
        if start > 0 {
            out.push('…');
        }
        out.push_str(slice);
        if end < total_chars {
            out.push('…');
        }
        out
    };

    highlight_first_term(base, lower_terms)
}

fn highlight_first_term(text: String, lower_terms: &[(String, usize)]) -> String {
    if lower_terms.is_empty() {
        return text;
    }
    let lower = text.to_lowercase();
    for (lower_term, term_chars) in lower_terms {
        if lower_term.is_empty() {
            continue;
        }
        if let Some(byte_idx) = lower.find(lower_term.as_str()) {
            let start_char = lower[..byte_idx].chars().count();
            if let Some((start_byte, end_byte)) = start_char
                .checked_add(*term_chars)
                .and_then(|end_char| char_range_bytes(&text, start_char, end_char))
            {
                let mut out = String::with_capacity(text.len() + "«»".len());
                out.push_str(&text[..start_byte]);
                out.push('«');
                out.push_str(&text[start_byte..end_byte]);
                out.push('»');
                out.push_str(&text[end_byte..]);
                return out;
            }
        }
    }
    text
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
                source_byte_offset: None,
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
                content:
                    "네, WAL 모드와 busy_timeout 설정으로 동시 읽기/쓰기 시 락 문제를 방지합니다."
                        .into(),
                content_size: 100,
                truncated: false,
                source_file: None,
                source_line: None,
                source_byte_offset: None,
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
            content:
                "진행률 100% 완료 — C++ error: std::io::Error (AND OR NOT) max_tool_result_bytes"
                    .into(),
            content_size: 90,
            truncated: false,
            source_file: None,
            source_line: None,
            source_byte_offset: None,
            metadata_json: None,
        }];
        storage.write_batch(Some(&session), &events, None).unwrap();

        for expected_hit in ["AND OR NOT", "C++", "std::io::Error", "100%", "%", "_"] {
            let hits = storage
                .search(&SearchQuery {
                    query: expected_hit.into(),
                    limit: 10,
                    ..Default::default()
                })
                .unwrap();
            assert_eq!(
                hits.len(),
                1,
                "query '{}' should actually match the indexed event",
                expected_hit
            );
        }

        for non_error_only in ["\"unclosed quote", "***", ""] {
            let res = storage.search(&SearchQuery {
                query: non_error_only.into(),
                limit: 10,
                ..Default::default()
            });
            assert!(
                res.is_ok(),
                "query '{}' should not fail: {:?}",
                non_error_only,
                res.err()
            );
        }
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
            source_byte_offset: None,
            metadata_json: None,
        }];
        storage.write_batch(Some(&session), &events, None).unwrap();

        let p1 = storage
            .get_event_detail(1, 0, 100, false, |_, _, _| None)
            .unwrap();
        let p2 = storage
            .get_event_detail(1, 100, 100, false, |_, _, _| None)
            .unwrap();
        let p3 = storage
            .get_event_detail(1, 200, 100, false, |_, _, _| None)
            .unwrap();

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
                role: if i % 2 == 0 {
                    Role::User
                } else {
                    Role::Assistant
                },
                event_type: EventType::Message,
                tool_name: None,
                content: format!("메시지{} {}", i, "내용".repeat(500)),
                content_size: 3000,
                truncated: false,
                source_file: None,
                source_line: None,
                source_byte_offset: None,
                metadata_json: None,
            })
            .collect();
        storage.write_batch(Some(&session), &events, None).unwrap();

        let ctx = storage.get_session_context(3, 2, 2, 1500).unwrap();
        assert!(ctx.truncated_by_budget);
        assert!(ctx.events.iter().any(|e| e.id == 3 && e.is_anchor));
        assert_eq!(ctx.events.iter().filter(|e| e.is_anchor).count(), 1);
        let total_chars: usize = ctx.events.iter().map(|e| e.content.chars().count()).sum();
        assert!(
            total_chars <= 1500,
            "total context chars {} must not exceed budget 1500",
            total_chars
        );

        let exact = storage.get_session_context(3, 1, 1, 32000).unwrap();
        assert_eq!(exact.events.len(), 3);
        assert!(!exact.truncated_by_budget);
        assert_eq!(
            exact.events.iter().map(|e| e.id).collect::<Vec<_>>(),
            vec![2, 3, 4]
        );
    }

    #[test]
    fn session_context_never_drops_anchor_even_with_many_before_events_and_tight_budget() {
        let mut storage = Storage::open_in_memory().unwrap();
        let session = SessionRecord {
            session_id: "s-tight".into(),
            source_agent: "antigravity".into(),
            session_kind: None,
            parent_session_id: None,
            project_path: None,
            title: Some("타이트 예산 테스트".into()),
            started_at: "2026-12-07T00:00:00Z".into(),
            updated_at: "2026-12-07T00:10:00Z".into(),
        };
        let events: Vec<EventInput> = (0..10)
            .map(|i| EventInput {
                session_id: "s-tight".into(),
                external_id: format!("tight:{}", i),
                seq: i * 100,
                timestamp: format!("2026-12-07T00:{:02}:00Z", i),
                role: Role::Assistant,
                event_type: EventType::Message,
                tool_name: None,
                content: format!("EV_{}_ANCHOR_CHECK {}", i, "가나다라마".repeat(200)),
                content_size: 3000,
                truncated: false,
                source_file: None,
                source_line: None,
                source_byte_offset: None,
                metadata_json: None,
            })
            .collect();
        storage.write_batch(Some(&session), &events, None).unwrap();

        let ctx = storage.get_session_context(8, 7, 2, 800).unwrap();
        assert!(ctx.truncated_by_budget);
        let anchor = ctx
            .events
            .iter()
            .find(|e| e.id == 8 && e.is_anchor)
            .expect("anchor must never be dropped by preceding events");
        assert!(anchor.content.contains("EV_7_ANCHOR_CHECK"));
        let total_chars: usize = ctx.events.iter().map(|e| e.content.chars().count()).sum();
        assert!(
            total_chars <= 800,
            "total chars {} exceeded tight budget 800",
            total_chars
        );

        let solo = storage.get_session_context(8, 0, 0, 500).unwrap();
        assert_eq!(solo.events.len(), 1);
        assert_eq!(solo.events[0].id, 8);
        assert!(solo.events[0].is_anchor);
        assert!(solo.events[0].content.chars().count() <= 500);
    }

    #[test]
    fn slice_chars_one_pass_handles_utf8_and_bounds() {
        assert_eq!(slice_chars_one_pass("", 0, 10), (String::new(), 0, 0));
        assert_eq!(
            slice_chars_one_pass("한글abc", 1, 2),
            ("글a".to_string(), 2, 5)
        );
        assert_eq!(slice_chars_one_pass("한글abc", 2, 0), (String::new(), 0, 5));
        assert_eq!(
            slice_chars_one_pass("한글abc", 99, 10),
            (String::new(), 0, 5)
        );
        assert_eq!(
            slice_chars_one_pass("한글abc", usize::MAX, 10),
            (String::new(), 0, 5)
        );
    }

    #[test]
    fn get_events_by_ids_handles_empty_dedup_missing_and_chunking() {
        let mut storage = Storage::open_in_memory().unwrap();
        assert!(storage.get_events_by_ids(&[]).unwrap().is_empty());

        let session = SessionRecord {
            session_id: "s-batch".into(),
            source_agent: "antigravity".into(),
            session_kind: None,
            parent_session_id: None,
            project_path: None,
            title: Some("배치 조회".into()),
            started_at: "2026-12-07T00:00:00Z".into(),
            updated_at: "2026-12-07T00:10:00Z".into(),
        };
        let events: Vec<EventInput> = (0..505)
            .map(|i| EventInput {
                session_id: "s-batch".into(),
                external_id: format!("batch:{}", i),
                seq: i,
                timestamp: "2026-12-07T00:00:00Z".into(),
                role: Role::Assistant,
                event_type: EventType::Message,
                tool_name: None,
                content: format!("event-{}", i),
                content_size: 8,
                truncated: false,
                source_file: None,
                source_line: None,
                source_byte_offset: None,
                metadata_json: None,
            })
            .collect();
        storage.write_batch(Some(&session), &events, None).unwrap();

        let mut query_ids: Vec<i64> = (1..=505).collect();
        query_ids.push(1);
        query_ids.push(505);
        query_ids.push(999_999);

        let map = storage.get_events_by_ids(&query_ids).unwrap();
        assert_eq!(map.len(), 505);
        assert_eq!(map[&1].content, "event-0");
        assert_eq!(map[&505].content, "event-504");
        assert!(!map.contains_key(&999_999));
    }

    #[test]
    fn query_plans_use_expected_indexes_for_context_and_sessions() {
        let storage = Storage::open_in_memory().unwrap();
        let explain = |sql: &str| -> Vec<String> {
            let mut stmt = storage
                .conn()
                .prepare(&format!("EXPLAIN QUERY PLAN {}", sql))
                .unwrap();
            stmt.query_map([], |r| r.get::<_, String>(3))
                .unwrap()
                .collect::<std::result::Result<Vec<_>, _>>()
                .unwrap()
        };

        let ctx_before = explain(
            "SELECT id, seq, timestamp, role, event_type, tool_name, content, truncated
             FROM events
             WHERE session_id = 's1' AND (seq, id) < (10, 5)
             ORDER BY seq DESC, id DESC
             LIMIT 5",
        );
        assert!(
            ctx_before
                .iter()
                .any(|p| p.contains("idx_events_session_seq") && p.contains("seq<")),
            "expected idx_events_session_seq range seek in before query, got: {:?}",
            ctx_before
        );
        assert!(
            ctx_before.iter().all(|p| !p.contains("TEMP B-TREE")),
            "unexpected temp B-tree in before query: {:?}",
            ctx_before
        );

        let ctx_after = explain(
            "SELECT id, seq, timestamp, role, event_type, tool_name, content, truncated
             FROM events
             WHERE session_id = 's1' AND (seq, id) > (10, 5)
             ORDER BY seq ASC, id ASC
             LIMIT 5",
        );
        assert!(
            ctx_after
                .iter()
                .any(|p| p.contains("idx_events_session_seq") && p.contains("seq>")),
            "expected idx_events_session_seq range seek in after query, got: {:?}",
            ctx_after
        );
        assert!(
            ctx_after.iter().all(|p| !p.contains("TEMP B-TREE")),
            "unexpected temp B-tree in after query: {:?}",
            ctx_after
        );

        let list_sess = explain(
            "SELECT p.session_id, p.source_agent, p.session_kind, p.parent_session_id,
                    p.project_path, p.title, p.started_at, p.updated_at,
                    (SELECT COUNT(*) FROM events e WHERE e.session_id = p.session_id) AS event_count
             FROM (
                 SELECT s.session_id, s.source_agent, s.session_kind, s.parent_session_id,
                        s.project_path, s.title, s.started_at, s.updated_at
                 FROM sessions s
                 WHERE 1=1 AND s.session_kind = 'user'
                 ORDER BY s.updated_at DESC
                 LIMIT 10 OFFSET 0
             ) p",
        );
        assert!(
            list_sess.iter().any(|p| p.contains("idx_sessions_kind")),
            "expected idx_sessions_kind in list_sessions, got: {:?}",
            list_sess
        );
        assert!(
            list_sess
                .iter()
                .any(|p| p.contains("COVERING INDEX idx_events_session_seq")),
            "expected covering index count in list_sessions, got: {:?}",
            list_sess
        );
        assert!(
            list_sess.iter().all(|p| !p.contains("TEMP B-TREE")),
            "unexpected temp B-tree in list_sessions: {:?}",
            list_sess
        );
    }

    #[test]
    fn large_session_id_lists_and_all_fts_hybrid_or_work() {
        let mut storage = Storage::open_in_memory().unwrap();
        let session = SessionRecord {
            session_id: "sess-target".into(),
            source_agent: "antigravity".into(),
            session_kind: Some(SessionKind::User),
            parent_session_id: None,
            project_path: None,
            title: Some("대량 세션 필터".into()),
            started_at: "2026-12-07T00:00:00Z".into(),
            updated_at: "2026-12-07T00:10:00Z".into(),
        };
        let events = vec![
            EventInput {
                session_id: "sess-target".into(),
                external_id: "large:0".into(),
                seq: 0,
                timestamp: "2026-12-07T00:00:00Z".into(),
                role: Role::User,
                event_type: EventType::Message,
                tool_name: None,
                content: "db lock timeout happened".into(),
                content_size: 24,
                truncated: false,
                source_file: None,
                source_line: None,
                source_byte_offset: None,
                metadata_json: None,
            },
            EventInput {
                session_id: "sess-target".into(),
                external_id: "large:1".into(),
                seq: 1,
                timestamp: "2026-12-07T00:01:00Z".into(),
                role: Role::Assistant,
                event_type: EventType::Message,
                tool_name: None,
                content: "lock alone without short token".into(),
                content_size: 30,
                truncated: false,
                source_file: None,
                source_line: None,
                source_byte_offset: None,
                metadata_json: None,
            },
            EventInput {
                session_id: "sess-target".into(),
                external_id: "large:2".into(),
                seq: 2,
                timestamp: "2026-12-07T00:02:00Z".into(),
                role: Role::Assistant,
                event_type: EventType::Message,
                tool_name: None,
                content: "sqlite wal mode active".into(),
                content_size: 22,
                truncated: false,
                source_file: None,
                source_line: None,
                source_byte_offset: None,
                metadata_json: None,
            },
        ];
        storage.write_batch(Some(&session), &events, None).unwrap();

        let mut many_ids: Vec<String> = (0..520).map(|i| format!("missing-{}", i)).collect();
        many_ids.push("sess-target".into());

        let sessions = storage
            .list_sessions(&ListSessionsQuery {
                session_ids: Some(many_ids.clone()),
                include_subagents: false,
                limit: 10,
                ..Default::default()
            })
            .unwrap();
        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions[0].session_id, "sess-target");
        assert_eq!(sessions[0].event_count, 3);

        // All-FTS HybridOr ("db lock OR sqlite wal") uses INNER JOIN with fts_matches and filters accurately.
        let hits = storage
            .search(&SearchQuery {
                query: "db lock OR sqlite wal".into(),
                session_ids: Some(many_ids),
                limit: 10,
                ..Default::default()
            })
            .unwrap();
        assert_eq!(hits.len(), 2);
        assert!(hits.iter().all(|h| !h.snippet.contains("lock alone")));
    }

    #[test]
    fn search_with_nonzero_offset_does_not_relax_to_or() {
        let mut storage = Storage::open_in_memory().unwrap();
        let session = SessionRecord {
            session_id: "sess-offset".into(),
            source_agent: "antigravity".into(),
            session_kind: Some(SessionKind::User),
            parent_session_id: None,
            project_path: None,
            title: Some("오프셋 완화 방지".into()),
            started_at: "2026-12-07T00:00:00Z".into(),
            updated_at: "2026-12-07T00:10:00Z".into(),
        };
        let events = vec![
            EventInput {
                session_id: "sess-offset".into(),
                external_id: "off:0".into(),
                seq: 0,
                timestamp: "2026-12-07T00:00:00Z".into(),
                role: Role::User,
                event_type: EventType::Message,
                tool_name: None,
                content: "alphaomega betagamma matched strictly".into(),
                content_size: 37,
                truncated: false,
                source_file: None,
                source_line: None,
                source_byte_offset: None,
                metadata_json: None,
            },
            EventInput {
                session_id: "sess-offset".into(),
                external_id: "off:1".into(),
                seq: 1,
                timestamp: "2026-12-07T00:01:00Z".into(),
                role: Role::Assistant,
                event_type: EventType::Message,
                tool_name: None,
                content: "alphaomega alone without second term".into(),
                content_size: 36,
                truncated: false,
                source_file: None,
                source_line: None,
                source_byte_offset: None,
                metadata_json: None,
            },
        ];
        storage.write_batch(Some(&session), &events, None).unwrap();

        let page1 = storage
            .search_with_meta(&SearchQuery {
                query: "alphaomega betagamma".into(),
                offset: 0,
                limit: 10,
                ..Default::default()
            })
            .unwrap();
        assert_eq!(page1.hits.len(), 1);
        assert!(!page1.relaxed_or);

        let page2 = storage
            .search_with_meta(&SearchQuery {
                query: "alphaomega betagamma".into(),
                offset: 1,
                limit: 10,
                ..Default::default()
            })
            .unwrap();
        assert!(page2.hits.is_empty());
        assert!(!page2.relaxed_or);
    }

    #[test]
    fn empty_or_whitespace_session_id_filter_returns_empty_for_search_and_list_sessions() {
        let mut storage = Storage::open_in_memory().unwrap();
        let session = SessionRecord {
            session_id: "sess-only".into(),
            source_agent: "antigravity".into(),
            session_kind: Some(SessionKind::User),
            parent_session_id: None,
            project_path: None,
            title: Some("세션 필터".into()),
            started_at: "2026-12-07T00:00:00Z".into(),
            updated_at: "2026-12-07T00:10:00Z".into(),
        };
        let events = vec![EventInput {
            session_id: "sess-only".into(),
            external_id: "sf:0".into(),
            seq: 0,
            timestamp: "2026-12-07T00:00:00Z".into(),
            role: Role::User,
            event_type: EventType::Message,
            tool_name: None,
            content: "needle payload inside session".into(),
            content_size: 29,
            truncated: false,
            source_file: None,
            source_line: None,
            source_byte_offset: None,
            metadata_json: None,
        }];
        storage.write_batch(Some(&session), &events, None).unwrap();

        for empty_filter in [vec![], vec!["   ".to_string(), "\t".to_string()]] {
            let search_res = storage
                .search_with_meta(&SearchQuery {
                    query: "needle".into(),
                    session_ids: Some(empty_filter.clone()),
                    limit: 10,
                    ..Default::default()
                })
                .unwrap();
            assert!(search_res.hits.is_empty());
            assert!(!search_res.relaxed_or);

            let sessions = storage
                .list_sessions(&ListSessionsQuery {
                    session_ids: Some(empty_filter),
                    include_subagents: true,
                    limit: 10,
                    ..Default::default()
                })
                .unwrap();
            assert!(sessions.is_empty());
        }
    }

    #[test]
    fn hybrid_or_failed_mixed_branch_does_not_leak_bm25_score() {
        let mut storage = Storage::open_in_memory().unwrap();
        let session = SessionRecord {
            session_id: "sess-hybrid".into(),
            source_agent: "antigravity".into(),
            session_kind: Some(SessionKind::User),
            parent_session_id: None,
            project_path: None,
            title: Some("unrelated".into()),
            started_at: "2026-12-07T00:00:00Z".into(),
            updated_at: "2026-12-07T00:10:00Z".into(),
        };
        let ts = "2026-12-07T00:00:00Z";
        let events = vec![
            // Event 1: matches failed mixed branch FTS ("sqlite") + short-only branch ("go"), missing "db"
            EventInput {
                session_id: "sess-hybrid".into(),
                external_id: "hyb:0".into(),
                seq: 0,
                timestamp: ts.into(),
                role: Role::Assistant,
                event_type: EventType::Message,
                tool_name: None,
                content: "sqlite runner will go now".into(),
                content_size: 25,
                truncated: false,
                source_file: None,
                source_line: None,
                source_byte_offset: None,
                metadata_json: None,
            },
            // Event 2: matches only short-only branch ("go"), no FTS term
            EventInput {
                session_id: "sess-hybrid".into(),
                external_id: "hyb:1".into(),
                seq: 1,
                timestamp: ts.into(),
                role: Role::Assistant,
                event_type: EventType::Message,
                tool_name: None,
                content: "plain runner will go now".into(),
                content_size: 24,
                truncated: false,
                source_file: None,
                source_line: None,
                source_byte_offset: None,
                metadata_json: None,
            },
            // Event 3: truly satisfies mixed branch ("sqlite" + "db")
            EventInput {
                session_id: "sess-hybrid".into(),
                external_id: "hyb:2".into(),
                seq: 2,
                timestamp: ts.into(),
                role: Role::Assistant,
                event_type: EventType::Message,
                tool_name: None,
                content: "sqlite db engine".into(),
                content_size: 16,
                truncated: false,
                source_file: None,
                source_line: None,
                source_byte_offset: None,
                metadata_json: None,
            },
            // Event 4: cross-branch mismatch for multi-FTS query ("sqlite" + "py" + "go")
            EventInput {
                session_id: "sess-hybrid".into(),
                external_id: "hyb:3".into(),
                seq: 3,
                timestamp: ts.into(),
                role: Role::Assistant,
                event_type: EventType::Message,
                tool_name: None,
                content: "sqlite py script go".into(),
                content_size: 19,
                truncated: false,
                source_file: None,
                source_line: None,
                source_byte_offset: None,
                metadata_json: None,
            },
        ];
        storage.write_batch(Some(&session), &events, None).unwrap();

        // Single mixed branch + short-only branch: "sqlite db OR go"
        let single = storage
            .search_with_meta(&SearchQuery {
                query: "sqlite db OR go".into(),
                limit: 10,
                ..Default::default()
            })
            .unwrap();
        let score_of = |res: &SearchResult, id: i64| {
            res.hits
                .iter()
                .find(|h| h.event_id == id)
                .map(|h| h.score)
                .unwrap()
        };
        let bm25_of = |res: &SearchResult, id: i64| {
            res.candidates
                .iter()
                .find(|c| c.event_id == id)
                .and_then(|c| c.bm25)
        };
        assert_eq!(single.hits.len(), 4);
        assert!(
            bm25_of(&single, 1).is_none(),
            "failed mixed branch leaked bm25"
        );
        assert!(bm25_of(&single, 2).is_none());
        assert!(bm25_of(&single, 3).is_some());
        assert!(
            (score_of(&single, 1) - score_of(&single, 2)).abs() < 1e-9,
            "failed mixed branch ({}) must score identically to pure short-only match ({})",
            score_of(&single, 1),
            score_of(&single, 2)
        );
        assert!(score_of(&single, 3) > score_of(&single, 1));

        // Multiple mixed branches + short-only branch: "sqlite db OR rust py OR go"
        let multi = storage
            .search_with_meta(&SearchQuery {
                query: "sqlite db OR rust py OR go".into(),
                limit: 10,
                ..Default::default()
            })
            .unwrap();
        assert_eq!(multi.hits.len(), 4);
        assert!(
            bm25_of(&multi, 4).is_none(),
            "cross-branch mismatch (sqlite + py) must not leak bm25"
        );
        assert!((score_of(&multi, 4) - score_of(&multi, 2)).abs() < 1e-9);
        assert!(bm25_of(&multi, 3).is_some());
        assert!(score_of(&multi, 3) > score_of(&multi, 4));
    }
}
