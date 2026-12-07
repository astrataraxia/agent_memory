use crate::config::Config;
use crate::domain::{EventType, Role, SearchQuery, SortOrder};
use crate::ingest;
use crate::ingest::antigravity::read_raw_content_at_line;
use crate::storage::Storage;
use anyhow::{anyhow, Result};
use serde_json::{json, Value};
use std::sync::{Condvar, Mutex};
use std::time::{Duration, Instant};

const SYNC_COOLDOWN: Duration = Duration::from_secs(5);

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
        let deadline = Instant::now() + budget;
        while *guard {
            let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                return true;
            };
            let (next_guard, timeout) = match self.done_cvar.wait_timeout(guard, remaining) {
                Ok(pair) => pair,
                Err(_) => return false,
            };
            guard = next_guard;
            if timeout.timed_out() && *guard {
                return true;
            }
        }
        false
    }
}

pub fn tool_definitions() -> Value {
    json!([
        {
            "name": "search_memory",
            "description": "Search past local agent conversations and raw event logs using SQLite FTS5 (native Korean trigram + short-token fallback). Returns concise snippets and metadata; follow up with get_session_context or get_event_detail to read full context.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "query": {
                        "type": "string",
                        "description": "Keywords or quoted phrases to search (supports Korean, English, error messages, code identifiers)."
                    },
                    "source_agent": {
                        "type": "string",
                        "description": "Optional agent filter (e.g. 'antigravity')."
                    },
                    "project": {
                        "type": "string",
                        "description": "Optional substring filter on project_path."
                    },
                    "session_id": {
                        "type": "string",
                        "description": "Optional exact session_id filter."
                    },
                    "role": {
                        "type": "string",
                        "enum": ["user", "assistant", "tool", "system"],
                        "description": "Optional speaker role filter."
                    },
                    "event_type": {
                        "type": "string",
                        "enum": ["message", "tool_call", "tool_result"],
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
                        "maximum": 50,
                        "default": 2,
                        "description": "Maximum hits returned per session when session_id is not set (0 for unlimited, default: 2)."
                    },
                    "sort": {
                        "type": "string",
                        "enum": ["relevance", "recent"],
                        "description": "Sort by BM25 relevance (default) or most recent timestamp."
                    },
                    "limit": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": 50,
                        "default": 10
                    }
                },
                "required": ["query"]
            }
        },
        {
            "name": "get_session_context",
            "description": "Retrieve the surrounding conversation flow (before and after events) around a specific event_id found via search_memory.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "event_id": {
                        "type": "integer",
                        "description": "The anchor event_id returned by search_memory."
                    },
                    "before": {
                        "type": "integer",
                        "minimum": 0,
                        "maximum": 30,
                        "default": 3,
                        "description": "Number of sequence steps before the anchor event."
                    },
                    "after": {
                        "type": "integer",
                        "minimum": 0,
                        "maximum": 30,
                        "default": 3,
                        "description": "Number of sequence steps after the anchor event."
                    },
                    "max_chars": {
                        "type": "integer",
                        "minimum": 500,
                        "maximum": 32000,
                        "default": 8000,
                        "description": "Total character budget across returned events."
                    }
                },
                "required": ["event_id"]
            }
        },
        {
            "name": "get_event_detail",
            "description": "Read a single event's full content with character pagination. Set full=true to read an untruncated tool_result directly from the original local transcript file when available.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "event_id": {
                        "type": "integer",
                        "description": "The event_id to inspect."
                    },
                    "offset": {
                        "type": "integer",
                        "minimum": 0,
                        "default": 0,
                        "description": "Character offset for pagination."
                    },
                    "limit": {
                        "type": "integer",
                        "minimum": 100,
                        "maximum": 64000,
                        "default": 8000,
                        "description": "Maximum characters to return."
                    },
                    "full": {
                        "type": "boolean",
                        "default": false,
                        "description": "If true and the event was truncated in DB, attempt to load full original text from source_file:source_line."
                    }
                },
                "required": ["event_id"]
            }
        },
        {
            "name": "list_recent_sessions",
            "description": "List recent conversation sessions ordered by latest activity, useful for resuming prior work or browsing history.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "project": {
                        "type": "string",
                        "description": "Optional substring filter on project_path."
                    },
                    "source_agent": {
                        "type": "string",
                        "description": "Optional agent filter (e.g. 'antigravity')."
                    },
                    "include_subagents": {
                        "type": "boolean",
                        "default": false,
                        "description": "Include internal subagent sessions in the listing (default: false)."
                    },
                    "limit": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": 50,
                        "default": 10
                    }
                }
            }
        }
    ])
}

pub fn call_tool(
    storage: &mut Storage,
    cfg: &Config,
    name: &str,
    args: &Value,
) -> Result<Value> {
    let coordinator = SyncCoordinator::new(false);
    call_tool_with_coordinator(storage, cfg, &coordinator, name, args)
}

pub fn call_tool_with_coordinator(
    storage: &mut Storage,
    cfg: &Config,
    coordinator: &SyncCoordinator,
    name: &str,
    args: &Value,
) -> Result<Value> {
    let budget = Duration::from_millis(cfg.lazy_sync_budget_ms);
    let sync_status = if coordinator.wait_if_running(budget) {
        json!({
            "sync_in_progress": true,
            "note": "Startup background catch-up sync is still finishing; serving newest synced records from SQLite WAL."
        })
    } else if coordinator.synced_within(SYNC_COOLDOWN) {
        json!({
            "synced_recently": true,
            "budget_reached": false
        })
    } else {
        let adapters = ingest::default_adapters(cfg);
        let report = ingest::sync_all(storage, &adapters, cfg, Some(budget))?;
        coordinator.record_sync_now();
        sync_meta(&report)
    };

    let payload = match name {
        "search_memory" => {
            let query_str = args
                .get("query")
                .and_then(Value::as_str)
                .ok_or_else(|| anyhow!("missing required string argument 'query'"))?;

            let sort = match args.get("sort").and_then(Value::as_str) {
                Some("recent") => SortOrder::Recent,
                _ => SortOrder::Relevance,
            };

            let role = opt_str(args, "role")
                .map(|s| s.parse::<Role>())
                .transpose()?;
            let event_type = opt_str(args, "event_type")
                .map(|s| s.parse::<EventType>())
                .transpose()?;

            let q = SearchQuery {
                query: query_str.to_string(),
                source_agent: opt_str(args, "source_agent"),
                project: opt_str(args, "project"),
                session_id: opt_str(args, "session_id"),
                role,
                event_type,
                date_from: opt_str(args, "date_from"),
                date_to: opt_str(args, "date_to"),
                include_subagents: args
                    .get("include_subagents")
                    .and_then(Value::as_bool)
                    .unwrap_or(true),
                max_per_session: match args.get("max_per_session").and_then(Value::as_u64) {
                    Some(0) => None,
                    Some(n) => Some(n as usize),
                    None => Some(2),
                },
                sort,
                limit: args
                    .get("limit")
                    .and_then(Value::as_u64)
                    .map(|v| v as usize)
                    .unwrap_or(10),
            };

            let hits = storage.search(&q)?;
            json!({
                "hits": hits,
                "count": hits.len(),
                "sync": sync_status,
            })
        }
        "get_session_context" => {
            let event_id = args
                .get("event_id")
                .and_then(Value::as_i64)
                .ok_or_else(|| anyhow!("missing required integer argument 'event_id'"))?;
            let before = args
                .get("before")
                .and_then(Value::as_u64)
                .unwrap_or(3) as usize;
            let after = args
                .get("after")
                .and_then(Value::as_u64)
                .unwrap_or(3) as usize;
            let max_chars = args
                .get("max_chars")
                .and_then(Value::as_u64)
                .unwrap_or(8000) as usize;

            let ctx = storage.get_session_context(event_id, before, after, max_chars)?;
            serde_json::to_value(ctx)?
        }
        "get_event_detail" => {
            let event_id = args
                .get("event_id")
                .and_then(Value::as_i64)
                .ok_or_else(|| anyhow!("missing required integer argument 'event_id'"))?;
            let offset = args
                .get("offset")
                .and_then(Value::as_u64)
                .unwrap_or(0) as usize;
            let limit = args
                .get("limit")
                .and_then(Value::as_u64)
                .unwrap_or(8000) as usize;
            let full = args
                .get("full")
                .and_then(Value::as_bool)
                .unwrap_or(false);

            let redact = cfg.redact_secrets;
            let detail = storage.get_event_detail(event_id, offset, limit, full, |file, line| {
                read_raw_content_at_line(file, line, redact)
            })?;
            serde_json::to_value(detail)?
        }
        "list_recent_sessions" => {
            let project = opt_str(args, "project");
            let source_agent = opt_str(args, "source_agent");
            let include_subagents = args
                .get("include_subagents")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let limit = args
                .get("limit")
                .and_then(Value::as_u64)
                .unwrap_or(10) as usize;

            let sessions = storage.list_recent_sessions(
                project.as_deref(),
                source_agent.as_deref(),
                include_subagents,
                limit,
            )?;
            json!({
                "sessions": sessions,
                "count": sessions.len(),
                "sync": sync_status,
            })
        }
        other => return Err(anyhow!("unknown tool '{}'", other)),
    };

    Ok(payload)
}

fn opt_str(args: &Value, key: &str) -> Option<String> {
    args.get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)
}

fn sync_meta(report: &crate::domain::SyncReport) -> Value {
    if report.budget_reached {
        json!({
            "files_synced": report.files_synced,
            "events_inserted": report.events_inserted,
            "budget_reached": true,
            "remaining_files": report.remaining_files,
            "note": "Time budget reached during incremental sync; older files remain queued for background/next sync."
        })
    } else {
        json!({
            "files_synced": report.files_synced,
            "events_inserted": report.events_inserted,
            "budget_reached": false
        })
    }
}
