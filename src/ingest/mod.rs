pub mod antigravity;
pub mod opencode;
pub mod redact;
pub mod truncate;

use crate::config::Config;
use crate::domain::{
    EventInput, SessionKind, SessionRecord, SyncReport, TOOL_GET_EVENT_DETAIL,
    TOOL_GET_SESSION_CONTEXT, TOOL_LIST_RECENT_SESSIONS, TOOL_QUERY_SQL, TOOL_SEARCH_MEMORY,
    UNTRUSTED_DATA_LEGACY_MARKER, UNTRUSTED_DATA_OPEN_PREFIX,
};
use crate::ingest::redact::redact_secrets_cow;
use crate::ingest::truncate::{floor_char_boundary, strip_base64_noise_cow};
use crate::storage::writer::CursorRecord;
use crate::storage::{Storage, IN_MEMORY_DB_PATH};
use crate::text::{normalize_newlines_cow, sanitize_single_line};
use anyhow::Result;
use serde_json::Value;
use std::borrow::Cow;
use std::fmt::Write as _;
use std::fs::{self, File, OpenOptions, TryLockError};
use std::io::{BufRead, BufReader, ErrorKind, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

pub(crate) const AGENT_ANTIGRAVITY: &str = "antigravity";
pub(crate) const AGENT_OPENCODE: &str = "opencode";
pub(crate) const FALLBACK_TIMESTAMP: &str = "1970-01-01T00:00:00Z";

const BATCH_COMMIT_SIZE: usize = 500;
const DEADLINE_CHECK_LINE_INTERVAL: u64 = 64;
const FINGERPRINT_WINDOW: u64 = 4096;
const RACY_SYNC_WINDOW_MS: i64 = 2000;
const RACY_MTIME_SENTINEL: i64 = -1;
const SYNC_LOCK_SUFFIX: &str = ".sync.lock";
const MAX_SESSION_TITLE_BYTES: usize = 120;
const SELF_MCP_SERVER_NAME: &str = "agent_memory";
const FILE_READER_BUFFER_BYTES: usize = 64 * 1024;
const LINE_BUF_INIT_CAPACITY: usize = 4096;
const MAX_RETAINED_LINE_BUF_BYTES: usize = 1024 * 1024;

const SPECIFIC_SELF_MEMORY_TOOLS: &[&str] = &[
    TOOL_SEARCH_MEMORY,
    TOOL_GET_SESSION_CONTEXT,
    TOOL_GET_EVENT_DETAIL,
    TOOL_LIST_RECENT_SESSIONS,
];

const ALL_SELF_MEMORY_TOOLS: &[&str] = &[
    TOOL_SEARCH_MEMORY,
    TOOL_GET_SESSION_CONTEXT,
    TOOL_GET_EVENT_DETAIL,
    TOOL_LIST_RECENT_SESSIONS,
    TOOL_QUERY_SQL,
];

const TOOL_NAME_SEPARATORS: &[&str] = &["::", "__", ":", "/", "_", "-", "."];

/// OS-level non-blocking cross-process lock guard for synchronizing writes across
/// multiple concurrent IDE/MCP/CLI processes sharing the same SQLite database.
/// The lock file is intentionally left on disk on drop to avoid an inode-unlink race;
/// the OS kernel automatically releases the lock on normal drop or process crash.
pub struct SyncLockGuard {
    _file: Option<File>,
}

/// Attempts to acquire an exclusive non-blocking OS lock for `<db_path>.sync.lock`.
/// Returns `Ok(Some(guard))` if acquired, or `Ok(None)` if another process is currently syncing.
pub fn try_acquire_sync_lock(db_path: &Path) -> Result<Option<SyncLockGuard>> {
    if db_path == Path::new(IN_MEMORY_DB_PATH) {
        return Ok(Some(SyncLockGuard { _file: None }));
    }
    if let Some(parent) = db_path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent)?;
        }
    }
    let mut lock_os = db_path.as_os_str().to_os_string();
    lock_os.push(SYNC_LOCK_SUFFIX);
    let lock_path = PathBuf::from(lock_os);
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&lock_path)?;
    match file.try_lock() {
        Ok(()) => Ok(Some(SyncLockGuard { _file: Some(file) })),
        Err(TryLockError::WouldBlock) => Ok(None),
        Err(TryLockError::Error(err)) => Err(err.into()),
    }
}

#[derive(Debug, Clone)]
pub struct DiscoveredFile {
    pub source_agent: String,
    pub session_id: String,
    pub file_path: PathBuf,
    pub file_mtime_ms: i64,
    pub file_size: u64,
}

#[derive(Debug, Default)]
pub struct ParseOutcome {
    pub session: Option<SessionRecord>,
    pub events: Vec<EventInput>,
}

#[derive(Debug, Default)]
pub struct StoreSyncOutcome {
    pub files_scanned: usize,
    pub files_synced: usize,
    pub events_inserted: usize,
    pub events_skipped: usize,
    pub remaining_files: usize,
    pub budget_reached: bool,
}

pub enum IngestAdapter {
    Antigravity(antigravity::AntigravityAdapter),
    OpenCode(opencode::OpenCodeAdapter),
}

pub fn default_adapters(cfg: &Config) -> Vec<IngestAdapter> {
    vec![
        IngestAdapter::Antigravity(antigravity::AntigravityAdapter::new(
            cfg.antigravity_home.clone(),
        )),
        IngestAdapter::OpenCode(opencode::OpenCodeAdapter::new(cfg.opencode_home.clone())),
    ]
}

fn apply_cow<'a>(text: Cow<'a, str>, f: impl FnOnce(&str) -> Cow<'_, str>) -> Cow<'a, str> {
    match f(&text) {
        Cow::Borrowed(_) => text,
        Cow::Owned(s) => Cow::Owned(s),
    }
}

pub(crate) fn strip_base64_cow<'a>(text: Cow<'a, str>) -> Cow<'a, str> {
    apply_cow(text, strip_base64_noise_cow)
}

pub(crate) fn maybe_redact_cow<'a>(text: Cow<'a, str>, enabled: bool) -> Cow<'a, str> {
    if !enabled {
        return text;
    }
    apply_cow(text, redact_secrets_cow)
}

pub(crate) fn clean_cow_text<'a>(
    text: Cow<'a, str>,
    strip_base64: bool,
    redact: bool,
) -> Cow<'a, str> {
    let no_b64 = if strip_base64 {
        strip_base64_cow(text)
    } else {
        text
    };
    maybe_redact_cow(no_b64, redact)
}

pub(crate) fn clean_event_text<'a>(raw: &'a str, strip_base64: bool, redact: bool) -> Cow<'a, str> {
    clean_cow_text(normalize_newlines_cow(raw), strip_base64, redact)
}

pub(crate) fn format_tool_call(name: &str, args: &Value) -> String {
    let args_str = serde_json::to_string(args).unwrap_or_default();
    format!("{}({})", name, args_str)
}

pub(crate) fn derive_session_title(user_text: &str) -> String {
    // Only normalize full text when NUL bytes are present (NUL is removed rather than turned into a space).
    let text: Cow<'_, str> = if user_text.contains('\0') {
        normalize_newlines_cow(user_text)
    } else {
        Cow::Borrowed(user_text)
    };
    let first_line = text
        .split(['\n', '\r'])
        .map(sanitize_single_line)
        .find(|l| !l.is_empty())
        .unwrap_or_default();
    let cleaned = first_line
        .trim_matches(|c| matches!(c, '#' | '*' | '`' | ' '))
        .trim();
    if cleaned.len() <= MAX_SESSION_TITLE_BYTES {
        if cleaned.len() == first_line.len() {
            first_line
        } else {
            cleaned.to_string()
        }
    } else {
        let end = floor_char_boundary(cleaned, MAX_SESSION_TITLE_BYTES);
        let mut out = String::with_capacity(end + '…'.len_utf8());
        out.push_str(&cleaned[..end]);
        out.push('…');
        out
    }
}

fn strip_suffix_ignore_ascii_case<'a>(s: &'a str, ascii_suffix: &str) -> Option<&'a str> {
    let split = s.len().checked_sub(ascii_suffix.len())?;
    // `ascii_suffix` is pure ASCII, so matching bytes guarantee `split` is a UTF-8 boundary.
    if s.as_bytes()[split..].eq_ignore_ascii_case(ascii_suffix.as_bytes()) {
        Some(&s[..split])
    } else {
        None
    }
}

fn normalize_server_byte(b: u8) -> u8 {
    if b == b'-' {
        b'_'
    } else {
        b.to_ascii_lowercase()
    }
}

fn eq_ignore_ascii_case_and_dash(candidate: &str, normalized_ascii: &str) -> bool {
    let a = candidate.as_bytes();
    let b = normalized_ascii.as_bytes();
    a.len() == b.len()
        && a.iter()
            .zip(b.iter())
            .all(|(&x, &y)| normalize_server_byte(x) == y)
}

fn contains_ignore_ascii_case_and_dash(haystack: &str, normalized_ascii: &str) -> bool {
    let needle = normalized_ascii.as_bytes();
    haystack.as_bytes().windows(needle.len()).any(|window| {
        window
            .iter()
            .zip(needle.iter())
            .all(|(&x, &y)| normalize_server_byte(x) == y)
    })
}

pub(crate) fn is_self_memory_tool(name: &str, args: &Value) -> bool {
    let trimmed = name.trim();

    if trimmed.eq_ignore_ascii_case("call_mcp_tool") {
        if let Some(obj) = args.as_object() {
            for key in ["ServerName", "server_name", "server"] {
                if let Some(val) = obj
                    .get(key)
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    return eq_ignore_ascii_case_and_dash(val, SELF_MCP_SERVER_NAME);
                }
            }
            for key in ["ToolName", "tool_name", "tool"] {
                if let Some(val) = obj.get(key).and_then(Value::as_str) {
                    let tool_name = val.trim();
                    if ALL_SELF_MEMORY_TOOLS
                        .iter()
                        .any(|t| tool_name.eq_ignore_ascii_case(t))
                    {
                        return true;
                    }
                }
            }
        }
        return false;
    }

    for tool in SPECIFIC_SELF_MEMORY_TOOLS {
        if let Some(prefix) = strip_suffix_ignore_ascii_case(trimmed, tool) {
            if prefix.is_empty() || TOOL_NAME_SEPARATORS.iter().any(|sep| prefix.ends_with(sep)) {
                return true;
            }
        }
    }

    if let Some(prefix) = strip_suffix_ignore_ascii_case(trimmed, TOOL_QUERY_SQL) {
        if prefix.is_empty() {
            return true;
        }
        for sep in TOOL_NAME_SEPARATORS {
            if let Some(ns) = prefix.strip_suffix(sep) {
                if contains_ignore_ascii_case_and_dash(ns, SELF_MCP_SERVER_NAME) {
                    return true;
                }
            }
        }
    }

    false
}

pub(crate) fn is_self_memory_result(stripped: &str) -> bool {
    if stripped.contains(UNTRUSTED_DATA_OPEN_PREFIX)
        || stripped.contains(UNTRUSTED_DATA_LEGACY_MARKER)
    {
        return true;
    }

    let trimmed = stripped.trim_start();
    if !trimmed.starts_with('{') {
        return false;
    }
    if trimmed.contains("\"anchor_event_id\"") && trimmed.contains("\"truncated_by_budget\"") {
        return true;
    }
    if trimmed.contains("\"loaded_from_source\"") && trimmed.contains("\"truncated_in_db\"") {
        return true;
    }
    let has_sync_status = trimmed.contains("\"sync\"")
        && (trimmed.contains("\"budget_reached\"")
            || trimmed.contains("\"sync_in_progress\"")
            || trimmed.contains("\"synced_recently\""));
    let has_payload_shape = trimmed.contains("\"hits\"")
        || trimmed.contains("\"sessions\"")
        || (trimmed.contains("\"columns\"") && trimmed.contains("\"row_count\""));
    has_sync_status && has_payload_shape
}

/// Dispatches full raw-content recovery to the adapter that owns `source_file`.
pub fn read_raw_content_from_source(
    source_file: &str,
    byte_offset: Option<i64>,
    line_number: Option<i64>,
    redact: bool,
) -> Option<String> {
    if opencode::is_opencode_source(source_file) {
        opencode::read_raw_content_at_source(source_file, redact)
    } else {
        antigravity::read_raw_content_at_offset_or_line(
            source_file,
            byte_offset,
            line_number,
            redact,
        )
    }
}

pub fn sync_all(
    storage: &mut Storage,
    adapters: &[IngestAdapter],
    cfg: &Config,
    time_budget: Option<Duration>,
) -> Result<SyncReport> {
    let started = Instant::now();
    let mut report = SyncReport::default();
    let deadline = SyncDeadline {
        started,
        budget: time_budget,
    };

    let mut work: Vec<(&antigravity::AntigravityAdapter, DiscoveredFile)> = Vec::new();
    for adapter in adapters {
        match adapter {
            IngestAdapter::OpenCode(oc) => {
                let outcome = oc.sync_store(storage, cfg, &deadline)?;
                report.files_scanned += outcome.files_scanned;
                report.files_synced += outcome.files_synced;
                report.events_inserted += outcome.events_inserted;
                report.events_skipped += outcome.events_skipped;
                report.remaining_files += outcome.remaining_files;
                if outcome.budget_reached {
                    report.budget_reached = true;
                }
            }
            IngestAdapter::Antigravity(ag) => {
                for file in ag.discover_files() {
                    work.push((ag, file));
                }
            }
        }
    }

    report.files_scanned += work.len();

    if !work.is_empty() {
        let total = work.len();
        if deadline.expired() {
            report.budget_reached = true;
            report.remaining_files += total;
        } else {
            work.sort_by_key(|a| std::cmp::Reverse(a.1.file_mtime_ms));

            let db_excluded = storage.get_excluded_sessions()?;
            let file_keys: Vec<Cow<'_, str>> = work
                .iter()
                .map(|(_, file)| file.file_path.to_string_lossy())
                .collect();
            let path_refs: Vec<&str> = work
                .iter()
                .zip(file_keys.iter())
                .filter(|((_, file), _)| {
                    !cfg.exclude_sessions.contains(&file.session_id)
                        && !db_excluded.contains(&file.session_id)
                })
                .map(|(_, key)| key.as_ref())
                .collect();
            let mut cursors = storage.get_cursors_by_paths(&path_refs)?;

            for (processed_idx, ((adapter, file), file_key)) in
                work.iter().zip(file_keys.iter()).enumerate()
            {
                if deadline.expired() {
                    report.budget_reached = true;
                    report.remaining_files += total.saturating_sub(processed_idx);
                    break;
                }

                if cfg.exclude_sessions.contains(&file.session_id)
                    || db_excluded.contains(&file.session_id)
                {
                    continue;
                }

                let existing_cursor = cursors.remove(file_key.as_ref());

                if let Some(cur) = &existing_cursor {
                    if cur.file_mtime_ms >= 0
                        && cur.file_mtime_ms == file.file_mtime_ms
                        && cur.file_size == file.file_size
                        && cur.byte_offset == file.file_size
                    {
                        continue;
                    }
                }

                let start = match existing_cursor {
                    Some(cur) => {
                        match can_resume_cursor(&file.file_path, file.file_size, &cur)? {
                            ResumeCheck::FileMissing => continue,
                            ResumeCheck::Resume => {
                                if cur.byte_offset == file.file_size {
                                    // Racily-clean or mtime-touched unchanged file whose fingerprints still match;
                                    // settle mtime/size once outside the racy window so future syncs hit the O(1) fast path.
                                    if current_unix_ms().saturating_sub(file.file_mtime_ms)
                                        > RACY_SYNC_WINDOW_MS
                                        && (cur.file_mtime_ms != file.file_mtime_ms
                                            || cur.file_size != file.file_size)
                                    {
                                        let settled = CursorRecord {
                                            file_mtime_ms: file.file_mtime_ms,
                                            file_size: file.file_size,
                                            ..cur
                                        };
                                        let _ = storage.write_batch(None, &[], Some(&settled))?;
                                    }
                                    continue;
                                }
                                FileCursorStart {
                                    offset: cur.byte_offset,
                                    line: cur.line_number,
                                }
                            }
                            ResumeCheck::Restart => FileCursorStart { offset: 0, line: 0 },
                        }
                    }
                    None => FileCursorStart { offset: 0, line: 0 },
                };

                let Some(file_result) = sync_single_file(
                    storage,
                    adapter,
                    file,
                    file_key.as_ref(),
                    start,
                    cfg,
                    &deadline,
                )?
                else {
                    continue;
                };

                report.files_synced += 1;
                report.events_inserted += file_result.inserted;
                report.events_skipped += file_result.skipped;

                if file_result.stopped_by_budget {
                    report.budget_reached = true;
                    report.remaining_files += total.saturating_sub(processed_idx);
                    break;
                }
            }
        }
    }

    report.elapsed_ms = started.elapsed().as_millis();
    Ok(report)
}

pub struct SyncDeadline {
    started: Instant,
    budget: Option<Duration>,
}

impl SyncDeadline {
    pub fn expired(&self) -> bool {
        self.budget.is_some_and(|b| self.started.elapsed() >= b)
    }
}

struct FileCursorStart {
    offset: u64,
    line: u64,
}

enum ResumeCheck {
    Resume,
    Restart,
    FileMissing,
}

struct FileSyncResult {
    inserted: usize,
    skipped: usize,
    stopped_by_budget: bool,
}

fn sync_single_file(
    storage: &mut Storage,
    adapter: &antigravity::AntigravityAdapter,
    file: &DiscoveredFile,
    file_key: &str,
    start: FileCursorStart,
    cfg: &Config,
    deadline: &SyncDeadline,
) -> Result<Option<FileSyncResult>> {
    let mut fh = match File::open(&file.file_path) {
        Ok(fh) => fh,
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err.into()),
    };
    fh.seek(SeekFrom::Start(start.offset))?;
    let mut reader = BufReader::with_capacity(FILE_READER_BUFFER_BYTES, fh);

    let mut current_offset = start.offset;
    let mut current_line = start.line;
    let mut lines_read = 0u64;
    let mut pending_events: Vec<EventInput> = Vec::with_capacity(BATCH_COMMIT_SIZE);
    let mut merged_session: Option<SessionRecord> = None;

    let mut total_inserted = 0usize;
    let mut total_skipped = 0usize;
    let mut stopped_by_budget = false;
    let mut raw_buf: Vec<u8> = Vec::with_capacity(LINE_BUF_INIT_CAPACITY);

    loop {
        if raw_buf.capacity() > MAX_RETAINED_LINE_BUF_BYTES {
            raw_buf = Vec::with_capacity(LINE_BUF_INIT_CAPACITY);
        } else {
            raw_buf.clear();
        }
        let line_start_offset = current_offset;
        let bytes_read = reader.read_until(b'\n', &mut raw_buf)?;
        if bytes_read == 0 {
            break;
        }
        lines_read += 1;

        let ends_with_newline = raw_buf.ends_with(b"\n");
        let line_str = String::from_utf8_lossy(&raw_buf);
        let next_line_no = current_line + 1;

        match adapter.parse_line(file, next_line_no, &line_str, cfg) {
            Ok(mut outcome) => {
                for ev in &mut outcome.events {
                    if ev.source_byte_offset.is_none() {
                        ev.source_byte_offset = Some(line_start_offset as i64);
                    }
                }
                current_offset += bytes_read as u64;
                current_line = next_line_no;

                if let Some(sess) = outcome.session {
                    merge_session(&mut merged_session, sess);
                }
                pending_events.extend(outcome.events);
            }
            Err(_) => {
                if !ends_with_newline {
                    break;
                }
                current_offset += bytes_read as u64;
                current_line = next_line_no;
            }
        }

        let hit_batch = pending_events.len() >= BATCH_COMMIT_SIZE;
        let hit_deadline = !hit_batch
            && lines_read.is_multiple_of(DEADLINE_CHECK_LINE_INTERVAL)
            && deadline.expired();

        if hit_batch || hit_deadline {
            // Hash the already-open file descriptor (restoring its OS offset without disturbing
            // BufReader's internal buffer) so mid-sync file rotation cannot mismatch fingerprints.
            let cursor = {
                let inner = reader.get_mut();
                let saved_pos = inner.stream_position()?;
                let cursor =
                    build_cursor_record(inner, file, file_key, current_offset, current_line)?;
                inner.seek(SeekFrom::Start(saved_pos))?;
                cursor
            };
            let res =
                storage.write_batch(merged_session.as_ref(), &pending_events, Some(&cursor))?;
            total_inserted += res.inserted;
            total_skipped += res.skipped;
            pending_events.clear();

            if hit_deadline || deadline.expired() {
                stopped_by_budget = true;
                break;
            }
        }
    }

    if !stopped_by_budget {
        let mut inner = reader.into_inner();
        let cursor = build_cursor_record(&mut inner, file, file_key, current_offset, current_line)?;
        let res = storage.write_batch(merged_session.as_ref(), &pending_events, Some(&cursor))?;
        total_inserted += res.inserted;
        total_skipped += res.skipped;
    }

    Ok(Some(FileSyncResult {
        inserted: total_inserted,
        skipped: total_skipped,
        stopped_by_budget,
    }))
}

fn merge_session(target: &mut Option<SessionRecord>, incoming: SessionRecord) {
    match target {
        None => *target = Some(incoming),
        Some(existing) => {
            if (existing.session_kind.is_none() || incoming.session_kind == Some(SessionKind::User))
                && incoming.session_kind.is_some()
            {
                existing.session_kind = incoming.session_kind;
            }
            if existing.parent_session_id.is_none() {
                existing.parent_session_id = incoming.parent_session_id;
            }
            if existing.title.is_none() {
                existing.title = incoming.title;
            }
            if existing.project_path.is_none() {
                existing.project_path = incoming.project_path;
            }
            if incoming.started_at < existing.started_at {
                existing.started_at = incoming.started_at;
            }
            if incoming.updated_at > existing.updated_at {
                existing.updated_at = incoming.updated_at;
            }
        }
    }
}

fn current_unix_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

fn build_cursor_record(
    fh: &mut File,
    file: &DiscoveredFile,
    file_key: &str,
    byte_offset: u64,
    line_number: u64,
) -> Result<CursorRecord> {
    let (head_sha, tail_sha) = compute_file_fingerprints(fh, byte_offset)?;

    let now_ms = current_unix_ms();
    let stored_mtime_ms = if now_ms.saturating_sub(file.file_mtime_ms) <= RACY_SYNC_WINDOW_MS {
        RACY_MTIME_SENTINEL
    } else {
        file.file_mtime_ms
    };

    Ok(CursorRecord {
        file_path: file_key.to_string(),
        source_agent: file.source_agent.clone(),
        session_id: Some(file.session_id.clone()),
        byte_offset,
        line_number,
        file_mtime_ms: stored_mtime_ms,
        file_size: file.file_size.max(byte_offset),
        head_sha,
        tail_sha,
    })
}

fn can_resume_cursor(file_path: &Path, file_size: u64, cur: &CursorRecord) -> Result<ResumeCheck> {
    if cur.byte_offset == 0 || cur.byte_offset > file_size {
        return Ok(ResumeCheck::Restart);
    }

    let mut fh = match File::open(file_path) {
        Ok(fh) => fh,
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(ResumeCheck::FileMissing),
        Err(err) => return Err(err.into()),
    };
    // Ensure resume starts at a line boundary rather than mid-line after a rewrite.
    fh.seek(SeekFrom::Start(cur.byte_offset - 1))?;
    let mut boundary = [0u8; 1];
    if fh.read(&mut boundary)? != 1 || boundary[0] != b'\n' {
        return Ok(ResumeCheck::Restart);
    }

    if cur.head_sha.is_none() && cur.tail_sha.is_none() {
        return Ok(ResumeCheck::Resume);
    }

    let (head_sha, tail_sha) = compute_file_fingerprints(&mut fh, cur.byte_offset)?;
    if cur.head_sha.is_some() && cur.head_sha != head_sha {
        return Ok(ResumeCheck::Restart);
    }
    if cur.tail_sha.is_some() && cur.tail_sha != tail_sha {
        return Ok(ResumeCheck::Restart);
    }

    Ok(ResumeCheck::Resume)
}

fn compute_file_fingerprints(
    fh: &mut File,
    offset: u64,
) -> Result<(Option<String>, Option<String>)> {
    if offset == 0 {
        return Ok((None, None));
    }

    let mut buf = [0u8; FINGERPRINT_WINDOW as usize];
    let head_len = offset.min(FINGERPRINT_WINDOW) as usize;
    fh.seek(SeekFrom::Start(0))?;
    fh.read_exact(&mut buf[..head_len])?;
    let head_sha = sha256_hex(&buf[..head_len]);

    let tail_start = offset.saturating_sub(FINGERPRINT_WINDOW);
    let tail_len = (offset - tail_start) as usize;
    let tail_sha = if tail_start == 0 && tail_len == head_len {
        head_sha.clone()
    } else {
        fh.seek(SeekFrom::Start(tail_start))?;
        fh.read_exact(&mut buf[..tail_len])?;
        sha256_hex(&buf[..tail_len])
    };

    Ok((Some(head_sha), Some(tail_sha)))
}

/// Minimal FIPS 180-4 SHA-256 implementation (zero external dependencies)
/// used for deterministic 4KB head/tail file cursor fingerprinting.
fn sha256_hex(data: &[u8]) -> String {
    let mut h: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
        0x5be0cd19,
    ];

    let (full_blocks, rem) = data.as_chunks::<64>();
    for block in full_blocks {
        sha256_compress(&mut h, block);
    }

    let bit_len = (data.len() as u64).wrapping_mul(8);
    let mut tail = [0u8; 128];
    tail[..rem.len()].copy_from_slice(rem);
    tail[rem.len()] = 0x80;
    let (tail_blocks, _) = tail.as_chunks::<64>();
    if rem.len() < 56 {
        let mut block = tail_blocks[0];
        block[56..64].copy_from_slice(&bit_len.to_be_bytes());
        sha256_compress(&mut h, &block);
    } else {
        let mut second = tail_blocks[1];
        second[56..64].copy_from_slice(&bit_len.to_be_bytes());
        sha256_compress(&mut h, &tail_blocks[0]);
        sha256_compress(&mut h, &second);
    }

    let mut out = String::with_capacity(64);
    for word in h {
        let _ = write!(out, "{:08x}", word);
    }
    out
}

fn sha256_compress(h: &mut [u32; 8], block: &[u8; 64]) {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4,
        0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe,
        0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f,
        0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7,
        0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc,
        0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b,
        0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116,
        0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
        0xc67178f2,
    ];

    let mut w = [0u32; 64];
    for (i, word) in block.as_chunks::<4>().0.iter().enumerate() {
        w[i] = u32::from_be_bytes(*word);
    }
    for i in 16..64 {
        let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
        let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
        w[i] = w[i - 16]
            .wrapping_add(s0)
            .wrapping_add(w[i - 7])
            .wrapping_add(s1);
    }

    let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh] = *h;
    for i in 0..64 {
        let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
        let ch = (e & f) ^ ((!e) & g);
        let temp1 = hh
            .wrapping_add(s1)
            .wrapping_add(ch)
            .wrapping_add(K[i])
            .wrapping_add(w[i]);
        let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
        let maj = (a & b) ^ (a & c) ^ (b & c);
        let temp2 = s0.wrapping_add(maj);

        hh = g;
        g = f;
        f = e;
        e = d.wrapping_add(temp1);
        d = c;
        c = b;
        b = a;
        a = temp1.wrapping_add(temp2);
    }

    h[0] = h[0].wrapping_add(a);
    h[1] = h[1].wrapping_add(b);
    h[2] = h[2].wrapping_add(c);
    h[3] = h[3].wrapping_add(d);
    h[4] = h[4].wrapping_add(e);
    h[5] = h[5].wrapping_add(f);
    h[6] = h[6].wrapping_add(g);
    h[7] = h[7].wrapping_add(hh);
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn sha256_matches_standard_test_vectors() {
        assert_eq!(
            sha256_hex(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        // 55 bytes (single-block padding boundary)
        assert_eq!(
            sha256_hex(&[b'a'; 55]),
            "9f4390f8d30c2dd92ec9f095b65e2b9ae9b0a925a5258e241c9f1e910f734318"
        );
        // 56 bytes (NIST 2-block padding boundary vector)
        assert_eq!(
            sha256_hex(b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq"),
            "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1"
        );
        // 64 bytes (exact block multiple)
        assert_eq!(
            sha256_hex(&[b'a'; 64]),
            "ffe054fe7ae0cb6dc65c3af9b61d5209f439851db43d0ba5997337df154668eb"
        );
    }

    #[test]
    fn derive_session_title_handles_cr_nul_and_empty_inputs() {
        assert_eq!(derive_session_title("   \r\n\t\r  "), "");
        assert_eq!(derive_session_title("first\rsecond"), "first");
        assert_eq!(derive_session_title("foo\0bar\nbaz"), "foobar");
        assert_eq!(derive_session_title("  plain title  "), "plain title");
    }

    #[test]
    fn is_self_memory_tool_handles_case_separators_and_unicode() {
        assert!(is_self_memory_tool("SEARCH_MEMORY", &Value::Null));
        assert!(is_self_memory_tool(
            "MCP__Agent-Memory__Query_SQL",
            &Value::Null
        ));
        assert!(!is_self_memory_tool(
            "mcp__postgres__query_sql",
            &Value::Null
        ));
        assert!(!is_self_memory_tool("한글_search_tool", &Value::Null));
        assert!(is_self_memory_tool(
            "CALL_MCP_TOOL",
            &json!({"server": "Agent-Memory", "tool": "anything"})
        ));
        assert!(!is_self_memory_tool(
            "call_mcp_tool",
            &json!({"ServerName": "postgres", "ToolName": "query_sql"})
        ));
        assert!(is_self_memory_tool(
            "call_mcp_tool",
            &json!({"ToolName": "GET_EVENT_DETAIL"})
        ));
    }

    #[test]
    fn toctou_not_found_is_skipped_cleanly_in_resume_and_sync() {
        let tmp = tempfile::TempDir::new().unwrap();
        let missing_path = tmp.path().join("vanished.jsonl");
        let cursor = CursorRecord {
            file_path: missing_path.to_string_lossy().into_owned(),
            source_agent: AGENT_ANTIGRAVITY.into(),
            session_id: Some("sess-vanished".into()),
            byte_offset: 32,
            line_number: 1,
            file_mtime_ms: 1000,
            file_size: 64,
            head_sha: None,
            tail_sha: None,
        };
        assert!(matches!(
            can_resume_cursor(&missing_path, 64, &cursor).unwrap(),
            ResumeCheck::FileMissing
        ));

        let mut storage = Storage::open_in_memory().unwrap();
        let adapter = antigravity::AntigravityAdapter::new(tmp.path().to_path_buf());
        let cfg = Config::for_test(PathBuf::from(IN_MEMORY_DB_PATH), tmp.path().to_path_buf());
        let deadline = SyncDeadline {
            started: Instant::now(),
            budget: None,
        };
        let file = DiscoveredFile {
            source_agent: AGENT_ANTIGRAVITY.into(),
            session_id: "sess-vanished".into(),
            file_path: missing_path.clone(),
            file_mtime_ms: 1000,
            file_size: 64,
        };
        let res = sync_single_file(
            &mut storage,
            &adapter,
            &file,
            &missing_path.to_string_lossy(),
            FileCursorStart { offset: 0, line: 0 },
            &cfg,
            &deadline,
        )
        .unwrap();
        assert!(res.is_none());
    }

    #[test]
    fn sync_all_uses_bulk_excluded_and_cursors_and_respects_line_deadline() {
        let tmp = tempfile::TempDir::new().unwrap();
        let write_transcript = |session_id: &str, body: &str| {
            let logs = tmp
                .path()
                .join("brain")
                .join(session_id)
                .join(".system_generated")
                .join("logs");
            fs::create_dir_all(&logs).unwrap();
            let path = logs.join("transcript_full.jsonl");
            fs::write(&path, body).unwrap();
            path
        };

        let line1 = r#"{"step_index":0,"source":"USER_EXPLICIT","type":"USER_INPUT","created_at":"2026-12-01T00:00:00Z","content":"hello one"}"#;
        let line2 = r#"{"step_index":0,"source":"USER_EXPLICIT","type":"USER_INPUT","created_at":"2026-12-01T00:01:00Z","content":"hello two"}"#;
        let p1 = write_transcript("s-keep-1", &format!("{line1}\n"));
        write_transcript("s-keep-2", &format!("{line2}\n"));
        write_transcript("s-excluded", &format!("{line1}\n"));

        let mut storage = Storage::open_in_memory().unwrap();
        storage.delete_session("s-excluded", true, None).unwrap();

        let cfg = Config::for_test(PathBuf::from(IN_MEMORY_DB_PATH), tmp.path().to_path_buf());
        let adapters = vec![IngestAdapter::Antigravity(
            antigravity::AntigravityAdapter::new(tmp.path().to_path_buf()),
        )];

        let r1 = sync_all(&mut storage, &adapters, &cfg, None).unwrap();
        assert_eq!(r1.files_scanned, 3);
        assert_eq!(r1.files_synced, 2);
        assert_eq!(r1.events_inserted, 2);

        // Second sync skips unchanged files via bulk-loaded cursors.
        let r2 = sync_all(&mut storage, &adapters, &cfg, None).unwrap();
        assert_eq!(r2.files_scanned, 3);
        assert_eq!(r2.files_synced, 0);
        assert_eq!(r2.events_inserted, 0);

        // Appending a line to s-keep-1 resumes incrementally; s-excluded remains excluded.
        let line1_b = r#"{"step_index":1,"source":"USER_EXPLICIT","type":"USER_INPUT","created_at":"2026-12-01T00:02:00Z","content":"follow up"}"#;
        let mut f = OpenOptions::new().append(true).open(&p1).unwrap();
        use std::io::Write as _;
        writeln!(f, "{line1_b}").unwrap();
        drop(f);

        let r3 = sync_all(&mut storage, &adapters, &cfg, None).unwrap();
        assert_eq!(r3.files_synced, 1);
        assert_eq!(r3.events_inserted, 1);
        assert_eq!(storage.stats().unwrap().session_count, 2);

        // Line-interval deadline stops and commits partial progress before BATCH_COMMIT_SIZE.
        let mut many_lines = String::new();
        for i in 0..(DEADLINE_CHECK_LINE_INTERVAL * 2 + 5) {
            let _ = writeln!(
                many_lines,
                r#"{{"step_index":{i},"source":"USER_EXPLICIT","type":"USER_INPUT","created_at":"2026-12-01T00:00:00Z","content":"line {i}"}}"#
            );
        }
        let p_many = write_transcript("s-deadline", &many_lines);
        let file = DiscoveredFile {
            source_agent: AGENT_ANTIGRAVITY.into(),
            session_id: "s-deadline".into(),
            file_path: p_many.clone(),
            file_mtime_ms: 0,
            file_size: fs::metadata(&p_many).unwrap().len(),
        };
        let expired = SyncDeadline {
            started: Instant::now(),
            budget: Some(Duration::ZERO),
        };
        let adapter = antigravity::AntigravityAdapter::new(tmp.path().to_path_buf());
        let partial = sync_single_file(
            &mut storage,
            &adapter,
            &file,
            &p_many.to_string_lossy(),
            FileCursorStart { offset: 0, line: 0 },
            &cfg,
            &expired,
        )
        .unwrap()
        .unwrap();
        assert!(partial.stopped_by_budget);
        assert_eq!(partial.inserted, DEADLINE_CHECK_LINE_INTERVAL as usize);
        let saved_cursor = storage
            .get_cursor(&p_many.to_string_lossy())
            .unwrap()
            .unwrap();
        assert_eq!(saved_cursor.line_number, DEADLINE_CHECK_LINE_INTERVAL);
    }

    #[test]
    fn clean_event_text_is_zero_copy_when_clean_and_transforms_when_dirty() {
        assert!(matches!(
            clean_event_text("clean\nline", true, true),
            Cow::Borrowed("clean\nline")
        ));
        let b64 = "A".repeat(600);
        let dirty = format!("a\r\ndata:image/png;base64,{b64}\npassword=\"SuperSecret99\"");
        let cleaned = clean_event_text(&dirty, true, true);
        assert!(matches!(cleaned, Cow::Owned(_)));
        assert!(!cleaned.contains('\r'));
        assert!(cleaned.contains("[base64 omitted: 600 bytes]"));
        assert!(cleaned.contains("password=\"[REDACTED]\""));
    }
}
