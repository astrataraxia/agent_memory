use crate::domain::{EventType, Role, SessionKind, CLI_TOOL_SEARCH, TOOL_SEARCH_MEMORY};
use crate::storage::usage::since_where_clause;
use crate::storage::{parse_db_enum, Storage};
use anyhow::Result;
use rusqlite::params;
use serde::Serialize;
use std::collections::BTreeMap;

const UNASSIGNED_PROJECT_LABEL: &str = "(unassigned)";
const DEFAULT_PROJECT_REPORT_LIMIT: i64 = 30;

fn get_str_ref<'a>(row: &'a rusqlite::Row<'_>, col_idx: usize) -> rusqlite::Result<&'a str> {
    let val = row.get_ref(col_idx)?;
    val.as_str().map_err(|err| {
        rusqlite::Error::FromSqlConversionFailure(col_idx, val.data_type(), Box::new(err))
    })
}

#[derive(Debug, Clone, Serialize)]
pub struct EventBreakdownRow {
    pub role: Role,
    pub event_type: EventType,
    pub count: i64,
    pub total_bytes: i64,
}

#[derive(Debug, Clone, Serialize)]
pub struct DailyActivityRow {
    pub day: String,
    pub events: i64,
    pub usage_calls: i64,
}

#[derive(Debug, Clone, Serialize)]
pub struct ProjectStatRow {
    pub project_path: String,
    pub sessions: i64,
    pub events: i64,
    pub last_updated: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct QueryStatRow {
    pub query: String,
    pub calls: i64,
    pub avg_results: f64,
    pub zero_count: i64,
    pub last_ts: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct ZeroResultQueryRow {
    pub query: String,
    pub count: i64,
    pub caller_agent: String,
    pub last_ts: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct RecentUsageRow {
    pub id: i64,
    pub ts: String,
    pub caller_agent: String,
    pub tool_name: String,
    pub query: Option<String>,
    pub result_count: i64,
    pub latency_ms: i64,
    pub followed_up: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct SessionReportRow {
    pub session_id: String,
    pub source_agent: String,
    pub session_kind: SessionKind,
    pub parent_session_id: Option<String>,
    pub project_path: Option<String>,
    pub title: Option<String>,
    pub started_at: String,
    pub updated_at: String,
    pub event_count: i64,
    pub subagent_count: i64,
}

impl Storage {
    pub fn utc_now_rfc3339(&self) -> Result<String> {
        Ok(self
            .conn()
            .query_row("SELECT strftime('%Y-%m-%dT%H:%M:%SZ', 'now')", [], |r| {
                r.get(0)
            })?)
    }

    pub fn report_event_breakdown(&self) -> Result<Vec<EventBreakdownRow>> {
        let mut stmt = self.conn().prepare(
            "SELECT role, event_type, COUNT(*) AS cnt, COALESCE(SUM(content_size), 0) AS bytes
             FROM events
             GROUP BY role, event_type
             ORDER BY cnt DESC",
        )?;
        let rows = stmt
            .query_map([], |row| {
                Ok(EventBreakdownRow {
                    role: parse_db_enum(get_str_ref(row, 0)?, 0)?,
                    event_type: parse_db_enum(get_str_ref(row, 1)?, 1)?,
                    count: row.get(2)?,
                    total_bytes: row.get(3)?,
                })
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    pub fn report_daily_activity(&self, days: i64) -> Result<Vec<DailyActivityRow>> {
        if days <= 0 {
            return Ok(Vec::new());
        }
        let days_usize = usize::try_from(days).unwrap_or(usize::MAX);
        let mut by_day: BTreeMap<String, (i64, i64)> = BTreeMap::new();

        {
            let mut stmt = self.conn().prepare(
                "SELECT substr(timestamp, 1, 10) AS day, COUNT(*)
                 FROM events
                 WHERE length(timestamp) >= 10
                 GROUP BY day
                 ORDER BY day DESC
                 LIMIT ?1",
            )?;
            let mut rows = stmt.query([days])?;
            while let Some(row) = rows.next()? {
                let day: String = row.get(0)?;
                let count: i64 = row.get(1)?;
                by_day.entry(day).or_insert((0, 0)).0 += count;
            }
        }

        {
            let mut stmt = self.conn().prepare(
                "SELECT substr(ts, 1, 10) AS day, COUNT(*)
                 FROM usage_log
                 WHERE length(ts) >= 10
                 GROUP BY day
                 ORDER BY day DESC
                 LIMIT ?1",
            )?;
            let mut rows = stmt.query([days])?;
            while let Some(row) = rows.next()? {
                let day: String = row.get(0)?;
                let count: i64 = row.get(1)?;
                by_day.entry(day).or_insert((0, 0)).1 += count;
            }
        }

        let skip = by_day.len().saturating_sub(days_usize);
        let all = by_day
            .into_iter()
            .skip(skip)
            .map(|(day, (events, usage_calls))| DailyActivityRow {
                day,
                events,
                usage_calls,
            })
            .collect();
        Ok(all)
    }

    pub fn report_projects(&self) -> Result<Vec<ProjectStatRow>> {
        // Pre-aggregate events per session on idx_events_session_seq to avoid
        // COUNT(DISTINCT session_id) across every joined event row.
        let mut stmt = self.conn().prepare(
            "SELECT COALESCE(NULLIF(TRIM(s.project_path), ''), ?1) AS proj,
                    COUNT(*) AS sessions,
                    COALESCE(SUM(ec.cnt), 0) AS events,
                    MAX(s.updated_at) AS last_updated
             FROM sessions s
             LEFT JOIN (
                 SELECT session_id, COUNT(*) AS cnt
                 FROM events
                 GROUP BY session_id
             ) ec ON ec.session_id = s.session_id
             GROUP BY proj
             ORDER BY events DESC
             LIMIT ?2",
        )?;
        let rows = stmt
            .query_map(
                params![UNASSIGNED_PROJECT_LABEL, DEFAULT_PROJECT_REPORT_LIMIT],
                |row| {
                    Ok(ProjectStatRow {
                        project_path: row.get(0)?,
                        sessions: row.get(1)?,
                        events: row.get(2)?,
                        last_updated: row.get::<_, Option<String>>(3)?.unwrap_or_default(),
                    })
                },
            )?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    pub fn report_top_queries(
        &self,
        since_secs: Option<i64>,
        limit: usize,
    ) -> Result<Vec<QueryStatRow>> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        let limit_i64 = i64::try_from(limit).unwrap_or(i64::MAX);
        let (time_filter, bind_time) = since_where_clause(since_secs, "ts", 4, "AND");
        let sql = format!(
            "SELECT TRIM(query) AS q,
                    COUNT(*) AS calls,
                    AVG(CAST(result_count AS REAL)) AS avg_results,
                    SUM(CASE WHEN result_count = 0 THEN 1 ELSE 0 END) AS zero_count,
                    MAX(ts) AS last_ts
             FROM usage_log
             WHERE tool_name IN (?2, ?3)
               AND query IS NOT NULL
               AND TRIM(query) != ''
               {}
             GROUP BY LOWER(TRIM(query))
             ORDER BY calls DESC, last_ts DESC
             LIMIT ?1",
            time_filter
        );
        let mut stmt = self.conn().prepare(&sql)?;
        let map_row = |row: &rusqlite::Row<'_>| {
            Ok(QueryStatRow {
                query: row.get(0)?,
                calls: row.get(1)?,
                avg_results: row.get(2)?,
                zero_count: row.get(3)?,
                last_ts: row.get(4)?,
            })
        };
        let out = match bind_time {
            Some(t) => stmt
                .query_map(
                    params![limit_i64, TOOL_SEARCH_MEMORY, CLI_TOOL_SEARCH, t],
                    map_row,
                )?
                .collect::<rusqlite::Result<Vec<_>>>()?,
            None => stmt
                .query_map(
                    params![limit_i64, TOOL_SEARCH_MEMORY, CLI_TOOL_SEARCH],
                    map_row,
                )?
                .collect::<rusqlite::Result<Vec<_>>>()?,
        };
        Ok(out)
    }

    pub fn report_zero_result_queries(
        &self,
        since_secs: Option<i64>,
        limit: usize,
    ) -> Result<Vec<ZeroResultQueryRow>> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        let limit_i64 = i64::try_from(limit).unwrap_or(i64::MAX);
        let (time_filter, bind_time) = since_where_clause(since_secs, "ts", 4, "AND");
        // Bare `caller_agent` binds to the row that attains `MAX(ts)` under SQLite's
        // aggregate bare-column rule, reporting the latest caller rather than lexicographic MAX.
        let sql = format!(
            "SELECT TRIM(query) AS q,
                    COUNT(*) AS cnt,
                    caller_agent,
                    MAX(ts) AS last_ts
             FROM usage_log
             WHERE tool_name IN (?2, ?3)
               AND result_count = 0
               AND query IS NOT NULL
               AND TRIM(query) != ''
               {}
             GROUP BY LOWER(TRIM(query))
             ORDER BY cnt DESC, last_ts DESC
             LIMIT ?1",
            time_filter
        );
        let mut stmt = self.conn().prepare(&sql)?;
        let map_row = |row: &rusqlite::Row<'_>| {
            Ok(ZeroResultQueryRow {
                query: row.get(0)?,
                count: row.get(1)?,
                caller_agent: row.get(2)?,
                last_ts: row.get(3)?,
            })
        };
        let out = match bind_time {
            Some(t) => stmt
                .query_map(
                    params![limit_i64, TOOL_SEARCH_MEMORY, CLI_TOOL_SEARCH, t],
                    map_row,
                )?
                .collect::<rusqlite::Result<Vec<_>>>()?,
            None => stmt
                .query_map(
                    params![limit_i64, TOOL_SEARCH_MEMORY, CLI_TOOL_SEARCH],
                    map_row,
                )?
                .collect::<rusqlite::Result<Vec<_>>>()?,
        };
        Ok(out)
    }

    pub fn report_recent_usage(
        &self,
        since_secs: Option<i64>,
        limit: usize,
    ) -> Result<Vec<RecentUsageRow>> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        let limit_i64 = i64::try_from(limit).unwrap_or(i64::MAX);
        let (time_filter, bind_time) = since_where_clause(since_secs, "u.ts", 2, "WHERE");
        let sql = format!(
            "SELECT u.id, u.ts, u.caller_agent, u.tool_name, u.query, u.result_count, u.latency_ms,
                    EXISTS(SELECT 1 FROM usage_log f WHERE f.linked_search_id = u.id) AS followed_up
             FROM usage_log u
             {}
             ORDER BY u.id DESC
             LIMIT ?1",
            time_filter
        );
        let mut stmt = self.conn().prepare(&sql)?;
        let map_row = |row: &rusqlite::Row<'_>| {
            let followed: i64 = row.get(7)?;
            Ok(RecentUsageRow {
                id: row.get(0)?,
                ts: row.get(1)?,
                caller_agent: row.get(2)?,
                tool_name: row.get(3)?,
                query: row.get(4)?,
                result_count: row.get(5)?,
                latency_ms: row.get(6)?,
                followed_up: followed != 0,
            })
        };
        let out = match bind_time {
            Some(t) => stmt
                .query_map(params![limit_i64, t], map_row)?
                .collect::<rusqlite::Result<Vec<_>>>()?,
            None => stmt
                .query_map(params![limit_i64], map_row)?
                .collect::<rusqlite::Result<Vec<_>>>()?,
        };
        Ok(out)
    }

    pub fn report_sessions(
        &self,
        limit: usize,
        include_subagents: bool,
    ) -> Result<Vec<SessionReportRow>> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        let limit_i64 = i64::try_from(limit).unwrap_or(i64::MAX);
        let where_clause = if include_subagents {
            ""
        } else {
            "WHERE s.session_kind = ?2"
        };
        let sql = format!(
            "SELECT s.session_id, s.source_agent, s.session_kind, s.parent_session_id,
                    s.project_path, s.title, s.started_at, s.updated_at,
                    (SELECT COUNT(*) FROM events e WHERE e.session_id = s.session_id) AS event_count,
                    (SELECT COUNT(*) FROM sessions sub
                      WHERE sub.parent_session_id = s.session_id) AS subagent_count
             FROM sessions s
             {}
             ORDER BY s.updated_at DESC
             LIMIT ?1",
            where_clause
        );
        let mut stmt = self.conn().prepare(&sql)?;
        let map_row = |row: &rusqlite::Row<'_>| {
            Ok(SessionReportRow {
                session_id: row.get(0)?,
                source_agent: row.get(1)?,
                session_kind: get_str_ref(row, 2)?.parse().unwrap_or(SessionKind::User),
                parent_session_id: row.get(3)?,
                project_path: row.get(4)?,
                title: row.get(5)?,
                started_at: row.get(6)?,
                updated_at: row.get(7)?,
                event_count: row.get(8)?,
                subagent_count: row.get(9)?,
            })
        };
        let rows = if include_subagents {
            stmt.query_map(params![limit_i64], map_row)?
                .collect::<rusqlite::Result<Vec<_>>>()?
        } else {
            stmt.query_map(params![limit_i64, SessionKind::User.as_str()], map_row)?
                .collect::<rusqlite::Result<Vec<_>>>()?
        };
        Ok(rows)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::{EventInput, SearchResult, SessionRecord};

    #[test]
    fn report_queries_handle_zero_negative_limits_and_unassigned_projects() {
        let mut storage = Storage::open_in_memory().unwrap();
        let s1 = SessionRecord {
            session_id: "s-proj".into(),
            source_agent: "antigravity".into(),
            session_kind: Some(SessionKind::User),
            parent_session_id: None,
            project_path: Some("/repo/app".into()),
            title: Some("With events".into()),
            started_at: "2026-12-10T00:00:00Z".into(),
            updated_at: "2026-12-10T00:05:00Z".into(),
        };
        let s2 = SessionRecord {
            session_id: "s-empty".into(),
            source_agent: "opencode".into(),
            session_kind: Some(SessionKind::User),
            parent_session_id: None,
            project_path: Some("   ".into()),
            title: Some("No events".into()),
            started_at: "2026-12-11T00:00:00Z".into(),
            updated_at: "2026-12-11T00:05:00Z".into(),
        };
        let events = [EventInput {
            session_id: "s-proj".into(),
            external_id: "e-1".into(),
            seq: 0,
            timestamp: "2026-12-10T00:01:00Z".into(),
            role: Role::User,
            event_type: EventType::Message,
            tool_name: None,
            content: "hello".into(),
            content_size: 5,
            truncated: false,
            source_file: None,
            source_line: None,
            source_byte_offset: None,
            metadata_json: None,
        }];
        storage.write_batch(Some(&s1), &events, None).unwrap();
        storage.write_batch(Some(&s2), &[], None).unwrap();

        let empty_res = SearchResult {
            hits: Vec::new(),
            relaxed_or: false,
            candidates: Vec::new(),
        };
        storage
            .record_search_usage("mcp", TOOL_SEARCH_MEMORY, "missing", &empty_res, 5)
            .unwrap();

        assert!(storage.report_daily_activity(0).unwrap().is_empty());
        assert!(storage.report_daily_activity(-5).unwrap().is_empty());
        assert_eq!(storage.report_daily_activity(1).unwrap().len(), 1);

        let projects = storage.report_projects().unwrap();
        assert_eq!(projects.len(), 2);
        assert_eq!(projects[0].project_path, "/repo/app");
        assert_eq!(projects[0].sessions, 1);
        assert_eq!(projects[0].events, 1);
        assert_eq!(projects[1].project_path, UNASSIGNED_PROJECT_LABEL);
        assert_eq!(projects[1].sessions, 1);
        assert_eq!(projects[1].events, 0);

        assert!(storage.report_top_queries(None, 0).unwrap().is_empty());
        assert!(storage
            .report_zero_result_queries(None, 0)
            .unwrap()
            .is_empty());
        assert!(storage.report_recent_usage(None, 0).unwrap().is_empty());
        assert!(storage.report_sessions(0, true).unwrap().is_empty());
    }

    #[test]
    fn report_zero_result_queries_returns_latest_caller_agent() {
        let storage = Storage::open_in_memory().unwrap();
        storage
            .conn()
            .execute_batch(
                "
                INSERT INTO usage_log (ts, caller_agent, tool_name, query, result_count, latency_ms)
                VALUES
                    ('2026-12-10T01:00:00Z', 'zeta',  'search_memory', 'MissingTerm', 0, 4),
                    ('2026-12-10T02:00:00Z', 'alpha', 'cli_search',    'missingterm', 0, 3);
                ",
            )
            .unwrap();

        let rows = storage.report_zero_result_queries(None, 10).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].count, 2);
        assert_eq!(rows[0].caller_agent, "alpha");
        assert_eq!(rows[0].last_ts, "2026-12-10T02:00:00Z");
    }
}
