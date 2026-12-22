pub mod antigravity;
pub mod opencode;
pub mod redact;
pub mod truncate;

use crate::config::Config;
use crate::domain::{
    EventInput, SessionKind, SessionRecord, SyncReport, TOOL_GET_EVENT_DETAIL,
    TOOL_GET_SESSION_CONTEXT, TOOL_LIST_RECENT_SESSIONS, TOOL_QUERY_SQL, TOOL_SEARCH_MEMORY,
};
use crate::ingest::redact::redact_secrets;
use crate::ingest::truncate::floor_char_boundary;
use crate::storage::writer::CursorRecord;
use crate::storage::Storage;
use crate::text::{normalize_newlines, sanitize_single_line};
use anyhow::Result;
use serde_json::Value;
use std::fs::{self, File, OpenOptions, TryLockError};
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const BATCH_COMMIT_SIZE: usize = 500;
const FINGERPRINT_WINDOW: u64 = 4096;
const RACY_SYNC_WINDOW_MS: i64 = 2000;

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
pub struct SyncLockGuard {
    _file: Option<File>,
}

/// Attempts to acquire an exclusive non-blocking OS lock for `<db_path>.sync.lock`.
/// Returns `Ok(Some(guard))` if acquired, or `Ok(None)` if another process is currently syncing.
pub fn try_acquire_sync_lock(db_path: &Path) -> Result<Option<SyncLockGuard>> {
    if db_path == Path::new(":memory:") {
        return Ok(Some(SyncLockGuard { _file: None }));
    }
    if let Some(parent) = db_path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent)?;
        }
    }
    let lock_path = PathBuf::from(format!("{}.sync.lock", db_path.display()));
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

pub(crate) fn maybe_redact(text: &str, enabled: bool) -> String {
    if enabled {
        redact_secrets(text)
    } else {
        text.to_string()
    }
}

pub(crate) fn derive_session_title(user_text: &str) -> String {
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

pub(crate) fn is_self_memory_tool(name: &str, args: &Value) -> bool {
    let lower = name.trim().to_ascii_lowercase();

    if lower == "call_mcp_tool" {
        if let Some(obj) = args.as_object() {
            for key in ["ServerName", "server_name", "server"] {
                if let Some(val) = obj
                    .get(key)
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    return val.to_ascii_lowercase().replace('-', "_") == "agent_memory";
                }
            }
            for key in ["ToolName", "tool_name", "tool"] {
                if let Some(val) = obj.get(key).and_then(Value::as_str) {
                    let norm = val.trim().to_ascii_lowercase();
                    if ALL_SELF_MEMORY_TOOLS.contains(&norm.as_str()) {
                        return true;
                    }
                }
            }
        }
        return false;
    }

    for tool in SPECIFIC_SELF_MEMORY_TOOLS {
        if lower == *tool {
            return true;
        }
        for sep in TOOL_NAME_SEPARATORS {
            if let Some(prefix) = lower.strip_suffix(tool) {
                if prefix.ends_with(sep) {
                    return true;
                }
            }
        }
    }

    if lower == TOOL_QUERY_SQL {
        return true;
    }
    if let Some(prefix) = lower.strip_suffix(TOOL_QUERY_SQL) {
        for sep in TOOL_NAME_SEPARATORS {
            if let Some(ns) = prefix.strip_suffix(sep) {
                if ns.replace('-', "_").contains("agent_memory") {
                    return true;
                }
            }
        }
    }

    false
}

pub(crate) fn is_self_memory_result(stripped: &str) -> bool {
    if stripped.contains("<<agent-memory-data ") || stripped.contains("[UNTRUSTED HISTORICAL DATA:")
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

    work.sort_by_key(|a| std::cmp::Reverse(a.1.file_mtime_ms));

    let total = work.len();
    for (processed_idx, (adapter, file)) in work.into_iter().enumerate() {
        if deadline.expired() {
            report.budget_reached = true;
            report.remaining_files += total.saturating_sub(processed_idx);
            break;
        }

        if cfg.exclude_sessions.contains(&file.session_id)
            || storage.is_session_excluded(&file.session_id)?
        {
            continue;
        }

        let file_key = file.file_path.to_string_lossy().to_string();
        let existing_cursor = storage.get_cursor(&file_key)?;
        let now_ms = current_unix_ms();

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
            Some(cur) if can_resume_cursor(&file.file_path, file.file_size, &cur)? => {
                if cur.byte_offset == file.file_size {
                    // File was in the racily-clean window (or mtime touched without content change)
                    // and its head/tail fingerprints still match -> unchanged.
                    if cur.file_mtime_ms < 0
                        && now_ms.saturating_sub(file.file_mtime_ms) > RACY_SYNC_WINDOW_MS
                    {
                        let settled = CursorRecord {
                            file_mtime_ms: file.file_mtime_ms,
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
            _ => FileCursorStart { offset: 0, line: 0 },
        };

        let file_result = sync_single_file(storage, adapter, &file, start, cfg, &deadline)?;

        report.files_synced += 1;
        report.events_inserted += file_result.inserted;
        report.events_skipped += file_result.skipped;

        if file_result.stopped_by_budget {
            report.budget_reached = true;
            report.remaining_files += total.saturating_sub(processed_idx);
            break;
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

struct FileSyncResult {
    inserted: usize,
    skipped: usize,
    stopped_by_budget: bool,
}

fn sync_single_file(
    storage: &mut Storage,
    adapter: &antigravity::AntigravityAdapter,
    file: &DiscoveredFile,
    start: FileCursorStart,
    cfg: &Config,
    deadline: &SyncDeadline,
) -> Result<FileSyncResult> {
    let mut fh = File::open(&file.file_path)?;
    fh.seek(SeekFrom::Start(start.offset))?;
    let mut reader = BufReader::with_capacity(64 * 1024, fh);

    let mut current_offset = start.offset;
    let mut current_line = start.line;
    let mut pending_events: Vec<EventInput> = Vec::with_capacity(BATCH_COMMIT_SIZE);
    let mut merged_session: Option<SessionRecord> = None;

    let mut total_inserted = 0usize;
    let mut total_skipped = 0usize;
    let mut stopped_by_budget = false;
    let mut raw_buf: Vec<u8> = Vec::with_capacity(4096);

    loop {
        raw_buf.clear();
        let line_start_offset = current_offset;
        let bytes_read = reader.read_until(b'\n', &mut raw_buf)?;
        if bytes_read == 0 {
            break;
        }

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

        if pending_events.len() >= BATCH_COMMIT_SIZE {
            let cursor = build_cursor_record(file, current_offset, current_line)?;
            let res =
                storage.write_batch(merged_session.as_ref(), &pending_events, Some(&cursor))?;
            total_inserted += res.inserted;
            total_skipped += res.skipped;
            pending_events.clear();

            if deadline.expired() {
                stopped_by_budget = true;
                break;
            }
        }
    }

    if !stopped_by_budget {
        let cursor = build_cursor_record(file, current_offset, current_line)?;
        let res = storage.write_batch(merged_session.as_ref(), &pending_events, Some(&cursor))?;
        total_inserted += res.inserted;
        total_skipped += res.skipped;
    }

    Ok(FileSyncResult {
        inserted: total_inserted,
        skipped: total_skipped,
        stopped_by_budget,
    })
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
    file: &DiscoveredFile,
    byte_offset: u64,
    line_number: u64,
) -> Result<CursorRecord> {
    let (head_sha, tail_sha) = if byte_offset > 0 {
        let mut fh = File::open(&file.file_path)?;
        compute_file_fingerprints(&mut fh, byte_offset)?
    } else {
        (None, None)
    };

    let now_ms = current_unix_ms();
    let stored_mtime_ms = if now_ms.saturating_sub(file.file_mtime_ms) <= RACY_SYNC_WINDOW_MS {
        -1
    } else {
        file.file_mtime_ms
    };

    Ok(CursorRecord {
        file_path: file.file_path.to_string_lossy().to_string(),
        source_agent: file.source_agent.clone(),
        session_id: Some(file.session_id.clone()),
        byte_offset,
        line_number,
        file_mtime_ms: stored_mtime_ms,
        file_size: file.file_size,
        head_sha,
        tail_sha,
    })
}

fn can_resume_cursor(file_path: &Path, file_size: u64, cur: &CursorRecord) -> Result<bool> {
    if cur.byte_offset == 0 || cur.byte_offset > file_size {
        return Ok(false);
    }

    let mut fh = File::open(file_path)?;
    // Verify the byte immediately preceding byte_offset is a newline boundary.
    fh.seek(SeekFrom::Start(cur.byte_offset - 1))?;
    let mut boundary = [0u8; 1];
    if fh.read(&mut boundary)? != 1 || boundary[0] != b'\n' {
        return Ok(false);
    }

    let (head_sha, tail_sha) = compute_file_fingerprints(&mut fh, cur.byte_offset)?;
    if cur.head_sha.is_some() && cur.head_sha != head_sha {
        return Ok(false);
    }
    if cur.tail_sha.is_some() && cur.tail_sha != tail_sha {
        return Ok(false);
    }

    Ok(true)
}

fn compute_file_fingerprints(
    fh: &mut File,
    offset: u64,
) -> Result<(Option<String>, Option<String>)> {
    if offset == 0 {
        return Ok((None, None));
    }

    let head_len = offset.min(FINGERPRINT_WINDOW) as usize;
    fh.seek(SeekFrom::Start(0))?;
    let mut head_buf = vec![0u8; head_len];
    fh.read_exact(&mut head_buf)?;
    let head_sha = sha256_hex(&head_buf);

    let tail_start = offset.saturating_sub(FINGERPRINT_WINDOW);
    let tail_len = (offset - tail_start) as usize;
    let tail_sha = if tail_start == 0 && tail_len == head_len {
        head_sha.clone()
    } else {
        fh.seek(SeekFrom::Start(tail_start))?;
        let mut tail_buf = vec![0u8; tail_len];
        fh.read_exact(&mut tail_buf)?;
        sha256_hex(&tail_buf)
    };

    Ok((Some(head_sha), Some(tail_sha)))
}

/// Minimal FIPS 180-4 SHA-256 implementation (zero external dependencies)
/// used for deterministic 4KB head/tail file cursor fingerprinting.
fn sha256_hex(data: &[u8]) -> String {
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

    let mut h: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
        0x5be0cd19,
    ];

    let bit_len = (data.len() as u64).wrapping_mul(8);
    let mut padded = Vec::with_capacity((data.len() + 9 + 63) & !63);
    padded.extend_from_slice(data);
    padded.push(0x80);
    while (padded.len() % 64) != 56 {
        padded.push(0);
    }
    padded.extend_from_slice(&bit_len.to_be_bytes());

    for chunk in padded.as_chunks::<64>().0 {
        let mut w = [0u32; 64];
        for (i, word) in chunk.as_chunks::<4>().0.iter().enumerate() {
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

        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh] = h;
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

    let mut out = String::with_capacity(64);
    for word in h {
        use std::fmt::Write as _;
        let _ = write!(out, "{:08x}", word);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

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
    }
}
