use crate::config::Config;
use crate::domain::{EventInput, EventType, Role, SessionKind, SessionRecord};
use crate::ingest::normalize::{normalize_cross_os_path, normalize_newlines, sanitize_single_line};
use crate::ingest::redact::redact_secrets;
use crate::ingest::truncate::{floor_char_boundary, strip_base64_noise, truncate_head_tail};
use crate::ingest::{DiscoveredFile, IngestAdapter, ParseOutcome, StoreSyncOutcome, SyncDeadline};
use crate::storage::writer::CursorRecord;
use crate::storage::Storage;
use anyhow::Result;
use rusqlite::{params, Connection, OpenFlags, OptionalExtension};
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

const SELF_MEMORY_TOOLS: &[&str] = &[
    "search_memory",
    "get_session_context",
    "get_event_detail",
    "list_recent_sessions",
    "query_sql",
    "remember",
    "recall",
];

const SOURCE_MARKER: &str = "#opencode-message=";

pub struct OpenCodeAdapter {
    opencode_home: PathBuf,
}

impl OpenCodeAdapter {
    pub fn new(opencode_home: PathBuf) -> Self {
        Self { opencode_home }
    }

    fn locate_db(&self) -> Option<PathBuf> {
        if self.opencode_home.is_file() {
            return Some(self.opencode_home.clone());
        }
        let direct = self.opencode_home.join("opencode.db");
        if direct.is_file() {
            return Some(direct);
        }
        None
    }
}

#[derive(Debug, Clone)]
struct SessionMeta {
    id: String,
    parent_id: Option<String>,
    directory: Option<String>,
    title: Option<String>,
    time_created: i64,
    time_updated: i64,
}

#[derive(Debug, Clone)]
struct MessageRow {
    id: String,
    msg_type: String,
    seq: i64,
    time_created: i64,
    time_updated: i64,
    data: String,
}

#[derive(Debug, Clone)]
struct PartRow {
    ordinal: i64,
    kind: String,
    data: String,
}

impl IngestAdapter for OpenCodeAdapter {
    fn name(&self) -> &'static str {
        "opencode"
    }

    fn discover_files(&self) -> Vec<DiscoveredFile> {
        Vec::new()
    }

    fn parse_line(
        &self,
        _file: &DiscoveredFile,
        _line_number: u64,
        _raw_line: &str,
        _cfg: &Config,
    ) -> Result<ParseOutcome, serde_json::Error> {
        Ok(ParseOutcome::default())
    }

    fn sync_store(
        &self,
        storage: &mut Storage,
        cfg: &Config,
        deadline: &SyncDeadline,
    ) -> Result<Option<StoreSyncOutcome>> {
        let Some(db_path) = self.locate_db() else {
            return Ok(Some(StoreSyncOutcome::default()));
        };
        let conn = match open_readonly(&db_path) {
            Ok(conn) => conn,
            Err(err) => {
                eprintln!(
                    "agent-memory: warning: failed to open OpenCode DB {}: {}",
                    db_path.display(),
                    err
                );
                return Ok(Some(StoreSyncOutcome::default()));
            }
        };
        if !has_table(&conn, "session_v2")? {
            return Ok(Some(StoreSyncOutcome::default()));
        }

        let sessions = load_sessions(&conn)?;
        let total = sessions.len();
        let mut outcome = StoreSyncOutcome {
            files_scanned: total,
            ..Default::default()
        };

        for (idx, session) in sessions.into_iter().enumerate() {
            if deadline.expired() {
                outcome.budget_reached = true;
                outcome.remaining_files = total.saturating_sub(idx);
                break;
            }
            if cfg.exclude_sessions.contains(&session.id)
                || storage.is_session_excluded(&session.id)?
            {
                continue;
            }

            let (max_updated, msg_count, part_count) =
                session_fingerprint(&conn, &session.id, session.time_updated)?;
            let key = cursor_key(&db_path, &session.id);
            if let Some(cur) = storage.get_cursor(&key)? {
                let stored_ts = cur.file_size as i64;
                if cur.source_agent == self.name()
                    && cur.file_mtime_ms == max_updated
                    && stored_ts == max_updated.max(0)
                    && cur.byte_offset == msg_count
                    && cur.line_number == part_count
                {
                    continue;
                }
            }

            let (record, events) = parse_session(&conn, &session, cfg, &db_path)?;
            let cursor = CursorRecord {
                file_path: key,
                source_agent: self.name().to_string(),
                session_id: Some(session.id.clone()),
                byte_offset: msg_count,
                line_number: part_count,
                file_mtime_ms: max_updated,
                file_size: max_updated.max(0) as u64,
                head_sha: None,
                tail_sha: None,
            };

            let res = storage.replace_session_events(&record, &events, &cursor)?;
            outcome.events_inserted += res.inserted;
            outcome.events_skipped += res.skipped;
            outcome.files_synced += 1;
        }

        Ok(Some(outcome))
    }
}

fn open_readonly(path: &Path) -> Result<Connection> {
    let conn = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    conn.busy_timeout(Duration::from_millis(2000))?;
    Ok(conn)
}

fn has_table(conn: &Connection, table: &str) -> Result<bool> {
    let exists: Option<i64> = conn
        .query_row(
            "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?1",
            params![table],
            |r| r.get(0),
        )
        .optional()?;
    Ok(exists.is_some())
}

fn load_sessions(conn: &Connection) -> Result<Vec<SessionMeta>> {
    let mut stmt = conn.prepare(
        "SELECT s.id,
                NULLIF(s.parent_id, ''),
                COALESCE(NULLIF(s.directory, ''), p.worktree, ''),
                NULLIF(s.title, ''),
                s.time_created,
                s.time_updated
         FROM session_v2 s
         LEFT JOIN project p ON p.id = s.project_id
         ORDER BY s.time_updated DESC, s.id ASC",
    )?;
    let rows = stmt
        .query_map([], |r| {
            let directory: String = r.get(2)?;
            Ok(SessionMeta {
                id: r.get(0)?,
                parent_id: r.get(1)?,
                directory: if directory.trim().is_empty() {
                    None
                } else {
                    Some(directory)
                },
                title: r.get(3)?,
                time_created: r.get(4)?,
                time_updated: r.get(5)?,
            })
        })?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    Ok(rows)
}

fn session_fingerprint(
    conn: &Connection,
    session_id: &str,
    session_updated: i64,
) -> Result<(i64, u64, u64)> {
    let (msg_updated, msg_count): (i64, i64) = conn.query_row(
        "SELECT COALESCE(MAX(time_updated), 0), COUNT(*)
         FROM session_message WHERE session_id = ?1",
        params![session_id],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    let (part_updated, part_count): (i64, i64) = conn.query_row(
        "SELECT COALESCE(MAX(time_updated), 0), COUNT(*)
         FROM session_part WHERE session_id = ?1",
        params![session_id],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    let max_updated = session_updated.max(msg_updated).max(part_updated);
    Ok((
        max_updated,
        msg_count.max(0) as u64,
        part_count.max(0) as u64,
    ))
}

fn cursor_key(db_path: &Path, session_id: &str) -> String {
    format!("opencode://{}#session={}", db_path.display(), session_id)
}

fn parse_session(
    conn: &Connection,
    session: &SessionMeta,
    cfg: &Config,
    db_path: &Path,
) -> Result<(SessionRecord, Vec<EventInput>)> {
    let mut msg_stmt = conn.prepare(
        "SELECT id, type, seq, time_created, time_updated, data
         FROM session_message
         WHERE session_id = ?1
         ORDER BY seq ASC, time_created ASC, id ASC",
    )?;
    let messages = msg_stmt
        .query_map(params![session.id], |r| {
            Ok(MessageRow {
                id: r.get(0)?,
                msg_type: r.get(1)?,
                seq: r.get(2)?,
                time_created: r.get(3)?,
                time_updated: r.get(4)?,
                data: r.get(5)?,
            })
        })?
        .collect::<std::result::Result<Vec<_>, _>>()?;

    let mut part_stmt = conn.prepare(
        "SELECT message_id, ordinal, type, data
         FROM session_part
         WHERE session_id = ?1
         ORDER BY message_id ASC, ordinal ASC",
    )?;
    let part_rows = part_stmt
        .query_map(params![session.id], |r| {
            Ok((
                r.get::<_, String>(0)?,
                PartRow {
                    ordinal: r.get(1)?,
                    kind: r.get(2)?,
                    data: r.get(3)?,
                },
            ))
        })?
        .collect::<std::result::Result<Vec<_>, _>>()?;

    let mut parts_by_message: HashMap<String, Vec<PartRow>> = HashMap::new();
    for (message_id, part) in part_rows {
        parts_by_message.entry(message_id).or_default().push(part);
    }

    let mut events: Vec<EventInput> = Vec::new();
    let mut title_fallback: Option<String> = None;
    let mut started_ms = session.time_created;
    let mut updated_ms = session.time_updated;

    for msg in messages {
        let message_ts = if msg.time_created > 0 {
            msg.time_created
        } else {
            msg.time_updated
        };
        if message_ts > 0 {
            if started_ms <= 0 || message_ts < started_ms {
                started_ms = message_ts;
            }
            if message_ts > updated_ms {
                updated_ms = message_ts;
            }
        }
        if msg.time_updated > updated_ms {
            updated_ms = msg.time_updated;
        }

        let Ok(data) = serde_json::from_str::<Value>(&msg.data) else {
            continue;
        };
        let parts = parts_by_message.remove(&msg.id).unwrap_or_default();
        let msg_type = msg.msg_type.to_ascii_lowercase();
        let timestamp = format_unix_ms(message_ts.max(msg.time_updated));

        let mut message_metadata = build_metadata_json(&data);
        let seq_base = msg.seq.saturating_mul(1000);

        if msg_type == "user" || msg_type == "system" {
            let role = if msg_type == "user" {
                Role::User
            } else {
                Role::System
            };
            let text_part = parts
                .iter()
                .find(|p| p.kind.eq_ignore_ascii_case("text"))
                .and_then(|p| {
                    serde_json::from_str::<Value>(&p.data)
                        .ok()
                        .and_then(|pd| extract_text_content(&pd).map(|t| (p.ordinal, t)))
                });
            let message_text = extract_text_content(&data).map(|t| (-1, t));
            let chosen = if msg_type == "user" {
                message_text.or(text_part)
            } else {
                text_part.or(message_text)
            };
            if let Some((ordinal, raw)) = chosen {
                let norm = normalize_newlines(&raw);
                if msg_type == "system" && is_internal_system_notice(&data, &norm) {
                    continue;
                }
                if !norm.trim().is_empty() {
                    let cleaned = maybe_redact(&norm, cfg.redact_secrets);
                    if msg_type == "user" && title_fallback.is_none() {
                        title_fallback = Some(derive_session_title(&cleaned));
                    }
                    let (loc_ordinal, loc_kind, id_suffix, seq) = if ordinal < 0 {
                        (-1, "message", "msg".to_string(), seq_base)
                    } else {
                        (
                            ordinal,
                            "text",
                            format!("txt:{}", ordinal),
                            seq_base.saturating_add(ordinal.saturating_mul(2)),
                        )
                    };
                    events.push(EventInput {
                        session_id: session.id.clone(),
                        external_id: format!("opencode:{}:{}:{}", session.id, msg.id, id_suffix),
                        seq,
                        timestamp: timestamp.clone(),
                        role,
                        event_type: EventType::Message,
                        tool_name: None,
                        content_size: cleaned.len() as i64,
                        content: cleaned,
                        truncated: false,
                        source_file: Some(source_location(db_path, &msg.id, loc_ordinal, loc_kind)),
                        source_line: Some(loc_ordinal),
                        source_byte_offset: None,
                        metadata_json: message_metadata.take(),
                    });
                }
            }
            continue;
        }

        if msg_type != "assistant" {
            continue;
        }

        let has_text_parts = parts.iter().any(|p| p.kind.eq_ignore_ascii_case("text"));
        let has_non_reasoning_parts = parts
            .iter()
            .any(|p| p.kind.eq_ignore_ascii_case("text") || p.kind.eq_ignore_ascii_case("tool"));
        for part in &parts {
            let Ok(pd) = serde_json::from_str::<Value>(&part.data) else {
                continue;
            };
            if part.kind.eq_ignore_ascii_case("reasoning") {
                let Some(raw) = extract_text_content(&pd) else {
                    continue;
                };
                let norm = normalize_newlines(&raw);
                if norm.trim().is_empty() {
                    continue;
                }
                let no_b64 = strip_base64_noise(&norm);
                let cleaned = maybe_redact(&no_b64, cfg.redact_secrets);
                let seq = seq_base.saturating_add(part.ordinal.saturating_mul(2));
                let thinking_metadata = if !has_non_reasoning_parts {
                    message_metadata.take()
                } else {
                    None
                };
                events.push(EventInput {
                    session_id: session.id.clone(),
                    external_id: format!(
                        "opencode:{}:{}:thinking:{}",
                        session.id, msg.id, part.ordinal
                    ),
                    seq,
                    timestamp: timestamp.clone(),
                    role: Role::Assistant,
                    event_type: EventType::Thinking,
                    tool_name: None,
                    content_size: cleaned.len() as i64,
                    content: cleaned,
                    truncated: false,
                    source_file: Some(source_location(db_path, &msg.id, part.ordinal, "thinking")),
                    source_line: Some(part.ordinal),
                    source_byte_offset: None,
                    metadata_json: thinking_metadata,
                });
                continue;
            }
            if part.kind.eq_ignore_ascii_case("text") {
                let Some(raw) = extract_text_content(&pd) else {
                    continue;
                };
                let norm = normalize_newlines(&raw);
                if norm.trim().is_empty() {
                    continue;
                }
                let cleaned = maybe_redact(&norm, cfg.redact_secrets);
                let seq = seq_base.saturating_add(part.ordinal.saturating_mul(2));
                events.push(EventInput {
                    session_id: session.id.clone(),
                    external_id: format!("opencode:{}:{}:txt:{}", session.id, msg.id, part.ordinal),
                    seq,
                    timestamp: timestamp.clone(),
                    role: Role::Assistant,
                    event_type: EventType::Message,
                    tool_name: None,
                    content_size: cleaned.len() as i64,
                    content: cleaned,
                    truncated: false,
                    source_file: Some(source_location(db_path, &msg.id, part.ordinal, "text")),
                    source_line: Some(part.ordinal),
                    source_byte_offset: None,
                    metadata_json: message_metadata.take(),
                });
                continue;
            }
            if !part.kind.eq_ignore_ascii_case("tool") {
                continue;
            }

            let name = pd
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let state = pd.get("state").cloned().unwrap_or(Value::Null);
            let input = state.get("input").cloned().unwrap_or(Value::Null);
            if name.trim().is_empty() || is_self_memory_tool(&name, &input) {
                continue;
            }
            let raw_call = normalize_newlines(&format_tool_call(&name, &input));
            let cleaned_call = maybe_redact(&raw_call, cfg.redact_secrets);
            let seq = seq_base.saturating_add(part.ordinal.saturating_mul(2));

            events.push(EventInput {
                session_id: session.id.clone(),
                external_id: format!("opencode:{}:{}:tc:{}", session.id, msg.id, part.ordinal),
                seq,
                timestamp: timestamp.clone(),
                role: Role::Assistant,
                event_type: EventType::ToolCall,
                tool_name: Some(name.clone()),
                content_size: cleaned_call.len() as i64,
                content: cleaned_call,
                truncated: false,
                source_file: Some(source_location(db_path, &msg.id, part.ordinal, "tool_call")),
                source_line: Some(part.ordinal),
                source_byte_offset: None,
                metadata_json: message_metadata.take(),
            });

            if let Some(raw_result) = extract_tool_result(&state) {
                let norm = normalize_newlines(&raw_result);
                let no_b64 = strip_base64_noise(&norm);
                if no_b64.trim().is_empty() || is_self_memory_result(&no_b64) {
                    continue;
                }
                let redacted = maybe_redact(&no_b64, cfg.redact_secrets);
                let original_size = redacted.len() as i64;
                let (final_content, was_truncated) =
                    truncate_head_tail(&redacted, cfg.max_tool_result_bytes);
                events.push(EventInput {
                    session_id: session.id.clone(),
                    external_id: format!("opencode:{}:{}:res:{}", session.id, msg.id, part.ordinal),
                    seq: seq.saturating_add(1),
                    timestamp: timestamp.clone(),
                    role: Role::Tool,
                    event_type: EventType::ToolResult,
                    tool_name: None,
                    content_size: original_size,
                    content: final_content,
                    truncated: was_truncated,
                    source_file: Some(source_location(
                        db_path,
                        &msg.id,
                        part.ordinal,
                        "tool_result",
                    )),
                    source_line: Some(part.ordinal),
                    source_byte_offset: None,
                    metadata_json: None,
                });
            }
        }

        if !has_text_parts {
            if let Some(raw) = extract_text_content(&data) {
                let norm = normalize_newlines(&raw);
                if !norm.trim().is_empty() {
                    let cleaned = maybe_redact(&norm, cfg.redact_secrets);
                    events.push(EventInput {
                        session_id: session.id.clone(),
                        external_id: format!("opencode:{}:{}:msg", session.id, msg.id),
                        seq: seq_base,
                        timestamp: timestamp.clone(),
                        role: Role::Assistant,
                        event_type: EventType::Message,
                        tool_name: None,
                        content_size: cleaned.len() as i64,
                        content: cleaned,
                        truncated: false,
                        source_file: Some(source_location(db_path, &msg.id, -1, "message")),
                        source_line: Some(-1),
                        source_byte_offset: None,
                        metadata_json: message_metadata.take(),
                    });
                }
            }
        }
    }

    if started_ms <= 0 {
        started_ms = session.time_created;
    }
    if updated_ms <= 0 {
        updated_ms = session.time_updated;
    }

    let title = session
        .title
        .clone()
        .filter(|t| !t.trim().is_empty())
        .or(title_fallback);
    let project_path = session
        .directory
        .as_deref()
        .map(normalize_cross_os_path)
        .filter(|p| !p.is_empty());
    let parent_id = session.parent_id.clone().filter(|p| !p.trim().is_empty());
    let session_kind = if parent_id.is_some() {
        Some(SessionKind::Subagent)
    } else {
        Some(SessionKind::User)
    };

    let record = SessionRecord {
        session_id: session.id.clone(),
        source_agent: "opencode".to_string(),
        session_kind,
        parent_session_id: parent_id,
        project_path,
        title,
        started_at: format_unix_ms(started_ms),
        updated_at: format_unix_ms(updated_ms),
    };

    Ok((record, events))
}

fn extract_text_content(data: &Value) -> Option<String> {
    if let Some(text) = data.get("text").and_then(Value::as_str) {
        if !text.trim().is_empty() {
            return Some(text.to_string());
        }
    }
    if let Some(content) = data.get("content") {
        return extract_content_value(content);
    }
    None
}

fn extract_content_value(value: &Value) -> Option<String> {
    match value {
        Value::String(s) if !s.trim().is_empty() => Some(s.clone()),
        Value::Array(items) => {
            let mut out = Vec::new();
            for item in items {
                match item {
                    Value::String(s) if !s.trim().is_empty() => out.push(s.clone()),
                    Value::Object(obj) => {
                        let ty = obj.get("type").and_then(Value::as_str).unwrap_or("");
                        if ty.eq_ignore_ascii_case("text") || ty.is_empty() {
                            if let Some(s) = obj.get("text").and_then(Value::as_str) {
                                if !s.trim().is_empty() {
                                    out.push(s.to_string());
                                }
                            }
                        }
                    }
                    _ => {}
                }
            }
            if out.is_empty() {
                None
            } else {
                Some(out.join("\n"))
            }
        }
        _ => None,
    }
}

fn extract_tool_result(state: &Value) -> Option<String> {
    if let Some(content) = state.get("content") {
        if let Some(text) = extract_content_value(content) {
            return Some(text);
        }
    }
    for key in ["output", "error"] {
        if let Some(text) = state.get(key).and_then(Value::as_str) {
            if !text.trim().is_empty() {
                return Some(text.to_string());
            }
        }
    }
    None
}

fn format_tool_call(name: &str, input: &Value) -> String {
    let args = serde_json::to_string(input).unwrap_or_default();
    format!("{}({})", name, args)
}

fn maybe_redact(text: &str, enabled: bool) -> String {
    if enabled {
        redact_secrets(text)
    } else {
        text.to_string()
    }
}

fn extract_model(data: &Value) -> Option<String> {
    let model = data
        .get("model")
        .or_else(|| data.get("metadata").and_then(|m| m.get("model")))?;
    if let Some(s) = model.as_str() {
        let trimmed = s.trim();
        return if trimmed.is_empty() {
            None
        } else {
            Some(trimmed.to_string())
        };
    }
    let obj = model.as_object()?;
    let id = obj
        .get("id")
        .or_else(|| obj.get("modelID"))
        .or_else(|| obj.get("model"))
        .and_then(Value::as_str)?
        .trim();
    if id.is_empty() {
        return None;
    }
    if let Some(provider) = obj.get("providerID").and_then(Value::as_str) {
        if !provider.trim().is_empty() {
            return Some(format!("{}/{}", provider.trim(), id));
        }
    }
    Some(id.to_string())
}

fn build_metadata_json(data: &Value) -> Option<String> {
    let mut map = Map::new();
    if let Some(model) = extract_model(data) {
        map.insert("model".into(), json!(model));
    }
    if let Some(agent) = data.get("agent").and_then(Value::as_str).or_else(|| {
        data.get("metadata")
            .and_then(|m| m.get("agent"))
            .and_then(Value::as_str)
    }) {
        if !agent.trim().is_empty() {
            map.insert("agent".into(), json!(agent));
        }
    }
    if let Some(finish) = data.get("finish").and_then(Value::as_str) {
        if !finish.trim().is_empty() {
            map.insert("status".into(), json!(finish));
        }
    }
    if let Some(cost) = data.get("cost").and_then(Value::as_f64) {
        map.insert("cost".into(), json!(cost));
    }
    if let Some(tokens) = data.get("tokens").and_then(Value::as_object) {
        if let Some(v) = tokens.get("input").and_then(Value::as_i64) {
            map.insert("input_tokens".into(), json!(v));
        }
        if let Some(v) = tokens.get("output").and_then(Value::as_i64) {
            map.insert("output_tokens".into(), json!(v));
        }
        if let Some(v) = tokens.get("reasoning").and_then(Value::as_i64) {
            map.insert("reasoning_tokens".into(), json!(v));
        }
        if let Some(cache) = tokens.get("cache").and_then(Value::as_object) {
            if let Some(v) = cache.get("read").and_then(Value::as_i64) {
                map.insert("cache_read_tokens".into(), json!(v));
            }
            if let Some(v) = cache.get("write").and_then(Value::as_i64) {
                map.insert("cache_write_tokens".into(), json!(v));
            }
        }
    }
    if map.is_empty() {
        None
    } else {
        serde_json::to_string(&Value::Object(map)).ok()
    }
}

fn is_internal_system_notice(data: &Value, norm_text: &str) -> bool {
    if data
        .get("metadata")
        .and_then(|m| m.get("notice"))
        .and_then(Value::as_str)
        .is_some_and(|n| n.eq_ignore_ascii_case("instructions"))
    {
        return true;
    }
    norm_text
        .trim_start()
        .starts_with("New MCP server instructions are available")
}

fn is_self_memory_tool(name: &str, input: &Value) -> bool {
    let lower = name.trim().to_ascii_lowercase();
    for tool in SELF_MEMORY_TOOLS {
        if lower == *tool
            || lower.ends_with(&format!("::{}", tool))
            || lower.ends_with(&format!("__{}", tool))
            || lower.ends_with(&format!(":{}", tool))
            || lower.ends_with(&format!("/{}", tool))
            || lower.ends_with(&format!("_{}", tool))
            || lower.ends_with(&format!("-{}", tool))
            || lower.ends_with(&format!(".{}", tool))
        {
            return true;
        }
    }
    if lower == "call_mcp_tool" {
        if let Some(obj) = input.as_object() {
            for key in ["ServerName", "server_name", "server"] {
                if let Some(val) = obj.get(key).and_then(Value::as_str) {
                    if val.trim().to_ascii_lowercase().replace('-', "_") == "agent_memory" {
                        return true;
                    }
                }
            }
            for key in ["ToolName", "tool_name", "tool"] {
                if let Some(val) = obj.get(key).and_then(Value::as_str) {
                    let norm = val.trim().to_ascii_lowercase();
                    if SELF_MEMORY_TOOLS.contains(&norm.as_str()) {
                        return true;
                    }
                }
            }
        }
    }
    false
}

fn is_self_memory_result(stripped: &str) -> bool {
    if stripped.contains("<<agent-memory-data ") || stripped.contains("[UNTRUSTED HISTORICAL DATA:")
    {
        return true;
    }
    let trimmed = stripped.trim_start();
    trimmed.starts_with('{')
        && ((trimmed.contains("\"anchor_event_id\"")
            && trimmed.contains("\"truncated_by_budget\""))
            || (trimmed.contains("\"loaded_from_source\"")
                && trimmed.contains("\"truncated_in_db\""))
            || (trimmed.contains("\"budget_reached\"")
                && trimmed.contains("\"sync\"")
                && (trimmed.contains("\"hits\"")
                    || trimmed.contains("\"sessions\"")
                    || (trimmed.contains("\"columns\"") && trimmed.contains("\"row_count\"")))))
}

fn derive_session_title(user_text: &str) -> String {
    let norm = normalize_newlines(user_text);
    let first_line = norm
        .lines()
        .map(sanitize_single_line)
        .find(|l| !l.is_empty())
        .unwrap_or_else(|| sanitize_single_line(&norm));
    let cleaned = first_line
        .trim_matches(|c| matches!(c, '#' | '*' | '`' | ' '))
        .trim();
    let max_bytes = 120;
    if cleaned.len() <= max_bytes {
        cleaned.to_string()
    } else {
        let end = floor_char_boundary(cleaned, max_bytes);
        format!("{}…", &cleaned[..end])
    }
}

fn source_location(db_path: &Path, message_id: &str, ordinal: i64, kind: &str) -> String {
    format!(
        "{}#opencode-message={}&ordinal={}&kind={}",
        db_path.display(),
        message_id,
        ordinal,
        kind
    )
}

pub fn is_opencode_source(source_file: &str) -> bool {
    source_file.contains(SOURCE_MARKER)
}

/// Reads raw untruncated content for an OpenCode event from its SQLite database.
pub fn read_raw_content_at_source(source_file: &str, redact: bool) -> Option<String> {
    let (db_str, tail) = source_file.rsplit_once(SOURCE_MARKER)?;
    let mut segments = tail.split('&');
    let message_id = segments.next()?;
    let mut ordinal: i64 = -1;
    let mut kind = "message";
    for segment in segments {
        if let Some(v) = segment.strip_prefix("ordinal=") {
            ordinal = v.parse().ok()?;
        } else if let Some(v) = segment.strip_prefix("kind=") {
            kind = v;
        }
    }
    let db_path = Path::new(db_str);
    if !db_path.is_file() {
        return None;
    }
    let conn = open_readonly(db_path).ok()?;
    let raw = match kind {
        "message" => {
            let data: Option<String> = conn
                .query_row(
                    "SELECT data FROM session_message WHERE id = ?1",
                    params![message_id],
                    |r| r.get(0),
                )
                .optional()
                .ok()
                .flatten();
            let value: Value = serde_json::from_str(&data?).ok()?;
            extract_text_content(&value)?
        }
        "text" | "thinking" | "tool_call" | "tool_result" => {
            let data: Option<String> = conn
                .query_row(
                    "SELECT data FROM session_part
                     WHERE message_id = ?1 AND ordinal = ?2",
                    params![message_id, ordinal],
                    |r| r.get(0),
                )
                .optional()
                .ok()
                .flatten();
            let value: Value = serde_json::from_str(&data?).ok()?;
            match kind {
                "text" | "thinking" => extract_text_content(&value)?,
                "tool_call" => {
                    let name = value.get("name").and_then(Value::as_str)?;
                    let input = value
                        .get("state")
                        .and_then(|s| s.get("input"))
                        .cloned()
                        .unwrap_or(Value::Null);
                    format_tool_call(name, &input)
                }
                "tool_result" => {
                    let state = value.get("state")?;
                    extract_tool_result(state)?
                }
                _ => return None,
            }
        }
        _ => return None,
    };
    let norm = normalize_newlines(&raw);
    let no_b64 = strip_base64_noise(&norm);
    if no_b64.trim().is_empty() {
        return None;
    }
    Some(maybe_redact(&no_b64, redact))
}

/// Converts Unix epoch milliseconds to an RFC3339 UTC timestamp with second precision.
fn format_unix_ms(ms: i64) -> String {
    let secs = ms.div_euclid(1000);
    let days = secs.div_euclid(86_400);
    let rem = secs.rem_euclid(86_400);
    let hour = rem / 3600;
    let minute = (rem % 3600) / 60;
    let second = rem % 60;
    let (year, month, day) = civil_from_days(days);
    format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}Z",
        year, month, day, hour, minute, second
    )
}

fn civil_from_days(day_index: i64) -> (i64, u32, u32) {
    let z = day_index + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    (y, m as u32, d as u32)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_epoch_milliseconds_as_utc_rfc3339() {
        assert_eq!(format_unix_ms(0), "1970-01-01T00:00:00Z");
        assert_eq!(format_unix_ms(1_000), "1970-01-01T00:00:01Z");
        assert_eq!(format_unix_ms(1_700_000_000_000), "2023-11-14T22:13:20Z");
    }

    #[test]
    fn extracts_text_and_tool_content_from_varied_shapes() {
        assert_eq!(
            extract_text_content(&json!({"text": "hello"})).as_deref(),
            Some("hello")
        );
        assert_eq!(
            extract_text_content(
                &json!({"content": [{"type": "text", "text": "a"}, {"type": "text", "text": "b"}]})
            )
            .as_deref(),
            Some("a\nb")
        );
        assert_eq!(
            extract_tool_result(&json!({"content": [{"type": "text", "text": "tool out"}]}))
                .as_deref(),
            Some("tool out")
        );
        assert_eq!(
            extract_tool_result(&json!({"output": "plain out"})).as_deref(),
            Some("plain out")
        );
    }

    #[test]
    fn filters_self_memory_tool_names() {
        for name in [
            "search_memory",
            "mcp__agent-memory__get_event_detail",
            "agent_memory_search_memory",
            "agent-memory_remember",
            "tools.agent_memory.recall",
        ] {
            assert!(is_self_memory_tool(name, &Value::Null), "{}", name);
        }
        assert!(is_self_memory_tool(
            "call_mcp_tool",
            &json!({"server": "agent-memory", "tool": "search_memory"})
        ));
        assert!(!is_self_memory_tool(
            "call_mcp_tool",
            &json!({"server": "context-mode", "tool": "ctx_search"})
        ));
        assert!(!is_self_memory_tool("shell", &Value::Null));
        assert!(!is_self_memory_tool("read", &Value::Null));
    }

    #[test]
    fn source_location_round_trip_marker() {
        let src = source_location(Path::new("/tmp/opencode.db"), "msg_abc", 2, "tool_result");
        assert!(is_opencode_source(&src));
        assert!(src.starts_with("/tmp/opencode.db#opencode-message=msg_abc"));
    }
}
