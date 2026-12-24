use super::{
    derive_session_title, format_tool_call, is_self_memory_result, is_self_memory_tool,
    maybe_redact, DiscoveredFile, ParseOutcome, AGENT_ANTIGRAVITY, FALLBACK_TIMESTAMP,
};
use crate::config::Config;
use crate::domain::{EventInput, EventType, Role, SessionKind, SessionRecord};
use crate::ingest::truncate::{strip_base64_noise, truncate_head_tail};
use crate::text::{extract_project_dir_cross_os, normalize_newlines};
use serde::Deserialize;
use serde_json::{json, Value};
use std::borrow::Cow;
use std::fs::{self, File};
use std::io::{BufRead, BufReader, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

const STEP_SEQ_STRIDE: i64 = 100;

const BRAIN_DIR: &str = "brain";
const SYSTEM_GENERATED_DIR: &str = ".system_generated";
const LOGS_DIR: &str = "logs";
const TRANSCRIPT_FULL_FILE: &str = "transcript_full.jsonl";
const TRANSCRIPT_COMPACT_FILE: &str = "transcript.jsonl";

const STEP_USER_INPUT: &str = "USER_INPUT";
const STEP_PLANNER_RESPONSE: &str = "PLANNER_RESPONSE";
const STEP_SYSTEM_MESSAGE: &str = "SYSTEM_MESSAGE";

const SOURCE_SYSTEM: &str = "SYSTEM";
const SOURCE_USER_EXPLICIT: &str = "USER_EXPLICIT";
const SOURCE_USER_IMPLICIT: &str = "USER_IMPLICIT";

const USER_REQUEST_OPEN: &str = "<USER_REQUEST>";
const USER_REQUEST_CLOSE: &str = "</USER_REQUEST>";
const SYSTEM_MESSAGE_OPEN: &str = "<SYSTEM_MESSAGE>";
const SYSTEM_MESSAGE_CLOSE: &str = "</SYSTEM_MESSAGE>";
const MESSAGE_LINE_PREFIX: &str = "[Message]";
const SENDER_PREFIX: &str = "sender=";
const CONTENT_PREFIX: &str = "content=";
const SUBAGENT_TITLE_PREFIX: &str = "[subagent] ";
const TOOL_CREATED_AT_PREFIX: &str = "Created At:";
const TOOL_COMPLETED_AT_PREFIX: &str = "Completed At:";

const PROJECT_DIR_KEYS: &[&str] = &["Cwd", "cwd", "Directory", "directory"];
const PROJECT_FILE_KEYS: &[&str] = &["Path", "path", "TargetFile", "FilePath"];

#[derive(Debug, Clone, PartialEq, Eq)]
struct SubagentMeta {
    parent_session_id: String,
    brief: String,
}

pub struct AntigravityAdapter {
    antigravity_home: PathBuf,
}

impl AntigravityAdapter {
    pub fn new(antigravity_home: PathBuf) -> Self {
        Self { antigravity_home }
    }

    pub fn name(&self) -> &'static str {
        AGENT_ANTIGRAVITY
    }

    pub fn discover_files(&self) -> Vec<DiscoveredFile> {
        let brain_dir = self.antigravity_home.join(BRAIN_DIR);
        let Ok(entries) = fs::read_dir(&brain_dir) else {
            return Vec::new();
        };

        let mut discovered = Vec::new();
        for entry in entries.flatten() {
            let conv_dir = entry.path();
            if !conv_dir.is_dir() {
                continue;
            }
            let Some(session_id) = conv_dir
                .file_name()
                .and_then(|n| n.to_str())
                .map(|s| s.to_string())
            else {
                continue;
            };

            let logs_dir = conv_dir.join(SYSTEM_GENERATED_DIR).join(LOGS_DIR);
            let full_path = logs_dir.join(TRANSCRIPT_FULL_FILE);
            let compact_path = logs_dir.join(TRANSCRIPT_COMPACT_FILE);

            let Some((chosen, meta)) = fs::metadata(&full_path)
                .ok()
                .filter(|m| m.is_file())
                .map(|m| (full_path, m))
                .or_else(|| {
                    fs::metadata(&compact_path)
                        .ok()
                        .filter(|m| m.is_file())
                        .map(|m| (compact_path, m))
                })
            else {
                continue;
            };

            let mtime_ms = meta
                .modified()
                .ok()
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .map(|d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
                .unwrap_or(0);

            discovered.push(DiscoveredFile {
                source_agent: AGENT_ANTIGRAVITY.to_string(),
                session_id,
                file_path: chosen,
                file_mtime_ms: mtime_ms,
                file_size: meta.len(),
            });
        }

        discovered
    }

    pub fn parse_line(
        &self,
        file: &DiscoveredFile,
        line_number: u64,
        raw_line: &str,
        cfg: &Config,
    ) -> Result<ParseOutcome, serde_json::Error> {
        let trimmed = raw_line.trim();
        if trimmed.is_empty() {
            return Ok(ParseOutcome::default());
        }

        let mut record: RawTranscriptLine = serde_json::from_str(trimmed)?;
        let line_no_i64 = i64::try_from(line_number).unwrap_or(i64::MAX);
        let step_index = record.step_index.unwrap_or(line_no_i64);
        let seq_base = step_index.saturating_mul(STEP_SEQ_STRIDE);
        let timestamp = record
            .created_at
            .take()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| FALLBACK_TIMESTAMP.to_string());
        let step_type = record.step_type.as_deref().unwrap_or("");
        let source_file = file.file_path.to_string_lossy();

        let mut outcome = ParseOutcome::default();
        let mut inferred_title: Option<String> = None;
        let mut inferred_project: Option<String> = None;
        let mut inferred_kind: Option<SessionKind> = None;
        let mut inferred_parent: Option<String> = None;

        match step_type {
            STEP_USER_INPUT => {
                inferred_kind = Some(SessionKind::User);
                if let Some(raw_content) = record.content.as_deref() {
                    let extracted = extract_user_request(raw_content);
                    if !extracted.trim().is_empty() {
                        let cleaned = maybe_redact(&extracted, cfg.redact_secrets);
                        inferred_title = Some(derive_session_title(&cleaned));
                        let content_size = cleaned.len() as i64;
                        let metadata_json = build_metadata_json(&record);

                        outcome.events.push(EventInput {
                            session_id: file.session_id.clone(),
                            external_id: format!(
                                "{AGENT_ANTIGRAVITY}:{}:{}:user",
                                file.session_id, step_index
                            ),
                            seq: seq_base,
                            timestamp: timestamp.clone(),
                            role: Role::User,
                            event_type: EventType::Message,
                            tool_name: None,
                            content: cleaned,
                            content_size,
                            truncated: false,
                            source_file: Some(source_file.to_string()),
                            source_line: Some(line_no_i64),
                            source_byte_offset: None,
                            metadata_json,
                        });
                    }
                }
            }
            STEP_PLANNER_RESPONSE => {
                let norm_content = record
                    .content
                    .as_deref()
                    .map(normalize_newlines_cow)
                    .filter(|s| !s.trim().is_empty());
                let has_msg = norm_content.is_some();
                let has_kept_tool_call = record.tool_calls.as_ref().is_some_and(|calls| {
                    calls.iter().any(|c| !is_self_memory_tool(&c.name, &c.args))
                });
                let mut step_metadata = build_metadata_json(&record);

                if let Some(raw_thinking) = record.thinking.as_deref() {
                    let norm_thinking = normalize_newlines_cow(raw_thinking);
                    if !norm_thinking.trim().is_empty() {
                        let no_b64 = strip_base64_noise(&norm_thinking);
                        let cleaned = maybe_redact(&no_b64, cfg.redact_secrets);
                        let content_size = cleaned.len() as i64;
                        let thinking_metadata = if !has_msg && !has_kept_tool_call {
                            step_metadata.take()
                        } else {
                            None
                        };

                        outcome.events.push(EventInput {
                            session_id: file.session_id.clone(),
                            external_id: format!(
                                "{AGENT_ANTIGRAVITY}:{}:{}:thinking",
                                file.session_id, step_index
                            ),
                            seq: seq_base,
                            timestamp: timestamp.clone(),
                            role: Role::Assistant,
                            event_type: EventType::Thinking,
                            tool_name: None,
                            content: cleaned,
                            content_size,
                            truncated: false,
                            source_file: Some(source_file.to_string()),
                            source_line: Some(line_no_i64),
                            source_byte_offset: None,
                            metadata_json: thinking_metadata,
                        });
                    }
                }

                if let Some(norm_content) = norm_content {
                    let cleaned = maybe_redact(&norm_content, cfg.redact_secrets);
                    let content_size = cleaned.len() as i64;

                    outcome.events.push(EventInput {
                        session_id: file.session_id.clone(),
                        external_id: format!(
                            "{AGENT_ANTIGRAVITY}:{}:{}:msg",
                            file.session_id, step_index
                        ),
                        seq: seq_base.saturating_add(1),
                        timestamp: timestamp.clone(),
                        role: Role::Assistant,
                        event_type: EventType::Message,
                        tool_name: None,
                        content: cleaned,
                        content_size,
                        truncated: false,
                        source_file: Some(source_file.to_string()),
                        source_line: Some(line_no_i64),
                        source_byte_offset: None,
                        metadata_json: step_metadata.take(),
                    });
                }

                if let Some(calls) = record.tool_calls.take() {
                    for (idx, call) in calls.into_iter().enumerate() {
                        if is_self_memory_tool(&call.name, &call.args) {
                            continue;
                        }
                        if inferred_project.is_none() {
                            inferred_project = infer_project_path_from_args(&call.args);
                        }
                        let formatted_call = format_tool_call(&call.name, &call.args);
                        let raw_call = normalize_newlines_cow(&formatted_call);
                        let cleaned = maybe_redact(&raw_call, cfg.redact_secrets);
                        let content_size = cleaned.len() as i64;
                        let idx_i64 = i64::try_from(idx).unwrap_or(i64::MAX);

                        outcome.events.push(EventInput {
                            session_id: file.session_id.clone(),
                            external_id: format!(
                                "{AGENT_ANTIGRAVITY}:{}:{}:tc:{}",
                                file.session_id, step_index, idx
                            ),
                            seq: seq_base.saturating_add(2).saturating_add(idx_i64),
                            timestamp: timestamp.clone(),
                            role: Role::Assistant,
                            event_type: EventType::ToolCall,
                            tool_name: Some(call.name),
                            content: cleaned,
                            content_size,
                            truncated: false,
                            source_file: Some(source_file.to_string()),
                            source_line: Some(line_no_i64),
                            source_byte_offset: None,
                            metadata_json: step_metadata.take(),
                        });
                    }
                }
            }
            _ => {
                if let Some(raw_content) = record.content.as_deref() {
                    let norm_raw = normalize_newlines_cow(raw_content);
                    let subagent_meta =
                        if is_subagent_system_step(step_index, step_type, record.source.as_deref())
                        {
                            parse_subagent_system_message(&norm_raw)
                        } else {
                            None
                        };

                    if let Some(sub_meta) = subagent_meta {
                        inferred_kind = Some(SessionKind::Subagent);
                        inferred_parent = Some(sub_meta.parent_session_id);
                        let no_b64 = strip_base64_noise(&sub_meta.brief);
                        let redacted = maybe_redact(&no_b64, cfg.redact_secrets);
                        let sub_title = derive_session_title(&redacted);
                        if !sub_title.is_empty() {
                            inferred_title = Some(format!("{SUBAGENT_TITLE_PREFIX}{sub_title}"));
                        }
                        let original_size = redacted.len() as i64;
                        let (final_content, was_truncated) =
                            truncate_head_tail(&redacted, cfg.max_tool_result_bytes);

                        outcome.events.push(EventInput {
                            session_id: file.session_id.clone(),
                            external_id: format!(
                                "{AGENT_ANTIGRAVITY}:{}:{}:sys",
                                file.session_id, step_index
                            ),
                            seq: seq_base,
                            timestamp: timestamp.clone(),
                            role: Role::System,
                            event_type: EventType::Message,
                            tool_name: None,
                            content: final_content,
                            content_size: original_size,
                            truncated: was_truncated,
                            source_file: Some(source_file.to_string()),
                            source_line: Some(line_no_i64),
                            source_byte_offset: None,
                            metadata_json: build_metadata_json(&record),
                        });
                    } else {
                        let stripped = strip_tool_timestamps_normalized(&norm_raw);
                        if !is_self_memory_result(stripped) && !stripped.trim().is_empty() {
                            let no_b64 = strip_base64_noise(stripped);
                            let redacted = maybe_redact(&no_b64, cfg.redact_secrets);
                            let original_size = redacted.len() as i64;
                            let (final_content, was_truncated) =
                                truncate_head_tail(&redacted, cfg.max_tool_result_bytes);

                            let role = match record.source.as_deref() {
                                Some(SOURCE_USER_EXPLICIT) | Some(SOURCE_USER_IMPLICIT) => {
                                    Role::User
                                }
                                Some(SOURCE_SYSTEM) => Role::System,
                                _ => Role::Tool,
                            };
                            let event_type = if role == Role::Tool {
                                EventType::ToolResult
                            } else {
                                EventType::Message
                            };

                            outcome.events.push(EventInput {
                                session_id: file.session_id.clone(),
                                external_id: format!(
                                    "{AGENT_ANTIGRAVITY}:{}:{}:res",
                                    file.session_id, step_index
                                ),
                                seq: seq_base,
                                timestamp: timestamp.clone(),
                                role,
                                event_type,
                                tool_name: None,
                                content: final_content,
                                content_size: original_size,
                                truncated: was_truncated,
                                source_file: Some(source_file.to_string()),
                                source_line: Some(line_no_i64),
                                source_byte_offset: None,
                                metadata_json: build_metadata_json(&record),
                            });
                        }
                    }
                }
            }
        }

        if !outcome.events.is_empty() {
            outcome.session = Some(SessionRecord {
                session_id: file.session_id.clone(),
                source_agent: AGENT_ANTIGRAVITY.to_string(),
                session_kind: inferred_kind,
                parent_session_id: inferred_parent,
                project_path: inferred_project,
                title: inferred_title,
                started_at: timestamp.clone(),
                updated_at: timestamp,
            });
        }

        Ok(outcome)
    }
}

#[derive(Debug, Deserialize)]
struct RawTranscriptLine {
    #[serde(default)]
    step_index: Option<i64>,
    #[serde(default)]
    source: Option<String>,
    #[serde(rename = "type", default)]
    step_type: Option<String>,
    #[serde(default)]
    status: Option<String>,
    #[serde(default)]
    created_at: Option<String>,
    #[serde(default)]
    model: Option<String>,
    #[serde(default)]
    input_tokens: Option<i64>,
    #[serde(default)]
    cache_read_tokens: Option<i64>,
    #[serde(default)]
    output_tokens: Option<i64>,
    #[serde(default)]
    content: Option<String>,
    #[serde(default)]
    thinking: Option<String>,
    #[serde(default)]
    tool_calls: Option<Vec<RawToolCall>>,
}

#[derive(Debug, Deserialize)]
struct RawToolCall {
    name: String,
    #[serde(default)]
    args: Value,
}

fn normalize_newlines_cow(text: &str) -> Cow<'_, str> {
    if !text.contains('\r') && !text.contains('\0') {
        Cow::Borrowed(text)
    } else {
        Cow::Owned(normalize_newlines(text))
    }
}

fn is_subagent_system_step(step_index: i64, step_type: &str, source: Option<&str>) -> bool {
    step_index == 0 && (step_type == STEP_SYSTEM_MESSAGE || source == Some(SOURCE_SYSTEM))
}

/// Reads the full untruncated content field from an original Antigravity JSONL file.
/// Uses O(1) byte-offset seek when `byte_offset` is available, falling back to `line_number` scan.
pub fn read_raw_content_at_offset_or_line(
    source_file: &str,
    byte_offset: Option<i64>,
    line_number: Option<i64>,
    redact: bool,
) -> Option<String> {
    let path = Path::new(source_file);
    if !path.is_file() {
        return None;
    }
    let mut file = File::open(path).ok()?;

    if let Some(off) = byte_offset.filter(|&o| o >= 0) {
        if file.seek(SeekFrom::Start(off as u64)).is_ok() {
            let mut reader = BufReader::new(&mut file);
            let mut buf = Vec::new();
            if reader.read_until(b'\n', &mut buf).ok().unwrap_or(0) > 0 {
                let line = String::from_utf8_lossy(&buf);
                if let Some(content) = extract_raw_content_from_line(&line, redact) {
                    return Some(content);
                }
            }
        }
    }

    let ln = line_number.filter(|&n| n > 0)?;
    file.seek(SeekFrom::Start(0)).ok()?;
    read_raw_content_from_reader(BufReader::new(file), ln, redact)
}

/// Reads the full untruncated content field from an original Antigravity JSONL file at `line_number` (1-based).
pub fn read_raw_content_at_line(
    source_file: &str,
    line_number: i64,
    redact: bool,
) -> Option<String> {
    if line_number <= 0 {
        return None;
    }
    let path = Path::new(source_file);
    if !path.is_file() {
        return None;
    }
    let file = File::open(path).ok()?;
    read_raw_content_from_reader(BufReader::new(file), line_number, redact)
}

fn read_raw_content_from_reader<R: BufRead>(
    mut reader: R,
    line_number: i64,
    redact: bool,
) -> Option<String> {
    let mut buf = Vec::new();
    for current in 1..=line_number {
        buf.clear();
        if reader.read_until(b'\n', &mut buf).ok()? == 0 {
            return None;
        }
        if current == line_number {
            let line = String::from_utf8_lossy(&buf);
            return extract_raw_content_from_line(&line, redact);
        }
    }
    None
}

fn extract_raw_content_from_line(line: &str, redact: bool) -> Option<String> {
    let parsed: RawTranscriptLine = serde_json::from_str(line).ok()?;
    let raw = parsed.content?;
    let norm = normalize_newlines_cow(&raw);
    let cleaned: Cow<'_, str> = if parsed.step_type.as_deref() == Some(STEP_USER_INPUT) {
        extract_user_request(&norm)
    } else if is_subagent_system_step(
        parsed.step_index.unwrap_or(-1),
        parsed.step_type.as_deref().unwrap_or(""),
        parsed.source.as_deref(),
    ) {
        parse_subagent_system_message(&norm)
            .map(|m| Cow::Owned(m.brief))
            .unwrap_or_else(|| Cow::Borrowed(strip_tool_timestamps_normalized(&norm)))
    } else {
        Cow::Borrowed(strip_tool_timestamps_normalized(&norm))
    };
    let no_b64 = strip_base64_noise(&cleaned);
    Some(maybe_redact(&no_b64, redact))
}

fn extract_user_request(raw: &str) -> Cow<'_, str> {
    match normalize_newlines_cow(raw) {
        Cow::Borrowed(s) => {
            let inner = extract_outer_envelope_normalized(s, USER_REQUEST_OPEN, USER_REQUEST_CLOSE)
                .unwrap_or_else(|| s.trim());
            Cow::Borrowed(inner)
        }
        Cow::Owned(s) => {
            let inner =
                extract_outer_envelope_normalized(&s, USER_REQUEST_OPEN, USER_REQUEST_CLOSE)
                    .unwrap_or_else(|| s.trim());
            Cow::Owned(inner.to_string())
        }
    }
}

fn extract_outer_envelope_normalized<'a>(
    normalized: &'a str,
    open_tag: &str,
    close_tag: &str,
) -> Option<&'a str> {
    let trimmed = normalized.trim();
    let after_open = trimmed.strip_prefix(open_tag)?;
    let close_idx = after_open.rfind(close_tag)?;
    Some(after_open[..close_idx].trim())
}

#[cfg(test)]
fn extract_outer_envelope(raw: &str, open_tag: &str, close_tag: &str) -> Option<String> {
    let normalized = normalize_newlines_cow(raw);
    extract_outer_envelope_normalized(&normalized, open_tag, close_tag).map(str::to_string)
}

enum SubagentEnvelopeParse {
    Matched(SubagentMeta),
    Rejected,
    NoHeader,
}

fn parse_subagent_envelope(inner: &str) -> SubagentEnvelopeParse {
    let msg_tail = inner
        .split_inclusive('\n')
        .scan(0usize, |offset, line| {
            let start = *offset;
            *offset += line.len();
            Some((start, line))
        })
        .find(|(_, line)| line.trim_start().starts_with(MESSAGE_LINE_PREFIX))
        .map(|(start, _)| &inner[start..])
        .unwrap_or(inner);

    let first_line_end = msg_tail.find('\n').unwrap_or(msg_tail.len());
    let first_line = &msg_tail[..first_line_end];
    let Some(sender_pos) = first_line.find(SENDER_PREFIX) else {
        return SubagentEnvelopeParse::NoHeader;
    };
    let after_sender_pos = sender_pos + SENDER_PREFIX.len();
    let after_sender_line = &first_line[after_sender_pos..];
    let sender = after_sender_line
        .split_whitespace()
        .next()
        .unwrap_or("")
        .trim();

    if sender.is_empty() || sender.eq_ignore_ascii_case("system") || sender.contains('/') {
        return SubagentEnvelopeParse::Rejected;
    }

    let brief = match after_sender_line.find(CONTENT_PREFIX) {
        Some(rel) => msg_tail[after_sender_pos + rel + CONTENT_PREFIX.len()..].trim(),
        None => inner,
    };

    if brief.is_empty() {
        return SubagentEnvelopeParse::Rejected;
    }

    SubagentEnvelopeParse::Matched(SubagentMeta {
        parent_session_id: sender.to_string(),
        brief: brief.to_string(),
    })
}

/// Parses an Antigravity subagent startup `SYSTEM_MESSAGE` to extract `parent_session_id` and brief.
/// Distinguishes subagent dispatches (`sender=<session_uuid>`) from background task notifications
/// (`sender=<session_uuid>/task-52` or `sender=system`).
fn parse_subagent_system_message(raw: &str) -> Option<SubagentMeta> {
    let normalized = normalize_newlines_cow(raw);
    let end = normalized.rfind(SYSTEM_MESSAGE_CLOSE)?;
    let before_close = &normalized[..end];

    // Scan `<SYSTEM_MESSAGE>` from the end so the leading preamble ("The following is a
    // <SYSTEM_MESSAGE>...") does not hijack the match, while still recovering if the brief
    // body itself mentions `<SYSTEM_MESSAGE>`.
    for (start, _) in before_close.rmatch_indices(SYSTEM_MESSAGE_OPEN) {
        let inner = before_close[start + SYSTEM_MESSAGE_OPEN.len()..].trim();
        match parse_subagent_envelope(inner) {
            SubagentEnvelopeParse::Matched(meta) => return Some(meta),
            SubagentEnvelopeParse::Rejected => return None,
            SubagentEnvelopeParse::NoHeader => continue,
        }
    }
    None
}

fn strip_tool_timestamps_normalized(norm: &str) -> &str {
    let mut rest = norm;
    loop {
        let (line, after) = match rest.split_once('\n') {
            Some((l, a)) => (l, Some(a)),
            None => (rest, None),
        };
        let trimmed = line.trim();
        if trimmed.starts_with(TOOL_CREATED_AT_PREFIX)
            || trimmed.starts_with(TOOL_COMPLETED_AT_PREFIX)
        {
            match after {
                Some(a) => rest = a,
                None => return "",
            }
        } else {
            break;
        }
    }
    rest.strip_suffix('\n').unwrap_or(rest)
}

fn infer_project_path_from_args(args: &Value) -> Option<String> {
    let obj = args.as_object()?;
    for key in PROJECT_DIR_KEYS {
        if let Some(val) = obj.get(*key).and_then(Value::as_str) {
            if let Some(dir) = extract_project_dir_cross_os(val, false) {
                return Some(dir);
            }
        }
    }
    for key in PROJECT_FILE_KEYS {
        if let Some(val) = obj.get(*key).and_then(Value::as_str) {
            if let Some(dir) = extract_project_dir_cross_os(val, true) {
                return Some(dir);
            }
        }
    }
    None
}

fn build_metadata_json(record: &RawTranscriptLine) -> Option<String> {
    let mut map = serde_json::Map::new();
    if let Some(m) = &record.model {
        map.insert("model".into(), json!(m));
    }
    if let Some(s) = &record.status {
        map.insert("status".into(), json!(s));
    }
    if let Some(v) = record.input_tokens {
        map.insert("input_tokens".into(), json!(v));
    }
    if let Some(v) = record.cache_read_tokens {
        map.insert("cache_read_tokens".into(), json!(v));
    }
    if let Some(v) = record.output_tokens {
        map.insert("output_tokens".into(), json!(v));
    }
    if map.is_empty() {
        None
    } else {
        serde_json::to_string(&Value::Object(map)).ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_user_request_and_strips_metadata() {
        let raw = "<USER_REQUEST>\n안녕하세요 테스트입니다\n</USER_REQUEST>\n<ADDITIONAL_METADATA>\ntime\n</ADDITIONAL_METADATA>";
        assert_eq!(extract_user_request(raw), "안녕하세요 테스트입니다");
    }

    #[test]
    fn extracts_user_request_plain_text_fallback() {
        let raw = "  태그 없는 일반 사용자 메시지  ";
        assert_eq!(extract_user_request(raw), "태그 없는 일반 사용자 메시지");
    }

    #[test]
    fn derive_session_title_strips_markdown_and_truncates_utf8() {
        assert_eq!(
            derive_session_title("### **핵심 메시지**\n둘째 줄"),
            "핵심 메시지"
        );
        let long_korean = format!("**{}**", "가나다라마바사아자차".repeat(10));
        let title = derive_session_title(&long_korean);
        assert!(title.ends_with('…'));
        assert!(title.len() <= 125);
    }

    #[test]
    fn infers_project_path_skipping_internal_antigravity_brain() {
        let internal =
            json!({"Path": "C:/Users/me/.gemini/antigravity/brain/abc/logs/transcript.jsonl"});
        assert!(infer_project_path_from_args(&internal).is_none());

        let workspace = json!({"Path": "/home/dev/project/src/main.rs"});
        assert_eq!(
            infer_project_path_from_args(&workspace).as_deref(),
            Some("/home/dev/project/src")
        );
    }

    #[test]
    fn discover_prefers_full_transcript_and_falls_back_to_compact() {
        let tmp = tempfile::TempDir::new().unwrap();
        let logs_a = tmp
            .path()
            .join("brain")
            .join("conv-full")
            .join(".system_generated")
            .join("logs");
        let logs_b = tmp
            .path()
            .join("brain")
            .join("conv-compact")
            .join(".system_generated")
            .join("logs");
        fs::create_dir_all(&logs_a).unwrap();
        fs::create_dir_all(&logs_b).unwrap();
        fs::write(logs_a.join("transcript.jsonl"), "{}\n").unwrap();
        fs::write(logs_a.join("transcript_full.jsonl"), "{}\n").unwrap();
        fs::write(logs_b.join("transcript.jsonl"), "{}\n").unwrap();

        let adapter = AntigravityAdapter::new(tmp.path().to_path_buf());
        let found = adapter.discover_files();
        assert_eq!(found.len(), 2);

        let full = found.iter().find(|f| f.session_id == "conv-full").unwrap();
        assert!(full.file_path.ends_with("transcript_full.jsonl"));

        let compact = found
            .iter()
            .find(|f| f.session_id == "conv-compact")
            .unwrap();
        assert!(compact.file_path.ends_with("transcript.jsonl"));
    }

    #[test]
    fn outer_envelope_preserves_inner_literal_closing_tag_and_angles() {
        let raw = "<USER_REQUEST>\n본문에 </USER_REQUEST> 와 a < b && c > d 및 C:\\dir\\file 포함\r\n</USER_REQUEST>";
        let inner = extract_outer_envelope(raw, "<USER_REQUEST>", "</USER_REQUEST>").unwrap();
        assert_eq!(
            inner,
            "본문에 </USER_REQUEST> 와 a < b && c > d 및 C:\\dir\\file 포함"
        );
    }

    #[test]
    fn parses_subagent_system_message_and_ignores_task_notifications() {
        let subagent = "The following is a <SYSTEM_MESSAGE> not actually sent by the user.\n\n<SYSTEM_MESSAGE>\n[Message] timestamp=2026-12-07T00:58:05Z sender=3f76f02a-6b39-49ed-aaf2-dac962aa7507 priority=MESSAGE_PRIORITY_HIGH content=Read ALL lines of `C:\\repo\\file.md`\n</SYSTEM_MESSAGE>";
        let meta = parse_subagent_system_message(subagent).unwrap();
        assert_eq!(
            meta.parent_session_id,
            "3f76f02a-6b39-49ed-aaf2-dac962aa7507"
        );
        assert!(meta.brief.starts_with("Read ALL lines of"));

        let task_notif = "<SYSTEM_MESSAGE>\n[Message] timestamp=2026-12-07T06:08:05Z sender=9e4b4597-dacf-4f2a-bdd4-64cff4ac6b1c/task-52 priority=MESSAGE_PRIORITY_HIGH content=Task finished\n</SYSTEM_MESSAGE>";
        assert!(parse_subagent_system_message(task_notif).is_none());
    }

    #[test]
    fn parses_multiline_subagent_system_message_with_preamble() {
        let multiline = concat!(
            "The following is a <SYSTEM_MESSAGE> not actually sent by the user. It is provided by the system.\n\n",
            "<SYSTEM_MESSAGE>\n",
            "[Message] timestamp=2026-12-24T07:41:17Z sender=1b294d8f-5f19-4d07-82f8-d1c8912027ab priority=MESSAGE_PRIORITY_HIGH content=Line 1: review src/ingest\n",
            "Line 2: check <SYSTEM_MESSAGE> edge case\n",
            "Line 3: run cargo test\n",
            "</SYSTEM_MESSAGE>"
        );
        let meta = parse_subagent_system_message(multiline).unwrap();
        assert_eq!(
            meta.parent_session_id,
            "1b294d8f-5f19-4d07-82f8-d1c8912027ab"
        );
        assert_eq!(
            meta.brief,
            "Line 1: review src/ingest\nLine 2: check <SYSTEM_MESSAGE> edge case\nLine 3: run cargo test"
        );
    }

    #[test]
    fn preserves_ui_tools_ok_results_and_emits_thinking_events() {
        let adapter = AntigravityAdapter::new(PathBuf::from("."));
        let file = DiscoveredFile {
            source_agent: "antigravity".into(),
            session_id: "conv-123".into(),
            file_path: PathBuf::from("transcript_full.jsonl"),
            file_mtime_ms: 1000,
            file_size: 500,
        };
        let cfg = Config::for_test(PathBuf::from(":memory:"), PathBuf::from("."));

        let line = r#"{"step_index":1,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","created_at":"2026-12-07T04:29:01Z","model":"gemini-4","thinking":"internal thought","tool_calls":[{"name":"update_focus","args":{"focus":"test"}},{"name":"run_command","args":{"CommandLine":"ls"}}]}"#;
        let out = adapter.parse_line(&file, 2, line, &cfg).unwrap();
        assert_eq!(out.events.len(), 3);
        assert_eq!(out.events[0].event_type, EventType::Thinking);
        assert_eq!(out.events[0].content, "internal thought");
        assert!(out.events[0].metadata_json.is_none());
        assert_eq!(out.events[1].event_type, EventType::ToolCall);
        assert_eq!(out.events[1].tool_name.as_deref(), Some("update_focus"));
        assert!(out.events[1]
            .metadata_json
            .as_deref()
            .unwrap()
            .contains("gemini-4"));
        assert!(!out.events[1]
            .metadata_json
            .as_deref()
            .unwrap()
            .contains("internal thought"));
        assert_eq!(out.events[2].event_type, EventType::ToolCall);
        assert_eq!(out.events[2].tool_name.as_deref(), Some("run_command"));

        let ok_line = r#"{"step_index":2,"source":"MODEL","type":"GENERIC","status":"DONE","created_at":"2026-12-07T04:29:08Z","content":"Created At: 2026-12-07T13:29:08+09:00\nCompleted At: 2026-12-07T13:29:09+09:00\nOK"}"#;
        let ok_out = adapter.parse_line(&file, 3, ok_line, &cfg).unwrap();
        assert_eq!(ok_out.events.len(), 1);
        assert_eq!(ok_out.events[0].event_type, EventType::ToolResult);
        assert_eq!(ok_out.events[0].content, "OK");
    }

    #[test]
    fn handles_seq_overflow_blank_timestamp_and_timestamp_stripping_edges() {
        let adapter = AntigravityAdapter::new(PathBuf::from("."));
        let file = DiscoveredFile {
            source_agent: AGENT_ANTIGRAVITY.into(),
            session_id: "conv-edge".into(),
            file_path: PathBuf::from("transcript_full.jsonl"),
            file_mtime_ms: 0,
            file_size: 100,
        };
        let cfg = Config::for_test(PathBuf::from(":memory:"), PathBuf::from("."));

        let line = format!(
            r#"{{"step_index":{},"source":"USER_EXPLICIT","type":"USER_INPUT","created_at":"   ","content":"hello"}}"#,
            i64::MAX
        );
        let out = adapter.parse_line(&file, 1, &line, &cfg).unwrap();
        assert_eq!(out.events.len(), 1);
        assert_eq!(out.events[0].seq, i64::MAX);
        assert_eq!(out.events[0].timestamp, FALLBACK_TIMESTAMP);

        assert_eq!(
            strip_tool_timestamps_normalized("Created At: a\nCompleted At: b\n"),
            ""
        );
        assert_eq!(strip_tool_timestamps_normalized("Created At: a"), "");
        assert_eq!(
            strip_tool_timestamps_normalized("Created At: a\nOK\n"),
            "OK"
        );
        assert_eq!(strip_tool_timestamps_normalized("OK\nline2\n"), "OK\nline2");
        assert_eq!(
            strip_tool_timestamps_normalized("Created At: a\n\n\n"),
            "\n"
        );
    }
}
