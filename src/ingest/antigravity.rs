use crate::config::Config;
use crate::domain::{EventInput, EventType, Role, SessionKind, SessionRecord};
use crate::ingest::normalize::{
    extract_outer_envelope, extract_project_dir_cross_os, normalize_newlines,
    parse_subagent_system_message, sanitize_single_line,
};
use crate::ingest::redact::redact_secrets;
use crate::ingest::truncate::{floor_char_boundary, strip_base64_noise, truncate_head_tail};
use crate::ingest::{DiscoveredFile, IngestAdapter, ParseOutcome};
use serde::Deserialize;
use serde_json::{json, Value};
use std::fs::{self, File};
use std::io::{BufRead, BufReader, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

const SELF_MEMORY_TOOLS: &[&str] = &[
    "search_memory",
    "get_session_context",
    "get_event_detail",
    "list_recent_sessions",
    "query_sql",
];

pub struct AntigravityAdapter {
    antigravity_home: PathBuf,
}

impl AntigravityAdapter {
    pub fn new(antigravity_home: PathBuf) -> Self {
        Self { antigravity_home }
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

impl IngestAdapter for AntigravityAdapter {
    fn name(&self) -> &'static str {
        "antigravity"
    }

    fn discover_files(&self) -> Vec<DiscoveredFile> {
        let brain_dir = self.antigravity_home.join("brain");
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

            let logs_dir = conv_dir.join(".system_generated").join("logs");
            let full_path = logs_dir.join("transcript_full.jsonl");
            let compact_path = logs_dir.join("transcript.jsonl");

            let chosen = if full_path.is_file() {
                full_path
            } else if compact_path.is_file() {
                compact_path
            } else {
                continue;
            };

            let Ok(meta) = fs::metadata(&chosen) else {
                continue;
            };
            let mtime_ms = meta
                .modified()
                .ok()
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .map(|d| d.as_millis() as i64)
                .unwrap_or(0);

            discovered.push(DiscoveredFile {
                source_agent: self.name().to_string(),
                session_id,
                file_path: chosen,
                file_mtime_ms: mtime_ms,
                file_size: meta.len(),
            });
        }

        discovered
    }

    fn parse_line(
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

        let record: RawTranscriptLine = serde_json::from_str(trimmed)?;
        let step_index = record.step_index.unwrap_or(line_number as i64);
        let timestamp = record
            .created_at
            .clone()
            .unwrap_or_else(|| "1970-01-01T00:00:00Z".to_string());
        let step_type = record.step_type.as_deref().unwrap_or("");
        let source_file_str = file.file_path.to_string_lossy().to_string();

        let mut outcome = ParseOutcome::default();
        let mut inferred_title: Option<String> = None;
        let mut inferred_project: Option<String> = None;
        let mut inferred_kind: Option<SessionKind> = None;
        let mut inferred_parent: Option<String> = None;

        match step_type {
            "USER_INPUT" => {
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
                                "antigravity:{}:{}:user",
                                file.session_id, step_index
                            ),
                            seq: step_index * 100,
                            timestamp: timestamp.clone(),
                            role: Role::User,
                            event_type: EventType::Message,
                            tool_name: None,
                            content: cleaned,
                            content_size,
                            truncated: false,
                            source_file: Some(source_file_str),
                            source_line: Some(line_number as i64),
                            source_byte_offset: None,
                            metadata_json,
                        });
                    }
                }
            }
            "PLANNER_RESPONSE" => {
                let mut step_metadata = build_metadata_json(&record);
                let has_msg = record
                    .content
                    .as_deref()
                    .is_some_and(|raw| !normalize_newlines(raw).trim().is_empty());
                let has_kept_tool_call = record
                    .tool_calls
                    .as_ref()
                    .is_some_and(|calls| calls.iter().any(|c| !is_self_memory_tool(c)));

                if let Some(raw_thinking) = record.thinking.as_deref() {
                    let norm_thinking = normalize_newlines(raw_thinking);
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
                                "antigravity:{}:{}:thinking",
                                file.session_id, step_index
                            ),
                            seq: step_index * 100,
                            timestamp: timestamp.clone(),
                            role: Role::Assistant,
                            event_type: EventType::Thinking,
                            tool_name: None,
                            content: cleaned,
                            content_size,
                            truncated: false,
                            source_file: Some(source_file_str.clone()),
                            source_line: Some(line_number as i64),
                            source_byte_offset: None,
                            metadata_json: thinking_metadata,
                        });
                    }
                }

                if let Some(raw_content) = record.content.as_deref() {
                    let norm_content = normalize_newlines(raw_content);
                    if !norm_content.trim().is_empty() {
                        let cleaned = maybe_redact(&norm_content, cfg.redact_secrets);
                        let content_size = cleaned.len() as i64;

                        outcome.events.push(EventInput {
                            session_id: file.session_id.clone(),
                            external_id: format!(
                                "antigravity:{}:{}:msg",
                                file.session_id, step_index
                            ),
                            seq: step_index * 100 + 1,
                            timestamp: timestamp.clone(),
                            role: Role::Assistant,
                            event_type: EventType::Message,
                            tool_name: None,
                            content: cleaned,
                            content_size,
                            truncated: false,
                            source_file: Some(source_file_str.clone()),
                            source_line: Some(line_number as i64),
                            source_byte_offset: None,
                            metadata_json: step_metadata.take(),
                        });
                    }
                }

                if let Some(calls) = record.tool_calls.as_ref() {
                    for (idx, call) in calls.iter().enumerate() {
                        if is_self_memory_tool(call) {
                            continue;
                        }
                        if inferred_project.is_none() {
                            inferred_project = infer_project_path_from_args(&call.args);
                        }
                        let args_str = serde_json::to_string(&call.args).unwrap_or_default();
                        let raw_call = normalize_newlines(&format!("{}({})", call.name, args_str));
                        let cleaned = maybe_redact(&raw_call, cfg.redact_secrets);
                        let content_size = cleaned.len() as i64;

                        outcome.events.push(EventInput {
                            session_id: file.session_id.clone(),
                            external_id: format!(
                                "antigravity:{}:{}:tc:{}",
                                file.session_id, step_index, idx
                            ),
                            seq: step_index * 100 + 2 + idx as i64,
                            timestamp: timestamp.clone(),
                            role: Role::Assistant,
                            event_type: EventType::ToolCall,
                            tool_name: Some(call.name.clone()),
                            content: cleaned,
                            content_size,
                            truncated: false,
                            source_file: Some(source_file_str.clone()),
                            source_line: Some(line_number as i64),
                            source_byte_offset: None,
                            metadata_json: step_metadata.take(),
                        });
                    }
                }
            }
            _ => {
                if let Some(raw_content) = record.content.as_deref() {
                    let norm_raw = normalize_newlines(raw_content);

                    if step_index == 0
                        && (step_type == "SYSTEM_MESSAGE"
                            || record.source.as_deref() == Some("SYSTEM"))
                    {
                        if let Some(sub_meta) = parse_subagent_system_message(&norm_raw) {
                            inferred_kind = Some(SessionKind::Subagent);
                            inferred_parent = Some(sub_meta.parent_session_id);
                            let sub_title = derive_session_title(&sub_meta.brief);
                            if !sub_title.is_empty() {
                                inferred_title = Some(format!("[subagent] {}", sub_title));
                            }
                            let no_b64 = strip_base64_noise(&sub_meta.brief);
                            let redacted = maybe_redact(&no_b64, cfg.redact_secrets);
                            let original_size = redacted.len() as i64;
                            let (final_content, was_truncated) =
                                truncate_head_tail(&redacted, cfg.max_tool_result_bytes);

                            outcome.events.push(EventInput {
                                session_id: file.session_id.clone(),
                                external_id: format!(
                                    "antigravity:{}:{}:sys",
                                    file.session_id, step_index
                                ),
                                seq: step_index * 100,
                                timestamp: timestamp.clone(),
                                role: Role::System,
                                event_type: EventType::Message,
                                tool_name: None,
                                content: final_content,
                                content_size: original_size,
                                truncated: was_truncated,
                                source_file: Some(source_file_str),
                                source_line: Some(line_number as i64),
                                source_byte_offset: None,
                                metadata_json: build_metadata_json(&record),
                            });

                            outcome.session = Some(SessionRecord {
                                session_id: file.session_id.clone(),
                                source_agent: self.name().to_string(),
                                session_kind: inferred_kind,
                                parent_session_id: inferred_parent,
                                project_path: inferred_project,
                                title: inferred_title,
                                started_at: timestamp.clone(),
                                updated_at: timestamp,
                            });
                            return Ok(outcome);
                        }
                    }

                    let stripped = strip_tool_timestamps(&norm_raw);
                    if !is_self_memory_result(&stripped) && !stripped.trim().is_empty() {
                        let no_b64 = strip_base64_noise(&stripped);
                        let redacted = maybe_redact(&no_b64, cfg.redact_secrets);
                        let original_size = redacted.len() as i64;
                        let (final_content, was_truncated) =
                            truncate_head_tail(&redacted, cfg.max_tool_result_bytes);

                        let role = match record.source.as_deref() {
                            Some("USER_EXPLICIT") | Some("USER_IMPLICIT") => Role::User,
                            Some("SYSTEM") => Role::System,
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
                                "antigravity:{}:{}:res",
                                file.session_id, step_index
                            ),
                            seq: step_index * 100,
                            timestamp: timestamp.clone(),
                            role,
                            event_type,
                            tool_name: None,
                            content: final_content,
                            content_size: original_size,
                            truncated: was_truncated,
                            source_file: Some(source_file_str),
                            source_line: Some(line_number as i64),
                            source_byte_offset: None,
                            metadata_json: build_metadata_json(&record),
                        });
                    }
                }
            }
        }

        if !outcome.events.is_empty() {
            outcome.session = Some(SessionRecord {
                session_id: file.session_id.clone(),
                source_agent: self.name().to_string(),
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

    if let Some(off) = byte_offset.filter(|&o| o >= 0) {
        if let Ok(mut file) = File::open(path) {
            if file.seek(SeekFrom::Start(off as u64)).is_ok() {
                let mut reader = BufReader::new(file);
                let mut line = String::new();
                if reader.read_line(&mut line).ok().unwrap_or(0) > 0 {
                    if let Some(content) = extract_raw_content_from_line(&line, redact) {
                        return Some(content);
                    }
                }
            }
        }
    }

    line_number.and_then(|ln| read_raw_content_at_line(source_file, ln, redact))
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
    let reader = BufReader::new(file);
    let line = reader.lines().nth((line_number - 1) as usize)?.ok()?;
    extract_raw_content_from_line(&line, redact)
}

fn extract_raw_content_from_line(line: &str, redact: bool) -> Option<String> {
    let parsed: RawTranscriptLine = serde_json::from_str(line).ok()?;
    let raw = parsed.content?;
    let norm = normalize_newlines(&raw);
    let cleaned = if parsed.step_type.as_deref() == Some("USER_INPUT") {
        extract_user_request(&norm)
    } else if parsed.step_index == Some(0)
        && (parsed.step_type.as_deref() == Some("SYSTEM_MESSAGE")
            || parsed.source.as_deref() == Some("SYSTEM"))
    {
        parse_subagent_system_message(&norm)
            .map(|m| m.brief)
            .unwrap_or_else(|| strip_tool_timestamps(&norm))
    } else {
        strip_tool_timestamps(&norm)
    };
    let no_b64 = strip_base64_noise(&cleaned);
    Some(maybe_redact(&no_b64, redact))
}

fn maybe_redact(text: &str, enabled: bool) -> String {
    if enabled {
        redact_secrets(text)
    } else {
        text.to_string()
    }
}

fn is_self_memory_tool(call: &RawToolCall) -> bool {
    let lower = call.name.to_ascii_lowercase();
    for tool in SELF_MEMORY_TOOLS {
        if lower == *tool
            || lower.ends_with(&format!("::{}", tool))
            || lower.ends_with(&format!("__{}", tool))
            || lower.ends_with(&format!(":{}", tool))
            || lower.ends_with(&format!("/{}", tool))
        {
            return true;
        }
    }

    if lower == "call_mcp_tool" {
        if let Some(obj) = call.args.as_object() {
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

fn extract_user_request(raw: &str) -> String {
    extract_outer_envelope(raw, "<USER_REQUEST>", "</USER_REQUEST>")
        .unwrap_or_else(|| normalize_newlines(raw).trim().to_string())
}

fn strip_tool_timestamps(raw: &str) -> String {
    let norm = normalize_newlines(raw);
    let mut lines = norm.lines().peekable();
    while let Some(line) = lines.peek() {
        let trimmed = line.trim();
        if trimmed.starts_with("Created At:") || trimmed.starts_with("Completed At:") {
            lines.next();
        } else {
            break;
        }
    }
    lines.collect::<Vec<_>>().join("\n")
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

fn infer_project_path_from_args(args: &Value) -> Option<String> {
    let obj = args.as_object()?;
    for key in ["Cwd", "cwd", "Directory", "directory"] {
        if let Some(val) = obj.get(key).and_then(|v| v.as_str()) {
            if let Some(dir) = extract_project_dir_cross_os(val, false) {
                return Some(dir);
            }
        }
    }
    for key in ["Path", "path", "TargetFile", "FilePath"] {
        if let Some(val) = obj.get(key).and_then(|v| v.as_str()) {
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
}
