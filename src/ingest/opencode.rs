use super::{
    derive_session_title, format_tool_call, is_self_memory_result, is_self_memory_tool,
    maybe_redact, StoreSyncOutcome, SyncDeadline, AGENT_OPENCODE,
};
use crate::config::Config;
use crate::domain::{EventInput, EventType, Role, SessionKind, SessionRecord};
use crate::ingest::truncate::{strip_base64_noise, truncate_head_tail};
use crate::storage::writer::CursorRecord;
use crate::storage::Storage;
use crate::text::{normalize_cross_os_path, normalize_newlines};
use anyhow::Result;
use rusqlite::{params, Connection, OpenFlags, OptionalExtension};
use serde_json::{json, Map, Value};
use std::borrow::Cow;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

const OPENCODE_DB_FILENAME: &str = "opencode.db";
const OPENCODE_BUSY_TIMEOUT_MS: u64 = 2_000;
const MSG_SEQ_STRIDE: i64 = 1_000;
const UNIX_SECONDS_MIN: i64 = 1_000_000_000;
const UNIX_SECONDS_MAX_EXCL: i64 = 10_000_000_000;
const SOURCE_MARKER: &str = "#opencode-message=";

const TABLE_PROJECT: &str = "project";
const TABLE_SESSION: &str = "session_v2";
const TABLE_MESSAGE: &str = "session_message";
const TABLE_PART: &str = "session_part";

const PART_TYPE_TEXT: &str = "text";
const PART_TYPE_REASONING: &str = "reasoning";
const PART_TYPE_TOOL: &str = "tool";

const SOURCE_KIND_TEXT: &str = "text";
const INTERNAL_NOTICE_PREFIX: &str = "New MCP server instructions are available";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SourceKind {
    Message,
    Text,
    Thinking,
    ToolCall,
    ToolResult,
}

impl SourceKind {
    fn as_str(self) -> &'static str {
        match self {
            Self::Message => EventType::Message.as_str(),
            Self::Text => SOURCE_KIND_TEXT,
            Self::Thinking => EventType::Thinking.as_str(),
            Self::ToolCall => EventType::ToolCall.as_str(),
            Self::ToolResult => EventType::ToolResult.as_str(),
        }
    }

    fn parse_exact(s: &str) -> Option<Self> {
        if s == SOURCE_KIND_TEXT {
            Some(Self::Text)
        } else if s == EventType::Message.as_str() {
            Some(Self::Message)
        } else if s == EventType::Thinking.as_str() {
            Some(Self::Thinking)
        } else if s == EventType::ToolCall.as_str() {
            Some(Self::ToolCall)
        } else if s == EventType::ToolResult.as_str() {
            Some(Self::ToolResult)
        } else {
            None
        }
    }
}

pub struct OpenCodeAdapter {
    opencode_home: PathBuf,
}

impl OpenCodeAdapter {
    pub fn new(opencode_home: PathBuf) -> Self {
        Self { opencode_home }
    }

    pub fn name(&self) -> &'static str {
        AGENT_OPENCODE
    }

    fn locate_db(&self) -> Option<PathBuf> {
        if self.opencode_home.is_file() {
            return Some(self.opencode_home.clone());
        }
        let direct = self.opencode_home.join(OPENCODE_DB_FILENAME);
        if direct.is_file() {
            return Some(direct);
        }
        None
    }

    pub fn sync_store(
        &self,
        storage: &mut Storage,
        cfg: &Config,
        deadline: &SyncDeadline,
    ) -> Result<StoreSyncOutcome> {
        let Some(db_path) = self.locate_db() else {
            return Ok(StoreSyncOutcome::default());
        };
        let conn = match open_readonly(&db_path) {
            Ok(conn) => conn,
            Err(err) => {
                eprintln!(
                    "agent-memory: warning: failed to open OpenCode DB {}: {}",
                    db_path.display(),
                    err
                );
                return Ok(StoreSyncOutcome::default());
            }
        };
        let tables = inspect_tables(&conn)?;
        if !tables.has_core_tables() {
            return Ok(StoreSyncOutcome::default());
        }

        let sessions = load_sessions(&conn, tables.has_project)?;
        let total = sessions.len();
        let mut outcome = StoreSyncOutcome {
            files_scanned: total,
            ..Default::default()
        };
        if total == 0 {
            return Ok(outcome);
        }
        if deadline.expired() {
            outcome.budget_reached = true;
            outcome.remaining_files = total;
            return Ok(outcome);
        }

        // Pre-aggregate message/part stats and bulk-load exclusions/cursors in O(1) queries
        // instead of per-session DB lookups.
        let fingerprints = load_session_fingerprints(&conn)?;
        let db_excluded = storage.get_excluded_sessions()?;
        let db_path_str = db_path.display().to_string();
        let cursor_keys: Vec<Option<String>> = sessions
            .iter()
            .map(|session| {
                if cfg.exclude_sessions.contains(&session.id) || db_excluded.contains(&session.id) {
                    None
                } else {
                    Some(cursor_key(&db_path_str, &session.id))
                }
            })
            .collect();
        let cursor_key_refs: Vec<&str> = cursor_keys.iter().flatten().map(String::as_str).collect();
        let mut cursors = storage.get_cursors_by_paths(&cursor_key_refs)?;

        for (idx, (session, key_opt)) in sessions.into_iter().zip(cursor_keys).enumerate() {
            if deadline.expired() {
                outcome.budget_reached = true;
                outcome.remaining_files = total.saturating_sub(idx);
                break;
            }
            let Some(key) = key_opt else {
                continue;
            };

            let fp = fingerprints.get(&session.id).copied().unwrap_or_default();
            let max_updated = session
                .time_updated
                .max(fp.msg_updated)
                .max(fp.part_updated);
            if let Some(cur) = cursors.remove(&key) {
                if cur.source_agent == AGENT_OPENCODE
                    && cur.file_mtime_ms == max_updated
                    && cur.byte_offset == fp.msg_count
                    && cur.line_number == fp.part_count
                    && cur.file_size == fp.data_len
                {
                    continue;
                }
            }

            let (record, events) = parse_session(&conn, &session, cfg, &db_path_str)?;
            let cursor = CursorRecord {
                file_path: key,
                source_agent: AGENT_OPENCODE.to_string(),
                session_id: Some(session.id.clone()),
                byte_offset: fp.msg_count,
                line_number: fp.part_count,
                file_mtime_ms: max_updated,
                file_size: fp.data_len,
                head_sha: None,
                tail_sha: None,
            };

            let res = storage.replace_session_events(&record, &events, &cursor)?;
            outcome.events_inserted += res.inserted;
            outcome.events_skipped += res.skipped;
            outcome.files_synced += 1;
        }

        Ok(outcome)
    }
}

#[derive(Debug, Default, Clone, Copy)]
struct TablePresence {
    has_project: bool,
    has_session_v2: bool,
    has_session_message: bool,
    has_session_part: bool,
}

impl TablePresence {
    fn has_core_tables(&self) -> bool {
        self.has_session_v2 && self.has_session_message && self.has_session_part
    }
}

#[derive(Debug, Default, Clone, Copy)]
struct SessionFingerprint {
    msg_updated: i64,
    part_updated: i64,
    msg_count: u64,
    part_count: u64,
    data_len: u64,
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

fn open_readonly(path: &Path) -> Result<Connection> {
    let conn = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    conn.busy_timeout(Duration::from_millis(OPENCODE_BUSY_TIMEOUT_MS))?;
    Ok(conn)
}

fn inspect_tables(conn: &Connection) -> Result<TablePresence> {
    let mut stmt = conn.prepare(
        "SELECT name FROM sqlite_master
         WHERE type = 'table' AND name IN (?1, ?2, ?3, ?4)",
    )?;
    let rows = stmt.query_map(
        params![TABLE_PROJECT, TABLE_SESSION, TABLE_MESSAGE, TABLE_PART],
        |r| r.get::<_, String>(0),
    )?;

    let mut presence = TablePresence::default();
    for row in rows {
        match row?.as_str() {
            TABLE_PROJECT => presence.has_project = true,
            TABLE_SESSION => presence.has_session_v2 = true,
            TABLE_MESSAGE => presence.has_session_message = true,
            TABLE_PART => presence.has_session_part = true,
            _ => {}
        }
    }
    Ok(presence)
}

fn load_sessions(conn: &Connection, has_project: bool) -> Result<Vec<SessionMeta>> {
    let sql = if has_project {
        "SELECT s.id,
                NULLIF(s.parent_id, ''),
                COALESCE(NULLIF(s.directory, ''), p.worktree, ''),
                NULLIF(s.title, ''),
                COALESCE(s.time_created, 0),
                COALESCE(s.time_updated, 0)
         FROM session_v2 s
         LEFT JOIN project p ON p.id = s.project_id
         ORDER BY s.time_updated DESC, s.id ASC"
    } else {
        "SELECT s.id,
                NULLIF(s.parent_id, ''),
                COALESCE(s.directory, ''),
                NULLIF(s.title, ''),
                COALESCE(s.time_created, 0),
                COALESCE(s.time_updated, 0)
         FROM session_v2 s
         ORDER BY s.time_updated DESC, s.id ASC"
    };
    let mut stmt = conn.prepare(sql)?;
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

fn load_session_fingerprints(conn: &Connection) -> Result<HashMap<String, SessionFingerprint>> {
    let mut map: HashMap<String, SessionFingerprint> = HashMap::new();

    let mut msg_stmt = conn.prepare(
        "SELECT session_id, COALESCE(MAX(time_updated), 0), COUNT(*), COALESCE(SUM(LENGTH(data)), 0)
         FROM session_message
         GROUP BY session_id",
    )?;
    let msg_rows = msg_stmt.query_map([], |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, i64>(1)?,
            r.get::<_, i64>(2)?,
            r.get::<_, i64>(3)?,
        ))
    })?;
    for row in msg_rows {
        let (session_id, updated, count, len) = row?;
        let entry = map.entry(session_id).or_default();
        entry.msg_updated = updated;
        entry.msg_count = count.max(0) as u64;
        entry.data_len = entry.data_len.saturating_add(len.max(0) as u64);
    }

    let mut part_stmt = conn.prepare(
        "SELECT session_id, COALESCE(MAX(time_updated), 0), COUNT(*), COALESCE(SUM(LENGTH(data)), 0)
         FROM session_part
         GROUP BY session_id",
    )?;
    let part_rows = part_stmt.query_map([], |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, i64>(1)?,
            r.get::<_, i64>(2)?,
            r.get::<_, i64>(3)?,
        ))
    })?;
    for row in part_rows {
        let (session_id, updated, count, len) = row?;
        let entry = map.entry(session_id).or_default();
        entry.part_updated = updated;
        entry.part_count = count.max(0) as u64;
        entry.data_len = entry.data_len.saturating_add(len.max(0) as u64);
    }

    Ok(map)
}

fn cursor_key(db_path: &str, session_id: &str) -> String {
    format!("opencode://{}#session={}", db_path, session_id)
}

fn normalize_newlines_cow(text: &str) -> Cow<'_, str> {
    if !text.contains('\r') && !text.contains('\0') {
        Cow::Borrowed(text)
    } else {
        Cow::Owned(normalize_newlines(text))
    }
}

fn has_non_empty_normalized_text(text: &str) -> bool {
    text.chars().any(|c| c != '\0' && !c.is_whitespace())
}

fn json_str<'a>(value: &'a Value, key: &str) -> Option<&'a str> {
    value.get(key).and_then(Value::as_str)
}

fn json_path<'a>(value: &'a Value, keys: &[&str]) -> Option<&'a Value> {
    keys.iter().try_fold(value, |curr, key| curr.get(*key))
}

fn find_first_text_part(parts: &[PartRow]) -> Option<(i64, String)> {
    parts.iter().find_map(|p| {
        if !p.kind.eq_ignore_ascii_case(PART_TYPE_TEXT) {
            return None;
        }
        let pd = serde_json::from_str::<Value>(&p.data).ok()?;
        let text = extract_text_content(&pd)?;
        if !has_non_empty_normalized_text(&text) {
            return None;
        }
        Some((p.ordinal, text.into_owned()))
    })
}

fn parse_session(
    conn: &Connection,
    session: &SessionMeta,
    cfg: &Config,
    db_path: &str,
) -> Result<(SessionRecord, Vec<EventInput>)> {
    let mut msg_stmt = conn.prepare_cached(
        "SELECT id, type, COALESCE(seq, 0), COALESCE(time_created, 0), COALESCE(time_updated, 0), data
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

    let mut part_stmt = conn.prepare_cached(
        "SELECT message_id, COALESCE(ordinal, 0), type, data
         FROM session_part
         WHERE session_id = ?1
         ORDER BY message_id ASC, ordinal ASC",
    )?;
    let mut parts_by_message: HashMap<String, Vec<PartRow>> = HashMap::new();
    let part_rows = part_stmt.query_map(params![session.id], |r| {
        Ok((
            r.get::<_, String>(0)?,
            PartRow {
                ordinal: r.get(1)?,
                kind: r.get(2)?,
                data: r.get(3)?,
            },
        ))
    })?;
    for row in part_rows {
        let (message_id, part) = row?;
        parts_by_message.entry(message_id).or_default().push(part);
    }

    let mut events: Vec<EventInput> = Vec::new();
    let mut title_fallback: Option<String> = None;
    let mut started_ms = normalize_unix_ms(session.time_created);
    let mut updated_ms = normalize_unix_ms(session.time_updated);

    for msg in messages {
        let msg_created = normalize_unix_ms(msg.time_created);
        let msg_updated = normalize_unix_ms(msg.time_updated);
        let message_ts = if msg_created > 0 {
            msg_created
        } else {
            msg_updated
        };
        if message_ts > 0 {
            if started_ms <= 0 || message_ts < started_ms {
                started_ms = message_ts;
            }
            if message_ts > updated_ms {
                updated_ms = message_ts;
            }
        }
        if msg_updated > 0 && msg_updated > updated_ms {
            updated_ms = msg_updated;
        }

        let Ok(data) = serde_json::from_str::<Value>(&msg.data) else {
            continue;
        };
        let Ok(msg_role) = msg.msg_type.parse::<Role>() else {
            continue;
        };
        let parts = parts_by_message.remove(&msg.id).unwrap_or_default();
        let timestamp = format_unix_ms(message_ts.max(msg_updated));

        let mut message_metadata = build_metadata_json(&data);
        let seq_base = msg.seq.saturating_mul(MSG_SEQ_STRIDE);

        match msg_role {
            Role::User | Role::System => {
                let chosen = if msg_role == Role::User {
                    extract_text_content(&data)
                        .map(|t| (-1, t.into_owned()))
                        .or_else(|| find_first_text_part(&parts))
                } else {
                    find_first_text_part(&parts)
                        .or_else(|| extract_text_content(&data).map(|t| (-1, t.into_owned())))
                };
                if let Some((ordinal, raw)) = chosen {
                    let norm = normalize_newlines_cow(&raw);
                    if msg_role == Role::System && is_internal_system_notice(&data, &norm) {
                        continue;
                    }
                    if !norm.trim().is_empty() {
                        let cleaned = maybe_redact(&norm, cfg.redact_secrets);
                        if msg_role == Role::User && title_fallback.is_none() {
                            title_fallback = Some(derive_session_title(&cleaned));
                        }
                        let (loc_ordinal, loc_kind, external_id, seq) = if ordinal < 0 {
                            (
                                -1,
                                SourceKind::Message,
                                format!("{AGENT_OPENCODE}:{}:{}:msg", session.id, msg.id),
                                seq_base,
                            )
                        } else {
                            (
                                ordinal,
                                SourceKind::Text,
                                format!(
                                    "{AGENT_OPENCODE}:{}:{}:txt:{}",
                                    session.id, msg.id, ordinal
                                ),
                                seq_base.saturating_add(ordinal.saturating_mul(2)),
                            )
                        };
                        events.push(EventInput {
                            session_id: session.id.clone(),
                            external_id,
                            seq,
                            timestamp: timestamp.clone(),
                            role: msg_role,
                            event_type: EventType::Message,
                            tool_name: None,
                            content_size: cleaned.len() as i64,
                            content: cleaned,
                            truncated: false,
                            source_file: Some(source_location(
                                db_path,
                                &msg.id,
                                loc_ordinal,
                                loc_kind,
                            )),
                            source_line: Some(loc_ordinal),
                            source_byte_offset: None,
                            metadata_json: message_metadata.take(),
                        });
                    }
                }
                continue;
            }
            Role::Tool => continue,
            Role::Assistant => {}
        }

        let has_text_parts = parts
            .iter()
            .any(|p| p.kind.eq_ignore_ascii_case(PART_TYPE_TEXT));
        let parsed_parts: Vec<(PartRow, Value)> = parts
            .into_iter()
            .filter_map(|p| {
                let pd = serde_json::from_str::<Value>(&p.data).ok()?;
                Some((p, pd))
            })
            .collect();

        let has_kept_non_reasoning = parsed_parts.iter().any(|(p, pd)| {
            if p.kind.eq_ignore_ascii_case(PART_TYPE_TEXT) {
                extract_text_content(pd).is_some_and(|raw| has_non_empty_normalized_text(&raw))
            } else if p.kind.eq_ignore_ascii_case(PART_TYPE_TOOL) {
                let name = json_str(pd, "name").unwrap_or("");
                let input = json_path(pd, &["state", "input"]).unwrap_or(&Value::Null);
                !name.trim().is_empty() && !is_self_memory_tool(name, input)
            } else {
                false
            }
        }) || (!has_text_parts
            && extract_text_content(&data).is_some_and(|raw| has_non_empty_normalized_text(&raw)));

        for (part, pd) in &parsed_parts {
            if part.kind.eq_ignore_ascii_case(PART_TYPE_REASONING) {
                let Some(raw) = extract_text_content(pd) else {
                    continue;
                };
                let norm = normalize_newlines_cow(&raw);
                if norm.trim().is_empty() {
                    continue;
                }
                let no_b64 = strip_base64_noise(&norm);
                let cleaned = maybe_redact(&no_b64, cfg.redact_secrets);
                let seq = seq_base.saturating_add(part.ordinal.saturating_mul(2));
                let thinking_metadata = if !has_kept_non_reasoning {
                    message_metadata.take()
                } else {
                    None
                };
                events.push(EventInput {
                    session_id: session.id.clone(),
                    external_id: format!(
                        "{AGENT_OPENCODE}:{}:{}:thinking:{}",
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
                    source_file: Some(source_location(
                        db_path,
                        &msg.id,
                        part.ordinal,
                        SourceKind::Thinking,
                    )),
                    source_line: Some(part.ordinal),
                    source_byte_offset: None,
                    metadata_json: thinking_metadata,
                });
                continue;
            }
            if part.kind.eq_ignore_ascii_case(PART_TYPE_TEXT) {
                let Some(raw) = extract_text_content(pd) else {
                    continue;
                };
                let norm = normalize_newlines_cow(&raw);
                if norm.trim().is_empty() {
                    continue;
                }
                let cleaned = maybe_redact(&norm, cfg.redact_secrets);
                let seq = seq_base.saturating_add(part.ordinal.saturating_mul(2));
                events.push(EventInput {
                    session_id: session.id.clone(),
                    external_id: format!(
                        "{AGENT_OPENCODE}:{}:{}:txt:{}",
                        session.id, msg.id, part.ordinal
                    ),
                    seq,
                    timestamp: timestamp.clone(),
                    role: Role::Assistant,
                    event_type: EventType::Message,
                    tool_name: None,
                    content_size: cleaned.len() as i64,
                    content: cleaned,
                    truncated: false,
                    source_file: Some(source_location(
                        db_path,
                        &msg.id,
                        part.ordinal,
                        SourceKind::Text,
                    )),
                    source_line: Some(part.ordinal),
                    source_byte_offset: None,
                    metadata_json: message_metadata.take(),
                });
                continue;
            }
            if !part.kind.eq_ignore_ascii_case(PART_TYPE_TOOL) {
                continue;
            }

            let name = json_str(pd, "name").unwrap_or("");
            let state = pd.get("state").unwrap_or(&Value::Null);
            let input = state.get("input").unwrap_or(&Value::Null);
            if name.trim().is_empty() || is_self_memory_tool(name, input) {
                continue;
            }
            let formatted_call = format_tool_call(name, input);
            let raw_call = normalize_newlines_cow(&formatted_call);
            let cleaned_call = maybe_redact(&raw_call, cfg.redact_secrets);
            let seq = seq_base.saturating_add(part.ordinal.saturating_mul(2));

            events.push(EventInput {
                session_id: session.id.clone(),
                external_id: format!(
                    "{AGENT_OPENCODE}:{}:{}:tc:{}",
                    session.id, msg.id, part.ordinal
                ),
                seq,
                timestamp: timestamp.clone(),
                role: Role::Assistant,
                event_type: EventType::ToolCall,
                tool_name: Some(name.to_string()),
                content_size: cleaned_call.len() as i64,
                content: cleaned_call,
                truncated: false,
                source_file: Some(source_location(
                    db_path,
                    &msg.id,
                    part.ordinal,
                    SourceKind::ToolCall,
                )),
                source_line: Some(part.ordinal),
                source_byte_offset: None,
                metadata_json: message_metadata.take(),
            });

            if let Some(raw_result) = extract_tool_result(state) {
                let norm = normalize_newlines_cow(&raw_result);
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
                    external_id: format!(
                        "{AGENT_OPENCODE}:{}:{}:res:{}",
                        session.id, msg.id, part.ordinal
                    ),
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
                        SourceKind::ToolResult,
                    )),
                    source_line: Some(part.ordinal),
                    source_byte_offset: None,
                    metadata_json: None,
                });
            }
        }

        if !has_text_parts {
            if let Some(raw) = extract_text_content(&data) {
                let norm = normalize_newlines_cow(&raw);
                if !norm.trim().is_empty() {
                    let cleaned = maybe_redact(&norm, cfg.redact_secrets);
                    events.push(EventInput {
                        session_id: session.id.clone(),
                        external_id: format!("{AGENT_OPENCODE}:{}:{}:msg", session.id, msg.id),
                        seq: seq_base,
                        timestamp: timestamp.clone(),
                        role: Role::Assistant,
                        event_type: EventType::Message,
                        tool_name: None,
                        content_size: cleaned.len() as i64,
                        content: cleaned,
                        truncated: false,
                        source_file: Some(source_location(
                            db_path,
                            &msg.id,
                            -1,
                            SourceKind::Message,
                        )),
                        source_line: Some(-1),
                        source_byte_offset: None,
                        metadata_json: message_metadata.take(),
                    });
                }
            }
        }
    }

    let title = session
        .title
        .as_deref()
        .filter(|t| !t.trim().is_empty())
        .map(|t| maybe_redact(t, cfg.redact_secrets))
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
        source_agent: AGENT_OPENCODE.to_string(),
        session_kind,
        parent_session_id: parent_id,
        project_path,
        title,
        started_at: format_unix_ms(started_ms),
        updated_at: format_unix_ms(updated_ms),
    };

    Ok((record, events))
}

fn extract_text_content(data: &Value) -> Option<Cow<'_, str>> {
    if let Some(text) = json_str(data, "text") {
        if !text.trim().is_empty() {
            return Some(Cow::Borrowed(text));
        }
    }
    data.get("content").and_then(extract_content_value)
}

fn extract_content_value(value: &Value) -> Option<Cow<'_, str>> {
    match value {
        Value::String(s) if !s.trim().is_empty() => Some(Cow::Borrowed(s.as_str())),
        Value::Array(items) => {
            let mut out: Vec<&str> = Vec::new();
            for item in items {
                match item {
                    Value::String(s) if !s.trim().is_empty() => out.push(s.as_str()),
                    Value::Object(obj) => {
                        let ty = obj.get("type").and_then(Value::as_str).unwrap_or("");
                        if ty.eq_ignore_ascii_case(PART_TYPE_TEXT) || ty.is_empty() {
                            if let Some(s) = obj.get("text").and_then(Value::as_str) {
                                if !s.trim().is_empty() {
                                    out.push(s);
                                }
                            }
                        }
                    }
                    _ => {}
                }
            }
            match out.as_slice() {
                [] => None,
                [single] => Some(Cow::Borrowed(single)),
                many => Some(Cow::Owned(many.join("\n"))),
            }
        }
        _ => None,
    }
}

fn extract_tool_result(state: &Value) -> Option<Cow<'_, str>> {
    if let Some(content) = state.get("content") {
        if let Some(text) = extract_content_value(content) {
            return Some(text);
        }
    }
    for key in ["output", "error"] {
        if let Some(text) = json_str(state, key) {
            if !text.trim().is_empty() {
                return Some(Cow::Borrowed(text));
            }
        }
    }
    None
}

fn extract_model(data: &Value) -> Option<String> {
    let model = data
        .get("model")
        .or_else(|| json_path(data, &["metadata", "model"]))?;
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
    if let Some(agent) = json_str(data, "agent")
        .or_else(|| json_path(data, &["metadata", "agent"]).and_then(Value::as_str))
    {
        if !agent.trim().is_empty() {
            map.insert("agent".into(), json!(agent));
        }
    }
    if let Some(finish) = json_str(data, "finish") {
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
    if json_path(data, &["metadata", "notice"])
        .and_then(Value::as_str)
        .is_some_and(|n| n.eq_ignore_ascii_case("instructions"))
    {
        return true;
    }
    norm_text.trim_start().starts_with(INTERNAL_NOTICE_PREFIX)
}

fn source_location(db_path: &str, message_id: &str, ordinal: i64, kind: SourceKind) -> String {
    format!(
        "{}{SOURCE_MARKER}{}&ordinal={}&kind={}",
        db_path,
        message_id,
        ordinal,
        kind.as_str()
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
    if message_id.is_empty() {
        return None;
    }
    let mut ordinal: i64 = -1;
    let mut kind = SourceKind::Message;
    for segment in segments {
        if let Some(v) = segment.strip_prefix("ordinal=") {
            ordinal = v.parse().ok()?;
        } else if let Some(v) = segment.strip_prefix("kind=") {
            kind = SourceKind::parse_exact(v)?;
        }
    }
    let db_path = Path::new(db_str);
    if !db_path.is_file() {
        return None;
    }
    let conn = open_readonly(db_path).ok()?;
    let raw = match kind {
        SourceKind::Message => {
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
            extract_text_content(&value)?.into_owned()
        }
        SourceKind::Text | SourceKind::Thinking | SourceKind::ToolCall | SourceKind::ToolResult => {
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
                SourceKind::Text | SourceKind::Thinking => {
                    extract_text_content(&value)?.into_owned()
                }
                SourceKind::ToolCall => {
                    let name = json_str(&value, "name")?;
                    let input = json_path(&value, &["state", "input"]).unwrap_or(&Value::Null);
                    format_tool_call(name, input)
                }
                SourceKind::ToolResult => {
                    let state = value.get("state")?;
                    extract_tool_result(state)?.into_owned()
                }
                SourceKind::Message => unreachable!(),
            }
        }
    };
    let norm = normalize_newlines_cow(&raw);
    let no_b64 = strip_base64_noise(&norm);
    if no_b64.trim().is_empty() {
        return None;
    }
    Some(maybe_redact(&no_b64, redact))
}

fn normalize_unix_ms(raw: i64) -> i64 {
    if raw <= 0 {
        0
    } else if (UNIX_SECONDS_MIN..UNIX_SECONDS_MAX_EXCL).contains(&raw) {
        raw * 1000
    } else {
        raw
    }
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
    let era = z.div_euclid(146_097);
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
    use std::time::Instant;

    #[test]
    fn formats_epoch_milliseconds_as_utc_rfc3339() {
        assert_eq!(format_unix_ms(0), "1970-01-01T00:00:00Z");
        assert_eq!(format_unix_ms(1_000), "1970-01-01T00:00:01Z");
        assert_eq!(format_unix_ms(1_700_000_000_000), "2023-11-14T22:13:20Z");
        assert_eq!(format_unix_ms(-1_000), "1969-12-31T23:59:59Z");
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
            "mcp__agent-memory__query_sql",
            "agent_memory_query_sql",
            "query_sql",
        ] {
            assert!(is_self_memory_tool(name, &Value::Null), "{}", name);
        }
        assert!(is_self_memory_tool(
            "call_mcp_tool",
            &json!({"server": "agent-memory", "tool": "search_memory"})
        ));
        assert!(is_self_memory_tool(
            "call_mcp_tool",
            &json!({"tool": "search_memory"})
        ));
        assert!(!is_self_memory_tool(
            "call_mcp_tool",
            &json!({"ServerName": "postgres", "ToolName": "query_sql"})
        ));
        assert!(!is_self_memory_tool(
            "mcp__postgres__query_sql",
            &Value::Null
        ));
        assert!(!is_self_memory_tool("cache_recall", &Value::Null));
        assert!(!is_self_memory_tool(
            "call_mcp_tool",
            &json!({"server": "context-mode", "tool": "ctx_search"})
        ));
        assert!(!is_self_memory_tool("shell", &Value::Null));
        assert!(!is_self_memory_tool("read", &Value::Null));
    }

    #[test]
    fn source_location_round_trip_marker() {
        let src = source_location("/tmp/opencode.db", "msg_abc", 2, SourceKind::ToolResult);
        assert!(is_opencode_source(&src));
        assert!(src.starts_with("/tmp/opencode.db#opencode-message=msg_abc"));
        assert!(src.ends_with("&ordinal=2&kind=tool_result"));
    }

    #[test]
    fn handles_missing_core_or_optional_project_tables_gracefully() {
        let tmp = tempfile::TempDir::new().unwrap();
        let db_path = tmp.path().join(OPENCODE_DB_FILENAME);
        let conn = Connection::open(&db_path).unwrap();
        conn.execute_batch(
            "CREATE TABLE session_v2 (
                id TEXT PRIMARY KEY,
                parent_id TEXT,
                project_id TEXT,
                directory TEXT,
                title TEXT,
                time_created INTEGER,
                time_updated INTEGER
            );",
        )
        .unwrap();
        drop(conn);

        let adapter = OpenCodeAdapter::new(tmp.path().to_path_buf());
        let mut storage = Storage::open_in_memory().unwrap();
        let cfg = Config::for_test(PathBuf::from(":memory:"), tmp.path().to_path_buf());
        let deadline = SyncDeadline {
            started: Instant::now(),
            budget: None,
        };

        // Missing session_message / session_part must be a clean no-op instead of erroring.
        let outcome = adapter.sync_store(&mut storage, &cfg, &deadline).unwrap();
        assert_eq!(outcome.files_scanned, 0);
        assert_eq!(outcome.files_synced, 0);

        // Adding session_message & session_part WITHOUT project table must still sync cleanly.
        let conn = Connection::open(&db_path).unwrap();
        conn.execute_batch(
            r#"
            CREATE TABLE session_message (
                id TEXT PRIMARY KEY,
                session_id TEXT,
                type TEXT,
                seq INTEGER,
                time_created INTEGER,
                time_updated INTEGER,
                data TEXT
            );
            CREATE TABLE session_part (
                message_id TEXT,
                session_id TEXT,
                ordinal INTEGER,
                type TEXT,
                time_updated INTEGER,
                data TEXT
            );
            INSERT INTO session_v2 VALUES ('s1', NULL, NULL, '/repo/no-project', 'No Project Table', 1700000000000, 1700000001000);
            INSERT INTO session_message VALUES ('m1', 's1', 'user', 0, 1700000000000, 1700000000000, '{"text":"hello without project"}');
            "#,
        )
        .unwrap();
        drop(conn);

        let outcome2 = adapter.sync_store(&mut storage, &cfg, &deadline).unwrap();
        assert_eq!(outcome2.files_scanned, 1);
        assert_eq!(outcome2.files_synced, 1);
        assert_eq!(outcome2.events_inserted, 1);
    }

    #[test]
    fn find_first_text_part_skips_empty_or_invalid_leading_text_parts() {
        let parts = vec![
            PartRow {
                ordinal: 0,
                kind: "text".into(),
                data: r#"{"text":"   "}"#.into(),
            },
            PartRow {
                ordinal: 1,
                kind: "text".into(),
                data: "not-json".into(),
            },
            PartRow {
                ordinal: 2,
                kind: "text".into(),
                data: r#"{"text":"\u0000"}"#.into(),
            },
            PartRow {
                ordinal: 3,
                kind: "text".into(),
                data: r#"{"text":"actual prompt"}"#.into(),
            },
        ];
        assert_eq!(
            find_first_text_part(&parts),
            Some((3, "actual prompt".to_string()))
        );
    }

    #[test]
    fn assistant_message_level_text_receives_metadata_instead_of_thinking_and_normalizes_timestamps(
    ) {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            r#"
            CREATE TABLE session_message (
                id TEXT PRIMARY KEY,
                session_id TEXT,
                type TEXT,
                seq INTEGER,
                time_created INTEGER,
                time_updated INTEGER,
                data TEXT
            );
            CREATE TABLE session_part (
                message_id TEXT,
                session_id TEXT,
                ordinal INTEGER,
                type TEXT,
                time_updated INTEGER,
                data TEXT
            );
            INSERT INTO session_message VALUES (
                'm1', 's1', 'assistant', 1, 1700000000, 1700000005,
                '{"text":"final answer","model":"claude-4","tokens":{"input":10,"output":20}}'
            );
            INSERT INTO session_part VALUES (
                'm1', 's1', 0, 'reasoning', 1700000002,
                '{"text":"step by step thought"}'
            );
            INSERT INTO session_message VALUES (
                'm2', 's1', 'user', 2, -500, -100,
                '{"text":"negative ts msg"}'
            );
            "#,
        )
        .unwrap();

        let session = SessionMeta {
            id: "s1".into(),
            parent_id: None,
            directory: Some("/repo/app".into()),
            title: Some("Meta & TS Test".into()),
            time_created: -10,
            time_updated: 1_700_000_000,
        };
        let cfg = Config::for_test(PathBuf::from(":memory:"), PathBuf::from("."));
        let (record, events) = parse_session(&conn, &session, &cfg, "/tmp/opencode.db").unwrap();

        // 10-digit Unix seconds converted to ms; negative session start replaced by message ts.
        assert_eq!(record.started_at, "2023-11-14T22:13:20Z");
        assert_eq!(record.updated_at, "2023-11-14T22:13:25Z");

        assert_eq!(events.len(), 3);
        let thinking = events
            .iter()
            .find(|e| e.event_type == EventType::Thinking)
            .unwrap();
        let assistant_msg = events
            .iter()
            .find(|e| e.role == Role::Assistant && e.event_type == EventType::Message)
            .unwrap();
        let neg_msg = events.iter().find(|e| e.role == Role::User).unwrap();

        // Message-level `data.text` gets metadata, not the reasoning/thinking event.
        assert!(thinking.metadata_json.is_none());
        assert!(assistant_msg
            .metadata_json
            .as_deref()
            .unwrap()
            .contains("claude-4"));
        assert_eq!(assistant_msg.timestamp, "2023-11-14T22:13:25Z");
        // Negative message timestamps clamp to epoch 0.
        assert_eq!(neg_msg.timestamp, "1970-01-01T00:00:00Z");

        assert_eq!(normalize_unix_ms(-42), 0);
        assert_eq!(normalize_unix_ms(0), 0);
        assert_eq!(normalize_unix_ms(1_700_000_000), 1_700_000_000_000);
        assert_eq!(normalize_unix_ms(1_700_000_000_000), 1_700_000_000_000);
    }
}
