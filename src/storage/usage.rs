use crate::domain::{
    AgentUsageCount, SearchResult, ToolUsageCount, UsageSummary, CLI_TOOL_SEARCH,
    TOOL_SEARCH_MEMORY,
};
use crate::storage::Storage;
use anyhow::{anyhow, Result};
use rusqlite::{params, types::Value};
use serde::Deserialize;
use std::collections::HashSet;

const MAX_LOGGED_CANDIDATES: usize = 50;
const SECONDS_PER_MINUTE: i64 = 60;
const SECONDS_PER_HOUR: i64 = 3_600;
const SECONDS_PER_DAY: i64 = 86_400;
const LINEAR_SCAN_THRESHOLD: usize = 8;

#[derive(Deserialize)]
struct CandidateEventId {
    event_id: i64,
}

#[derive(Deserialize)]
struct CandidateRank {
    event_id: i64,
    rank: usize,
}

/// Parses a relative time window such as `"7d"`, `"24h"`, `"30m"`, `"7"`, or `"all"`.
/// Returns `Ok(None)` for `"all"`, or `Ok(Some(seconds))` for bounded windows.
pub fn parse_since_seconds(spec: &str) -> Result<Option<i64>> {
    let trimmed = spec.trim();
    if trimmed.is_empty() {
        return Err(anyhow!(
            "--since cannot be empty (use e.g. 7d, 24h, 30m, or all)"
        ));
    }
    if trimmed.eq_ignore_ascii_case("all") {
        return Ok(None);
    }

    let (num_part, multiplier) = if let Some(n) = trimmed.strip_suffix(['d', 'D']) {
        (n, SECONDS_PER_DAY)
    } else if let Some(n) = trimmed.strip_suffix(['h', 'H']) {
        (n, SECONDS_PER_HOUR)
    } else if let Some(n) = trimmed.strip_suffix(['m', 'M']) {
        (n, SECONDS_PER_MINUTE)
    } else {
        (trimmed, SECONDS_PER_DAY)
    };

    let value: i64 = num_part.parse().map_err(|_| {
        anyhow!(
            "invalid --since value '{}'; expected e.g. 7d, 24h, 30m, or all",
            spec
        )
    })?;
    if value <= 0 {
        return Err(anyhow!("--since duration must be > 0, got '{}'", spec));
    }

    value
        .checked_mul(multiplier)
        .map(Some)
        .ok_or_else(|| anyhow!("--since duration '{}' overflows", spec))
}

pub(crate) fn since_where_clause(
    since_secs: Option<i64>,
    column: &str,
    param_idx: usize,
    leading_keyword: &str,
) -> (String, Option<Value>) {
    match since_secs {
        Some(secs) => (
            // COALESCE guards against SQLite strftime returning NULL for cutoffs before 4713 BC.
            format!(
                "{} {} >= COALESCE(strftime('%Y-%m-%dT%H:%M:%SZ', 'now', ?{}), '')",
                leading_keyword, column, param_idx
            ),
            Some(Value::Text(format!("-{} seconds", secs))),
        ),
        None => (String::new(), None),
    }
}

fn min_matching_rank(cands: &[CandidateRank], targets: &[i64]) -> Option<usize> {
    if targets.is_empty() || cands.is_empty() {
        return None;
    }
    if targets.len() <= LINEAR_SCAN_THRESHOLD {
        cands
            .iter()
            .filter(|c| targets.contains(&c.event_id))
            .map(|c| c.rank)
            .min()
    } else {
        let target_set: HashSet<i64> = targets.iter().copied().collect();
        cands
            .iter()
            .filter(|c| target_set.contains(&c.event_id))
            .map(|c| c.rank)
            .min()
    }
}

impl Storage {
    /// Records a search invocation along with compact candidate feature snapshots
    /// (never storing result body text or snippets).
    pub fn record_search_usage(
        &self,
        caller_agent: &str,
        tool_name: &str,
        query: &str,
        result: &SearchResult,
        latency_ms: u64,
    ) -> Result<i64> {
        let candidates_json = serde_json::to_string(
            &result.candidates[..result.candidates.len().min(MAX_LOGGED_CANDIDATES)],
        )?;
        let latency_i64 = i64::try_from(latency_ms).unwrap_or(i64::MAX);
        let result_count = i64::try_from(result.hits.len()).unwrap_or(i64::MAX);

        self.conn().execute(
            "INSERT INTO usage_log (
                ts, caller_agent, tool_name, query, result_count,
                latency_ms, relaxed_or, candidates_json
             ) VALUES (
                strftime('%Y-%m-%dT%H:%M:%SZ', 'now'),
                ?1, ?2, ?3, ?4, ?5, ?6, ?7
             )",
            params![
                caller_agent,
                tool_name,
                query,
                result_count,
                latency_i64,
                i64::from(result.relaxed_or),
                candidates_json
            ],
        )?;

        Ok(self.conn().last_insert_rowid())
    }

    /// Records a follow-up inspection call (`get_session_context`, `get_event_detail`,
    /// `cli_context`, `cli_detail`) and links it to the most recent matching search.
    pub fn record_followup_usage(
        &self,
        caller_agent: &str,
        tool_name: &str,
        target_event_ids: &[i64],
        result_count: usize,
        latency_ms: u64,
    ) -> Result<i64> {
        let linked_search_id = if target_event_ids.is_empty() {
            None
        } else {
            self.find_recent_matching_search(caller_agent, target_event_ids)?
        };

        let target_json = serde_json::to_string(target_event_ids)?;
        let result_count_i64 = i64::try_from(result_count).unwrap_or(i64::MAX);
        let latency_i64 = i64::try_from(latency_ms).unwrap_or(i64::MAX);

        self.conn().execute(
            "INSERT INTO usage_log (
                ts, caller_agent, tool_name, result_count,
                latency_ms, target_event_ids, linked_search_id
             ) VALUES (
                strftime('%Y-%m-%dT%H:%M:%SZ', 'now'),
                ?1, ?2, ?3, ?4, ?5, ?6
             )",
            params![
                caller_agent,
                tool_name,
                result_count_i64,
                latency_i64,
                target_json,
                linked_search_id
            ],
        )?;

        Ok(self.conn().last_insert_rowid())
    }

    pub fn record_other_usage(
        &self,
        caller_agent: &str,
        tool_name: &str,
        result_count: usize,
        latency_ms: u64,
    ) -> Result<i64> {
        let result_count_i64 = i64::try_from(result_count).unwrap_or(i64::MAX);
        let latency_i64 = i64::try_from(latency_ms).unwrap_or(i64::MAX);
        self.conn().execute(
            "INSERT INTO usage_log (
                ts, caller_agent, tool_name, result_count, latency_ms
             ) VALUES (
                strftime('%Y-%m-%dT%H:%M:%SZ', 'now'),
                ?1, ?2, ?3, ?4
             )",
            params![caller_agent, tool_name, result_count_i64, latency_i64],
        )?;
        Ok(self.conn().last_insert_rowid())
    }

    fn find_recent_matching_search(
        &self,
        caller_agent: &str,
        target_ids: &[i64],
    ) -> Result<Option<i64>> {
        let mut stmt = self.conn().prepare(
            "SELECT id, candidates_json
             FROM usage_log
             WHERE tool_name IN (?1, ?2)
               AND caller_agent = ?3
               AND ts >= strftime('%Y-%m-%dT%H:%M:%SZ', 'now', '-10 minutes')
               AND candidates_json IS NOT NULL
               AND candidates_json != '[]'
             ORDER BY id DESC
             LIMIT 20",
        )?;

        let target_set: Option<HashSet<i64>> = if target_ids.len() > LINEAR_SCAN_THRESHOLD {
            Some(target_ids.iter().copied().collect())
        } else {
            None
        };

        let mut rows = stmt.query(params![TOOL_SEARCH_MEMORY, CLI_TOOL_SEARCH, caller_agent])?;
        while let Some(row) = rows.next()? {
            let search_id: i64 = row.get(0)?;
            let raw_json: String = row.get(1)?;
            if let Ok(cands) = serde_json::from_str::<Vec<CandidateEventId>>(&raw_json) {
                let matched = match &target_set {
                    Some(set) => cands.iter().any(|c| set.contains(&c.event_id)),
                    None => cands.iter().any(|c| target_ids.contains(&c.event_id)),
                };
                if matched {
                    return Ok(Some(search_id));
                }
            }
        }

        Ok(None)
    }

    fn since_cutoff_ts(&self, since_secs: i64) -> Result<String> {
        let modifier = format!("-{} seconds", since_secs);
        // SQLite strftime returns NULL if the cutoff predates Julian day 0 (4713 BC);
        // empty string compares smaller than all RFC3339 timestamps.
        let cutoff: Option<String> = self.conn().query_row(
            "SELECT strftime('%Y-%m-%dT%H:%M:%SZ', 'now', ?1)",
            [&modifier],
            |r| r.get(0),
        )?;
        Ok(cutoff.unwrap_or_default())
    }

    /// Aggregates local usage metrics and implicit follow-up quality over `since_spec`.
    pub fn usage_summary(&self, since_spec: &str) -> Result<UsageSummary> {
        let since_secs = parse_since_seconds(since_spec)?;
        self.usage_summary_with_since_secs(since_spec, since_secs)
    }

    pub(crate) fn usage_summary_with_since_secs(
        &self,
        since_spec: &str,
        since_secs: Option<i64>,
    ) -> Result<UsageSummary> {
        let cutoff = match since_secs {
            Some(secs) => Some(self.since_cutoff_ts(secs)?),
            None => None,
        };

        let scalars_sql = format!(
            "SELECT
                COUNT(*),
                COALESCE(AVG(CAST(latency_ms AS REAL)), 0.0),
                COALESCE(SUM(CASE WHEN tool_name IN (?1, ?2) THEN 1 ELSE 0 END), 0),
                COALESCE(SUM(CASE WHEN tool_name IN (?1, ?2) AND result_count = 0 THEN 1 ELSE 0 END), 0),
                COUNT(CASE
                    WHEN tool_name IN (?1, ?2)
                     AND query IS NOT NULL
                     AND TRIM(query, char(9, 10, 11, 12, 13, 32)) != ''
                    THEN 1
                END)
                - COUNT(DISTINCT CASE
                    WHEN tool_name IN (?1, ?2)
                     AND query IS NOT NULL
                     AND TRIM(query, char(9, 10, 11, 12, 13, 32)) != ''
                    THEN LOWER(TRIM(query, char(9, 10, 11, 12, 13, 32)))
                END)
             FROM usage_log
             {}",
            if cutoff.is_some() {
                "WHERE ts >= ?3"
            } else {
                ""
            }
        );
        let mut scalars_stmt = self.conn().prepare(&scalars_sql)?;
        let map_scalars = |r: &rusqlite::Row<'_>| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, f64>(1)?,
                r.get::<_, i64>(2)?,
                r.get::<_, i64>(3)?,
                r.get::<_, i64>(4)?,
            ))
        };
        let (total_calls, avg_latency_ms, search_calls, zero_result_searches, repeated_queries) =
            match cutoff.as_deref() {
                Some(ts) => scalars_stmt.query_row(
                    params![TOOL_SEARCH_MEMORY, CLI_TOOL_SEARCH, ts],
                    map_scalars,
                )?,
                None => scalars_stmt
                    .query_row(params![TOOL_SEARCH_MEMORY, CLI_TOOL_SEARCH], map_scalars)?,
            };

        if total_calls == 0 {
            return Ok(UsageSummary {
                since: since_spec.to_string(),
                total_calls: 0,
                search_calls: 0,
                zero_result_searches: 0,
                zero_result_rate: 0.0,
                repeated_query_rate: 0.0,
                followed_up_searches: 0,
                follow_up_rate: 0.0,
                follow_up_mrr: None,
                avg_latency_ms: 0.0,
                calls_by_tool: Vec::new(),
                calls_by_agent: Vec::new(),
            });
        }

        let where_ts = if cutoff.is_some() {
            "WHERE ts >= ?1"
        } else {
            ""
        };

        let calls_by_tool = {
            let sql = format!(
                "SELECT tool_name, COUNT(*) AS calls
                 FROM usage_log
                 {}
                 GROUP BY tool_name
                 ORDER BY calls DESC, tool_name ASC",
                where_ts
            );
            let mut stmt = self.conn().prepare(&sql)?;
            let map_row = |row: &rusqlite::Row<'_>| {
                Ok(ToolUsageCount {
                    tool_name: row.get(0)?,
                    calls: row.get(1)?,
                })
            };
            match cutoff.as_deref() {
                Some(ts) => stmt
                    .query_map([ts], map_row)?
                    .collect::<rusqlite::Result<Vec<_>>>()?,
                None => stmt
                    .query_map([], map_row)?
                    .collect::<rusqlite::Result<Vec<_>>>()?,
            }
        };

        let calls_by_agent = {
            let sql = format!(
                "SELECT caller_agent, COUNT(*) AS calls
                 FROM usage_log
                 {}
                 GROUP BY caller_agent
                 ORDER BY calls DESC, caller_agent ASC",
                where_ts
            );
            let mut stmt = self.conn().prepare(&sql)?;
            let map_row = |row: &rusqlite::Row<'_>| {
                Ok(AgentUsageCount {
                    caller_agent: row.get(0)?,
                    calls: row.get(1)?,
                })
            };
            match cutoff.as_deref() {
                Some(ts) => stmt
                    .query_map([ts], map_row)?
                    .collect::<rusqlite::Result<Vec<_>>>()?,
                None => stmt
                    .query_map([], map_row)?
                    .collect::<rusqlite::Result<Vec<_>>>()?,
            }
        };

        let (followed_up_searches, follow_up_mrr) = if search_calls > 0 {
            self.compute_followup_mrr(cutoff.as_deref())?
        } else {
            (0, None)
        };

        let zero_result_rate = if search_calls > 0 {
            zero_result_searches as f64 / search_calls as f64
        } else {
            0.0
        };
        let repeated_query_rate = if search_calls > 0 {
            repeated_queries as f64 / search_calls as f64
        } else {
            0.0
        };
        let follow_up_rate = if search_calls > 0 {
            followed_up_searches as f64 / search_calls as f64
        } else {
            0.0
        };

        Ok(UsageSummary {
            since: since_spec.to_string(),
            total_calls,
            search_calls,
            zero_result_searches,
            zero_result_rate,
            repeated_query_rate,
            followed_up_searches,
            follow_up_rate,
            follow_up_mrr,
            avg_latency_ms,
            calls_by_tool,
            calls_by_agent,
        })
    }

    fn compute_followup_mrr(&self, cutoff: Option<&str>) -> Result<(i64, Option<f64>)> {
        // Both follow-up and linked search must lie inside the window so follow_up_rate stays <= 1.0.
        let time_filter = if cutoff.is_some() {
            "AND f.ts >= ?3 AND s.ts >= ?3"
        } else {
            ""
        };
        let sql = format!(
            "SELECT s.id, s.candidates_json, f.target_event_ids
             FROM usage_log f
             JOIN usage_log s ON s.id = f.linked_search_id
             WHERE f.linked_search_id IS NOT NULL
               AND f.target_event_ids IS NOT NULL
               AND s.tool_name IN (?1, ?2)
               AND s.candidates_json IS NOT NULL
               {}
             ORDER BY s.id ASC",
            time_filter
        );

        let mut stmt = self.conn().prepare(&sql)?;
        let mut rows = match cutoff {
            Some(ts) => stmt.query(params![TOOL_SEARCH_MEMORY, CLI_TOOL_SEARCH, ts])?,
            None => stmt.query(params![TOOL_SEARCH_MEMORY, CLI_TOOL_SEARCH])?,
        };

        let mut current_search_id: Option<i64> = None;
        let mut current_cands: Vec<CandidateRank> = Vec::new();
        let mut current_best_rank: Option<usize> = None;
        let mut followed_up_searches: i64 = 0;
        let mut mrr_sum: f64 = 0.0;

        while let Some(row) = rows.next()? {
            let search_id: i64 = row.get(0)?;
            if current_search_id != Some(search_id) {
                if let Some(rank) = current_best_rank.take() {
                    followed_up_searches += 1;
                    mrr_sum += 1.0 / (rank as f64 + 1.0);
                }
                current_search_id = Some(search_id);
                let raw_cands: String = row.get(1)?;
                current_cands = serde_json::from_str(&raw_cands).unwrap_or_default();
            }
            if current_cands.is_empty() {
                continue;
            }
            let raw_targets: String = row.get(2)?;
            if let Ok(targets) = serde_json::from_str::<Vec<i64>>(&raw_targets) {
                if let Some(rank) = min_matching_rank(&current_cands, &targets) {
                    current_best_rank = Some(match current_best_rank {
                        Some(prev) => prev.min(rank),
                        None => rank,
                    });
                }
            }
        }

        if let Some(rank) = current_best_rank {
            followed_up_searches += 1;
            mrr_sum += 1.0 / (rank as f64 + 1.0);
        }

        let mrr = if followed_up_searches > 0 {
            Some(mrr_sum / followed_up_searches as f64)
        } else {
            None
        };
        Ok((followed_up_searches, mrr))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::{
        EventInput, EventType, Role, SearchQuery, SessionKind, SessionRecord, TOOL_GET_EVENT_DETAIL,
    };
    use rusqlite::Connection;
    use tempfile::TempDir;

    fn seed_storage() -> Storage {
        let mut storage = Storage::open_in_memory().unwrap();
        let session = SessionRecord {
            session_id: "sess-1".into(),
            source_agent: "antigravity".into(),
            session_kind: Some(SessionKind::User),
            parent_session_id: None,
            project_path: Some("C:/workspace/agent_memory".into()),
            title: Some("SQLite WAL locking".into()),
            started_at: "2026-12-10T00:00:00Z".into(),
            updated_at: "2026-12-10T00:01:00Z".into(),
        };

        let events = [
            EventInput {
                session_id: "sess-1".into(),
                external_id: "ext-1".into(),
                seq: 0,
                timestamp: "2026-12-10T00:00:00Z".into(),
                role: Role::User,
                event_type: EventType::Message,
                tool_name: None,
                content: "SECRET_SNIPPET_NEVER_LOGGED SQLite lock question".into(),
                content_size: 48,
                truncated: false,
                source_file: None,
                source_line: None,
                source_byte_offset: None,
                metadata_json: None,
            },
            EventInput {
                session_id: "sess-1".into(),
                external_id: "ext-2".into(),
                seq: 1,
                timestamp: "2026-12-10T00:01:00Z".into(),
                role: Role::Assistant,
                event_type: EventType::Message,
                tool_name: None,
                content: "SECRET_ANSWER_NEVER_LOGGED Enable SQLite WAL and busy_timeout".into(),
                content_size: 54,
                truncated: false,
                source_file: None,
                source_line: None,
                source_byte_offset: None,
                metadata_json: None,
            },
        ];

        storage.write_batch(Some(&session), &events, None).unwrap();
        storage
    }

    #[test]
    fn parse_since_seconds_handles_valid_and_invalid() {
        assert_eq!(parse_since_seconds("7d").unwrap(), Some(7 * 86_400));
        assert_eq!(parse_since_seconds("24h").unwrap(), Some(24 * 3_600));
        assert_eq!(parse_since_seconds("30m").unwrap(), Some(30 * 60));
        assert_eq!(parse_since_seconds("3").unwrap(), Some(3 * 86_400));
        assert_eq!(parse_since_seconds("all").unwrap(), None);
        assert_eq!(parse_since_seconds("ALL").unwrap(), None);

        assert!(parse_since_seconds("").is_err());
        assert!(parse_since_seconds("0d").is_err());
        assert!(parse_since_seconds("-5d").is_err());
        assert!(parse_since_seconds("abc").is_err());
    }

    #[test]
    fn records_search_and_followup_without_storing_snippets() {
        let storage = seed_storage();
        let res = storage
            .search_with_meta(&SearchQuery {
                query: "SQLite".into(),
                boost_project: Some("agent_memory".into()),
                limit: 5,
                ..Default::default()
            })
            .unwrap();
        assert_eq!(res.hits.len(), 2);

        let search_id = storage
            .record_search_usage("mcp", TOOL_SEARCH_MEMORY, "SQLite", &res, 12)
            .unwrap();

        let raw_cands: String = storage
            .conn()
            .query_row(
                "SELECT candidates_json FROM usage_log WHERE id = ?1",
                [search_id],
                |r| r.get(0),
            )
            .unwrap();
        assert!(!raw_cands.contains("SECRET_SNIPPET_NEVER_LOGGED"));
        assert!(!raw_cands.contains("SECRET_ANSWER_NEVER_LOGGED"));

        let second_id = res.hits[1].event_id;
        storage
            .record_followup_usage("mcp", TOOL_GET_EVENT_DETAIL, &[second_id], 1, 4)
            .unwrap();

        let empty_res = SearchResult {
            hits: Vec::new(),
            relaxed_or: false,
            candidates: Vec::new(),
        };
        storage
            .record_search_usage("mcp", TOOL_SEARCH_MEMORY, "nonexistent_xyz", &empty_res, 3)
            .unwrap();
        storage
            .record_search_usage("mcp", TOOL_SEARCH_MEMORY, " sqlite ", &res, 8)
            .unwrap();

        let summary = storage.usage_summary("7d").unwrap();
        assert_eq!(summary.total_calls, 4);
        assert_eq!(summary.search_calls, 3);
        assert_eq!(summary.zero_result_searches, 1);
        assert!((summary.zero_result_rate - (1.0 / 3.0)).abs() < 1e-6);
        assert!((summary.repeated_query_rate - (1.0 / 3.0)).abs() < 1e-6);
        assert_eq!(summary.followed_up_searches, 1);
        assert!((summary.follow_up_rate - (1.0 / 3.0)).abs() < 1e-6);
        assert!((summary.follow_up_mrr.unwrap() - 0.5).abs() < 1e-6);
    }

    #[test]
    fn migrates_v1_database_to_v2_usage_log() {
        let tmp = TempDir::new().unwrap();
        let db_path = tmp.path().join("v1.db");

        {
            let conn = Connection::open(&db_path).unwrap();
            conn.execute_batch(
                "
                CREATE TABLE sessions (
                    session_id TEXT PRIMARY KEY,
                    source_agent TEXT NOT NULL,
                    session_kind TEXT NOT NULL DEFAULT 'user',
                    parent_session_id TEXT,
                    project_path TEXT,
                    title TEXT,
                    started_at TEXT NOT NULL,
                    updated_at TEXT NOT NULL
                );
                CREATE TABLE events (
                    id INTEGER PRIMARY KEY AUTOINCREMENT,
                    session_id TEXT NOT NULL,
                    external_id TEXT NOT NULL UNIQUE,
                    seq INTEGER NOT NULL,
                    timestamp TEXT NOT NULL,
                    role TEXT NOT NULL,
                    event_type TEXT NOT NULL,
                    tool_name TEXT,
                    content TEXT NOT NULL,
                    content_size INTEGER NOT NULL,
                    truncated INTEGER NOT NULL DEFAULT 0,
                    source_file TEXT,
                    source_line INTEGER,
                    metadata_json TEXT
                );
                CREATE TABLE ingest_cursors (
                    file_path TEXT PRIMARY KEY,
                    source_agent TEXT NOT NULL,
                    session_id TEXT,
                    byte_offset INTEGER NOT NULL,
                    line_number INTEGER NOT NULL,
                    file_mtime_ms INTEGER NOT NULL,
                    file_size INTEGER NOT NULL,
                    updated_at TEXT NOT NULL
                );
                CREATE TABLE excluded_sessions (
                    session_id TEXT PRIMARY KEY,
                    reason TEXT,
                    excluded_at TEXT NOT NULL
                );
                PRAGMA user_version = 1;
                ",
            )
            .unwrap();
        }

        let storage = Storage::open(&db_path).unwrap();
        let version: i32 = storage
            .conn()
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .unwrap();
        assert!(version >= 2);

        let summary = storage.usage_summary("all").unwrap();
        assert_eq!(summary.total_calls, 0);
    }

    #[test]
    fn usage_summary_empty_and_unmatched_followup_never_corrupts_mrr() {
        let storage = seed_storage();

        let empty = storage.usage_summary("7d").unwrap();
        assert_eq!(empty.total_calls, 0);
        assert_eq!(empty.zero_result_rate, 0.0);
        assert_eq!(empty.follow_up_rate, 0.0);
        assert!(empty.follow_up_mrr.is_none());

        let res = storage
            .search_with_meta(&SearchQuery {
                query: "SQLite".into(),
                limit: 5,
                ..Default::default()
            })
            .unwrap();
        storage
            .record_search_usage("mcp", TOOL_SEARCH_MEMORY, "SQLite", &res, 5)
            .unwrap();
        storage
            .record_followup_usage("mcp", TOOL_GET_EVENT_DETAIL, &[9999], 0, 2)
            .unwrap();

        let summary = storage.usage_summary("7d").unwrap();
        assert_eq!(summary.total_calls, 2);
        assert_eq!(summary.search_calls, 1);
        assert_eq!(summary.followed_up_searches, 0);
        assert!(summary.follow_up_mrr.is_none());

        assert_eq!(parse_since_seconds("  7D ").unwrap(), Some(7 * 86_400));
        assert!(parse_since_seconds("   ").is_err());
        assert!(parse_since_seconds("0").is_err());
        assert!(parse_since_seconds("0h").is_err());
        assert!(parse_since_seconds("0m").is_err());
        assert!(parse_since_seconds("7x").is_err());
        assert!(parse_since_seconds("106751991167301d").is_err());
        assert!(parse_since_seconds("999999999999999999999999d").is_err());
    }

    #[test]
    fn usage_summary_picks_best_followup_rank_and_handles_window_edges() {
        let storage = seed_storage();
        let res = storage
            .search_with_meta(&SearchQuery {
                query: "SQLite".into(),
                limit: 5,
                ..Default::default()
            })
            .unwrap();
        assert_eq!(res.hits.len(), 2);
        let first_id = res.hits[0].event_id;
        let second_id = res.hits[1].event_id;

        // First search followed up twice: rank 1 then rank 0 -> best rank is 0 (RR = 1.0).
        storage
            .record_search_usage("mcp", TOOL_SEARCH_MEMORY, "SQLite", &res, 10)
            .unwrap();
        storage
            .record_followup_usage("mcp", TOOL_GET_EVENT_DETAIL, &[second_id], 1, 2)
            .unwrap();
        let many_targets = [9001, 9002, 9003, 9004, 9005, 9006, 9007, 9008, first_id];
        storage
            .record_followup_usage("mcp", TOOL_GET_EVENT_DETAIL, &many_targets, 1, 3)
            .unwrap();

        // Second search followed up at rank 1 (RR = 0.5) -> average MRR = (1.0 + 0.5) / 2 = 0.75.
        let s2 = storage
            .record_search_usage("cli", CLI_TOOL_SEARCH, "WAL", &res, 20)
            .unwrap();
        storage
            .record_followup_usage("cli", TOOL_GET_EVENT_DETAIL, &[second_id], 1, 5)
            .unwrap();

        // Search whose timestamp falls outside a 1d window must not be counted even if follow-up is inside.
        let old_s = storage
            .record_search_usage("mcp", TOOL_SEARCH_MEMORY, "old", &res, 10)
            .unwrap();
        storage
            .record_followup_usage("mcp", TOOL_GET_EVENT_DETAIL, &[first_id], 1, 2)
            .unwrap();
        storage
            .conn()
            .execute(
                "UPDATE usage_log SET ts = '2020-01-01T00:00:00Z' WHERE id = ?1",
                [old_s],
            )
            .unwrap();

        let summary_1d = storage.usage_summary("1d").unwrap();
        assert_eq!(summary_1d.search_calls, 2);
        assert_eq!(summary_1d.followed_up_searches, 2);
        assert!((summary_1d.follow_up_rate - 1.0).abs() < 1e-6);
        assert!((summary_1d.follow_up_mrr.unwrap() - 0.75).abs() < 1e-6);

        // Huge duration that makes SQLite strftime return NULL still includes all rows.
        let summary_huge = storage.usage_summary("5000000d").unwrap();
        assert_eq!(summary_huge.search_calls, 3);
        assert_eq!(summary_huge.followed_up_searches, 3);
        let _ = s2;
    }

    #[test]
    fn followup_links_only_same_caller_agent() {
        let storage = seed_storage();
        let res = storage
            .search_with_meta(&SearchQuery {
                query: "SQLite".into(),
                limit: 5,
                ..Default::default()
            })
            .unwrap();
        let first_id = res.hits[0].event_id;

        let search_id = storage
            .record_search_usage("mcp", TOOL_SEARCH_MEMORY, "SQLite", &res, 10)
            .unwrap();

        let cross_followup_id = storage
            .record_followup_usage("cli", TOOL_GET_EVENT_DETAIL, &[first_id], 1, 2)
            .unwrap();
        let cross_link: Option<i64> = storage
            .conn()
            .query_row(
                "SELECT linked_search_id FROM usage_log WHERE id = ?1",
                [cross_followup_id],
                |r| r.get(0),
            )
            .unwrap();
        assert!(cross_link.is_none());

        let summary_before = storage.usage_summary("7d").unwrap();
        assert_eq!(summary_before.followed_up_searches, 0);

        let same_followup_id = storage
            .record_followup_usage("mcp", TOOL_GET_EVENT_DETAIL, &[first_id], 1, 3)
            .unwrap();
        let same_link: Option<i64> = storage
            .conn()
            .query_row(
                "SELECT linked_search_id FROM usage_log WHERE id = ?1",
                [same_followup_id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(same_link, Some(search_id));

        let summary_after = storage.usage_summary("7d").unwrap();
        assert_eq!(summary_after.followed_up_searches, 1);
    }
}
