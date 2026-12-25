use crate::config::Config;
use crate::domain::{
    EventType, ListSessionsQuery, Role, SearchQuery, SortOrder, SqlQueryOptions,
    DEFAULT_CONTEXT_AFTER, DEFAULT_CONTEXT_BEFORE, DEFAULT_CONTEXT_MAX_CHARS, DEFAULT_DETAIL_LIMIT,
    DEFAULT_MAX_PER_SESSION, DEFAULT_SEARCH_LIMIT, DEFAULT_SESSIONS_LIMIT, DEFAULT_SQL_MAX_ROWS,
    DEFAULT_SQL_TIMEOUT_MS, MAX_CONTEXT_CHARS, MAX_CONTEXT_WINDOW, MAX_DETAIL_LIMIT,
    MAX_PER_SESSION_CAP, MAX_SEARCH_LIMIT, MAX_SESSIONS_LIMIT, MAX_SQL_MAX_ROWS,
    MAX_SQL_TIMEOUT_MS, MIN_CONTEXT_CHARS, MIN_SQL_TIMEOUT_MS, TOOL_GET_EVENT_DETAIL,
    TOOL_GET_SESSION_CONTEXT, TOOL_LIST_RECENT_SESSIONS, TOOL_QUERY_SQL, TOOL_SEARCH_MEMORY,
};
use crate::mcp::format::{
    format_context_compact, format_detail_compact, format_details_batch_compact,
    format_search_compact, format_sessions_compact, format_sql_compact, frame_untrusted,
    BatchDetailItem, SyncStatus,
};
use crate::service::{merge_session_filters, ContextRequest, DetailRequest, MemoryService};
use crate::storage::Storage;
use anyhow::{anyhow, Result};
use serde_json::{json, Value};
use std::borrow::Cow;
use std::sync::{Condvar, Mutex};
use std::time::{Duration, Instant};

const SYNC_COOLDOWN: Duration = Duration::from_secs(5);
const ENV_CALLER_AGENT: &str = "AGENT_MEMORY_CALLER";
// Persisted into usage_log.caller_agent when AGENT_MEMORY_CALLER is unset.
const DEFAULT_CALLER_AGENT: &str = "mcp";
const MAX_BATCH_DETAIL_IDS: usize = 20;
const DEFAULT_BATCH_DETAIL_BUDGET: usize = 16_000;

pub struct SyncCoordinator {
    in_progress: Mutex<bool>,
    done_cvar: Condvar,
    last_sync_at: Mutex<Option<Instant>>,
}

impl SyncCoordinator {
    pub fn new(initial_in_progress: bool) -> Self {
        Self {
            in_progress: Mutex::new(initial_in_progress),
            done_cvar: Condvar::new(),
            last_sync_at: Mutex::new(None),
        }
    }

    pub fn mark_finished(&self) {
        self.record_sync_now();
        if let Ok(mut guard) = self.in_progress.lock() {
            *guard = false;
            self.done_cvar.notify_all();
        }
    }

    pub fn record_sync_now(&self) {
        if let Ok(mut last) = self.last_sync_at.lock() {
            *last = Some(Instant::now());
        }
    }

    pub fn synced_within(&self, cooldown: Duration) -> bool {
        self.last_sync_at
            .lock()
            .ok()
            .and_then(|g| *g)
            .is_some_and(|t| t.elapsed() < cooldown)
    }

    /// Waits up to `budget` for an active startup sync to finish.
    /// Returns `true` if a sync is still running after `budget` elapsed.
    pub fn wait_if_running(&self, budget: Duration) -> bool {
        let Ok(mut guard) = self.in_progress.lock() else {
            return false;
        };
        let deadline = Instant::now().checked_add(budget);
        while *guard {
            let next_guard = match deadline {
                Some(deadline) => {
                    let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                        return true;
                    };
                    let Ok((g, timeout)) = self.done_cvar.wait_timeout(guard, remaining) else {
                        return false;
                    };
                    if timeout.timed_out() && *g {
                        return true;
                    }
                    g
                }
                None => match self.done_cvar.wait(guard) {
                    Ok(g) => g,
                    Err(_) => return false,
                },
            };
            guard = next_guard;
        }
        false
    }
}

fn read_only_tool(name: &str, title: &str, description: &str, input_schema: Value) -> Value {
    json!({
        "name": name,
        "description": description,
        "inputSchema": input_schema,
        "annotations": {
            "title": title,
            "readOnlyHint": true,
            "destructiveHint": false,
            "idempotentHint": true,
            "openWorldHint": false
        }
    })
}

pub fn tool_definitions() -> Value {
    Value::Array(vec![
        read_only_tool(
            TOOL_SEARCH_MEMORY,
            "Search Memory",
            "Step 1: Search past local agent conversations and raw event logs using SQLite FTS5 (native Korean trigram + short-token fallback). Supports quoted phrases, explicit uppercase OR branches, -term negation, and automatic OR fallback when multi-term AND returns 0 hits. Returns a compact index with event IDs and ~Nt token estimates; follow up with get_session_context or get_event_detail.",
            json!({
                "type": "object",
                "properties": {
                    "query": {
                        "type": "string",
                        "description": "Keywords, quoted phrases, explicit uppercase OR branches, or -excluded terms (supports Korean, English, error messages, code identifiers)."
                    },
                    "source_agent": {
                        "type": "string",
                        "description": "Optional agent filter (e.g. 'antigravity', 'opencode')."
                    },
                    "project": {
                        "type": "string",
                        "description": "Optional hard substring filter on project_path."
                    },
                    "boost_project": {
                        "type": "string",
                        "description": "Optional soft 1.5x relevance boost for matching project_path without filtering out other projects."
                    },
                    "session_id": {
                        "type": "string",
                        "description": "Optional exact session_id filter."
                    },
                    "session_ids": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "Optional list of exact session_ids to restrict search to."
                    },
                    "role": {
                        "type": "string",
                        "enum": ["user", "assistant", "tool", "system"],
                        "description": "Optional speaker role filter."
                    },
                    "event_type": {
                        "type": "string",
                        "enum": ["message", "thinking", "tool_call", "tool_result"],
                        "description": "Optional event type filter."
                    },
                    "date_from": {
                        "type": "string",
                        "description": "Optional lower timestamp bound (ISO-8601, e.g. '2026-12-01')."
                    },
                    "date_to": {
                        "type": "string",
                        "description": "Optional upper timestamp bound (ISO-8601, e.g. '2026-12-07')."
                    },
                    "include_subagents": {
                        "type": "boolean",
                        "default": true,
                        "description": "Whether to include internal subagent sessions in search results (default: true)."
                    },
                    "max_per_session": {
                        "type": "integer",
                        "minimum": 0,
                        "maximum": MAX_PER_SESSION_CAP,
                        "default": DEFAULT_MAX_PER_SESSION,
                        "description": "Maximum hits returned per session when session_id is not set (0 for unlimited, default: 2)."
                    },
                    "sort": {
                        "type": "string",
                        "enum": ["relevance", "recent"],
                        "description": "Sort by composite relevance (default) or most recent timestamp."
                    },
                    "offset": {
                        "type": "integer",
                        "minimum": 0,
                        "default": 0,
                        "description": "Pagination offset into ranked/sorted results."
                    },
                    "limit": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": MAX_SEARCH_LIMIT,
                        "default": DEFAULT_SEARCH_LIMIT
                    },
                    "response_format": {
                        "type": "string",
                        "enum": ["compact", "json"],
                        "default": "compact",
                        "description": "Output format: 'compact' (default, token-efficient nonce-framed text) or 'json'."
                    }
                },
                "required": ["query"]
            }),
        ),
        read_only_tool(
            TOOL_GET_SESSION_CONTEXT,
            "Get Session Context",
            "Step 2: Retrieve the surrounding conversation flow (before and after events) around a specific event_id found via search_memory.",
            json!({
                "type": "object",
                "properties": {
                    "event_id": {
                        "type": "integer",
                        "description": "The anchor event_id returned by search_memory."
                    },
                    "before": {
                        "type": "integer",
                        "minimum": 0,
                        "maximum": MAX_CONTEXT_WINDOW,
                        "default": DEFAULT_CONTEXT_BEFORE,
                        "description": "Number of sequence steps before the anchor event."
                    },
                    "after": {
                        "type": "integer",
                        "minimum": 0,
                        "maximum": MAX_CONTEXT_WINDOW,
                        "default": DEFAULT_CONTEXT_AFTER,
                        "description": "Number of sequence steps after the anchor event."
                    },
                    "max_chars": {
                        "type": "integer",
                        "minimum": MIN_CONTEXT_CHARS,
                        "maximum": MAX_CONTEXT_CHARS,
                        "default": DEFAULT_CONTEXT_MAX_CHARS,
                        "description": "Total character budget across returned events."
                    },
                    "response_format": {
                        "type": "string",
                        "enum": ["compact", "json"],
                        "default": "compact",
                        "description": "Output format: 'compact' (default, token-efficient nonce-framed text) or 'json'."
                    }
                },
                "required": ["event_id"]
            }),
        ),
        read_only_tool(
            TOOL_GET_EVENT_DETAIL,
            "Get Event Detail",
            "Step 3: Read full content for one event_id (with pagination) or a batch of event_ids (with fair per-record budgeting). Set full=true to read untruncated tool_result text from the original local transcript file.",
            json!({
                "type": "object",
                "properties": {
                    "event_id": {
                        "type": "integer",
                        "description": "Single event_id to inspect (use event_ids for batch fetching)."
                    },
                    "event_ids": {
                        "type": "array",
                        "items": { "type": "integer" },
                        "minItems": 1,
                        "maxItems": MAX_BATCH_DETAIL_IDS,
                        "description": "Batch of event_ids to inspect in one call with fair per-record character budgeting."
                    },
                    "offset": {
                        "type": "integer",
                        "minimum": 0,
                        "default": 0,
                        "description": "Character offset for single-event pagination."
                    },
                    "limit": {
                        "type": "integer",
                        "minimum": 100,
                        "maximum": MAX_DETAIL_LIMIT,
                        "default": DEFAULT_DETAIL_LIMIT,
                        "description": "Maximum characters to return (total budget when using event_ids, default 16000 for batch)."
                    },
                    "full": {
                        "type": "boolean",
                        "default": false,
                        "description": "If true and the event was truncated in DB, attempt to load full original text from source_file:source_line."
                    },
                    "response_format": {
                        "type": "string",
                        "enum": ["compact", "json"],
                        "default": "compact",
                        "description": "Output format: 'compact' (default, token-efficient nonce-framed text) or 'json'."
                    }
                }
            }),
        ),
        read_only_tool(
            TOOL_LIST_RECENT_SESSIONS,
            "List Recent Sessions",
            "List recent conversation sessions ordered by latest activity, useful for resuming prior work or browsing history.",
            json!({
                "type": "object",
                "properties": {
                    "project": {
                        "type": "string",
                        "description": "Optional substring filter on project_path."
                    },
                    "source_agent": {
                        "type": "string",
                        "description": "Optional agent filter (e.g. 'antigravity', 'opencode')."
                    },
                    "session_ids": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "Optional list of exact session_ids to include."
                    },
                    "date_from": {
                        "type": "string",
                        "description": "Optional lower updated_at bound (ISO-8601, e.g. '2026-12-01'). Alias: from_date."
                    },
                    "date_to": {
                        "type": "string",
                        "description": "Optional upper updated_at bound (ISO-8601, e.g. '2026-12-07'). Alias: to_date."
                    },
                    "include_subagents": {
                        "type": "boolean",
                        "default": false,
                        "description": "Include internal subagent sessions in the listing (default: false)."
                    },
                    "offset": {
                        "type": "integer",
                        "minimum": 0,
                        "default": 0,
                        "description": "Pagination offset."
                    },
                    "limit": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": MAX_SESSIONS_LIMIT,
                        "default": DEFAULT_SESSIONS_LIMIT
                    },
                    "response_format": {
                        "type": "string",
                        "enum": ["compact", "json"],
                        "default": "compact",
                        "description": "Output format: 'compact' (default, token-efficient nonce-framed text) or 'json'."
                    }
                }
            }),
        ),
        read_only_tool(
            TOOL_QUERY_SQL,
            "Query Memory SQL",
            "Run a single read-only SQLite query (SELECT/WITH/EXPLAIN SELECT) over the raw event log database for aggregations, multi-filter exploration, timeline analysis, or FTS5 joins. Tables: sessions(session_id, source_agent, session_kind, parent_session_id, project_path, title, started_at, updated_at), events(id, session_id, external_id, seq, timestamp, role, event_type, tool_name, content, content_size, truncated, source_file, source_line, source_byte_offset, metadata_json), events_fts(content) [FTS5 trigram, rowid=events.id], usage_log(id, ts, caller_agent, tool_name, query, result_count, latency_ms, relaxed_or). Enforces SQLITE_OPEN_READ_ONLY, PRAGMA query_only=ON, row cap, and timeout.",
            json!({
                "type": "object",
                "properties": {
                    "sql": {
                        "type": "string",
                        "description": "Single read-only SELECT, WITH, or EXPLAIN SELECT query (max 8192 chars)."
                    },
                    "max_rows": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": MAX_SQL_MAX_ROWS,
                        "default": DEFAULT_SQL_MAX_ROWS,
                        "description": "Maximum rows to return (default: 100, max: 500)."
                    },
                    "timeout_ms": {
                        "type": "integer",
                        "minimum": MIN_SQL_TIMEOUT_MS,
                        "maximum": MAX_SQL_TIMEOUT_MS,
                        "default": DEFAULT_SQL_TIMEOUT_MS,
                        "description": "Execution timeout in milliseconds (default: 2000, max: 10000)."
                    },
                    "response_format": {
                        "type": "string",
                        "enum": ["compact", "json"],
                        "default": "compact",
                        "description": "Output format: 'compact' (default, nonce-framed pipe table) or 'json'."
                    }
                },
                "required": ["sql"]
            }),
        ),
    ])
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ResponseFormat {
    Compact,
    Json,
}

fn parse_response_format(args: &Value) -> Result<ResponseFormat> {
    match args.get("response_format").and_then(Value::as_str) {
        None | Some("compact") => Ok(ResponseFormat::Compact),
        Some("json") => Ok(ResponseFormat::Json),
        Some(other) => Err(anyhow!(
            "invalid response_format '{}'; expected 'compact' or 'json'",
            other
        )),
    }
}

enum ToolOutput {
    Compact(String),
    Json(Value),
}

pub fn call_tool_formatted_with_coordinator(
    storage: &mut Storage,
    cfg: &Config,
    coordinator: &SyncCoordinator,
    name: &str,
    args: &Value,
) -> Result<String> {
    let format = parse_response_format(args)?;
    match execute_tool(
        storage,
        cfg,
        coordinator,
        name,
        args,
        format == ResponseFormat::Compact,
    )? {
        ToolOutput::Compact(text) => Ok(frame_untrusted(&text)),
        ToolOutput::Json(value) => Ok(serde_json::to_string(&value)?),
    }
}

fn execute_tool(
    storage: &mut Storage,
    cfg: &Config,
    coordinator: &SyncCoordinator,
    name: &str,
    args: &Value,
    render_compact: bool,
) -> Result<ToolOutput> {
    let caller = caller_agent_name();
    let mut service = MemoryService::new(storage, cfg, &caller);
    let budget = Duration::from_millis(cfg.lazy_sync_budget_ms);
    let sync_status = resolve_sync_status(&mut service, coordinator, budget)?;

    match name {
        TOOL_SEARCH_MEMORY => handle_search(&service, args, &sync_status, render_compact),
        TOOL_GET_SESSION_CONTEXT => handle_session_context(&service, args, render_compact),
        TOOL_GET_EVENT_DETAIL => handle_event_detail(&service, args, render_compact),
        TOOL_LIST_RECENT_SESSIONS => {
            handle_list_sessions(&service, args, &sync_status, render_compact)
        }
        TOOL_QUERY_SQL => handle_query_sql(&service, args, &sync_status, render_compact),
        other => Err(anyhow!("unknown tool '{}'", other)),
    }
}

fn resolve_sync_status(
    service: &mut MemoryService<'_>,
    coordinator: &SyncCoordinator,
    budget: Duration,
) -> Result<SyncStatus> {
    if coordinator.wait_if_running(budget) {
        return Ok(SyncStatus::InProgress(
            "Startup background catch-up sync is still finishing; serving newest synced records from SQLite WAL.",
        ));
    }
    if coordinator.synced_within(SYNC_COOLDOWN) {
        return Ok(SyncStatus::SyncedRecently);
    }
    match service.lazy_sync()? {
        Some(report) => {
            coordinator.record_sync_now();
            Ok(SyncStatus::Completed(report))
        }
        None => Ok(SyncStatus::InProgress(
            "Another agent-memory process is currently syncing; serving newest committed records from SQLite WAL.",
        )),
    }
}

fn handle_search(
    service: &MemoryService<'_>,
    args: &Value,
    sync_status: &SyncStatus,
    render_compact: bool,
) -> Result<ToolOutput> {
    let query_str = req_str(args, "query")?;
    let sort = match opt_str_ref(args, "sort") {
        None => SortOrder::Relevance,
        Some(s) => s.parse::<SortOrder>()?,
    };
    let role = opt_str_ref(args, "role")
        .map(str::parse::<Role>)
        .transpose()?;
    let event_type = opt_str_ref(args, "event_type")
        .map(str::parse::<EventType>)
        .transpose()?;
    let session_ids = merge_session_filters(
        opt_str(args, "session_id"),
        opt_str_vec(args, "session_ids")?,
    );
    let q = SearchQuery {
        query: query_str.to_string(),
        source_agent: opt_str(args, "source_agent"),
        project: opt_str(args, "project"),
        boost_project: opt_str(args, "boost_project"),
        session_ids,
        role,
        event_type,
        date_from: opt_str(args, "date_from").or_else(|| opt_str(args, "from_date")),
        date_to: opt_str(args, "date_to").or_else(|| opt_str(args, "to_date")),
        include_subagents: opt_bool(args, "include_subagents", true)?,
        max_per_session: parse_max_per_session(args),
        sort,
        offset: opt_usize(args, "offset", 0),
        limit: opt_usize(args, "limit", DEFAULT_SEARCH_LIMIT),
    };

    let res = service.search(TOOL_SEARCH_MEMORY, &q)?;
    if render_compact {
        Ok(ToolOutput::Compact(format_search_compact(
            &res.hits,
            res.relaxed_or,
            sync_status,
        )))
    } else {
        Ok(ToolOutput::Json(json!({
            "hits": res.hits,
            "count": res.hits.len(),
            "relaxed_or": res.relaxed_or,
            "sync": sync_status.to_json(),
        })))
    }
}

fn handle_session_context(
    service: &MemoryService<'_>,
    args: &Value,
    render_compact: bool,
) -> Result<ToolOutput> {
    let event_id = req_i64(args, "event_id")?;
    let req = ContextRequest {
        event_id,
        before: opt_usize(args, "before", DEFAULT_CONTEXT_BEFORE),
        after: opt_usize(args, "after", DEFAULT_CONTEXT_AFTER),
        max_chars: opt_usize(args, "max_chars", DEFAULT_CONTEXT_MAX_CHARS),
    };

    let ctx = service.session_context(TOOL_GET_SESSION_CONTEXT, req)?;
    if render_compact {
        Ok(ToolOutput::Compact(format_context_compact(&ctx)))
    } else {
        Ok(ToolOutput::Json(serde_json::to_value(ctx)?))
    }
}

fn handle_event_detail(
    service: &MemoryService<'_>,
    args: &Value,
    render_compact: bool,
) -> Result<ToolOutput> {
    let ids = collect_event_ids(args)?;
    let full = opt_bool(args, "full", false)?;

    if ids.len() == 1 {
        let req = DetailRequest {
            event_id: ids[0],
            offset: opt_usize(args, "offset", 0),
            limit: opt_usize(args, "limit", DEFAULT_DETAIL_LIMIT),
            full,
        };
        let detail = service.event_detail(TOOL_GET_EVENT_DETAIL, req)?;
        return if render_compact {
            Ok(ToolOutput::Compact(format_detail_compact(&detail)))
        } else {
            Ok(ToolOutput::Json(serde_json::to_value(detail)?))
        };
    }

    let total_budget = opt_usize(args, "limit", DEFAULT_BATCH_DETAIL_BUDGET);
    let items = service.event_details_batch(TOOL_GET_EVENT_DETAIL, &ids, total_budget, full)?;
    if render_compact {
        Ok(ToolOutput::Compact(format_details_batch_compact(&items)))
    } else {
        let json_items: Vec<Value> = items
            .into_iter()
            .map(|item| match item {
                BatchDetailItem::Found(detail) => json!({"found": true, "detail": detail}),
                BatchDetailItem::NotFound(id) => {
                    json!({"event_id": id, "found": false, "error": "not found"})
                }
            })
            .collect();
        let count = json_items.len();
        Ok(ToolOutput::Json(
            json!({"items": json_items, "count": count}),
        ))
    }
}

fn handle_list_sessions(
    service: &MemoryService<'_>,
    args: &Value,
    sync_status: &SyncStatus,
    render_compact: bool,
) -> Result<ToolOutput> {
    let session_ids = opt_str_vec(args, "session_ids")?;
    let q = ListSessionsQuery {
        project: opt_str(args, "project"),
        source_agent: opt_str(args, "source_agent"),
        session_ids: (!session_ids.is_empty()).then_some(session_ids),
        date_from: opt_str(args, "date_from").or_else(|| opt_str(args, "from_date")),
        date_to: opt_str(args, "date_to").or_else(|| opt_str(args, "to_date")),
        include_subagents: opt_bool(args, "include_subagents", false)?,
        offset: opt_usize(args, "offset", 0),
        limit: opt_usize(args, "limit", DEFAULT_SESSIONS_LIMIT),
    };

    let sessions = service.list_sessions(TOOL_LIST_RECENT_SESSIONS, &q)?;
    if render_compact {
        Ok(ToolOutput::Compact(format_sessions_compact(
            &sessions,
            sync_status,
        )))
    } else {
        Ok(ToolOutput::Json(json!({
            "sessions": sessions,
            "count": sessions.len(),
            "sync": sync_status.to_json(),
        })))
    }
}

fn handle_query_sql(
    service: &MemoryService<'_>,
    args: &Value,
    sync_status: &SyncStatus,
    render_compact: bool,
) -> Result<ToolOutput> {
    let sql = req_str(args, "sql")?;
    let defaults = SqlQueryOptions::default();
    let opts = SqlQueryOptions {
        max_rows: opt_usize(args, "max_rows", defaults.max_rows),
        timeout_ms: opt_u64(args, "timeout_ms", defaults.timeout_ms),
        ..defaults
    };
    let result = service.query_sql(TOOL_QUERY_SQL, sql, &opts)?;
    if render_compact {
        Ok(ToolOutput::Compact(format_sql_compact(
            &result,
            sync_status,
        )))
    } else {
        Ok(ToolOutput::Json(json!({
            "columns": result.columns,
            "rows": result.rows,
            "row_count": result.row_count,
            "truncated": result.truncated,
            "elapsed_ms": result.elapsed_ms,
            "sync": sync_status.to_json(),
        })))
    }
}

fn req_str<'a>(args: &'a Value, key: &str) -> Result<&'a str> {
    args.get(key)
        .and_then(Value::as_str)
        .ok_or_else(|| anyhow!("missing required string argument '{}'", key))
}

fn req_i64(args: &Value, key: &str) -> Result<i64> {
    args.get(key)
        .and_then(Value::as_i64)
        .ok_or_else(|| anyhow!("missing required integer argument '{}'", key))
}

fn opt_u64(args: &Value, key: &str, default: u64) -> u64 {
    args.get(key).and_then(Value::as_u64).unwrap_or(default)
}

fn opt_usize(args: &Value, key: &str, default: usize) -> usize {
    args.get(key)
        .and_then(Value::as_u64)
        .map(u64_to_usize_saturating)
        .unwrap_or(default)
}

fn u64_to_usize_saturating(n: u64) -> usize {
    usize::try_from(n).unwrap_or(usize::MAX)
}

fn parse_max_per_session(args: &Value) -> Option<usize> {
    match args.get("max_per_session").and_then(Value::as_u64) {
        Some(0) => None,
        Some(n) => Some(u64_to_usize_saturating(n).min(MAX_PER_SESSION_CAP)),
        None => Some(DEFAULT_MAX_PER_SESSION),
    }
}

fn opt_bool(args: &Value, key: &str, default: bool) -> Result<bool> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(default),
        Some(Value::Bool(b)) => Ok(*b),
        Some(_) => Err(anyhow!("invalid boolean argument '{}'", key)),
    }
}

fn caller_agent_name() -> Cow<'static, str> {
    std::env::var(ENV_CALLER_AGENT)
        .ok()
        .and_then(|raw| {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                None
            } else if trimmed.len() == raw.len() {
                Some(Cow::Owned(raw))
            } else {
                Some(Cow::Owned(trimmed.to_string()))
            }
        })
        .unwrap_or(Cow::Borrowed(DEFAULT_CALLER_AGENT))
}

fn collect_event_ids(args: &Value) -> Result<Vec<i64>> {
    let arr_len = args
        .get("event_ids")
        .and_then(Value::as_array)
        .map_or(0, Vec::len);
    let mut ids = Vec::with_capacity(arr_len.saturating_add(1).min(MAX_BATCH_DETAIL_IDS));

    if let Some(id_val) = args.get("event_id") {
        if !id_val.is_null() {
            let id = id_val
                .as_i64()
                .ok_or_else(|| anyhow!("invalid integer argument 'event_id'"))?;
            ids.push(id);
        }
    }

    if let Some(arr_val) = args.get("event_ids") {
        if !arr_val.is_null() {
            let arr = arr_val
                .as_array()
                .ok_or_else(|| anyhow!("invalid array argument 'event_ids'"))?;
            for item in arr {
                let id = item
                    .as_i64()
                    .ok_or_else(|| anyhow!("event_ids elements must be integers"))?;
                if !ids.contains(&id) {
                    ids.push(id);
                    if ids.len() >= MAX_BATCH_DETAIL_IDS {
                        break;
                    }
                }
            }
        }
    }

    if ids.is_empty() {
        return Err(anyhow!(
            "missing required integer argument 'event_id' or non-empty 'event_ids'"
        ));
    }

    Ok(ids)
}

fn opt_str_ref<'a>(args: &'a Value, key: &str) -> Option<&'a str> {
    args.get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

fn opt_str(args: &Value, key: &str) -> Option<String> {
    opt_str_ref(args, key).map(str::to_string)
}

fn opt_str_vec(args: &Value, key: &str) -> Result<Vec<String>> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(Vec::new()),
        Some(Value::Array(arr)) => {
            let mut out = Vec::with_capacity(arr.len());
            for item in arr {
                let s = item
                    .as_str()
                    .ok_or_else(|| anyhow!("'{}' elements must be strings", key))?;
                let trimmed = s.trim();
                if !trimmed.is_empty() {
                    out.push(trimmed.to_string());
                }
            }
            Ok(out)
        }
        Some(_) => Err(anyhow!("invalid array argument '{}'", key)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn arg_helpers_and_collect_event_ids_handle_edge_cases() {
        let args = json!({
            "q": "  hello  ",
            "empty": "   ",
            "n": 42,
            "neg": -5,
            "bad": "not-a-num"
        });
        assert_eq!(req_str(&args, "q").unwrap(), "  hello  ");
        assert!(req_str(&args, "missing").is_err());
        assert_eq!(req_i64(&args, "n").unwrap(), 42);
        assert_eq!(req_i64(&args, "neg").unwrap(), -5);
        assert!(req_i64(&args, "bad").is_err());
        assert_eq!(opt_str_ref(&args, "q"), Some("hello"));
        assert_eq!(opt_str_ref(&args, "empty"), None);
        assert_eq!(opt_usize(&args, "n", 10), 42);
        assert_eq!(opt_usize(&args, "neg", 10), 10);
        assert_eq!(opt_usize(&args, "bad", 10), 10);
        assert_eq!(opt_u64(&args, "n", 1), 42);
        assert_eq!(opt_u64(&args, "missing", 7), 7);

        let dedup = collect_event_ids(&json!({
            "event_id": 5,
            "event_ids": [5, 1, 2, 1, 3]
        }))
        .unwrap();
        assert_eq!(dedup, vec![5, 1, 2, 3]);

        let many: Vec<i64> = (1..=30).collect();
        let capped = collect_event_ids(&json!({ "event_ids": many })).unwrap();
        assert_eq!(capped.len(), MAX_BATCH_DETAIL_IDS);
    }

    #[test]
    fn wait_if_running_handles_large_budget_without_overflow() {
        let coord = SyncCoordinator::new(false);
        assert!(!coord.wait_if_running(Duration::MAX));
    }

    #[test]
    fn max_per_session_clamps_to_schema_cap_and_handles_zero_and_defaults() {
        assert_eq!(
            parse_max_per_session(&json!({})),
            Some(DEFAULT_MAX_PER_SESSION)
        );
        assert_eq!(
            parse_max_per_session(&json!({ "max_per_session": 0 })),
            None
        );
        assert_eq!(
            parse_max_per_session(&json!({ "max_per_session": 12 })),
            Some(12)
        );
        assert_eq!(
            parse_max_per_session(&json!({ "max_per_session": 999 })),
            Some(MAX_PER_SESSION_CAP)
        );
        assert_eq!(
            parse_max_per_session(&json!({ "max_per_session": u64::MAX })),
            Some(MAX_PER_SESSION_CAP)
        );
        assert_eq!(
            parse_max_per_session(&json!({ "max_per_session": -5 })),
            Some(DEFAULT_MAX_PER_SESSION)
        );
    }
}
