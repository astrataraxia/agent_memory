use crate::config::Config;
use crate::domain::{
    CuratedMemoryInput, CuratedMemoryKind, CuratedMemoryStatus, CurationKind, EventType,
    RecallQuery, Role, SearchQuery, SortOrder, TOOL_GET_EVENT_DETAIL, TOOL_GET_SESSION_CONTEXT,
    TOOL_LIST_RECENT_SESSIONS, TOOL_RECALL, TOOL_REMEMBER, TOOL_SEARCH_MEMORY,
};
use crate::ingest;
use crate::mcp::format::{
    format_context_compact, format_detail_compact, format_details_batch_compact,
    format_recall_compact, format_remember_compact, format_search_compact, format_sessions_compact,
    frame_untrusted, BatchDetailItem,
};
use crate::storage::Storage;
use anyhow::{anyhow, Result};
use serde_json::{json, Value};
use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

const SYNC_COOLDOWN: Duration = Duration::from_secs(5);
const BG_CURATE_BUDGET: Duration = Duration::from_secs(10);

pub struct SyncCoordinator {
    in_progress: Mutex<bool>,
    done_cvar: Condvar,
    last_sync_at: Mutex<Option<Instant>>,
    curating: Arc<AtomicBool>,
}

impl SyncCoordinator {
    pub fn new(initial_in_progress: bool) -> Self {
        Self {
            in_progress: Mutex::new(initial_in_progress),
            done_cvar: Condvar::new(),
            last_sync_at: Mutex::new(None),
            curating: Arc::new(AtomicBool::new(false)),
        }
    }

    /// Spawns a non-blocking background thread to curate unclassified messages if
    /// `auto_curate` is enabled and the local ONNX model is available.
    /// At most one background curation task runs at a time per coordinator.
    pub fn spawn_background_curation(&self, cfg: &Config) {
        if !crate::decision::is_auto_curate_ready(cfg) {
            return;
        }
        if self
            .curating
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            return;
        }

        let bg_cfg = cfg.clone();
        let flag = Arc::clone(&self.curating);
        thread::spawn(move || {
            struct ResetGuard(Arc<AtomicBool>);
            impl Drop for ResetGuard {
                fn drop(&mut self) {
                    self.0.store(false, Ordering::SeqCst);
                }
            }
            let _guard = ResetGuard(flag);

            match Storage::open(&bg_cfg.db_path) {
                Ok(bg_storage) => {
                    if let Err(err) = crate::decision::curate_pending_best_effort(
                        &bg_storage,
                        &bg_cfg,
                        bg_cfg.auto_curate_limit,
                        Some(BG_CURATE_BUDGET),
                    ) {
                        eprintln!("[agent-memory] background auto-curate warning: {}", err);
                    }
                }
                Err(err) => {
                    eprintln!(
                        "[agent-memory] background auto-curate storage open error: {}",
                        err
                    );
                }
            }
        });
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
            "description": "Step 1: Search past local agent conversations and raw event logs using SQLite FTS5 (native Korean trigram + short-token fallback). Supports quoted phrases, -term negation, and automatic OR fallback when multi-term AND returns 0 hits. Returns a compact index with event IDs and ~Nt token estimates; follow up with get_session_context or get_event_detail.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "query": {
                        "type": "string",
                        "description": "Keywords, quoted phrases, or -excluded terms (supports Korean, English, error messages, code identifiers)."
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
                    "curated_only": {
                        "type": "boolean",
                        "default": false,
                        "description": "Return only curated signal events (decision, preference, resolution)."
                    },
                    "curation_kind": {
                        "type": "string",
                        "enum": CurationKind::ALL.iter().map(|k| k.as_str()).collect::<Vec<_>>(),
                        "description": "Filter by exact curation kind."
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
                        "description": "Sort by composite relevance (default) or most recent timestamp."
                    },
                    "limit": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": 50,
                        "default": 10
                    },
                    "response_format": {
                        "type": "string",
                        "enum": ["compact", "json"],
                        "default": "compact",
                        "description": "Output format: 'compact' (default, token-efficient nonce-framed text) or 'json'."
                    }
                },
                "required": ["query"]
            }
        },
        {
            "name": "get_session_context",
            "description": "Step 2: Retrieve the surrounding conversation flow (before and after events) around a specific event_id found via search_memory.",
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
                    },
                    "response_format": {
                        "type": "string",
                        "enum": ["compact", "json"],
                        "default": "compact",
                        "description": "Output format: 'compact' (default, token-efficient nonce-framed text) or 'json'."
                    }
                },
                "required": ["event_id"]
            }
        },
        {
            "name": "get_event_detail",
            "description": "Step 3: Read full content for one event_id (with pagination) or a batch of event_ids (with fair per-record budgeting). Set full=true to read untruncated tool_result text from the original local transcript file.",
            "inputSchema": {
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
                        "maxItems": 20,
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
                        "maximum": 64000,
                        "default": 8000,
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
                        "description": "Optional agent filter (e.g. 'antigravity', 'opencode')."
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
                    },
                    "response_format": {
                        "type": "string",
                        "enum": ["compact", "json"],
                        "default": "compact",
                        "description": "Output format: 'compact' (default, token-efficient nonce-framed text) or 'json'."
                    }
                }
            }
        },
        {
            "name": "remember",
            "description": "Save a curated memory (pattern, troubleshooting, preference, or session_summary) while keeping raw logs intact. Use topic_key (e.g. 'infra/nfs-mount') to supersede older versions of the same topic; check existing topics first with recall(list_topics=true) to avoid duplicates.",
            "inputSchema": {
                "type": "object",
                "required": ["kind", "title", "summary"],
                "properties": {
                    "kind": {
                        "type": "string",
                        "enum": ["pattern", "troubleshooting", "preference", "session_summary"],
                        "description": "pattern (how/why something succeeded), troubleshooting (recurring issue + fix), preference (ongoing user rule/style), or session_summary (compressed session recap)."
                    },
                    "title": {
                        "type": "string",
                        "description": "One-line concise title shown in compact recall indexes."
                    },
                    "summary": {
                        "type": "string",
                        "description": "Core takeaway, decision rationale, or checklist (3-5 lines)."
                    },
                    "details": {
                        "type": "string",
                        "description": "Optional detailed commands, snippets, or context."
                    },
                    "project_path": {
                        "type": "string",
                        "description": "Optional project path scope. Omit for global/cross-project knowledge."
                    },
                    "topic_key": {
                        "type": "string",
                        "description": "Normalized topic slug (e.g. 'infra/nfs-mount'). Reusing an existing topic_key in the same scope supersedes the previous active entry."
                    },
                    "tags": {
                        "type": "array",
                        "items": {"type": "string"},
                        "description": "Optional lowercase keyword tags."
                    },
                    "source_session_id": {
                        "type": "string",
                        "description": "Optional session_id this memory was distilled from."
                    },
                    "source_event_ids": {
                        "type": "array",
                        "items": {"type": "integer"},
                        "description": "Optional raw event IDs supporting this memory."
                    },
                    "response_format": {
                        "type": "string",
                        "enum": ["compact", "json"],
                        "default": "compact"
                    }
                }
            }
        },
        {
            "name": "recall",
            "description": "Recall curated memories (patterns, troubleshooting playbooks, preferences, session summaries) before searching raw logs. Supports FTS5 + Korean short-token search, project scoping (with global fallback), and list_topics=true to inspect active topic_keys.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "query": {
                        "type": "string",
                        "description": "Optional search keywords."
                    },
                    "kind": {
                        "type": "string",
                        "enum": ["pattern", "troubleshooting", "preference", "session_summary"],
                        "description": "Optional curated memory kind filter."
                    },
                    "project_path": {
                        "type": "string",
                        "description": "Optional project path; matching entries are ranked first."
                    },
                    "include_global": {
                        "type": "boolean",
                        "default": true,
                        "description": "Include global (project_path=NULL) entries alongside project_path matches (default: true)."
                    },
                    "topic_key": {
                        "type": "string",
                        "description": "Optional exact topic_key filter."
                    },
                    "status": {
                        "type": "string",
                        "enum": ["active", "superseded", "archived"],
                        "default": "active"
                    },
                    "list_topics": {
                        "type": "boolean",
                        "default": false,
                        "description": "Return compact 1-line topic index (id, kind, topic_key, title) without incrementing recall_count."
                    },
                    "include_details": {
                        "type": "boolean",
                        "default": false,
                        "description": "Include full details field in compact output (default: false)."
                    },
                    "limit": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": 100,
                        "default": 20
                    },
                    "response_format": {
                        "type": "string",
                        "enum": ["compact", "json"],
                        "default": "compact"
                    }
                }
            }
        }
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

pub fn call_tool(storage: &mut Storage, cfg: &Config, name: &str, args: &Value) -> Result<Value> {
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
    let (_, value) = execute_tool(storage, cfg, coordinator, name, args, false)?;
    Ok(value)
}

pub fn call_tool_formatted_with_coordinator(
    storage: &mut Storage,
    cfg: &Config,
    coordinator: &SyncCoordinator,
    name: &str,
    args: &Value,
) -> Result<String> {
    let format = parse_response_format(args)?;
    let (compact_text, json_value) = execute_tool(
        storage,
        cfg,
        coordinator,
        name,
        args,
        format == ResponseFormat::Compact,
    )?;
    match format {
        ResponseFormat::Compact => Ok(frame_untrusted(&compact_text)),
        ResponseFormat::Json => Ok(serde_json::to_string(&json_value)?),
    }
}

fn execute_tool(
    storage: &mut Storage,
    cfg: &Config,
    coordinator: &SyncCoordinator,
    name: &str,
    args: &Value,
    render_compact: bool,
) -> Result<(String, Value)> {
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
        match ingest::try_acquire_sync_lock(&cfg.db_path)? {
            Some(_lock) => {
                let adapters = ingest::default_adapters(cfg);
                let report = ingest::sync_all(storage, &adapters, cfg, Some(budget))?;
                coordinator.record_sync_now();
                if report.events_inserted > 0 {
                    coordinator.spawn_background_curation(cfg);
                }
                sync_meta(&report)
            }
            None => json!({
                "sync_in_progress": true,
                "note": "Another agent-memory process is currently syncing; serving newest committed records from SQLite WAL."
            }),
        }
    };

    match name {
        TOOL_SEARCH_MEMORY => {
            let t0 = Instant::now();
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

            let curation_kind = opt_str(args, "curation_kind")
                .map(|s| s.parse::<CurationKind>())
                .transpose()?;

            let q = SearchQuery {
                query: query_str.to_string(),
                source_agent: opt_str(args, "source_agent"),
                project: opt_str(args, "project"),
                boost_project: opt_str(args, "boost_project"),
                session_id: opt_str(args, "session_id"),
                role,
                event_type,
                date_from: opt_str(args, "date_from"),
                date_to: opt_str(args, "date_to"),
                curated_only: opt_bool(args, "curated_only", false)?,
                curation_kind,
                include_subagents: opt_bool(args, "include_subagents", true)?,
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

            let res = storage.search_with_meta(&q)?;
            if cfg.usage_metrics {
                let caller = caller_agent_name();
                let elapsed_ms = t0.elapsed().as_millis() as u64;
                let _ = storage.record_search_usage(
                    &caller,
                    "search_memory",
                    query_str,
                    &res.hits,
                    res.relaxed_or,
                    elapsed_ms,
                );
            }
            if render_compact {
                let text = format_search_compact(&res.hits, res.relaxed_or, &sync_status);
                Ok((text, Value::Null))
            } else {
                let payload = json!({
                    "hits": res.hits,
                    "count": res.hits.len(),
                    "relaxed_or": res.relaxed_or,
                    "sync": sync_status,
                });
                Ok((String::new(), payload))
            }
        }
        TOOL_GET_SESSION_CONTEXT => {
            let t0 = Instant::now();
            let event_id = args
                .get("event_id")
                .and_then(Value::as_i64)
                .ok_or_else(|| anyhow!("missing required integer argument 'event_id'"))?;
            let before = args.get("before").and_then(Value::as_u64).unwrap_or(3) as usize;
            let after = args.get("after").and_then(Value::as_u64).unwrap_or(3) as usize;
            let max_chars = args
                .get("max_chars")
                .and_then(Value::as_u64)
                .unwrap_or(8000) as usize;

            let ctx = storage.get_session_context(event_id, before, after, max_chars)?;
            if cfg.usage_metrics {
                let caller = caller_agent_name();
                let elapsed_ms = t0.elapsed().as_millis() as u64;
                let _ = storage.record_followup_usage(
                    &caller,
                    TOOL_GET_SESSION_CONTEXT,
                    &[event_id],
                    ctx.events.len(),
                    elapsed_ms,
                );
            }
            if render_compact {
                Ok((format_context_compact(&ctx), Value::Null))
            } else {
                Ok((String::new(), serde_json::to_value(ctx)?))
            }
        }
        TOOL_GET_EVENT_DETAIL => {
            let t0 = Instant::now();
            let ids = collect_event_ids(args)?;
            let full = opt_bool(args, "full", false)?;
            let redact = cfg.redact_secrets;

            if ids.len() == 1 {
                let offset = args.get("offset").and_then(Value::as_u64).unwrap_or(0) as usize;
                let limit = args.get("limit").and_then(Value::as_u64).unwrap_or(8000) as usize;
                let detail = storage.get_event_detail_with_offset(
                    ids[0],
                    offset,
                    limit,
                    full,
                    |file, byte_offset, line| {
                        ingest::read_raw_content_from_source(file, byte_offset, line, redact)
                    },
                )?;
                if cfg.usage_metrics {
                    let caller = caller_agent_name();
                    let elapsed_ms = t0.elapsed().as_millis() as u64;
                    let _ = storage.record_followup_usage(
                        &caller,
                        TOOL_GET_EVENT_DETAIL,
                        &ids,
                        1,
                        elapsed_ms,
                    );
                }
                if render_compact {
                    Ok((format_detail_compact(&detail), Value::Null))
                } else {
                    Ok((String::new(), serde_json::to_value(detail)?))
                }
            } else {
                let total_budget = args
                    .get("limit")
                    .and_then(Value::as_u64)
                    .unwrap_or(16_000)
                    .clamp(1000, 64_000) as usize;
                let per_item_limit = (total_budget / ids.len()).max(500);

                let mut items = Vec::with_capacity(ids.len());
                let mut found_count = 0usize;
                for &id in &ids {
                    if storage.get_event(id)?.is_none() {
                        items.push(BatchDetailItem::NotFound(id));
                    } else {
                        let detail = storage.get_event_detail_with_offset(
                            id,
                            0,
                            per_item_limit,
                            full,
                            |file, byte_offset, line| {
                                ingest::read_raw_content_from_source(
                                    file,
                                    byte_offset,
                                    line,
                                    redact,
                                )
                            },
                        )?;
                        found_count += 1;
                        items.push(BatchDetailItem::Found(Box::new(detail)));
                    }
                }
                if cfg.usage_metrics {
                    let caller = caller_agent_name();
                    let elapsed_ms = t0.elapsed().as_millis() as u64;
                    let _ = storage.record_followup_usage(
                        &caller,
                        TOOL_GET_EVENT_DETAIL,
                        &ids,
                        found_count,
                        elapsed_ms,
                    );
                }

                if render_compact {
                    Ok((format_details_batch_compact(&items), Value::Null))
                } else {
                    let json_items: Vec<Value> = items
                        .into_iter()
                        .map(|item| match item {
                            BatchDetailItem::Found(detail) => {
                                json!({"found": true, "detail": detail})
                            }
                            BatchDetailItem::NotFound(id) => {
                                json!({"event_id": id, "found": false, "error": "not found"})
                            }
                        })
                        .collect();
                    let count = json_items.len();
                    Ok((String::new(), json!({"items": json_items, "count": count})))
                }
            }
        }
        TOOL_LIST_RECENT_SESSIONS => {
            let t0 = Instant::now();
            let project = opt_str(args, "project");
            let source_agent = opt_str(args, "source_agent");
            let include_subagents = opt_bool(args, "include_subagents", false)?;
            let limit = args.get("limit").and_then(Value::as_u64).unwrap_or(10) as usize;

            let sessions = storage.list_recent_sessions(
                project.as_deref(),
                source_agent.as_deref(),
                include_subagents,
                limit,
            )?;
            if cfg.usage_metrics {
                let caller = caller_agent_name();
                let elapsed_ms = t0.elapsed().as_millis() as u64;
                let _ = storage.record_other_usage(
                    &caller,
                    TOOL_LIST_RECENT_SESSIONS,
                    sessions.len(),
                    elapsed_ms,
                );
            }
            if render_compact {
                Ok((
                    format_sessions_compact(&sessions, &sync_status),
                    Value::Null,
                ))
            } else {
                let payload = json!({
                    "sessions": sessions,
                    "count": sessions.len(),
                    "sync": sync_status,
                });
                Ok((String::new(), payload))
            }
        }
        TOOL_REMEMBER => {
            let t0 = Instant::now();
            let kind = opt_str(args, "kind")
                .ok_or_else(|| anyhow!("missing required string argument 'kind'"))?
                .parse::<CuratedMemoryKind>()?;
            let title = opt_str(args, "title")
                .ok_or_else(|| anyhow!("missing required string argument 'title'"))?;
            let summary = opt_str(args, "summary")
                .ok_or_else(|| anyhow!("missing required string argument 'summary'"))?;
            let tags = opt_str_vec(args, "tags")?;
            let source_event_ids = opt_i64_vec(args, "source_event_ids")?;

            let input = CuratedMemoryInput {
                kind,
                project_path: opt_str(args, "project_path"),
                topic_key: opt_str(args, "topic_key"),
                title,
                summary,
                details: opt_str(args, "details"),
                tags,
                source_session_id: opt_str(args, "source_session_id"),
                source_event_ids,
            };
            let result = storage.remember_memory(&input)?;
            if cfg.usage_metrics {
                let caller = caller_agent_name();
                let elapsed_ms = t0.elapsed().as_millis() as u64;
                let _ = storage.record_other_usage(&caller, TOOL_REMEMBER, 1, elapsed_ms);
            }
            if render_compact {
                Ok((format_remember_compact(&result, &sync_status), Value::Null))
            } else {
                Ok((
                    String::new(),
                    json!({
                        "memory": result,
                        "sync": sync_status,
                    }),
                ))
            }
        }
        TOOL_RECALL => {
            let t0 = Instant::now();
            let kind = opt_str(args, "kind")
                .map(|s| s.parse::<CuratedMemoryKind>())
                .transpose()?;
            let status = opt_str(args, "status")
                .map(|s| s.parse::<CuratedMemoryStatus>())
                .transpose()?;
            let list_topics = opt_bool(args, "list_topics", false)?;
            let include_details = opt_bool(args, "include_details", false)?;
            let include_global = opt_bool(args, "include_global", true)?;
            let limit = args.get("limit").and_then(Value::as_u64).unwrap_or(20) as usize;

            let q = RecallQuery {
                query: opt_str(args, "query"),
                kind,
                project_path: opt_str(args, "project_path"),
                include_global,
                topic_key: opt_str(args, "topic_key"),
                status,
                list_topics,
                record_recall: !list_topics,
                limit,
            };
            let records = storage.recall_memories(&q)?;
            if cfg.usage_metrics {
                let caller = caller_agent_name();
                let elapsed_ms = t0.elapsed().as_millis() as u64;
                let _ = storage.record_other_usage(&caller, TOOL_RECALL, records.len(), elapsed_ms);
            }
            if render_compact {
                Ok((
                    format_recall_compact(&records, list_topics, include_details, &sync_status),
                    Value::Null,
                ))
            } else {
                Ok((
                    String::new(),
                    json!({
                        "memories": records,
                        "count": records.len(),
                        "sync": sync_status,
                    }),
                ))
            }
        }
        other => Err(anyhow!("unknown tool '{}'", other)),
    }
}

fn opt_bool(args: &Value, key: &str, default: bool) -> Result<bool> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(default),
        Some(Value::Bool(b)) => Ok(*b),
        Some(_) => Err(anyhow!("invalid boolean argument '{}'", key)),
    }
}

fn caller_agent_name() -> String {
    std::env::var("AGENT_MEMORY_CALLER")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "mcp".to_string())
}

fn collect_event_ids(args: &Value) -> Result<Vec<i64>> {
    let mut ids = Vec::new();
    let mut seen = HashSet::new();

    if let Some(id_val) = args.get("event_id") {
        if !id_val.is_null() {
            let id = id_val
                .as_i64()
                .ok_or_else(|| anyhow!("invalid integer argument 'event_id'"))?;
            if seen.insert(id) {
                ids.push(id);
            }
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
                if seen.insert(id) {
                    ids.push(id);
                    if ids.len() >= 20 {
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

fn opt_str(args: &Value, key: &str) -> Option<String> {
    args.get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)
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

fn opt_i64_vec(args: &Value, key: &str) -> Result<Vec<i64>> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(Vec::new()),
        Some(Value::Array(arr)) => {
            let mut out = Vec::with_capacity(arr.len());
            for item in arr {
                let n = item
                    .as_i64()
                    .ok_or_else(|| anyhow!("'{}' elements must be integers", key))?;
                out.push(n);
            }
            Ok(out)
        }
        Some(_) => Err(anyhow!("invalid array argument '{}'", key)),
    }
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
