pub mod antigravity;
pub mod normalize;
pub mod redact;
pub mod truncate;

use crate::config::Config;
use crate::domain::{EventInput, SessionKind, SessionRecord, SyncReport};
use crate::storage::writer::CursorRecord;
use crate::storage::Storage;
use anyhow::Result;
use std::fs::File;
use std::io::{BufRead, BufReader, Seek, SeekFrom};
use std::path::PathBuf;
use std::time::{Duration, Instant};

const BATCH_COMMIT_SIZE: usize = 500;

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

pub trait IngestAdapter: Send + Sync {
    fn name(&self) -> &'static str;
    fn discover_files(&self) -> Vec<DiscoveredFile>;
    fn parse_line(
        &self,
        file: &DiscoveredFile,
        line_number: u64,
        raw_line: &str,
        cfg: &Config,
    ) -> Result<ParseOutcome, serde_json::Error>;
}

pub fn default_adapters(cfg: &Config) -> Vec<Box<dyn IngestAdapter>> {
    vec![Box::new(antigravity::AntigravityAdapter::new(
        cfg.antigravity_home.clone(),
    ))]
}

pub fn sync_all(
    storage: &mut Storage,
    adapters: &[Box<dyn IngestAdapter>],
    cfg: &Config,
    time_budget: Option<Duration>,
) -> Result<SyncReport> {
    let started = Instant::now();
    let mut report = SyncReport::default();

    let mut work: Vec<(usize, DiscoveredFile)> = Vec::new();
    for (idx, adapter) in adapters.iter().enumerate() {
        for file in adapter.discover_files() {
            work.push((idx, file));
        }
    }

    report.files_scanned = work.len();

    work.sort_by_key(|a| std::cmp::Reverse(a.1.file_mtime_ms));

    let deadline = SyncDeadline {
        started,
        budget: time_budget,
    };

    let total = work.len();
    for (processed_idx, (adapter_idx, file)) in work.into_iter().enumerate() {
        if deadline.expired() {
            report.budget_reached = true;
            report.remaining_files = total.saturating_sub(processed_idx);
            break;
        }

        if cfg.exclude_sessions.contains(&file.session_id)
            || storage.is_session_excluded(&file.session_id)?
        {
            continue;
        }

        let file_key = file.file_path.to_string_lossy().to_string();
        let existing_cursor = storage.get_cursor(&file_key)?;

        if let Some(cur) = &existing_cursor {
            if cur.file_mtime_ms == file.file_mtime_ms && cur.file_size == file.file_size {
                continue;
            }
        }

        let start = match existing_cursor {
            Some(cur) if cur.byte_offset <= file.file_size => FileCursorStart {
                offset: cur.byte_offset,
                line: cur.line_number,
            },
            _ => FileCursorStart { offset: 0, line: 0 },
        };

        let adapter = &adapters[adapter_idx];
        let file_result =
            sync_single_file(storage, adapter.as_ref(), &file, start, cfg, &deadline)?;

        report.files_synced += 1;
        report.events_inserted += file_result.inserted;
        report.events_skipped += file_result.skipped;

        if file_result.stopped_by_budget {
            report.budget_reached = true;
            report.remaining_files = total.saturating_sub(processed_idx);
            break;
        }
    }

    report.elapsed_ms = started.elapsed().as_millis();
    Ok(report)
}

struct SyncDeadline {
    started: Instant,
    budget: Option<Duration>,
}

impl SyncDeadline {
    fn expired(&self) -> bool {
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
    adapter: &dyn IngestAdapter,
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
        let bytes_read = reader.read_until(b'\n', &mut raw_buf)?;
        if bytes_read == 0 {
            break;
        }

        let ends_with_newline = raw_buf.ends_with(b"\n");
        let line_str = String::from_utf8_lossy(&raw_buf);
        let next_line_no = current_line + 1;

        match adapter.parse_line(file, next_line_no, &line_str, cfg) {
            Ok(outcome) => {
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
            let cursor = CursorRecord {
                file_path: file.file_path.to_string_lossy().to_string(),
                source_agent: file.source_agent.clone(),
                session_id: Some(file.session_id.clone()),
                byte_offset: current_offset,
                line_number: current_line,
                file_mtime_ms: file.file_mtime_ms,
                file_size: file.file_size,
            };
            let res = storage.write_batch(merged_session.as_ref(), &pending_events, Some(&cursor))?;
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
        let cursor = CursorRecord {
            file_path: file.file_path.to_string_lossy().to_string(),
            source_agent: file.source_agent.clone(),
            session_id: Some(file.session_id.clone()),
            byte_offset: current_offset,
            line_number: current_line,
            file_mtime_ms: file.file_mtime_ms,
            file_size: file.file_size,
        };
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
