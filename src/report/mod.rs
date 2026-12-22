use crate::domain::{DbStats, UsageSummary};
pub use crate::storage::report::{
    DailyActivityRow, EventBreakdownRow, ProjectStatRow, QueryStatRow, RecentUsageRow,
    SessionReportRow, ZeroResultQueryRow,
};
use crate::storage::usage::parse_since_seconds;
use crate::storage::Storage;
use anyhow::Result;
use serde::Serialize;

const TEMPLATE_HTML: &str = include_str!("template.html");
const REPORT_DATA_PLACEHOLDER: &str = "__AGENT_MEMORY_REPORT_JSON__";

#[derive(Debug, Clone)]
pub struct ReportOptions {
    pub since: String,
    pub session_limit: usize,
    pub query_limit: usize,
    pub include_subagents: bool,
}

impl Default for ReportOptions {
    fn default() -> Self {
        Self {
            since: "30d".to_string(),
            session_limit: 50,
            query_limit: 50,
            include_subagents: false,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct ReportData {
    pub generated_at: String,
    pub since: String,
    pub stats: DbStats,
    pub usage: UsageSummary,
    pub event_breakdown: Vec<EventBreakdownRow>,
    pub daily_activity: Vec<DailyActivityRow>,
    pub projects: Vec<ProjectStatRow>,
    pub top_queries: Vec<QueryStatRow>,
    pub zero_result_queries: Vec<ZeroResultQueryRow>,
    pub recent_usage: Vec<RecentUsageRow>,
    pub sessions: Vec<SessionReportRow>,
}

pub fn build_report(storage: &Storage, opts: &ReportOptions) -> Result<ReportData> {
    let generated_at = storage.utc_now_rfc3339()?;
    let stats = storage.stats()?;
    let usage = storage.usage_summary(&opts.since)?;

    let event_breakdown = storage.report_event_breakdown()?;
    let daily_activity = storage.report_daily_activity(30)?;
    let projects = storage.report_projects()?;

    let since_secs = parse_since_seconds(&opts.since)?;
    let top_queries = storage.report_top_queries(since_secs, opts.query_limit)?;
    let zero_result_queries = storage.report_zero_result_queries(since_secs, opts.query_limit)?;
    let recent_usage = storage.report_recent_usage(since_secs, opts.query_limit)?;
    let sessions = storage.report_sessions(opts.session_limit, opts.include_subagents)?;

    Ok(ReportData {
        generated_at,
        since: opts.since.clone(),
        stats,
        usage,
        event_breakdown,
        daily_activity,
        projects,
        top_queries,
        zero_result_queries,
        recent_usage,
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::{
        EventInput, EventType, Role, SearchResult, SessionKind, SessionRecord, TOOL_SEARCH_MEMORY,
    };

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

        let empty_res = SearchResult {
            hits: Vec::new(),
            relaxed_or: false,
            candidates: Vec::new(),
        };
        storage
            .record_search_usage("antigravity", TOOL_SEARCH_MEMORY, "uv", &empty_res, 12)
            .unwrap();

        let data = build_report(&storage, &ReportOptions::default()).unwrap();
        assert_eq!(data.stats.session_count, 1);
        assert_eq!(data.stats.event_count, 1);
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
