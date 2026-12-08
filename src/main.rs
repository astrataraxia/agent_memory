use agent_memory::config::Config;
use agent_memory::domain::{EventType, Role, SearchQuery, SessionKind, SortOrder};
use agent_memory::ingest;
use agent_memory::ingest::antigravity::read_raw_content_at_offset_or_line;
use agent_memory::mcp;
use agent_memory::storage::Storage;
use anyhow::{anyhow, Result};
use clap::{Parser, Subcommand};
use std::path::PathBuf;
use std::time::Duration;

#[derive(Parser)]
#[command(
    name = "agent-memory",
    version,
    about = "Local-first lossless raw event log agent memory powered by SQLite FTS5"
)]
struct Cli {
    /// Override SQLite database file path
    #[arg(long, global = true)]
    db: Option<PathBuf>,

    /// Override Antigravity home directory (default: ~/.gemini/antigravity)
    #[arg(long, global = true)]
    antigravity_home: Option<PathBuf>,

    /// Output JSON instead of human-readable text
    #[arg(long, global = true)]
    json: bool,

    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// Run stdio MCP server (for Antigravity, Claude Code, Cursor, etc.)
    Mcp,

    /// Incrementally sync raw event logs into SQLite
    Sync {
        /// Optional time budget in milliseconds (default: unlimited)
        #[arg(long)]
        budget_ms: Option<u64>,

        /// Clear synced events/sessions/cursors and re-index everything cleanly (preserves excluded sessions)
        #[arg(long)]
        force: bool,
    },

    /// Search past events using native SQLite FTS5 (trigram + short-token fallback)
    Search {
        /// Search query (Korean, English, code identifiers, error messages)
        query: String,

        #[arg(short, long, default_value_t = 10)]
        limit: usize,

        #[arg(long)]
        agent: Option<String>,

        #[arg(long)]
        project: Option<String>,

        #[arg(long)]
        session: Option<String>,

        #[arg(long)]
        role: Option<String>,

        #[arg(long = "type")]
        event_type: Option<String>,

        #[arg(long)]
        from: Option<String>,

        #[arg(long)]
        to: Option<String>,

        /// Exclude internal subagent sessions from search results
        #[arg(long)]
        no_subagents: bool,

        /// Max hits per session when searching across all sessions (0 for unlimited)
        #[arg(long, default_value_t = 2)]
        max_per_session: usize,

        /// Sort by most recent timestamp instead of BM25 relevance
        #[arg(long)]
        recent: bool,

        /// Skip automatic lazy sync before searching
        #[arg(long)]
        no_sync: bool,
    },

    /// Show surrounding conversation context around an event_id
    Context {
        event_id: i64,

        #[arg(long, default_value_t = 3)]
        before: usize,

        #[arg(long, default_value_t = 3)]
        after: usize,

        #[arg(long, default_value_t = 8000)]
        max_chars: usize,
    },

    /// Show detailed content of a single event_id
    Detail {
        event_id: i64,

        #[arg(long, default_value_t = 0)]
        offset: usize,

        #[arg(long, default_value_t = 8000)]
        limit: usize,

        /// Attempt to load full untruncated content from original transcript file
        #[arg(long)]
        full: bool,
    },

    /// List recent conversation sessions
    Sessions {
        #[arg(short, long, default_value_t = 15)]
        limit: usize,

        #[arg(long)]
        project: Option<String>,

        #[arg(long)]
        agent: Option<String>,

        /// Include internal subagent sessions
        #[arg(long)]
        include_subagents: bool,

        #[arg(long)]
        no_sync: bool,
    },

    /// Show database size, session/event counts, and sync status
    Stats,

    /// Merge FTS5 index segments and vacuum freed pages to shrink DB size
    Compact,

    /// Delete a session from the database (optionally exclude from future syncs)
    DeleteSession {
        session_id: String,

        /// Permanently exclude this session_id from future syncs
        #[arg(long)]
        exclude: bool,

        /// Optional reason recorded when excluding
        #[arg(long)]
        reason: Option<String>,
    },
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    let cfg = Config::load(cli.db, cli.antigravity_home)?;

    match cli.command {
        Commands::Mcp => mcp::run_stdio_server(cfg),
        Commands::Sync { budget_ms, force } => {
            let Some(_lock) = ingest::try_acquire_sync_lock(&cfg.db_path)? else {
                return Err(anyhow!(
                    "another agent-memory sync process is already running for {}",
                    cfg.db_path.display()
                ));
            };
            let mut storage = Storage::open(&cfg.db_path)?;
            if force {
                storage.clear_synced_data()?;
            }
            let adapters = ingest::default_adapters(&cfg);
            let budget = budget_ms.map(Duration::from_millis);
            let report = ingest::sync_all(&mut storage, &adapters, &cfg, budget)?;
            if force {
                storage.optimize_fts(true)?;
            } else if report.events_inserted >= 200 || report.files_synced >= 5 {
                storage.optimize_fts(false)?;
            }

            if cli.json {
                println!("{}", serde_json::to_string_pretty(&report)?);
            } else {
                println!(
                    "Synced {}/{} files | +{} inserted ({} skipped) | {} ms{}",
                    report.files_synced,
                    report.files_scanned,
                    report.events_inserted,
                    report.events_skipped,
                    report.elapsed_ms,
                    if report.budget_reached {
                        format!(" [budget reached, {} remaining]", report.remaining_files)
                    } else {
                        String::new()
                    }
                );
            }
            Ok(())
        }
        Commands::Search {
            query,
            limit,
            agent,
            project,
            session,
            role,
            event_type,
            from,
            to,
            no_subagents,
            max_per_session,
            recent,
            no_sync,
        } => {
            let mut storage = Storage::open(&cfg.db_path)?;
            if !no_sync {
                if let Some(_lock) = ingest::try_acquire_sync_lock(&cfg.db_path)? {
                    let adapters = ingest::default_adapters(&cfg);
                    let _ = ingest::sync_all(
                        &mut storage,
                        &adapters,
                        &cfg,
                        Some(Duration::from_millis(cfg.lazy_sync_budget_ms)),
                    )?;
                }
            }

            let parsed_role = role.as_deref().map(str::parse::<Role>).transpose()?;
            let parsed_event_type = event_type
                .as_deref()
                .map(str::parse::<EventType>)
                .transpose()?;

            let hits = storage.search(&SearchQuery {
                query,
                source_agent: agent,
                project,
                boost_project: None,
                session_id: session,
                role: parsed_role,
                event_type: parsed_event_type,
                date_from: from,
                date_to: to,
                include_subagents: !no_subagents,
                max_per_session: if max_per_session == 0 {
                    None
                } else {
                    Some(max_per_session)
                },
                sort: if recent {
                    SortOrder::Recent
                } else {
                    SortOrder::Relevance
                },
                limit,
            })?;

            if cli.json {
                println!("{}", serde_json::to_string_pretty(&hits)?);
            } else if hits.is_empty() {
                println!("No matches found.");
            } else {
                for hit in hits {
                    let tool_tag = hit
                        .tool_name
                        .as_deref()
                        .map(|t| format!(" ({})", t))
                        .unwrap_or_default();
                    let trunc_tag = if hit.truncated { " [truncated]" } else { "" };
                    let parent_tag = hit
                        .parent_session_id
                        .as_deref()
                        .map(|p| format!(" parent={}", short_id(p)))
                        .unwrap_or_default();
                    println!(
                        "[#{}] {} | {} | {}/{}{}{} | session={}{}",
                        hit.event_id,
                        hit.timestamp,
                        hit.source_agent,
                        hit.role,
                        hit.event_type,
                        tool_tag,
                        trunc_tag,
                        short_id(&hit.session_id),
                        parent_tag
                    );
                    if let Some(title) = &hit.session_title {
                        println!("  title: {}", title);
                    }
                    println!("  {}\n", hit.snippet);
                }
            }
            Ok(())
        }
        Commands::Context {
            event_id,
            before,
            after,
            max_chars,
        } => {
            let storage = Storage::open(&cfg.db_path)?;
            let ctx = storage.get_session_context(event_id, before, after, max_chars)?;
            if cli.json {
                println!("{}", serde_json::to_string_pretty(&ctx)?);
            } else {
                println!(
                    "Session {} ({}) — {}",
                    ctx.session.session_id,
                    ctx.session.source_agent,
                    ctx.session.title.as_deref().unwrap_or("(untitled)")
                );
                println!("{}", "-".repeat(72));
                for ev in ctx.events {
                    let marker = if ev.is_anchor { ">>> " } else { "    " };
                    println!(
                        "{}[#{}] {} {}/{}:",
                        marker, ev.id, ev.timestamp, ev.role, ev.event_type
                    );
                    println!("{}\n", ev.content);
                }
            }
            Ok(())
        }
        Commands::Detail {
            event_id,
            offset,
            limit,
            full,
        } => {
            let storage = Storage::open(&cfg.db_path)?;
            let redact = cfg.redact_secrets;
            let detail = storage.get_event_detail_with_offset(
                event_id,
                offset,
                limit,
                full,
                |file, byte_offset, line| {
                    read_raw_content_at_offset_or_line(file, byte_offset, line, redact)
                },
            )?;
            if cli.json {
                println!("{}", serde_json::to_string_pretty(&detail)?);
            } else {
                println!(
                    "[#{}] {} | session={} | {}/{} | chars {}-{} of {}{}",
                    detail.id,
                    detail.timestamp,
                    detail.session_id,
                    detail.role,
                    detail.event_type,
                    detail.offset,
                    detail.offset + detail.returned_chars,
                    detail.total_chars,
                    if detail.loaded_from_source {
                        " [loaded from original transcript]"
                    } else {
                        ""
                    }
                );
                println!("{}", "-".repeat(72));
                println!("{}", detail.content);
            }
            Ok(())
        }
        Commands::Sessions {
            limit,
            project,
            agent,
            include_subagents,
            no_sync,
        } => {
            let mut storage = Storage::open(&cfg.db_path)?;
            if !no_sync {
                if let Some(_lock) = ingest::try_acquire_sync_lock(&cfg.db_path)? {
                    let adapters = ingest::default_adapters(&cfg);
                    let _ = ingest::sync_all(
                        &mut storage,
                        &adapters,
                        &cfg,
                        Some(Duration::from_millis(cfg.lazy_sync_budget_ms)),
                    )?;
                }
            }

            let sessions = storage.list_recent_sessions(
                project.as_deref(),
                agent.as_deref(),
                include_subagents,
                limit,
            )?;
            if cli.json {
                println!("{}", serde_json::to_string_pretty(&sessions)?);
            } else if sessions.is_empty() {
                println!("No sessions indexed yet.");
            } else {
                for s in sessions {
                    let parent_tag = if s.session_kind == SessionKind::Subagent {
                        s.parent_session_id
                            .as_deref()
                            .map(|p| format!(" [<- {}]", short_id(p)))
                            .unwrap_or_else(|| " [subagent]".to_string())
                    } else {
                        String::new()
                    };
                    println!(
                        "{} | {} | {:>4} events | {}{} | {}",
                        s.updated_at,
                        s.source_agent,
                        s.event_count,
                        short_id(&s.session_id),
                        parent_tag,
                        s.title.as_deref().unwrap_or("(untitled)")
                    );
                }
            }
            Ok(())
        }
        Commands::Stats => {
            let storage = Storage::open(&cfg.db_path)?;
            let stats = storage.stats()?;
            if cli.json {
                println!("{}", serde_json::to_string_pretty(&stats)?);
            } else {
                println!("DB Path  : {}", stats.db_path);
                println!(
                    "DB Size  : {:.2} MB ({} bytes)",
                    stats.db_size_bytes as f64 / (1024.0 * 1024.0),
                    stats.db_size_bytes
                );
                println!(
                    "Sessions : {} (excluded: {})",
                    stats.session_count, stats.excluded_session_count
                );
                println!("Events   : {}", stats.event_count);
                println!("Cursors  : {}", stats.cursor_count);
                for a in stats.agents {
                    println!(
                        "  - {}: {} sessions, {} events",
                        a.source_agent, a.sessions, a.events
                    );
                }
            }
            Ok(())
        }
        Commands::Compact => {
            let mut storage = Storage::open(&cfg.db_path)?;
            let before_bytes = storage.stats()?.db_size_bytes;
            storage.optimize_fts(true)?;
            let after_bytes = storage.stats()?.db_size_bytes;

            if cli.json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&serde_json::json!({
                        "db_path": cfg.db_path.display().to_string(),
                        "before_bytes": before_bytes,
                        "after_bytes": after_bytes,
                        "saved_bytes": before_bytes.saturating_sub(after_bytes),
                    }))?
                );
            } else {
                println!(
                    "Compacted {}: {:.2} MB -> {:.2} MB (saved {:.2} MB)",
                    cfg.db_path.display(),
                    before_bytes as f64 / (1024.0 * 1024.0),
                    after_bytes as f64 / (1024.0 * 1024.0),
                    before_bytes.saturating_sub(after_bytes) as f64 / (1024.0 * 1024.0)
                );
            }
            Ok(())
        }
        Commands::DeleteSession {
            session_id,
            exclude,
            reason,
        } => {
            let mut storage = Storage::open(&cfg.db_path)?;
            let deleted = storage.delete_session(&session_id, exclude, reason.as_deref())?;
            println!(
                "Deleted session {} ({} events){}",
                session_id,
                deleted,
                if exclude {
                    " and excluded from future syncs"
                } else {
                    ""
                }
            );
            Ok(())
        }
    }
}

fn short_id(id: &str) -> String {
    id.chars().take(8).collect()
}
