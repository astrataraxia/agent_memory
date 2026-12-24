use anyhow::{anyhow, Error};
use serde::{Deserialize, Serialize};
use std::fmt;
use std::str::FromStr;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionKind {
    User,
    Subagent,
}

impl SessionKind {
    pub const fn as_str(&self) -> &'static str {
        match self {
            SessionKind::User => "user",
            SessionKind::Subagent => "subagent",
        }
    }
}

impl fmt::Display for SessionKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for SessionKind {
    type Err = Error;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "user" => Ok(SessionKind::User),
            "subagent" => Ok(SessionKind::Subagent),
            other => Err(anyhow!(
                "invalid session_kind '{}'; expected 'user' or 'subagent'",
                other
            )),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    User,
    Assistant,
    Tool,
    System,
}

impl Role {
    pub const fn as_str(&self) -> &'static str {
        match self {
            Role::User => "user",
            Role::Assistant => "assistant",
            Role::Tool => "tool",
            Role::System => "system",
        }
    }
}

impl fmt::Display for Role {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for Role {
    type Err = Error;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "user" => Ok(Role::User),
            "assistant" => Ok(Role::Assistant),
            "tool" => Ok(Role::Tool),
            "system" => Ok(Role::System),
            other => Err(anyhow!(
                "invalid role '{}'; expected one of: user, assistant, tool, system",
                other
            )),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EventType {
    Message,
    Thinking,
    ToolCall,
    ToolResult,
}

impl EventType {
    pub const fn as_str(&self) -> &'static str {
        match self {
            EventType::Message => "message",
            EventType::Thinking => "thinking",
            EventType::ToolCall => "tool_call",
            EventType::ToolResult => "tool_result",
        }
    }
}

impl fmt::Display for EventType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for EventType {
    type Err = Error;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "message" => Ok(EventType::Message),
            "thinking" => Ok(EventType::Thinking),
            "tool_call" => Ok(EventType::ToolCall),
            "tool_result" => Ok(EventType::ToolResult),
            other => Err(anyhow!(
                "invalid event_type '{}'; expected one of: message, thinking, tool_call, tool_result",
                other
            )),
        }
    }
}

pub const TOOL_SEARCH_MEMORY: &str = "search_memory";
pub const TOOL_GET_SESSION_CONTEXT: &str = "get_session_context";
pub const TOOL_GET_EVENT_DETAIL: &str = "get_event_detail";
pub const TOOL_LIST_RECENT_SESSIONS: &str = "list_recent_sessions";
pub const TOOL_QUERY_SQL: &str = "query_sql";
pub const CLI_TOOL_SEARCH: &str = "cli_search";
pub const CLI_TOOL_CONTEXT: &str = "cli_context";
pub const CLI_TOOL_DETAIL: &str = "cli_detail";
pub const CLI_TOOL_SESSIONS: &str = "cli_sessions";
pub const CLI_TOOL_SQL: &str = "cli_sql";

// Shared query/tool defaults and bounds across CLI, MCP, and storage.
pub const DEFAULT_SEARCH_LIMIT: usize = 10;
pub const MAX_SEARCH_LIMIT: usize = 50;
pub const DEFAULT_MAX_PER_SESSION: usize = 2;
pub const MAX_PER_SESSION_CAP: usize = 50;

pub const DEFAULT_CONTEXT_BEFORE: usize = 3;
pub const DEFAULT_CONTEXT_AFTER: usize = 3;
pub const MAX_CONTEXT_WINDOW: usize = 30;
pub const DEFAULT_CONTEXT_MAX_CHARS: usize = 8_000;
pub const MIN_CONTEXT_CHARS: usize = 500;
pub const MAX_CONTEXT_CHARS: usize = 32_000;

pub const DEFAULT_DETAIL_LIMIT: usize = 8_000;
pub const MAX_DETAIL_LIMIT: usize = 64_000;

pub const DEFAULT_SESSIONS_LIMIT: usize = 10;
pub const MAX_SESSIONS_LIMIT: usize = 100;

pub const DEFAULT_SQL_MAX_ROWS: usize = 100;
pub const MAX_SQL_MAX_ROWS: usize = 500;
pub const DEFAULT_SQL_TIMEOUT_MS: u64 = 2_000;
pub const MIN_SQL_TIMEOUT_MS: u64 = 50;
pub const MAX_SQL_TIMEOUT_MS: u64 = 10_000;
pub const DEFAULT_SQL_MAX_CELL_CHARS: usize = 2_000;

pub const FTS_AUTO_OPTIMIZE_EVENTS: usize = 200;
pub const FTS_AUTO_OPTIMIZE_FILES: usize = 5;

// Shared framing markers between MCP output and ingest self-memory filtering.
pub const UNTRUSTED_DATA_OPEN_PREFIX: &str = "<<agent-memory-data ";
pub const UNTRUSTED_DATA_LEGACY_MARKER: &str = "[UNTRUSTED HISTORICAL DATA:";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionRecord {
    pub session_id: String,
    pub source_agent: String,
    pub session_kind: Option<SessionKind>,
    pub parent_session_id: Option<String>,
    pub project_path: Option<String>,
    pub title: Option<String>,
    pub started_at: String,
    pub updated_at: String,
}

#[derive(Debug, Clone)]
pub struct EventInput {
    pub session_id: String,
    pub external_id: String,
    pub seq: i64,
    pub timestamp: String,
    pub role: Role,
    pub event_type: EventType,
    pub tool_name: Option<String>,
    pub content: String,
    pub content_size: i64,
    pub truncated: bool,
    pub source_file: Option<String>,
    pub source_line: Option<i64>,
    pub source_byte_offset: Option<i64>,
    pub metadata_json: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EventRow {
    pub id: i64,
    pub session_id: String,
    pub source_agent: String,
    pub external_id: String,
    pub seq: i64,
    pub timestamp: String,
    pub role: Role,
    pub event_type: EventType,
    pub tool_name: Option<String>,
    pub content: String,
    pub content_size: i64,
    pub truncated: bool,
    pub source_file: Option<String>,
    pub source_line: Option<i64>,
    pub source_byte_offset: Option<i64>,
    pub metadata_json: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum SortOrder {
    #[default]
    Relevance,
    Recent,
}

impl FromStr for SortOrder {
    type Err = Error;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "relevance" => Ok(SortOrder::Relevance),
            "recent" => Ok(SortOrder::Recent),
            other => Err(anyhow!(
                "invalid sort '{}'; expected 'relevance' or 'recent'",
                other
            )),
        }
    }
}

#[derive(Debug, Clone)]
pub struct SearchQuery {
    pub query: String,
    pub source_agent: Option<String>,
    pub project: Option<String>,
    pub boost_project: Option<String>,
    pub session_ids: Option<Vec<String>>,
    pub role: Option<Role>,
    pub event_type: Option<EventType>,
    pub date_from: Option<String>,
    pub date_to: Option<String>,
    pub include_subagents: bool,
    pub max_per_session: Option<usize>,
    pub sort: SortOrder,
    pub offset: usize,
    pub limit: usize,
}

impl Default for SearchQuery {
    fn default() -> Self {
        Self {
            query: String::new(),
            source_agent: None,
            project: None,
            boost_project: None,
            session_ids: None,
            role: None,
            event_type: None,
            date_from: None,
            date_to: None,
            include_subagents: true,
            max_per_session: None,
            sort: SortOrder::default(),
            offset: 0,
            limit: 0,
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct ListSessionsQuery {
    pub project: Option<String>,
    pub source_agent: Option<String>,
    pub session_ids: Option<Vec<String>>,
    pub date_from: Option<String>,
    pub date_to: Option<String>,
    pub include_subagents: bool,
    pub offset: usize,
    pub limit: usize,
}

#[derive(Debug, Clone)]
pub struct SqlQueryOptions {
    pub max_rows: usize,
    pub timeout_ms: u64,
    pub max_cell_chars: usize,
}

impl Default for SqlQueryOptions {
    fn default() -> Self {
        Self {
            max_rows: DEFAULT_SQL_MAX_ROWS,
            timeout_ms: DEFAULT_SQL_TIMEOUT_MS,
            max_cell_chars: DEFAULT_SQL_MAX_CELL_CHARS,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SqlQueryResult {
    pub columns: Vec<String>,
    pub rows: Vec<Vec<serde_json::Value>>,
    pub row_count: usize,
    pub truncated: bool,
    pub elapsed_ms: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SearchHit {
    pub event_id: i64,
    pub session_id: String,
    pub source_agent: String,
    pub session_kind: SessionKind,
    pub parent_session_id: Option<String>,
    pub session_title: Option<String>,
    pub project_path: Option<String>,
    pub timestamp: String,
    pub role: Role,
    pub event_type: EventType,
    pub tool_name: Option<String>,
    pub snippet: String,
    pub content_size: i64,
    pub truncated: bool,
    pub score: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SearchResult {
    pub hits: Vec<SearchHit>,
    pub relaxed_or: bool,
    #[serde(skip)]
    pub candidates: Vec<UsageCandidateFeature>,
}

pub enum BatchDetailItem {
    Found(Box<EventDetailResult>),
    NotFound(i64),
}

pub fn estimate_tokens(content_size_bytes: i64) -> i64 {
    ((content_size_bytes.max(0) + 3) / 4).max(1)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn from_str_rejects_invalid_variants_and_estimate_tokens_handles_edges() {
        assert!("invalid".parse::<SessionKind>().is_err());
        assert!("invalid".parse::<Role>().is_err());
        assert!("invalid".parse::<EventType>().is_err());
        assert!("invalid".parse::<SortOrder>().is_err());

        assert_eq!(estimate_tokens(-100), 1);
        assert_eq!(estimate_tokens(0), 1);
        assert_eq!(estimate_tokens(1), 1);
        assert_eq!(estimate_tokens(4), 1);
        assert_eq!(estimate_tokens(5), 2);
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionSummary {
    pub session_id: String,
    pub source_agent: String,
    pub session_kind: SessionKind,
    pub parent_session_id: Option<String>,
    pub project_path: Option<String>,
    pub title: Option<String>,
    pub started_at: String,
    pub updated_at: String,
    pub event_count: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionContextResult {
    pub anchor_event_id: i64,
    pub session: SessionSummary,
    pub events: Vec<ContextEvent>,
    pub truncated_by_budget: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ContextEvent {
    pub id: i64,
    pub seq: i64,
    pub timestamp: String,
    pub role: Role,
    pub event_type: EventType,
    pub tool_name: Option<String>,
    pub content: String,
    pub is_anchor: bool,
    pub truncated: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EventDetailResult {
    pub id: i64,
    pub session_id: String,
    pub source_agent: String,
    pub seq: i64,
    pub timestamp: String,
    pub role: Role,
    pub event_type: EventType,
    pub tool_name: Option<String>,
    pub content: String,
    pub total_chars: usize,
    pub offset: usize,
    pub returned_chars: usize,
    pub has_more: bool,
    pub truncated_in_db: bool,
    pub loaded_from_source: bool,
    pub source_file: Option<String>,
    pub source_line: Option<i64>,
    pub metadata_json: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgentStat {
    pub source_agent: String,
    pub sessions: i64,
    pub events: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DbStats {
    pub db_path: String,
    pub db_size_bytes: u64,
    pub session_count: i64,
    pub event_count: i64,
    pub excluded_session_count: i64,
    pub cursor_count: i64,
    pub agents: Vec<AgentStat>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SyncReport {
    pub files_scanned: usize,
    pub files_synced: usize,
    pub events_inserted: usize,
    pub events_skipped: usize,
    pub remaining_files: usize,
    pub elapsed_ms: u128,
    pub budget_reached: bool,
}

impl SyncReport {
    pub fn should_optimize_fts(&self) -> bool {
        self.events_inserted >= FTS_AUTO_OPTIMIZE_EVENTS
            || self.files_synced >= FTS_AUTO_OPTIMIZE_FILES
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UsageCandidateFeature {
    pub event_id: i64,
    pub rank: usize,
    pub score: f64,
    pub bm25: Option<f64>,
    pub role: Role,
    pub event_type: EventType,
    pub age_days: Option<f64>,
    pub project_match: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolUsageCount {
    pub tool_name: String,
    pub calls: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgentUsageCount {
    pub caller_agent: String,
    pub calls: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UsageSummary {
    pub since: String,
    pub total_calls: i64,
    pub search_calls: i64,
    pub zero_result_searches: i64,
    pub zero_result_rate: f64,
    pub repeated_query_rate: f64,
    pub followed_up_searches: i64,
    pub follow_up_rate: f64,
    pub follow_up_mrr: Option<f64>,
    pub avg_latency_ms: f64,
    pub calls_by_tool: Vec<ToolUsageCount>,
    pub calls_by_agent: Vec<AgentUsageCount>,
}
