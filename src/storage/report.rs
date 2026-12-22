use crate::domain::{EventType, Role, SessionKind, CLI_TOOL_SEARCH, TOOL_SEARCH_MEMORY};
use crate::storage::usage::since_where_clause;
use crate::storage::Storage;
use anyhow::Result;
use rusqlite::params;
use serde::Serialize;
use std::collections::BTreeMap;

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
                let role_str: String = row.get(0)?;
                let type_str: String = row.get(1)?;
                let role = role_str.parse().map_err(|err: anyhow::Error| {
                    rusqlite::Error::FromSqlConversionFailure(
                        0,
                        rusqlite::types::Type::Text,
                        err.into(),
                    )
                })?;
                let event_type = type_str.parse().map_err(|err: anyhow::Error| {
                    rusqlite::Error::FromSqlConversionFailure(
                        1,
                        rusqlite::types::Type::Text,
                        err.into(),
                    )
                })?;
                Ok(EventBreakdownRow {
                    role,
                    event_type,
                    count: row.get(2)?,
                    total_bytes: row.get(3)?,
                })
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    pub fn report_daily_activity(&self, days: i64) -> Result<Vec<DailyActivityRow>> {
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

        let mut all: Vec<DailyActivityRow> = by_day
            .into_iter()
            .map(|(day, (events, usage_calls))| DailyActivityRow {
                day,
                events,
                usage_calls,
            })
            .collect();
        if all.len() > days as usize {
            all = all.split_off(all.len() - days as usize);
        }
        Ok(all)
    }

    pub fn report_projects(&self) -> Result<Vec<ProjectStatRow>> {
        let mut stmt = self.conn().prepare(
            "SELECT COALESCE(NULLIF(TRIM(s.project_path), ''), '(unassigned)') AS proj,
                    COUNT(DISTINCT s.session_id) AS sessions,
                    COUNT(e.id) AS events,
                    MAX(s.updated_at) AS last_updated
             FROM sessions s
             LEFT JOIN events e ON e.session_id = s.session_id
             GROUP BY proj
             ORDER BY events DESC
             LIMIT 30",
        )?;
        let rows = stmt
            .query_map([], |row| {
                Ok(ProjectStatRow {
                    project_path: row.get(0)?,
                    sessions: row.get(1)?,
                    events: row.get(2)?,
                    last_updated: row.get::<_, Option<String>>(3)?.unwrap_or_default(),
                })
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    pub fn report_top_queries(
        &self,
        since_secs: Option<i64>,
        limit: usize,
    ) -> Result<Vec<QueryStatRow>> {
        let (time_filter, bind_time) = since_where_clause(since_secs, "ts", 2, "AND");
        let sql = format!(
            "SELECT TRIM(query) AS q,
                    COUNT(*) AS calls,
                    AVG(CAST(result_count AS REAL)) AS avg_results,
                    SUM(CASE WHEN result_count = 0 THEN 1 ELSE 0 END) AS zero_count,
                    MAX(ts) AS last_ts
             FROM usage_log
             WHERE tool_name IN ('{}', '{}')
               AND query IS NOT NULL
               AND TRIM(query) != ''
               {}
             GROUP BY LOWER(TRIM(query))
             ORDER BY calls DESC, last_ts DESC
             LIMIT ?1",
            TOOL_SEARCH_MEMORY, CLI_TOOL_SEARCH, time_filter
        );
        let mut stmt = self.conn().prepare(&sql)?;
        let mut rows = match bind_time {
            Some(t) => stmt.query(params![limit as i64, t])?,
            None => stmt.query(params![limit as i64])?,
        };
        let mut out = Vec::new();
        while let Some(row) = rows.next()? {
            out.push(QueryStatRow {
                query: row.get(0)?,
                calls: row.get(1)?,
                avg_results: row.get(2)?,
                zero_count: row.get(3)?,
                last_ts: row.get(4)?,
            });
        }
        Ok(out)
    }

    pub fn report_zero_result_queries(
        &self,
        since_secs: Option<i64>,
        limit: usize,
    ) -> Result<Vec<ZeroResultQueryRow>> {
        let (time_filter, bind_time) = since_where_clause(since_secs, "ts", 2, "AND");
        let sql = format!(
            "SELECT TRIM(query) AS q,
                    COUNT(*) AS cnt,
                    MAX(caller_agent) AS caller_agent,
                    MAX(ts) AS last_ts
             FROM usage_log
             WHERE tool_name IN ('{}', '{}')
               AND result_count = 0
               AND query IS NOT NULL
               AND TRIM(query) != ''
               {}
             GROUP BY LOWER(TRIM(query))
             ORDER BY cnt DESC, last_ts DESC
             LIMIT ?1",
            TOOL_SEARCH_MEMORY, CLI_TOOL_SEARCH, time_filter
        );
        let mut stmt = self.conn().prepare(&sql)?;
        let mut rows = match bind_time {
            Some(t) => stmt.query(params![limit as i64, t])?,
            None => stmt.query(params![limit as i64])?,
        };
        let mut out = Vec::new();
        while let Some(row) = rows.next()? {
            out.push(ZeroResultQueryRow {
                query: row.get(0)?,
                count: row.get(1)?,
                caller_agent: row.get(2)?,
                last_ts: row.get(3)?,
            });
        }
        Ok(out)
    }

    pub fn report_recent_usage(
        &self,
        since_secs: Option<i64>,
        limit: usize,
    ) -> Result<Vec<RecentUsageRow>> {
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
        let mut rows = match bind_time {
            Some(t) => stmt.query(params![limit as i64, t])?,
            None => stmt.query(params![limit as i64])?,
        };
        let mut out = Vec::new();
        while let Some(row) = rows.next()? {
            let followed: i64 = row.get(7)?;
            out.push(RecentUsageRow {
                id: row.get(0)?,
                ts: row.get(1)?,
                caller_agent: row.get(2)?,
                tool_name: row.get(3)?,
                query: row.get(4)?,
                result_count: row.get(5)?,
                latency_ms: row.get(6)?,
                followed_up: followed != 0,
            });
        }
        Ok(out)
    }

    pub fn report_sessions(
        &self,
        limit: usize,
        include_subagents: bool,
    ) -> Result<Vec<SessionReportRow>> {
        let where_clause = if include_subagents {
            ""
        } else {
            "WHERE s.session_kind = 'user'"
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
        let rows = stmt
            .query_map([limit as i64], |row| {
                let kind_str: String = row.get(2)?;
                Ok(SessionReportRow {
                    session_id: row.get(0)?,
                    source_agent: row.get(1)?,
                    session_kind: kind_str.parse().unwrap_or(SessionKind::User),
                    parent_session_id: row.get(3)?,
                    project_path: row.get(4)?,
                    title: row.get(5)?,
                    started_at: row.get(6)?,
                    updated_at: row.get(7)?,
                    event_count: row.get(8)?,
                    subagent_count: row.get(9)?,
                })
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(rows)
    }
}
