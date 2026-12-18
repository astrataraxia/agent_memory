use anyhow::{anyhow, Error};
use serde::{Deserialize, Serialize};
use std::str::FromStr;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionKind {
    User,
    Subagent,
}

impl SessionKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            SessionKind::User => "user",
            SessionKind::Subagent => "subagent",
        }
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
    pub fn as_str(&self) -> &'static str {
        match self {
            Role::User => "user",
            Role::Assistant => "assistant",
            Role::Tool => "tool",
            Role::System => "system",
        }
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
    ToolCall,
    ToolResult,
}

impl EventType {
    pub fn as_str(&self) -> &'static str {
        match self {
            EventType::Message => "message",
            EventType::ToolCall => "tool_call",
            EventType::ToolResult => "tool_result",
        }
    }
}

impl FromStr for EventType {
    type Err = Error;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "message" => Ok(EventType::Message),
            "tool_call" => Ok(EventType::ToolCall),
            "tool_result" => Ok(EventType::ToolResult),
            other => Err(anyhow!(
                "invalid event_type '{}'; expected one of: message, tool_call, tool_result",
                other
            )),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CurationKind {
    Decision,
    Preference,
    Resolution,
    Noise,
}

impl CurationKind {
    pub const ALL: [Self; 4] = [
        Self::Decision,
        Self::Preference,
        Self::Resolution,
        Self::Noise,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Decision => "decision",
            Self::Preference => "preference",
            Self::Resolution => "resolution",
            Self::Noise => "noise",
        }
    }

    pub fn is_worth_saving(self) -> bool {
        !matches!(self, Self::Noise)
    }
}

impl FromStr for CurationKind {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> std::result::Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "decision" => Ok(Self::Decision),
            "preference" => Ok(Self::Preference),
            "resolution" => Ok(Self::Resolution),
            "noise" => Ok(Self::Noise),
            other => Err(anyhow!(
                "invalid curation_kind '{}'; expected one of: decision, preference, resolution, noise",
                other
            )),
        }
    }
}

impl std::fmt::Display for CurationKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

pub const TOOL_SEARCH_MEMORY: &str = "search_memory";
pub const TOOL_GET_SESSION_CONTEXT: &str = "get_session_context";
pub const TOOL_GET_EVENT_DETAIL: &str = "get_event_detail";
pub const TOOL_LIST_RECENT_SESSIONS: &str = "list_recent_sessions";
pub const TOOL_REMEMBER: &str = "remember";
pub const TOOL_RECALL: &str = "recall";
pub const CLI_TOOL_SEARCH: &str = "cli_search";
pub const CLI_TOOL_CONTEXT: &str = "cli_context";
pub const CLI_TOOL_DETAIL: &str = "cli_detail";
pub const CLI_TOOL_SESSIONS: &str = "cli_sessions";
pub const CLI_TOOL_REMEMBER: &str = "cli_remember";
pub const CLI_TOOL_RECALL: &str = "cli_recall";

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CuratedMemoryKind {
    Pattern,
    Troubleshooting,
    Preference,
    SessionSummary,
}

impl CuratedMemoryKind {
    pub const ALL: [Self; 4] = [
        Self::Pattern,
        Self::Troubleshooting,
        Self::Preference,
        Self::SessionSummary,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pattern => "pattern",
            Self::Troubleshooting => "troubleshooting",
            Self::Preference => "preference",
            Self::SessionSummary => "session_summary",
        }
    }
}

impl FromStr for CuratedMemoryKind {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> std::result::Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "pattern" => Ok(Self::Pattern),
            "troubleshooting" => Ok(Self::Troubleshooting),
            "preference" => Ok(Self::Preference),
            "session_summary" => Ok(Self::SessionSummary),
            other => Err(anyhow!(
                "invalid curated memory kind '{}'; expected one of: pattern, troubleshooting, preference, session_summary",
                other
            )),
        }
    }
}

impl std::fmt::Display for CuratedMemoryKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CuratedMemoryStatus {
    Active,
    Superseded,
    Archived,
}

impl CuratedMemoryStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Active => "active",
            Self::Superseded => "superseded",
            Self::Archived => "archived",
        }
    }
}

impl FromStr for CuratedMemoryStatus {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> std::result::Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "active" => Ok(Self::Active),
            "superseded" => Ok(Self::Superseded),
            "archived" => Ok(Self::Archived),
            other => Err(anyhow!(
                "invalid curated memory status '{}'; expected one of: active, superseded, archived",
                other
            )),
        }
    }
}

impl std::fmt::Display for CuratedMemoryStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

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
    pub role: String,
    pub event_type: String,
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

#[derive(Debug, Clone)]
pub struct SearchQuery {
    pub query: String,
    pub source_agent: Option<String>,
    pub project: Option<String>,
    pub boost_project: Option<String>,
    pub session_id: Option<String>,
    pub role: Option<Role>,
    pub event_type: Option<EventType>,
    pub date_from: Option<String>,
    pub date_to: Option<String>,
    pub curated_only: bool,
    pub curation_kind: Option<CurationKind>,
    pub include_subagents: bool,
    pub max_per_session: Option<usize>,
    pub sort: SortOrder,
    pub limit: usize,
}

impl Default for SearchQuery {
    fn default() -> Self {
        Self {
            query: String::new(),
            source_agent: None,
            project: None,
            boost_project: None,
            session_id: None,
            role: None,
            event_type: None,
            date_from: None,
            date_to: None,
            curated_only: false,
            curation_kind: None,
            include_subagents: true,
            max_per_session: None,
            sort: SortOrder::default(),
            limit: 0,
        }
    }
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
    pub role: String,
    pub event_type: String,
    pub tool_name: Option<String>,
    pub snippet: String,
    pub content_size: i64,
    pub truncated: bool,
    pub score: f64,
    #[serde(skip)]
    pub raw_bm25: Option<f64>,
    #[serde(skip)]
    pub age_days: Option<f64>,
    #[serde(skip)]
    pub project_matched: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SearchResult {
    pub hits: Vec<SearchHit>,
    pub relaxed_or: bool,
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
    pub role: String,
    pub event_type: String,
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
    pub role: String,
    pub event_type: String,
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
    #[serde(default)]
    pub events_curated: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UsageCandidateFeature {
    pub event_id: i64,
    pub rank: usize,
    pub score: f64,
    pub bm25: Option<f64>,
    pub role: String,
    pub event_type: String,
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

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CuratedMemoryInput {
    pub kind: CuratedMemoryKind,
    pub project_path: Option<String>,
    pub topic_key: Option<String>,
    pub title: String,
    pub summary: String,
    pub details: Option<String>,
    pub tags: Vec<String>,
    pub source_session_id: Option<String>,
    pub source_event_ids: Vec<i64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CuratedMemoryRecord {
    pub id: i64,
    pub kind: CuratedMemoryKind,
    pub project_path: Option<String>,
    pub topic_key: Option<String>,
    pub title: String,
    pub summary: String,
    pub details: Option<String>,
    pub tags: Vec<String>,
    pub source_session_id: Option<String>,
    pub source_event_ids: Vec<i64>,
    pub status: CuratedMemoryStatus,
    pub superseded_by: Option<i64>,
    pub recall_count: i64,
    pub last_recalled_at: Option<String>,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RememberResult {
    pub id: i64,
    pub kind: CuratedMemoryKind,
    pub topic_key: Option<String>,
    pub superseded_id: Option<i64>,
}

#[derive(Debug, Clone, Default)]
pub struct RecallQuery {
    pub query: Option<String>,
    pub kind: Option<CuratedMemoryKind>,
    pub project_path: Option<String>,
    pub include_global: bool,
    pub topic_key: Option<String>,
    pub status: Option<CuratedMemoryStatus>,
    pub list_topics: bool,
    pub record_recall: bool,
    pub limit: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UnsummarizedSession {
    pub session_id: String,
    pub source_agent: String,
    pub project_path: Option<String>,
    pub title: Option<String>,
    pub message_count: i64,
    pub updated_at: String,
}
