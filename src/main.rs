use agent_memory::config::Config;
use agent_memory::domain::{
    EventType, ListSessionsQuery, Role, SearchQuery, SessionKind, SortOrder, SqlQueryOptions,
    CLI_TOOL_CONTEXT, CLI_TOOL_DETAIL, CLI_TOOL_SEARCH, CLI_TOOL_SESSIONS, CLI_TOOL_SQL,
    DEFAULT_CONTEXT_AFTER, DEFAULT_CONTEXT_BEFORE, DEFAULT_CONTEXT_MAX_CHARS, DEFAULT_DETAIL_LIMIT,
    DEFAULT_MAX_PER_SESSION, DEFAULT_SEARCH_LIMIT, DEFAULT_SQL_MAX_ROWS, DEFAULT_SQL_TIMEOUT_MS,
};
use agent_memory::ingest;
use agent_memory::mcp;
use agent_memory::report::{
    build_report, render_html, ReportOptions, DEFAULT_REPORT_QUERY_LIMIT,
    DEFAULT_REPORT_SESSION_LIMIT, DEFAULT_REPORT_SINCE,
};
use agent_memory::service::{merge_session_filters, ContextRequest, DetailRequest, MemoryService};
use agent_memory::storage::Storage;
use agent_memory::text::short_id;
use anyhow::{anyhow, Result};
use clap::{Args, Parser, Subcommand};
use std::path::PathBuf;
use std::time::Duration;

// Persisted into usage_log.caller_agent; usage/report aggregations group by this value.
const CLI_CALLER_AGENT: &str = "cli";
const BYTES_PER_MIB: f64 = 1024.0 * 1024.0;
const SEPARATOR_WIDTH: usize = 72;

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
    },

    /// Search past events using native SQLite FTS5 (trigram + short-token fallback)
    Search(SearchArgs),

    /// Show surrounding conversation context around an event_id
    Context(ContextArgs),

    /// Show detailed content of a single event_id
    Detail(DetailArgs),

    /// List recent conversation sessions
    Sessions(SessionsArgs),

    /// Execute a single read-only SQL query (SELECT/WITH/EXPLAIN SELECT) against the event log DB
    Sql(SqlArgs),

    /// Show database size, session/event counts, and sync status
    Stats,

    /// Show local tool usage metrics and implicit follow-up quality
    Usage {
        /// Relative time window (e.g. 7d, 24h, 30m, or all)
        #[arg(long, default_value = "7d")]
        since: String,
    },

    /// Generate a self-contained single-file HTML report of memory contents and usage
    Report(ReportArgs),

    /// Merge FTS5 index segments and vacuum freed pages to shrink DB size
    Compact,

    /// Delete a session from the database (optionally exclude from future syncs)
    DeleteSession(DeleteSessionArgs),
}

#[derive(Args)]
struct SearchArgs {
    /// Search query (Korean, English, code identifiers, error messages)
    query: String,

    #[arg(short, long, default_value_t = DEFAULT_SEARCH_LIMIT)]
    limit: usize,

    #[arg(long)]
    agent: Option<String>,

    #[arg(long)]
    project: Option<String>,

    #[arg(long)]
    session: Option<String>,

    /// Restrict search to one or more session IDs (repeatable)
    #[arg(long = "session-id")]
    session_ids: Vec<String>,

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
    #[arg(long, default_value_t = DEFAULT_MAX_PER_SESSION)]
    max_per_session: usize,

    /// Sort by most recent timestamp instead of BM25 relevance
    #[arg(long)]
    recent: bool,

    /// Pagination offset into search results
    #[arg(long, default_value_t = 0)]
    offset: usize,

    /// Skip automatic lazy sync before searching
    #[arg(long)]
    no_sync: bool,
}

#[derive(Args)]
struct ContextArgs {
    event_id: i64,

    #[arg(long, default_value_t = DEFAULT_CONTEXT_BEFORE)]
    before: usize,

    #[arg(long, default_value_t = DEFAULT_CONTEXT_AFTER)]
    after: usize,

    #[arg(long, default_value_t = DEFAULT_CONTEXT_MAX_CHARS)]
    max_chars: usize,
}

#[derive(Args)]
struct DetailArgs {
    event_id: i64,

    #[arg(long, default_value_t = 0)]
    offset: usize,

    #[arg(long, default_value_t = DEFAULT_DETAIL_LIMIT)]
    limit: usize,

    /// Attempt to load full untruncated content from original transcript file
    #[arg(long)]
    full: bool,
}

#[derive(Args)]
struct SessionsArgs {
    #[arg(short, long, default_value_t = 15)]
    limit: usize,

    #[arg(long)]
    project: Option<String>,

    #[arg(long)]
    agent: Option<String>,

    /// Restrict listing to one or more session IDs (repeatable)
    #[arg(long = "session-id")]
    session_ids: Vec<String>,

    #[arg(long)]
    from: Option<String>,

    #[arg(long)]
    to: Option<String>,

    /// Pagination offset
    #[arg(long, default_value_t = 0)]
    offset: usize,

    /// Include internal subagent sessions
    #[arg(long)]
    include_subagents: bool,

    #[arg(long)]
    no_sync: bool,
}

#[derive(Args)]
struct SqlArgs {
    /// SQL query text
    query: String,

    /// Maximum rows to return (max 500)
    #[arg(long, default_value_t = DEFAULT_SQL_MAX_ROWS)]
    max_rows: usize,

    /// Timeout in milliseconds (50..=10000)
    #[arg(long, default_value_t = DEFAULT_SQL_TIMEOUT_MS)]
    timeout_ms: u64,

    /// Skip automatic lazy sync before executing SQL
    #[arg(long)]
    no_sync: bool,
}

#[derive(Args)]
struct ReportArgs {
    /// Output HTML file path (use '-' to write HTML to stdout)
    #[arg(short, long, default_value = "agent-memory-report.html")]
    out: PathBuf,

    /// Relative time window for usage metrics (e.g. 30d, 7d, 24h, or all)
    #[arg(long, default_value = DEFAULT_REPORT_SINCE)]
    since: String,

    /// Max sessions to embed in the report
    #[arg(long, default_value_t = DEFAULT_REPORT_SESSION_LIMIT)]
    session_limit: usize,

    /// Max top/zero-result/recent usage queries to embed
    #[arg(long, default_value_t = DEFAULT_REPORT_QUERY_LIMIT)]
    query_limit: usize,

    /// Include internal subagent sessions in the sessions table
    #[arg(long)]
    include_subagents: bool,
}

#[derive(Args)]
struct DeleteSessionArgs {
    session_id: String,

    /// Permanently exclude this session_id from future syncs
    #[arg(long)]
    exclude: bool,

    /// Optional reason recorded when excluding
    #[arg(long)]
    reason: Option<String>,
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    let cfg = Config::load(cli.db, cli.antigravity_home, cli.opencode_home)?;

    match cli.command {
        Commands::Mcp => mcp::run_stdio_server(cfg),
        Commands::Sync { budget_ms, force } => cmd_sync(&cfg, cli.json, budget_ms, force),
        Commands::Search(args) => cmd_search(&cfg, cli.json, args),
        Commands::Context(args) => cmd_context(&cfg, cli.json, args),
        Commands::Detail(args) => cmd_detail(&cfg, cli.json, args),
        Commands::Sessions(args) => cmd_sessions(&cfg, cli.json, args),
        Commands::Sql(args) => cmd_sql(&cfg, cli.json, args),
        Commands::Stats => cmd_stats(&cfg, cli.json),
        Commands::Usage { since } => cmd_usage(&cfg, cli.json, &since),
        Commands::Report(args) => cmd_report(&cfg, cli.json, args),
        Commands::Compact => cmd_compact(&cfg, cli.json),
        Commands::DeleteSession(args) => cmd_delete_session(&cfg, args),
    }
}

fn cmd_sync(cfg: &Config, json: bool, budget_ms: Option<u64>, force: bool) -> Result<()> {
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
    let adapters = ingest::default_adapters(cfg);
    let report = ingest::sync_all(
        &mut storage,
        &adapters,
        cfg,
        budget_ms.map(Duration::from_millis),
    )?;
    if force {
        storage.optimize_fts(true)?;
    } else if report.should_optimize_fts() {
        storage.optimize_fts(false)?;
    }

    if json {
        println!("{}", serde_json::to_string_pretty(&report)?);
    } else {
        let budget_note = if report.budget_reached {
            format!(" [budget reached, {} remaining]", report.remaining_files)
        } else {
            String::new()
        };
        println!(
            "Synced {}/{} files | +{} inserted ({} skipped) | {} ms{}",
            report.files_synced,
            report.files_scanned,
            report.events_inserted,
            report.events_skipped,
            report.elapsed_ms,
            budget_note
        );
    }
    Ok(())
}

fn cmd_search(cfg: &Config, json: bool, args: SearchArgs) -> Result<()> {
    let mut storage = Storage::open(&cfg.db_path)?;
    let mut service = MemoryService::new(&mut storage, cfg, CLI_CALLER_AGENT);
    if !args.no_sync {
        let _ = service.lazy_sync()?;
    }
    let q = SearchQuery {
        query: args.query,
        source_agent: args.agent,
        project: args.project,
        boost_project: None,
        session_ids: merge_session_filters(args.session, args.session_ids),
        role: args.role.as_deref().map(str::parse::<Role>).transpose()?,
        event_type: args
            .event_type
            .as_deref()
            .map(str::parse::<EventType>)
            .transpose()?,
        date_from: args.from,
        date_to: args.to,
        include_subagents: !args.no_subagents,
        max_per_session: (args.max_per_session > 0).then_some(args.max_per_session),
        sort: if args.recent {
            SortOrder::Recent
        } else {
            SortOrder::Relevance
        },
        offset: args.offset,
        limit: args.limit,
    };
    let hits = service.search(CLI_TOOL_SEARCH, &q)?.hits;
    if json {
        println!("{}", serde_json::to_string_pretty(&hits)?);
        return Ok(());
    }
    if hits.is_empty() {
        println!("No matches found.");
        return Ok(());
    }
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
    Ok(())
}

fn cmd_context(cfg: &Config, json: bool, args: ContextArgs) -> Result<()> {
    let mut storage = Storage::open(&cfg.db_path)?;
    let service = MemoryService::new(&mut storage, cfg, CLI_CALLER_AGENT);
    let ctx = service.session_context(
        CLI_TOOL_CONTEXT,
        ContextRequest {
            event_id: args.event_id,
            before: args.before,
            after: args.after,
            max_chars: args.max_chars,
        },
    )?;
    if json {
        println!("{}", serde_json::to_string_pretty(&ctx)?);
        return Ok(());
    }
    println!(
        "Session {} ({}) — {}",
        ctx.session.session_id,
        ctx.session.source_agent,
        ctx.session.title.as_deref().unwrap_or("(untitled)")
    );
    println!("{}", "-".repeat(SEPARATOR_WIDTH));
    for ev in ctx.events {
        let marker = if ev.is_anchor { ">>> " } else { "    " };
        println!(
            "{}[#{}] {} {}/{}:",
            marker, ev.id, ev.timestamp, ev.role, ev.event_type
        );
        println!("{}\n", ev.content);
    }
    Ok(())
}

fn cmd_detail(cfg: &Config, json: bool, args: DetailArgs) -> Result<()> {
    let mut storage = Storage::open(&cfg.db_path)?;
    let service = MemoryService::new(&mut storage, cfg, CLI_CALLER_AGENT);
    let detail = service.event_detail(
        CLI_TOOL_DETAIL,
        DetailRequest {
            event_id: args.event_id,
            offset: args.offset,
            limit: args.limit,
            full: args.full,
        },
    )?;
    if json {
        println!("{}", serde_json::to_string_pretty(&detail)?);
        return Ok(());
    }
    let src_tag = if detail.loaded_from_source {
        " [loaded from original transcript]"
    } else {
        ""
    };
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
        src_tag
    );
    println!("{}", "-".repeat(SEPARATOR_WIDTH));
    println!("{}", detail.content);
    Ok(())
}

fn cmd_sessions(cfg: &Config, json: bool, args: SessionsArgs) -> Result<()> {
    let mut storage = Storage::open(&cfg.db_path)?;
    let mut service = MemoryService::new(&mut storage, cfg, CLI_CALLER_AGENT);
    if !args.no_sync {
        let _ = service.lazy_sync()?;
    }
    let sessions = service.list_sessions(
        CLI_TOOL_SESSIONS,
        &ListSessionsQuery {
            project: args.project,
            source_agent: args.agent,
            session_ids: (!args.session_ids.is_empty()).then_some(args.session_ids),
            date_from: args.from,
            date_to: args.to,
            include_subagents: args.include_subagents,
            offset: args.offset,
            limit: args.limit,
        },
    )?;
    if json {
        println!("{}", serde_json::to_string_pretty(&sessions)?);
        return Ok(());
    }
    if sessions.is_empty() {
        println!("No sessions indexed yet.");
        return Ok(());
    }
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
    Ok(())
}

fn cmd_sql(cfg: &Config, json: bool, args: SqlArgs) -> Result<()> {
    let mut storage = Storage::open(&cfg.db_path)?;
    let mut service = MemoryService::new(&mut storage, cfg, CLI_CALLER_AGENT);
    if !args.no_sync {
        let _ = service.lazy_sync()?;
    }
    let result = service.query_sql(
        CLI_TOOL_SQL,
        &args.query,
        &SqlQueryOptions {
            max_rows: args.max_rows,
            timeout_ms: args.timeout_ms,
            ..Default::default()
        },
    )?;
    if json {
        println!("{}", serde_json::to_string_pretty(&result)?);
        return Ok(());
    }
    let trunc = if result.truncated { " [truncated]" } else { "" };
    println!(
        "Rows: {} ({} ms){}",
        result.row_count, result.elapsed_ms, trunc
    );
    if !result.columns.is_empty() {
        println!("{}", result.columns.join(" | "));
    }
    for row in &result.rows {
        let cells: Vec<String> = row
            .iter()
            .map(|v| match v {
                serde_json::Value::Null => "NULL".to_string(),
                serde_json::Value::String(s) => s.replace(['\r', '\n'], " "),
                other => other.to_string(),
            })
            .collect();
        println!("{}", cells.join(" | "));
    }
    Ok(())
}

fn cmd_stats(cfg: &Config, json: bool) -> Result<()> {
    let storage = Storage::open(&cfg.db_path)?;
    let stats = storage.stats()?;
    if json {
        println!("{}", serde_json::to_string_pretty(&stats)?);
        return Ok(());
    }
    println!("DB Path  : {}", stats.db_path);
    println!(
        "DB Size  : {:.2} MB ({} bytes)",
        stats.db_size_bytes as f64 / BYTES_PER_MIB,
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
    Ok(())
}

fn cmd_usage(cfg: &Config, json: bool, since: &str) -> Result<()> {
    let storage = Storage::open(&cfg.db_path)?;
    let summary = storage.usage_summary(since)?;
    if json {
        println!("{}", serde_json::to_string_pretty(&summary)?);
        return Ok(());
    }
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
    Ok(())
}

fn cmd_report(cfg: &Config, json: bool, args: ReportArgs) -> Result<()> {
    let storage = Storage::open(&cfg.db_path)?;
    let data = build_report(
        &storage,
        &ReportOptions {
            since: args.since,
            session_limit: args.session_limit,
            query_limit: args.query_limit,
            include_subagents: args.include_subagents,
        },
    )?;
    if json {
        println!("{}", serde_json::to_string_pretty(&data)?);
        return Ok(());
    }
    let html = render_html(&data)?;
    if args.out.as_os_str() == "-" {
        print!("{}", html);
        return Ok(());
    }
    if let Some(parent) = args.out.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)?;
        }
    }
    std::fs::write(&args.out, html.as_bytes())?;
    println!(
        "Wrote HTML report to {} ({} sessions, {} events, {} usage calls)",
        args.out.display(),
        data.stats.session_count,
        data.stats.event_count,
        data.usage.total_calls
    );
    Ok(())
}

fn cmd_compact(cfg: &Config, json: bool) -> Result<()> {
    let mut storage = Storage::open(&cfg.db_path)?;
    let before_bytes = storage.stats()?.db_size_bytes;
    storage.optimize_fts(true)?;
    let after_bytes = storage.stats()?.db_size_bytes;

    if json {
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
            before_bytes as f64 / BYTES_PER_MIB,
            after_bytes as f64 / BYTES_PER_MIB,
            before_bytes.saturating_sub(after_bytes) as f64 / BYTES_PER_MIB
        );
    }
    Ok(())
}

fn cmd_delete_session(cfg: &Config, args: DeleteSessionArgs) -> Result<()> {
    let mut storage = Storage::open(&cfg.db_path)?;
    let deleted = storage.delete_session(&args.session_id, args.exclude, args.reason.as_deref())?;
    let note = if args.exclude {
        " and excluded from future syncs"
    } else {
        ""
    };
    println!(
        "Deleted session {} ({} events){}",
        args.session_id, deleted, note
    );
    Ok(())
}
