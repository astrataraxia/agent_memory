use crate::domain::{
    AgentUsageCount, SearchHit, ToolUsageCount, UsageCandidateFeature, UsageSummary,
    CLI_TOOL_SEARCH, TOOL_SEARCH_MEMORY,
};
use crate::storage::Storage;
use anyhow::{anyhow, Result};
use rusqlite::{params, types::Value};
use std::collections::{HashMap, HashSet};

const MAX_LOGGED_CANDIDATES: usize = 50;

/// Parses a relative time window such as `"7d"`, `"24h"`, `"30m"`, `"7"`, or `"all"`.
/// Returns `Ok(None)` for `"all"`, or `Ok(Some(seconds))` for bounded windows.
pub fn parse_since_seconds(spec: &str) -> Result<Option<i64>> {
    let trimmed = spec.trim().to_ascii_lowercase();
    if trimmed.is_empty() {
        return Err(anyhow!(
            "--since cannot be empty (use e.g. 7d, 24h, 30m, or all)"
        ));
    }
    if trimmed == "all" {
        return Ok(None);
    }

    let (num_part, multiplier) = if let Some(n) = trimmed.strip_suffix('d') {
        (n, 86_400_i64)
    } else if let Some(n) = trimmed.strip_suffix('h') {
        (n, 3_600_i64)
    } else if let Some(n) = trimmed.strip_suffix('m') {
        (n, 60_i64)
    } else {
        (trimmed.as_str(), 86_400_i64)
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

impl Storage {
    /// Records a search invocation along with compact candidate feature snapshots
    /// (never storing result body text or snippets).
    pub fn record_search_usage(
        &self,
        caller_agent: &str,
        tool_name: &str,
        query: &str,
        hits: &[SearchHit],
        relaxed_or: bool,
        latency_ms: u64,
    ) -> Result<i64> {
        let features: Vec<UsageCandidateFeature> = hits
            .iter()
            .take(MAX_LOGGED_CANDIDATES)
            .enumerate()
            .map(|(rank, h)| UsageCandidateFeature {
                event_id: h.event_id,
                rank,
                score: h.score,
                bm25: h.raw_bm25,
                role: h.role.clone(),
                event_type: h.event_type.clone(),
                age_days: h.age_days,
                project_match: h.project_matched,
            })
            .collect();

        let candidates_json = serde_json::to_string(&features)?;
        let latency_i64 = i64::try_from(latency_ms).unwrap_or(i64::MAX);
        let result_count = hits.len() as i64;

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
                i64::from(relaxed_or),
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
        let target_set: HashSet<i64> = target_event_ids.iter().copied().collect();
        let linked_search_id = if target_set.is_empty() {
            None
        } else {
            self.find_recent_matching_search(&target_set)?
        };

        let target_json = serde_json::to_string(target_event_ids)?;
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
                result_count as i64,
                latency_i64,
                target_json,
                linked_search_id
            ],
        )?;

        Ok(self.conn().last_insert_rowid())
    }

    /// Records a non-search, non-followup tool call (e.g. `list_recent_sessions`).
    pub fn record_other_usage(
        &self,
        caller_agent: &str,
        tool_name: &str,
        result_count: usize,
        latency_ms: u64,
    ) -> Result<i64> {
        let latency_i64 = i64::try_from(latency_ms).unwrap_or(i64::MAX);
        self.conn().execute(
            "INSERT INTO usage_log (
                ts, caller_agent, tool_name, result_count, latency_ms
             ) VALUES (
                strftime('%Y-%m-%dT%H:%M:%SZ', 'now'),
                ?1, ?2, ?3, ?4
             )",
            params![caller_agent, tool_name, result_count as i64, latency_i64],
        )?;
        Ok(self.conn().last_insert_rowid())
    }

    fn find_recent_matching_search(&self, target_ids: &HashSet<i64>) -> Result<Option<i64>> {
        let mut stmt = self.conn().prepare(
            "SELECT id, candidates_json
             FROM usage_log
             WHERE tool_name IN ('search_memory', 'cli_search')
               AND ts >= strftime('%Y-%m-%dT%H:%M:%SZ', 'now', '-10 minutes')
               AND candidates_json IS NOT NULL
             ORDER BY id DESC
             LIMIT 20",
        )?;

        let mut rows = stmt.query([])?;
        while let Some(row) = rows.next()? {
            let search_id: i64 = row.get(0)?;
            let raw_json: String = row.get(1)?;
            if let Ok(cands) = serde_json::from_str::<Vec<UsageCandidateFeature>>(&raw_json) {
                if cands.iter().any(|c| target_ids.contains(&c.event_id)) {
                    return Ok(Some(search_id));
                }
            }
        }

        Ok(None)
    }

    /// Aggregates local usage metrics and implicit follow-up quality over `since_spec`.
    pub fn usage_summary(&self, since_spec: &str) -> Result<UsageSummary> {
        let since_secs = parse_since_seconds(since_spec)?;
        let (where_clause, bind_param): (&str, Option<Value>) = match since_secs {
            Some(secs) => (
                "WHERE ts >= strftime('%Y-%m-%dT%H:%M:%SZ', 'now', ?1)",
                Some(Value::Text(format!("-{} seconds", secs))),
            ),
            None => ("", None),
        };

        let sql = format!(
            "SELECT id, caller_agent, tool_name, query, result_count, latency_ms,
                    candidates_json, target_event_ids, linked_search_id
             FROM usage_log
             {}
             ORDER BY id ASC",
            where_clause
        );

        let mut stmt = self.conn().prepare(&sql)?;
        let rows = match &bind_param {
            Some(p) => stmt.query([p]),
            None => stmt.query([]),
        }?;

        let mut total_calls: i64 = 0;
        let mut total_latency_ms: i64 = 0;
        let mut tool_counts: HashMap<String, i64> = HashMap::new();
        let mut agent_counts: HashMap<String, i64> = HashMap::new();

        let mut search_calls: i64 = 0;
        let mut zero_result_searches: i64 = 0;
        let mut seen_queries: HashSet<String> = HashSet::new();
        let mut repeated_queries: i64 = 0;
        let mut search_candidates: HashMap<i64, HashMap<i64, usize>> = HashMap::new();
        let mut best_followup_rank: HashMap<i64, usize> = HashMap::new();

        let mut rows = rows;
        while let Some(row) = rows.next()? {
            let id: i64 = row.get(0)?;
            let caller_agent: String = row.get(1)?;
            let tool_name: String = row.get(2)?;
            let query: Option<String> = row.get(3)?;
            let result_count: i64 = row.get(4)?;
            let latency_ms: i64 = row.get(5)?;
            let candidates_json: Option<String> = row.get(6)?;
            let target_event_ids_json: Option<String> = row.get(7)?;
            let linked_search_id: Option<i64> = row.get(8)?;

            total_calls += 1;
            total_latency_ms += latency_ms;
            *tool_counts.entry(tool_name.clone()).or_insert(0) += 1;
            *agent_counts.entry(caller_agent).or_insert(0) += 1;

            if matches!(tool_name.as_str(), TOOL_SEARCH_MEMORY | CLI_TOOL_SEARCH) {
                search_calls += 1;
                if result_count == 0 {
                    zero_result_searches += 1;
                }
                if let Some(q) = query {
                    let norm = q.trim().to_ascii_lowercase();
                    if !norm.is_empty() && !seen_queries.insert(norm) {
                        repeated_queries += 1;
                    }
                }
                if let Some(raw) = candidates_json {
                    if let Ok(cands) = serde_json::from_str::<Vec<UsageCandidateFeature>>(&raw) {
                        let rank_map = cands.into_iter().map(|c| (c.event_id, c.rank)).collect();
                        search_candidates.insert(id, rank_map);
                    }
                }
            }

            if let Some(search_id) = linked_search_id {
                if let Some(rank_map) = search_candidates.get(&search_id) {
                    if let Some(raw_targets) = target_event_ids_json {
                        if let Ok(targets) = serde_json::from_str::<Vec<i64>>(&raw_targets) {
                            let min_rank = targets
                                .iter()
                                .filter_map(|tid| rank_map.get(tid).copied())
                                .min();
                            if let Some(rank) = min_rank {
                                best_followup_rank
                                    .entry(search_id)
                                    .and_modify(|prev| *prev = (*prev).min(rank))
                                    .or_insert(rank);
                            }
                        }
                    }
                }
            }
        }

        let followed_up_searches = best_followup_rank.len() as i64;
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
        let follow_up_mrr = if followed_up_searches > 0 {
            let sum: f64 = best_followup_rank
                .values()
                .map(|&r| 1.0 / (r as f64 + 1.0))
                .sum();
            Some(sum / followed_up_searches as f64)
        } else {
            None
        };
        let avg_latency_ms = if total_calls > 0 {
            total_latency_ms as f64 / total_calls as f64
        } else {
            0.0
        };

        let mut calls_by_tool: Vec<ToolUsageCount> = tool_counts
            .into_iter()
            .map(|(tool_name, calls)| ToolUsageCount { tool_name, calls })
            .collect();
        calls_by_tool.sort_by(|a, b| b.calls.cmp(&a.calls).then(a.tool_name.cmp(&b.tool_name)));

        let mut calls_by_agent: Vec<AgentUsageCount> = agent_counts
            .into_iter()
            .map(|(caller_agent, calls)| AgentUsageCount {
                caller_agent,
                calls,
            })
            .collect();
        calls_by_agent.sort_by(|a, b| {
            b.calls
                .cmp(&a.calls)
                .then(a.caller_agent.cmp(&b.caller_agent))
        });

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
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::{EventInput, EventType, Role, SearchQuery, SessionKind, SessionRecord};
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
            .record_search_usage(
                "mcp",
                "search_memory",
                "SQLite",
                &res.hits,
                res.relaxed_or,
                12,
            )
            .unwrap();

        // Privacy check: candidates_json must not contain event content/snippet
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

        // Follow up on rank-1 hit (index 1 -> MRR contribution 0.5)
        let second_id = res.hits[1].event_id;
        storage
            .record_followup_usage("mcp", "get_event_detail", &[second_id], 1, 4)
            .unwrap();

        // Zero-result search + repeated query
        storage
            .record_search_usage("mcp", "search_memory", "nonexistent_xyz", &[], false, 3)
            .unwrap();
        storage
            .record_search_usage("mcp", "search_memory", " sqlite ", &res.hits, false, 8)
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

        // Empty usage_log -> zero rates, no NaN, follow_up_mrr is None
        let empty = storage.usage_summary("7d").unwrap();
        assert_eq!(empty.total_calls, 0);
        assert_eq!(empty.zero_result_rate, 0.0);
        assert_eq!(empty.follow_up_rate, 0.0);
        assert!(empty.follow_up_mrr.is_none());

        // Search returns events [1, 2], but follow-up accesses unrelated event_id 9999
        let res = storage
            .search_with_meta(&SearchQuery {
                query: "SQLite".into(),
                limit: 5,
                ..Default::default()
            })
            .unwrap();
        storage
            .record_search_usage("mcp", "search_memory", "SQLite", &res.hits, false, 5)
            .unwrap();
        storage
            .record_followup_usage("mcp", "get_event_detail", &[9999], 0, 2)
            .unwrap();

        let summary = storage.usage_summary("7d").unwrap();
        assert_eq!(summary.total_calls, 2);
        assert_eq!(summary.search_calls, 1);
        assert_eq!(summary.followed_up_searches, 0);
        assert!(summary.follow_up_mrr.is_none());

        // Extra parse_since_seconds edge cases (whitespace, uppercase, overflow, bad unit)
        assert_eq!(parse_since_seconds("  7D ").unwrap(), Some(7 * 86_400));
        assert!(parse_since_seconds("7x").is_err());
        assert!(parse_since_seconds("999999999999999999999999d").is_err());
    }
}
