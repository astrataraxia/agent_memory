use agent_memory::config::Config;
use agent_memory::decision::{
    curate_pending_best_effort, resolve_curation_model_dir, CurationClassifier,
};
use agent_memory::domain::{
    CuratedMemoryInput, CuratedMemoryKind, CuratedMemoryStatus, CurationKind, EventType,
    RecallQuery, Role, SearchQuery, SessionKind, SortOrder, CLI_TOOL_CONTEXT, CLI_TOOL_DETAIL,
    CLI_TOOL_RECALL, CLI_TOOL_REMEMBER, CLI_TOOL_SEARCH, CLI_TOOL_SESSIONS,
};
use agent_memory::ingest;
use agent_memory::mcp;
use agent_memory::report::{build_report, render_html, ReportOptions};
use agent_memory::storage::Storage;
use anyhow::{anyhow, Result};
use clap::{Parser, Subcommand};
use std::path::PathBuf;
use std::time::{Duration, Instant};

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

    /// Override OpenCode data directory containing opencode.db (default: ~/.local/share/opencode)
    #[arg(long, global = true)]
    opencode_home: Option<PathBuf>,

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

        /// Skip automatic curation of unclassified messages after syncing
        #[arg(long)]
        no_curate: bool,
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

        /// Return only curated high-signal events (decision, preference, resolution)
        #[arg(long)]
        curated_only: bool,

        /// Filter by exact curation kind (decision, preference, resolution, noise)
        #[arg(long)]
        kind: Option<String>,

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

    /// Show local tool usage metrics and implicit follow-up quality
    Usage {
        /// Relative time window (e.g. 7d, 24h, 30m, or all)
        #[arg(long, default_value = "7d")]
        since: String,
    },

    /// Generate a self-contained single-file HTML report of memory contents, curation, and usage
    Report {
        /// Output HTML file path (use '-' to write HTML to stdout)
        #[arg(short, long, default_value = "agent-memory-report.html")]
        out: PathBuf,

        /// Relative time window for usage metrics (e.g. 30d, 7d, 24h, or all)
        #[arg(long, default_value = "30d")]
        since: String,

        /// Max curated events to embed in the report
        #[arg(long, default_value_t = 100)]
        curated_limit: usize,

        /// Max sessions to embed in the report
        #[arg(long, default_value_t = 50)]
        session_limit: usize,

        /// Max top/zero-result/recent usage queries to embed
        #[arg(long, default_value_t = 50)]
        query_limit: usize,

        /// Include internal subagent sessions in the sessions table
        #[arg(long)]
        include_subagents: bool,
    },

    /// Classify events using local ONNX INT8 curation model (requires --features decision)
    Curate {
        /// Max unclassified events to process in this run
        #[arg(short, long, default_value_t = 100)]
        limit: usize,

        /// Include tool_call and tool_result events too (default: conversation messages only)
        #[arg(long)]
        all_events: bool,

        /// Override local ONNX curation model directory
        #[arg(long)]
        model_dir: Option<PathBuf>,

        /// Classify a single ad-hoc text string without writing to SQLite
        #[arg(long)]
        text: Option<String>,
    },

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

    /// Save a curated memory (pattern, troubleshooting, preference, or session_summary)
    Remember {
        #[arg(long, value_parser = ["pattern", "troubleshooting", "preference", "session_summary"])]
        kind: String,

        #[arg(long)]
        title: String,

        #[arg(long)]
        summary: String,

        #[arg(long)]
        details: Option<String>,

        #[arg(long)]
        project: Option<String>,

        #[arg(long)]
        topic_key: Option<String>,

        #[arg(long = "tag")]
        tags: Vec<String>,

        #[arg(long)]
        session_id: Option<String>,

        #[arg(long = "event-id")]
        event_ids: Vec<i64>,
    },

    /// Recall curated memories (patterns, troubleshooting, preferences, session summaries)
    Recall {
        query: Option<String>,

        #[arg(long, value_parser = ["pattern", "troubleshooting", "preference", "session_summary"])]
        kind: Option<String>,

        #[arg(long)]
        project: Option<String>,

        #[arg(long)]
        no_global: bool,

        #[arg(long)]
        topic_key: Option<String>,

        #[arg(long, value_parser = ["active", "superseded", "archived"])]
        status: Option<String>,

        #[arg(long)]
        list_topics: bool,

        #[arg(long)]
        details: bool,

        #[arg(short, long, default_value_t = 20)]
        limit: usize,
    },

    /// List user sessions that do not yet have an active session_summary
    Unsummarized {
        #[arg(long, default_value_t = 10)]
        min_messages: usize,

        #[arg(short, long, default_value_t = 20)]
        limit: usize,
    },
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    let cfg = Config::load_with_opencode(cli.db, cli.antigravity_home, cli.opencode_home)?;

    match cli.command {
        Commands::Mcp => mcp::run_stdio_server(cfg),
        Commands::Sync {
            budget_ms,
            force,
            no_curate,
        } => {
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
            let t0 = Instant::now();
            let budget = budget_ms.map(Duration::from_millis);
            let mut report = ingest::sync_all(&mut storage, &adapters, &cfg, budget)?;
            if force {
                storage.optimize_fts(true)?;
            } else if report.events_inserted >= 200 || report.files_synced >= 5 {
                storage.optimize_fts(false)?;
            }

            if !no_curate && cfg.auto_curate && !report.budget_reached {
                let remaining_budget = budget.map(|b| b.saturating_sub(t0.elapsed()));
                let has_time = remaining_budget.is_none_or(|rem| !rem.is_zero());
                if has_time {
                    match curate_pending_best_effort(
                        &storage,
                        &cfg,
                        cfg.auto_curate_limit,
                        remaining_budget,
                    ) {
                        Ok(curate_report) => {
                            report.events_curated = curate_report.classified;
                        }
                        Err(err) => {
                            eprintln!("[agent-memory] auto-curate warning: {}", err);
                        }
                    }
                }
            }

            if cli.json {
                println!("{}", serde_json::to_string_pretty(&report)?);
            } else {
                let curated_tag = if report.events_curated > 0 {
                    format!(" | curated {} msgs", report.events_curated)
                } else {
                    String::new()
                };
                println!(
                    "Synced {}/{} files | +{} inserted ({} skipped){} | {} ms{}",
                    report.files_synced,
                    report.files_scanned,
                    report.events_inserted,
                    report.events_skipped,
                    curated_tag,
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
            curated_only,
            kind,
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
            let parsed_kind = kind
                .as_deref()
                .map(str::parse::<CurationKind>)
                .transpose()?;

            let t0 = Instant::now();
            let search_res = storage.search_with_meta(&SearchQuery {
                query: query.clone(),
                source_agent: agent,
                project,
                boost_project: None,
                session_id: session,
                role: parsed_role,
                event_type: parsed_event_type,
                date_from: from,
                date_to: to,
                curated_only,
                curation_kind: parsed_kind,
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
            if cfg.usage_metrics {
                let elapsed_ms = t0.elapsed().as_millis() as u64;
                let _ = storage.record_search_usage(
                    "cli",
                    CLI_TOOL_SEARCH,
                    &query,
                    &search_res.hits,
                    search_res.relaxed_or,
                    elapsed_ms,
                );
            }
            let hits = search_res.hits;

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
            let t0 = Instant::now();
            let ctx = storage.get_session_context(event_id, before, after, max_chars)?;
            if cfg.usage_metrics {
                let elapsed_ms = t0.elapsed().as_millis() as u64;
                let _ = storage.record_followup_usage(
                    "cli",
                    CLI_TOOL_CONTEXT,
                    &[event_id],
                    ctx.events.len(),
                    elapsed_ms,
                );
            }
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
            let t0 = Instant::now();
            let detail = storage.get_event_detail_with_offset(
                event_id,
                offset,
                limit,
                full,
                |file, byte_offset, line| {
                    ingest::read_raw_content_from_source(file, byte_offset, line, redact)
                },
            )?;
            if cfg.usage_metrics {
                let elapsed_ms = t0.elapsed().as_millis() as u64;
                let _ = storage.record_followup_usage(
                    "cli",
                    CLI_TOOL_DETAIL,
                    &[event_id],
                    1,
                    elapsed_ms,
                );
            }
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

            let t0 = Instant::now();
            let sessions = storage.list_recent_sessions(
                project.as_deref(),
                agent.as_deref(),
                include_subagents,
                limit,
            )?;
            if cfg.usage_metrics {
                let elapsed_ms = t0.elapsed().as_millis() as u64;
                let _ = storage.record_other_usage(
                    "cli",
                    CLI_TOOL_SESSIONS,
                    sessions.len(),
                    elapsed_ms,
                );
            }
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
        Commands::Usage { since } => {
            let storage = Storage::open(&cfg.db_path)?;
            let summary = storage.usage_summary(&since)?;
            if cli.json {
                println!("{}", serde_json::to_string_pretty(&summary)?);
            } else {
                println!("Usage summary (since {}):", summary.since);
                println!("  Total calls:      {}", summary.total_calls);
                println!("  Search calls:     {}", summary.search_calls);
                println!(
                    "  Zero-result rate: {:.1}% ({}/{})",
                    summary.zero_result_rate * 100.0,
                    summary.zero_result_searches,
                    summary.search_calls
                );
                println!(
                    "  Repeated queries: {:.1}%",
                    summary.repeated_query_rate * 100.0
                );
                println!(
                    "  Follow-up rate:   {:.1}% ({}/{})",
                    summary.follow_up_rate * 100.0,
                    summary.followed_up_searches,
                    summary.search_calls
                );
                match summary.follow_up_mrr {
                    Some(mrr) => println!("  Follow-up MRR:    {:.3}", mrr),
                    None => println!("  Follow-up MRR:    n/a"),
                }
                println!("  Avg latency:      {:.1} ms", summary.avg_latency_ms);
                if !summary.calls_by_tool.is_empty() {
                    println!("  By tool:");
                    for t in &summary.calls_by_tool {
                        println!("    - {}: {}", t.tool_name, t.calls);
                    }
                }
                if !summary.calls_by_agent.is_empty() {
                    println!("  By agent:");
                    for a in &summary.calls_by_agent {
                        println!("    - {}: {}", a.caller_agent, a.calls);
                    }
                }
            }
            Ok(())
        }
        Commands::Report {
            out,
            since,
            curated_limit,
            session_limit,
            query_limit,
            include_subagents,
        } => {
            let storage = Storage::open(&cfg.db_path)?;
            let opts = ReportOptions {
                since,
                curated_limit,
                session_limit,
                query_limit,
                include_subagents,
            };
            let data = build_report(&storage, &opts)?;
            if cli.json {
                println!("{}", serde_json::to_string_pretty(&data)?);
                return Ok(());
            }
            let html = render_html(&data)?;
            if out.as_os_str() == "-" {
                print!("{}", html);
            } else {
                if let Some(parent) = out.parent() {
                    if !parent.as_os_str().is_empty() {
                        std::fs::create_dir_all(parent)?;
                    }
                }
                std::fs::write(&out, html.as_bytes())?;
                println!(
                    "Wrote HTML report to {} ({} sessions, {} events, {} usage calls)",
                    out.display(),
                    data.stats.session_count,
                    data.stats.event_count,
                    data.usage.total_calls
                );
            }
            Ok(())
        }
        Commands::Curate {
            limit,
            all_events,
            model_dir,
            text,
        } => {
            let dir = model_dir.unwrap_or_else(|| resolve_curation_model_dir(&cfg));
            let mut clf = CurationClassifier::load(&dir)?;

            if let Some(sample) = text {
                let t0 = Instant::now();
                let pred = clf.classify(&sample)?;
                let elapsed_ms = t0.elapsed().as_millis();
                if cli.json {
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&serde_json::json!({
                            "prediction": pred,
                            "elapsed_ms": elapsed_ms,
                            "model_dir": dir.display().to_string(),
                        }))?
                    );
                } else {
                    println!(
                        "kind={} (conf={:.3}) | worth_saving={} ({:.3}) | {} ms",
                        pred.kind,
                        pred.confidence,
                        pred.worth_saving,
                        pred.worth_saving_prob,
                        elapsed_ms
                    );
                }
                return Ok(());
            }

            let storage = Storage::open(&cfg.db_path)?;
            let pending = storage.list_uncurated_events(limit, !all_events)?;
            let t0 = Instant::now();
            let mut batch_counts: std::collections::BTreeMap<CurationKind, usize> =
                std::collections::BTreeMap::new();
            let model_name = clf.model_name().to_string();

            for (ev_id, role, ev_type, content) in &pending {
                let input = format!("[{}/{}] {}", role, ev_type, content.trim());
                let pred = clf.classify(&input)?;
                *batch_counts.entry(pred.kind).or_insert(0) += 1;
                storage.upsert_event_curation(*ev_id, &pred, &model_name)?;
            }

            let elapsed_ms = t0.elapsed().as_millis();
            let total_counts = storage.curation_counts()?;
            if cli.json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&serde_json::json!({
                        "classified": pending.len(),
                        "elapsed_ms": elapsed_ms,
                        "batch_counts": batch_counts,
                        "total_counts": total_counts,
                    }))?
                );
            } else {
                let avg_ms = if pending.is_empty() {
                    0.0
                } else {
                    elapsed_ms as f64 / pending.len() as f64
                };
                println!(
                    "Curated {} events in {} ms ({:.1} ms/event)",
                    pending.len(),
                    elapsed_ms,
                    avg_ms
                );
                if !batch_counts.is_empty() {
                    println!("  Batch: {:?}", batch_counts);
                }
                if !total_counts.is_empty() {
                    println!("  Total curated in DB: {:?}", total_counts);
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
        Commands::Remember {
            kind,
            title,
            summary,
            details,
            project,
            topic_key,
            tags,
            session_id,
            event_ids,
        } => {
            let mut storage = Storage::open(&cfg.db_path)?;
            let t0 = Instant::now();
            let result = storage.remember_memory(&CuratedMemoryInput {
                kind: kind.parse::<CuratedMemoryKind>()?,
                project_path: project,
                topic_key,
                title,
                summary,
                details,
                tags,
                source_session_id: session_id,
                source_event_ids: event_ids,
            })?;
            if cfg.usage_metrics {
                let elapsed_ms = t0.elapsed().as_millis() as u64;
                let _ = storage.record_other_usage("cli", CLI_TOOL_REMEMBER, 1, elapsed_ms);
            }
            if cli.json {
                println!("{}", serde_json::to_string_pretty(&result)?);
            } else {
                let key_tag = result
                    .topic_key
                    .as_deref()
                    .map(|k| format!(" key={}", k))
                    .unwrap_or_default();
                let sup_tag = result
                    .superseded_id
                    .map(|id| format!(" (superseded id={})", id))
                    .unwrap_or_default();
                println!(
                    "Saved curated memory id={} [{}]{}{}",
                    result.id, result.kind, key_tag, sup_tag
                );
            }
            Ok(())
        }
        Commands::Recall {
            query,
            kind,
            project,
            no_global,
            topic_key,
            status,
            list_topics,
            details,
            limit,
        } => {
            let storage = Storage::open(&cfg.db_path)?;
            let t0 = Instant::now();
            let records = storage.recall_memories(&RecallQuery {
                query,
                kind: kind.map(|s| s.parse::<CuratedMemoryKind>()).transpose()?,
                project_path: project,
                include_global: !no_global,
                topic_key,
                status: status
                    .map(|s| s.parse::<CuratedMemoryStatus>())
                    .transpose()?,
                list_topics,
                record_recall: !list_topics,
                limit,
            })?;
            if cfg.usage_metrics {
                let elapsed_ms = t0.elapsed().as_millis() as u64;
                let _ =
                    storage.record_other_usage("cli", CLI_TOOL_RECALL, records.len(), elapsed_ms);
            }
            if cli.json {
                println!("{}", serde_json::to_string_pretty(&records)?);
            } else if records.is_empty() {
                println!("No curated memories found.");
            } else {
                for r in &records {
                    let proj_tag = r.project_path.as_deref().unwrap_or("global");
                    let key_tag = r
                        .topic_key
                        .as_deref()
                        .map(|k| format!(" key={}", k))
                        .unwrap_or_default();
                    println!(
                        "- id={} [{}] ({}){} | {}",
                        r.id, r.kind, proj_tag, key_tag, r.title
                    );
                    if !list_topics {
                        println!("  {}", r.summary);
                        if details {
                            if let Some(ref d) = r.details {
                                println!("  details: {}", d);
                            }
                        }
                    }
                }
            }
            Ok(())
        }
        Commands::Unsummarized {
            min_messages,
            limit,
        } => {
            let storage = Storage::open(&cfg.db_path)?;
            let sessions = storage.list_unsummarized_sessions(min_messages, limit)?;
            if cli.json {
                println!("{}", serde_json::to_string_pretty(&sessions)?);
            } else if sessions.is_empty() {
                println!(
                    "No unsummarized user sessions with >= {} messages.",
                    min_messages
                );
            } else {
                for s in &sessions {
                    let proj = s.project_path.as_deref().unwrap_or("(none)");
                    let title = s.title.as_deref().unwrap_or("(untitled)");
                    println!(
                        "- {} | msgs={} | {} | {}",
                        short_id(&s.session_id),
                        s.message_count,
                        proj,
                        title
                    );
                }
            }
            Ok(())
        }
    }
}

fn short_id(id: &str) -> String {
    id.chars().take(8).collect()
}
