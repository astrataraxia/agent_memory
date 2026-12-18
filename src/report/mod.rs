use crate::domain::{
    CuratedMemoryKind, CuratedMemoryRecord, CuratedMemoryStatus, CurationKind, DbStats,
    RecallQuery, UsageSummary, CLI_TOOL_SEARCH, TOOL_SEARCH_MEMORY,
};
use crate::storage::usage::parse_since_seconds;
use crate::storage::Storage;
use anyhow::Result;
use rusqlite::{params, types::Value};
use serde::Serialize;
use std::collections::BTreeMap;

const TEMPLATE_HTML: &str = include_str!("template.html");
const REPORT_DATA_PLACEHOLDER: &str = "__AGENT_MEMORY_REPORT_JSON__";
const MAX_CONTENT_PREVIEW_CHARS: usize = 600;

#[derive(Debug, Clone)]
pub struct ReportOptions {
    pub since: String,
    pub curated_limit: usize,
    pub session_limit: usize,
    pub query_limit: usize,
    pub include_subagents: bool,
}

impl Default for ReportOptions {
    fn default() -> Self {
        Self {
            since: "30d".to_string(),
            curated_limit: 100,
            session_limit: 50,
            query_limit: 50,
            include_subagents: false,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct EventBreakdownRow {
    pub role: String,
    pub event_type: String,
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
    pub curated: i64,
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
pub struct CuratedItemRow {
    pub event_id: i64,
    pub session_id: String,
    pub session_title: Option<String>,
    pub project_path: Option<String>,
    pub timestamp: String,
    pub role: String,
    pub kind: String,
    pub confidence: f64,
    pub worth_saving_prob: f64,
    pub model_name: String,
    pub content: String,
    pub truncated: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct SessionReportRow {
    pub session_id: String,
    pub source_agent: String,
    pub session_kind: String,
    pub parent_session_id: Option<String>,
    pub project_path: Option<String>,
    pub title: Option<String>,
    pub started_at: String,
    pub updated_at: String,
    pub event_count: i64,
    pub curated_count: i64,
    pub subagent_count: i64,
}

#[derive(Debug, Clone, Serialize)]
pub struct ReportData {
    pub generated_at: String,
    pub since: String,
    pub stats: DbStats,
    pub usage: UsageSummary,
    pub curation_counts: BTreeMap<String, i64>,
    pub uncurated_messages: i64,
    pub event_breakdown: Vec<EventBreakdownRow>,
    pub daily_activity: Vec<DailyActivityRow>,
    pub projects: Vec<ProjectStatRow>,
    pub top_queries: Vec<QueryStatRow>,
    pub zero_result_queries: Vec<ZeroResultQueryRow>,
    pub recent_usage: Vec<RecentUsageRow>,
    pub curated_items: Vec<CuratedItemRow>,
    pub curated_memory_counts: BTreeMap<String, i64>,
    pub curated_memories: Vec<CuratedMemoryRecord>,
    pub sessions: Vec<SessionReportRow>,
}

pub fn build_report(storage: &Storage, opts: &ReportOptions) -> Result<ReportData> {
    let generated_at: String =
        storage
            .conn()
            .query_row("SELECT strftime('%Y-%m-%dT%H:%M:%SZ', 'now')", [], |r| {
                r.get(0)
            })?;
    let stats = storage.stats()?;
    let usage = storage.usage_summary(&opts.since)?;

    let raw_curation_counts = storage.curation_counts()?;
    let mut curation_counts = BTreeMap::new();
    for kind in CurationKind::ALL {
        curation_counts.insert(
            kind.as_str().to_string(),
            raw_curation_counts.get(&kind).copied().unwrap_or(0),
        );
    }

    let uncurated_messages: i64 = storage.conn().query_row(
        "SELECT COUNT(*)
         FROM events e
         LEFT JOIN event_curation ec ON ec.event_id = e.id
         WHERE ec.event_id IS NULL
           AND e.event_type = 'message'
           AND LENGTH(TRIM(e.content)) >= 4",
        [],
        |r| r.get(0),
    )?;

    let event_breakdown = query_event_breakdown(storage)?;
    let daily_activity = query_daily_activity(storage, 30)?;
    let projects = query_projects(storage)?;

    let since_secs = parse_since_seconds(&opts.since)?;
    let top_queries = query_top_queries(storage, since_secs, opts.query_limit)?;
    let zero_result_queries = query_zero_result_queries(storage, since_secs, opts.query_limit)?;
    let recent_usage = query_recent_usage(storage, since_secs, opts.query_limit)?;
    let curated_items = query_curated_items(storage, opts.curated_limit)?;
    let (curated_memory_counts, curated_memories) = query_curated_memories_report(storage)?;
    let sessions = query_sessions(storage, opts.session_limit, opts.include_subagents)?;

    Ok(ReportData {
        generated_at,
        since: opts.since.clone(),
        stats,
        usage,
        curation_counts,
        uncurated_messages,
        event_breakdown,
        daily_activity,
        projects,
        top_queries,
        zero_result_queries,
        recent_usage,
        curated_items,
        curated_memory_counts,
        curated_memories,
        sessions,
    })
}

pub fn render_html(data: &ReportData) -> Result<String> {
    let json = serde_json::to_string(data)?;
    // Prevent premature closing of <script> tags and HTML comment hazards inside inline JSON.
    let safe_json = json
        .replace("</", "<\\/")
        .replace("<!--", "<\\!--")
        .replace('\u{2028}', "\\u2028")
        .replace('\u{2029}', "\\u2029");
    Ok(TEMPLATE_HTML.replace(REPORT_DATA_PLACEHOLDER, &safe_json))
}

fn query_event_breakdown(storage: &Storage) -> Result<Vec<EventBreakdownRow>> {
    let mut stmt = storage.conn().prepare(
        "SELECT role, event_type, COUNT(*) AS cnt, COALESCE(SUM(content_size), 0) AS bytes
         FROM events
         GROUP BY role, event_type
         ORDER BY cnt DESC",
    )?;
    let rows = stmt
        .query_map([], |row| {
            Ok(EventBreakdownRow {
                role: row.get(0)?,
                event_type: row.get(1)?,
                count: row.get(2)?,
                total_bytes: row.get(3)?,
            })
        })?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    Ok(rows)
}

fn query_daily_activity(storage: &Storage, days: i64) -> Result<Vec<DailyActivityRow>> {
    let mut by_day: BTreeMap<String, (i64, i64)> = BTreeMap::new();

    {
        let mut stmt = storage.conn().prepare(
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
        let mut stmt = storage.conn().prepare(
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

    // Keep at most the latest `days` entries in chronological order.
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

fn query_projects(storage: &Storage) -> Result<Vec<ProjectStatRow>> {
    let mut stmt = storage.conn().prepare(
        "SELECT COALESCE(NULLIF(TRIM(s.project_path), ''), '(unassigned)') AS proj,
                COUNT(DISTINCT s.session_id) AS sessions,
                COUNT(e.id) AS events,
                COUNT(CASE WHEN ec.kind IS NOT NULL AND ec.kind != 'noise' THEN 1 END) AS curated,
                MAX(s.updated_at) AS last_updated
         FROM sessions s
         LEFT JOIN events e ON e.session_id = s.session_id
         LEFT JOIN event_curation ec ON ec.event_id = e.id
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
                curated: row.get(3)?,
                last_updated: row.get::<_, Option<String>>(4)?.unwrap_or_default(),
            })
        })?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    Ok(rows)
}

fn query_top_queries(
    storage: &Storage,
    since_secs: Option<i64>,
    limit: usize,
) -> Result<Vec<QueryStatRow>> {
    let (time_filter, bind_time): (&str, Option<Value>) = match since_secs {
        Some(secs) => (
            "AND ts >= strftime('%Y-%m-%dT%H:%M:%SZ', 'now', ?2)",
            Some(Value::Text(format!("-{} seconds", secs))),
        ),
        None => ("", None),
    };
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
    let mut stmt = storage.conn().prepare(&sql)?;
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

fn query_zero_result_queries(
    storage: &Storage,
    since_secs: Option<i64>,
    limit: usize,
) -> Result<Vec<ZeroResultQueryRow>> {
    let (time_filter, bind_time): (&str, Option<Value>) = match since_secs {
        Some(secs) => (
            "AND ts >= strftime('%Y-%m-%dT%H:%M:%SZ', 'now', ?2)",
            Some(Value::Text(format!("-{} seconds", secs))),
        ),
        None => ("", None),
    };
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
    let mut stmt = storage.conn().prepare(&sql)?;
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

fn query_recent_usage(
    storage: &Storage,
    since_secs: Option<i64>,
    limit: usize,
) -> Result<Vec<RecentUsageRow>> {
    let (time_filter, bind_time): (&str, Option<Value>) = match since_secs {
        Some(secs) => (
            "WHERE u.ts >= strftime('%Y-%m-%dT%H:%M:%SZ', 'now', ?2)",
            Some(Value::Text(format!("-{} seconds", secs))),
        ),
        None => ("", None),
    };
    let sql = format!(
        "SELECT u.id, u.ts, u.caller_agent, u.tool_name, u.query, u.result_count, u.latency_ms,
                EXISTS(SELECT 1 FROM usage_log f WHERE f.linked_search_id = u.id) AS followed_up
         FROM usage_log u
         {}
         ORDER BY u.id DESC
         LIMIT ?1",
        time_filter
    );
    let mut stmt = storage.conn().prepare(&sql)?;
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

fn query_curated_items(storage: &Storage, limit: usize) -> Result<Vec<CuratedItemRow>> {
    let mut stmt = storage.conn().prepare(
        "SELECT e.id, e.session_id, s.title, s.project_path, e.timestamp, e.role,
                ec.kind, ec.confidence, ec.worth_saving_prob, ec.model_name, e.content
         FROM event_curation ec
         JOIN events e ON e.id = ec.event_id
         JOIN sessions s ON s.session_id = e.session_id
         ORDER BY (ec.kind = 'noise') ASC, e.timestamp DESC, e.id DESC
         LIMIT ?1",
    )?;
    let rows = stmt
        .query_map([limit as i64], |row| {
            let raw_content: String = row.get(10)?;
            let (content, truncated) = truncate_chars(&raw_content, MAX_CONTENT_PREVIEW_CHARS);
            Ok(CuratedItemRow {
                event_id: row.get(0)?,
                session_id: row.get(1)?,
                session_title: row.get(2)?,
                project_path: row.get(3)?,
                timestamp: row.get(4)?,
                role: row.get(5)?,
                kind: row.get(6)?,
                confidence: row.get(7)?,
                worth_saving_prob: row.get(8)?,
                model_name: row.get(9)?,
                content,
                truncated,
            })
        })?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    Ok(rows)
}

fn query_sessions(
    storage: &Storage,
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
                (SELECT COUNT(*) FROM events e
                   JOIN event_curation ec ON ec.event_id = e.id
                  WHERE e.session_id = s.session_id AND ec.kind != 'noise') AS curated_count,
                (SELECT COUNT(*) FROM sessions sub
                  WHERE sub.parent_session_id = s.session_id) AS subagent_count
         FROM sessions s
         {}
         ORDER BY s.updated_at DESC
         LIMIT ?1",
        where_clause
    );
    let mut stmt = storage.conn().prepare(&sql)?;
    let rows = stmt
        .query_map([limit as i64], |row| {
            Ok(SessionReportRow {
                session_id: row.get(0)?,
                source_agent: row.get(1)?,
                session_kind: row.get(2)?,
                parent_session_id: row.get(3)?,
                project_path: row.get(4)?,
                title: row.get(5)?,
                started_at: row.get(6)?,
                updated_at: row.get(7)?,
                event_count: row.get(8)?,
                curated_count: row.get(9)?,
                subagent_count: row.get(10)?,
            })
        })?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    Ok(rows)
}

fn query_curated_memories_report(
    storage: &Storage,
) -> Result<(BTreeMap<String, i64>, Vec<CuratedMemoryRecord>)> {
    let mut counts = BTreeMap::new();
    for kind in CuratedMemoryKind::ALL {
        counts.insert(kind.as_str().to_string(), 0);
    }

    let mut records = storage.recall_memories(&RecallQuery {
        status: Some(CuratedMemoryStatus::Active),
        include_global: true,
        record_recall: false,
        limit: 100,
        ..Default::default()
    })?;

    for rec in &records {
        *counts.entry(rec.kind.as_str().to_string()).or_insert(0) += 1;
    }

    let superseded = storage.recall_memories(&RecallQuery {
        status: Some(CuratedMemoryStatus::Superseded),
        include_global: true,
        record_recall: false,
        limit: 50,
        ..Default::default()
    })?;
    records.extend(superseded);

    Ok((counts, records))
}

fn truncate_chars(s: &str, max_chars: usize) -> (String, bool) {
    let mut iter = s.chars();
    let taken: String = iter.by_ref().take(max_chars).collect();
    if iter.next().is_some() {
        (format!("{}…", taken.trim_end()), true)
    } else {
        (taken, false)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::decision::CurationPrediction;
    use crate::domain::{EventInput, EventType, Role, SessionKind, SessionRecord};

    #[test]
    fn build_and_render_report_escapes_script_tags_and_aggregates_metrics() {
        let mut storage = Storage::open_in_memory().unwrap();
        let session = SessionRecord {
            session_id: "sess-rpt-1".into(),
            source_agent: "antigravity".into(),
            session_kind: Some(SessionKind::User),
            parent_session_id: None,
            project_path: Some("/repo/agent_memory".into()),
            title: Some("Report </script> test".into()),
            started_at: "2026-12-16T10:00:00Z".into(),
            updated_at: "2026-12-16T10:05:00Z".into(),
        };
        let events = [EventInput {
            session_id: "sess-rpt-1".into(),
            external_id: "ext-rpt-1".into(),
            seq: 0,
            timestamp: "2026-12-16T10:01:00Z".into(),
            role: Role::User,
            event_type: EventType::Message,
            tool_name: None,
            content: "앞으로 패키지 매니저는 uv로 통일하자 </script><script>alert(1)</script>"
                .into(),
            content_size: 80,
            truncated: false,
            source_file: None,
            source_line: None,
            source_byte_offset: None,
            metadata_json: None,
        }];
        storage.write_batch(Some(&session), &events, None).unwrap();

        let uncurated = storage.list_uncurated_events(10, true).unwrap();
        let event_id = uncurated[0].0;
        storage
            .upsert_event_curation(
                event_id,
                &CurationPrediction {
                    kind: CurationKind::Preference,
                    confidence: 0.94,
                    worth_saving_prob: 0.96,
                    worth_saving: true,
                    probs: BTreeMap::new(),
                },
                "test-model",
            )
            .unwrap();

        storage
            .record_search_usage("antigravity", TOOL_SEARCH_MEMORY, "uv", &[], false, 12)
            .unwrap();

        storage
            .remember_memory(&crate::domain::CuratedMemoryInput {
                kind: CuratedMemoryKind::Pattern,
                project_path: Some("/repo/agent_memory".into()),
                topic_key: Some("workflow/uv".into()),
                title: "Use uv for Python".into(),
                summary: "Standardize on uv for Python tooling".into(),
                details: None,
                tags: vec!["python".into()],
                source_session_id: Some("sess-rpt-1".into()),
                source_event_ids: vec![event_id],
            })
            .unwrap();

        let data = build_report(&storage, &ReportOptions::default()).unwrap();
        assert_eq!(data.stats.session_count, 1);
        assert_eq!(data.stats.event_count, 1);
        assert_eq!(data.curation_counts.get("preference"), Some(&1));
        assert_eq!(data.curated_items.len(), 1);
        assert_eq!(data.curated_memory_counts.get("pattern"), Some(&1));
        assert_eq!(data.curated_memories.len(), 1);
        assert_eq!(data.zero_result_queries.len(), 1);
        assert_eq!(data.zero_result_queries[0].query, "uv");
        assert_eq!(data.sessions.len(), 1);

        let html = render_html(&data).unwrap();
        assert!(html.contains("<!DOCTYPE html>"));
        assert!(html.contains("agent-memory"));
        assert!(!html.contains("</script><script>alert(1)</script>"));
        assert!(html.contains("<\\/script>"));
    }
}
