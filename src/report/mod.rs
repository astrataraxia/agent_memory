use crate::domain::{DbStats, UsageSummary};
pub use crate::storage::report::{
    DailyActivityRow, EventBreakdownRow, ProjectStatRow, QueryStatRow, RecentUsageRow,
    SessionReportRow, ZeroResultQueryRow,
};
use crate::storage::usage::parse_since_seconds;
use crate::storage::Storage;
use anyhow::Result;
use serde::Serialize;
use std::borrow::Cow;

pub const DEFAULT_REPORT_SINCE: &str = "30d";
pub const DEFAULT_REPORT_SESSION_LIMIT: usize = 50;
pub const DEFAULT_REPORT_QUERY_LIMIT: usize = 50;

const DAILY_ACTIVITY_DAYS: i64 = 30;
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
            since: DEFAULT_REPORT_SINCE.to_string(),
            session_limit: DEFAULT_REPORT_SESSION_LIMIT,
            query_limit: DEFAULT_REPORT_QUERY_LIMIT,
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
    let since_secs = parse_since_seconds(&opts.since)?;
    let generated_at = storage.utc_now_rfc3339()?;
    let stats = storage.stats()?;
    let usage = storage.usage_summary_with_since_secs(&opts.since, since_secs)?;

    let event_breakdown = storage.report_event_breakdown()?;
    let daily_activity = storage.report_daily_activity(DAILY_ACTIVITY_DAYS)?;
    let projects = storage.report_projects()?;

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

/// Escapes inline JSON for `<script type="application/json">` using only RFC 8259-valid
/// escape sequences (`\/` and `\uXXXX`) so `JSON.parse` always succeeds and HTML script
/// parsing cannot break out via `</script>`, `<!--`, `-->`, or JS line separators.
fn escape_json_for_script_tag(json: &str) -> Cow<'_, str> {
    const LINE_SEP: &[u8] = "\u{2028}".as_bytes();
    const PARA_SEP: &[u8] = "\u{2029}".as_bytes();

    let bytes = json.as_bytes();
    let mut out: Option<String> = None;
    let mut last = 0usize;
    let mut i = 0usize;

    while i < bytes.len() {
        let replacement = match bytes[i] {
            b'<' if bytes[i..].starts_with(b"</") => Some(("<\\/", 2)),
            b'<' if bytes[i..].starts_with(b"<!--") => Some(("\\u003c!--", 4)),
            b'-' if bytes[i..].starts_with(b"-->") => Some(("--\\u003e", 3)),
            0xE2 if bytes[i..].starts_with(LINE_SEP) => Some(("\\u2028", LINE_SEP.len())),
            0xE2 if bytes[i..].starts_with(PARA_SEP) => Some(("\\u2029", PARA_SEP.len())),
            _ => None,
        };

        if let Some((esc, len)) = replacement {
            let buf = out.get_or_insert_with(|| String::with_capacity(json.len() + 16));
            buf.push_str(&json[last..i]);
            buf.push_str(esc);
            i += len;
            last = i;
        } else {
            i += 1;
        }
    }

    match out {
        Some(mut buf) => {
            buf.push_str(&json[last..]);
            Cow::Owned(buf)
        }
        None => Cow::Borrowed(json),
    }
}

pub fn render_html(data: &ReportData) -> Result<String> {
    let json = serde_json::to_string(data)?;
    let safe_json = escape_json_for_script_tag(&json);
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
        let hazardous_title =
            "Report <!-- comment --> </script><script>alert(1)</script>\u{2028}\u{2029} test";
        let session = SessionRecord {
            session_id: "sess-rpt-1".into(),
            source_agent: "antigravity".into(),
            session_kind: Some(SessionKind::User),
            parent_session_id: None,
            project_path: Some("/repo/agent_memory".into()),
            title: Some(hazardous_title.into()),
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

        let open_tag = r#"<script id="report-data" type="application/json">"#;
        let start = html.find(open_tag).unwrap() + open_tag.len();
        let end = start + html[start..].find("</script>").unwrap();
        let embedded = &html[start..end];
        assert!(!embedded.contains("<!--"));
        assert!(!embedded.contains("-->"));
        assert!(!embedded.contains("</"));
        assert!(!embedded.contains('\u{2028}'));
        assert!(!embedded.contains('\u{2029}'));

        let parsed: serde_json::Value = serde_json::from_str(embedded).unwrap();
        assert_eq!(
            parsed["sessions"][0]["title"].as_str(),
            Some(hazardous_title)
        );

        let bad_opts = ReportOptions {
            since: "0d".into(),
            ..Default::default()
        };
        assert!(build_report(&storage, &bad_opts).is_err());
    }
}
