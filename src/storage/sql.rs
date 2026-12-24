use crate::domain::{SqlQueryOptions, SqlQueryResult};
pub use crate::domain::{
    DEFAULT_SQL_MAX_CELL_CHARS as DEFAULT_MAX_CELL_CHARS, MAX_SQL_MAX_ROWS as MAX_SQL_ROWS,
    MAX_SQL_TIMEOUT_MS, MIN_SQL_TIMEOUT_MS,
};
use crate::storage::Storage;
use anyhow::{anyhow, Result};
use rusqlite::hooks::{AuthAction, AuthContext, Authorization};
use rusqlite::limits::Limit;
use rusqlite::types::ValueRef;
use rusqlite::{Connection, ErrorCode, OpenFlags};
use serde_json::Value;
use std::time::{Duration, Instant};

pub const MAX_SQL_QUERY_CHARS: usize = 8_192;
pub const MAX_CELL_CHARS: usize = 32_000;
const MAX_SQL_VALUE_BYTES: i32 = 4 * 1024 * 1024;
const CELL_TRUNCATED_SUFFIX: &str = "… [truncated]";
const PRAGMA_TABLE_PREFIX: &str = "pragma_";

const FORBIDDEN_KEYWORDS: &[&str] = &["ATTACH", "DETACH", "PRAGMA", "VACUUM", "REINDEX"];

fn has_pragma_table_prefix(ident: &str) -> bool {
    ident
        .get(..PRAGMA_TABLE_PREFIX.len())
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case(PRAGMA_TABLE_PREFIX))
}

fn is_select_or_with(tok: &str) -> bool {
    tok.eq_ignore_ascii_case("SELECT") || tok.eq_ignore_ascii_case("WITH")
}

/// Validates that `sql` is a single read-only SQLite query (`SELECT`, `WITH`,
/// `EXPLAIN SELECT/WITH`, or `EXPLAIN QUERY PLAN SELECT/WITH`) within length bounds.
pub fn validate_readonly_sql(sql: &str) -> Result<String> {
    let trimmed = sql.trim();
    if trimmed.is_empty() {
        return Err(anyhow!("SQL query cannot be empty"));
    }
    if trimmed.len() > MAX_SQL_QUERY_CHARS && trimmed.chars().nth(MAX_SQL_QUERY_CHARS).is_some() {
        return Err(anyhow!(
            "SQL query exceeds maximum length of {} characters",
            MAX_SQL_QUERY_CHARS
        ));
    }

    let (tokens, statement_sql) = lex_single_statement(trimmed)?;
    let Some(&first) = tokens.first() else {
        return Err(anyhow!("SQL query cannot be empty"));
    };

    let allowed_start = if is_select_or_with(first) {
        true
    } else if first.eq_ignore_ascii_case("EXPLAIN") {
        match tokens.get(1).copied() {
            Some(t) if is_select_or_with(t) => true,
            Some(t)
                if t.eq_ignore_ascii_case("QUERY")
                    && tokens
                        .get(2)
                        .is_some_and(|t2| t2.eq_ignore_ascii_case("PLAN"))
                    && tokens.get(3).is_some_and(|t3| is_select_or_with(t3)) =>
            {
                true
            }
            _ => false,
        }
    } else {
        false
    };

    if !allowed_start {
        return Err(anyhow!(
            "only single read-only SELECT/WITH (or EXPLAIN SELECT/WITH) queries are allowed; got '{}'",
            first.to_ascii_uppercase()
        ));
    }

    for &tok in &tokens {
        if FORBIDDEN_KEYWORDS
            .iter()
            .any(|kw| tok.eq_ignore_ascii_case(kw))
            || has_pragma_table_prefix(tok)
        {
            return Err(anyhow!(
                "forbidden SQL keyword '{}'",
                tok.to_ascii_uppercase()
            ));
        }
    }

    Ok(statement_sql.to_string())
}

fn lex_single_statement(input: &str) -> Result<(Vec<&str>, &str)> {
    let bytes = input.as_bytes();
    let mut i = 0usize;
    let mut tokens: Vec<&str> = Vec::new();
    let mut saw_semicolon_at: Option<usize> = None;

    while i < bytes.len() {
        let b = bytes[i];

        if b.is_ascii_whitespace() {
            i += 1;
            continue;
        }

        if b == b'-' && bytes.get(i + 1) == Some(&b'-') {
            i += 2;
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }

        if b == b'/' && bytes.get(i + 1) == Some(&b'*') {
            i += 2;
            let mut closed = false;
            while i + 1 < bytes.len() {
                if bytes[i] == b'*' && bytes[i + 1] == b'/' {
                    i += 2;
                    closed = true;
                    break;
                }
                i += 1;
            }
            if !closed {
                return Err(anyhow!("unterminated block comment in SQL query"));
            }
            continue;
        }

        if saw_semicolon_at.is_some() {
            return Err(anyhow!(
                "multiple SQL statements are not allowed; send a single SELECT/WITH query"
            ));
        }

        if b == b';' {
            saw_semicolon_at = Some(i);
            i += 1;
            continue;
        }

        if b == b'\'' || b == b'"' || b == b'`' {
            let quote = b;
            i += 1;
            while i < bytes.len() {
                if bytes[i] == quote {
                    if bytes.get(i + 1) == Some(&quote) {
                        i += 2;
                        continue;
                    }
                    i += 1;
                    break;
                }
                i += 1;
            }
            continue;
        }

        if b == b'[' {
            i += 1;
            while i < bytes.len() && bytes[i] != b']' {
                i += 1;
            }
            if i < bytes.len() {
                i += 1;
            }
            continue;
        }

        if b.is_ascii_alphabetic() || b == b'_' {
            let start = i;
            i += 1;
            while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                i += 1;
            }
            tokens.push(&input[start..i]);
            continue;
        }

        i += 1;
    }

    let statement_sql = match saw_semicolon_at {
        Some(pos) => input[..pos].trim(),
        None => input.trim(),
    };
    Ok((tokens, statement_sql))
}

impl Storage {
    /// Executes a validated read-only SQL query against the event log database.
    /// File-backed databases open an isolated read-only connection so concurrent
    /// writes or accidental mutations cannot leak across the boundary.
    pub fn query_sql(&self, sql: &str, opts: &SqlQueryOptions) -> Result<SqlQueryResult> {
        let validated_sql = validate_readonly_sql(sql)?;
        let max_rows = opts.max_rows.clamp(1, MAX_SQL_ROWS);
        let timeout_ms = opts
            .timeout_ms
            .clamp(MIN_SQL_TIMEOUT_MS, MAX_SQL_TIMEOUT_MS);
        let max_cell_chars = if opts.max_cell_chars == 0 {
            DEFAULT_MAX_CELL_CHARS
        } else {
            opts.max_cell_chars.min(MAX_CELL_CHARS)
        };

        if self.is_in_memory() {
            let guard = InMemoryReadOnlyGuard::enter(self.conn())?;
            execute_readonly_query(
                guard.conn,
                &validated_sql,
                max_rows,
                timeout_ms,
                max_cell_chars,
            )
        } else {
            let conn = Connection::open_with_flags(
                self.db_path(),
                OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
            )?;
            conn.set_limit(Limit::SQLITE_LIMIT_LENGTH, MAX_SQL_VALUE_BYTES);
            conn.set_limit(Limit::SQLITE_LIMIT_ATTACHED, 0);
            conn.execute_batch(&format!(
                "
                PRAGMA query_only = ON;
                PRAGMA busy_timeout = {timeout_ms};
                PRAGMA temp_store = MEMORY;
                PRAGMA cache_size = -8000;
                ",
            ))?;
            execute_readonly_query(&conn, &validated_sql, max_rows, timeout_ms, max_cell_chars)
        }
    }
}

struct InMemoryReadOnlyGuard<'a> {
    conn: &'a Connection,
    prev_length_limit: i32,
    prev_attached_limit: i32,
}

impl<'a> InMemoryReadOnlyGuard<'a> {
    fn enter(conn: &'a Connection) -> Result<Self> {
        conn.execute_batch("PRAGMA query_only = ON;")?;
        let prev_length_limit = conn.set_limit(Limit::SQLITE_LIMIT_LENGTH, MAX_SQL_VALUE_BYTES);
        let prev_attached_limit = conn.set_limit(Limit::SQLITE_LIMIT_ATTACHED, 0);
        Ok(Self {
            conn,
            prev_length_limit,
            prev_attached_limit,
        })
    }
}

impl Drop for InMemoryReadOnlyGuard<'_> {
    fn drop(&mut self) {
        self.conn
            .set_limit(Limit::SQLITE_LIMIT_ATTACHED, self.prev_attached_limit);
        self.conn
            .set_limit(Limit::SQLITE_LIMIT_LENGTH, self.prev_length_limit);
        let _ = self.conn.execute_batch("PRAGMA query_only = OFF;");
    }
}

// Removes authorizer and progress hooks before returning so shared in-memory
// connections can restore PRAGMA query_only = OFF and resume normal writes.
struct QueryHooksGuard<'a>(&'a Connection);

impl Drop for QueryHooksGuard<'_> {
    fn drop(&mut self) {
        self.0.progress_handler(0, None::<fn() -> bool>);
        self.0
            .authorizer(None::<fn(AuthContext<'_>) -> Authorization>);
    }
}

// SQLite parser-level defense-in-depth: rejects quoted pragma_* table-valued
// functions, PRAGMA, ATTACH/DETACH, and any write/DDL actions even if bypassed
// past lexical validation.
fn authorize_readonly_sql(ctx: AuthContext<'_>) -> Authorization {
    match ctx.action {
        AuthAction::Select | AuthAction::Recursive | AuthAction::Function { .. } => {
            Authorization::Allow
        }
        AuthAction::Read { table_name, .. } => {
            if has_pragma_table_prefix(table_name) {
                Authorization::Deny
            } else {
                Authorization::Allow
            }
        }
        // FTS5 internally queries read-only `PRAGMA data_version` to check cache validity;
        // direct table-valued `pragma_data_version` is still denied by AuthAction::Read above.
        AuthAction::Pragma {
            pragma_name,
            pragma_value: None,
        } if pragma_name.eq_ignore_ascii_case("data_version") => Authorization::Allow,
        _ => Authorization::Deny,
    }
}

fn execute_readonly_query(
    conn: &Connection,
    sql: &str,
    max_rows: usize,
    timeout_ms: u64,
    max_cell_chars: usize,
) -> Result<SqlQueryResult> {
    let t0 = Instant::now();
    let deadline = t0 + Duration::from_millis(timeout_ms);
    let _hooks_guard = QueryHooksGuard(conn);
    conn.progress_handler(1_000, Some(move || Instant::now() >= deadline));
    conn.authorizer(Some(authorize_readonly_sql));

    let mut stmt = conn
        .prepare(sql)
        .map_err(|err| map_sqlite_error(err, timeout_ms))?;
    if !stmt.readonly() {
        return Err(anyhow!("only read-only SQL statements are allowed"));
    }

    let columns: Vec<String> = stmt
        .column_names()
        .iter()
        .map(|c| (*c).to_string())
        .collect();
    let col_count = columns.len();
    let mut rows: Vec<Vec<Value>> = Vec::new();
    let mut truncated = false;

    let mut sql_rows = stmt
        .query([])
        .map_err(|err| map_sqlite_error(err, timeout_ms))?;
    loop {
        match sql_rows.next() {
            Ok(Some(row)) => {
                if rows.len() >= max_rows {
                    truncated = true;
                    break;
                }
                let mut out_row = Vec::with_capacity(col_count);
                for idx in 0..col_count {
                    let val = row
                        .get_ref(idx)
                        .map_err(|err| map_sqlite_error(err, timeout_ms))?;
                    out_row.push(value_ref_to_json(val, max_cell_chars));
                }
                rows.push(out_row);
            }
            Ok(None) => break,
            Err(err) => return Err(map_sqlite_error(err, timeout_ms)),
        }
    }

    let elapsed_ms = u64::try_from(t0.elapsed().as_millis()).unwrap_or(u64::MAX);
    let row_count = rows.len();
    Ok(SqlQueryResult {
        columns,
        rows,
        row_count,
        truncated,
        elapsed_ms,
    })
}

fn map_sqlite_error(err: rusqlite::Error, timeout_ms: u64) -> anyhow::Error {
    if matches!(
        err,
        rusqlite::Error::SqliteFailure(e, _) if e.code == ErrorCode::OperationInterrupted
    ) {
        anyhow!("SQL query timed out after {} ms", timeout_ms)
    } else {
        anyhow!("SQL error: {}", err)
    }
}

fn value_ref_to_json(val: ValueRef<'_>, max_cell_chars: usize) -> Value {
    match val {
        ValueRef::Null => Value::Null,
        ValueRef::Integer(i) => Value::from(i),
        ValueRef::Real(f) => serde_json::Number::from_f64(f)
            .map(Value::Number)
            .unwrap_or(Value::Null),
        ValueRef::Text(bytes) => {
            let s = String::from_utf8_lossy(bytes);
            if s.len() <= max_cell_chars {
                return Value::String(s.into_owned());
            }
            match s.char_indices().nth(max_cell_chars) {
                None => Value::String(s.into_owned()),
                Some((byte_idx, _)) => {
                    let prefix = &s[..byte_idx];
                    let mut out =
                        String::with_capacity(prefix.len() + CELL_TRUNCATED_SUFFIX.len());
                    out.push_str(prefix);
                    out.push_str(CELL_TRUNCATED_SUFFIX);
                    Value::String(out)
                }
            }
        }
        ValueRef::Blob(bytes) => Value::String(format!("<blob {} bytes>", bytes.len())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::{EventInput, EventType, Role, SessionKind, SessionRecord};

    fn seed_storage(storage: &mut Storage) {
        let session = SessionRecord {
            session_id: "sess-sql-1".into(),
            source_agent: "antigravity".into(),
            session_kind: Some(SessionKind::User),
            parent_session_id: None,
            project_path: Some("/repo/app".into()),
            title: Some("SQL test session".into()),
            started_at: "2026-12-01T00:00:00Z".into(),
            updated_at: "2026-12-01T00:10:00Z".into(),
        };
        let events: Vec<EventInput> = (0..5)
            .map(|i| EventInput {
                session_id: "sess-sql-1".into(),
                external_id: format!("ext-sql-{}", i),
                seq: i * 10,
                timestamp: format!("2026-12-01T00:0{}:00Z", i),
                role: if i % 2 == 0 {
                    Role::User
                } else {
                    Role::Assistant
                },
                event_type: if i == 3 {
                    EventType::Thinking
                } else {
                    EventType::Message
                },
                tool_name: None,
                content: if i == 4 {
                    format!("LONG_CELL_{}", "가".repeat(300))
                } else {
                    format!("SQL_NEEDLE_{} hello; DROP TABLE events;", i)
                },
                content_size: 40,
                truncated: false,
                source_file: None,
                source_line: None,
                source_byte_offset: None,
                metadata_json: None,
            })
            .collect();
        storage.write_batch(Some(&session), &events, None).unwrap();
    }

    #[test]
    fn validator_accepts_single_readonly_queries_and_handles_comments_and_literals() {
        for ok_sql in [
            "SELECT * FROM events LIMIT 5",
            "  select count(*) from sessions;  ",
            "WITH cte AS (SELECT id FROM events) SELECT * FROM cte",
            "-- leading comment\nSELECT 'a; DROP TABLE events' AS s /* block */",
            "EXPLAIN SELECT * FROM events WHERE id = 1",
            "EXPLAIN QUERY PLAN SELECT * FROM events",
        ] {
            assert!(
                validate_readonly_sql(ok_sql).is_ok(),
                "expected valid SQL: {}",
                ok_sql
            );
        }
    }

    #[test]
    fn validator_rejects_writes_ddl_pragmas_multistatements_and_limits() {
        let too_long = format!("SELECT '{}'", "a".repeat(MAX_SQL_QUERY_CHARS + 1));
        for bad_sql in [
            "",
            "   -- only comment",
            "INSERT INTO events VALUES (1)",
            "UPDATE events SET content = 'x'",
            "DELETE FROM events",
            "DROP TABLE events",
            "ALTER TABLE events ADD COLUMN x TEXT",
            "CREATE TABLE t(a INT)",
            "REPLACE INTO sessions VALUES ('a')",
            "PRAGMA user_version = 99",
            "SELECT * FROM pragma_database_list",
            "SELECT * FROM pragma_table_info('events')",
            "ATTACH DATABASE ':memory:' AS other",
            "DETACH DATABASE other",
            "VACUUM",
            "REINDEX",
            "SELECT 1; DROP TABLE events",
            "SELECT 1; SELECT 2",
            "SELECT 1 /* unterminated",
            too_long.as_str(),
        ] {
            assert!(
                validate_readonly_sql(bad_sql).is_err(),
                "expected rejected SQL: {}",
                bad_sql
            );
        }
    }

    #[test]
    fn query_sql_supports_joins_fts_row_caps_cell_clipping_and_timeout() {
        let mut storage = Storage::open_in_memory().unwrap();
        seed_storage(&mut storage);

        let joined = storage
            .query_sql(
                "SELECT s.source_agent, e.event_type, COUNT(*) AS cnt
                 FROM events e
                 JOIN sessions s ON s.session_id = e.session_id
                 GROUP BY s.source_agent, e.event_type
                 ORDER BY e.event_type",
                &SqlQueryOptions::default(),
            )
            .unwrap();
        assert_eq!(joined.columns, vec!["source_agent", "event_type", "cnt"]);
        assert_eq!(joined.row_count, 2);
        assert!(!joined.truncated);

        let fts = storage
            .query_sql(
                "SELECT e.id, e.content FROM events_fts f JOIN events e ON e.id = f.rowid WHERE events_fts MATCH '\"SQL_NEEDLE_3\"'",
                &SqlQueryOptions::default(),
            )
            .unwrap();
        assert_eq!(fts.row_count, 1);

        let capped = storage
            .query_sql(
                "SELECT id, content FROM events ORDER BY id",
                &SqlQueryOptions {
                    max_rows: 2,
                    timeout_ms: 2000,
                    max_cell_chars: 100,
                },
            )
            .unwrap();
        assert_eq!(capped.row_count, 2);
        assert!(capped.truncated);

        let clipped = storage
            .query_sql(
                "SELECT content FROM events WHERE seq = 40",
                &SqlQueryOptions {
                    max_rows: 10,
                    timeout_ms: 2000,
                    max_cell_chars: 25,
                },
            )
            .unwrap();
        let cell = clipped.rows[0][0].as_str().unwrap();
        assert!(cell.ends_with(CELL_TRUNCATED_SUFFIX));
        assert_eq!(
            cell.strip_suffix(CELL_TRUNCATED_SUFFIX)
                .unwrap()
                .chars()
                .count(),
            25
        );

        let timed_out = storage.query_sql(
            "WITH RECURSIVE cnt(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM cnt) SELECT COUNT(*) FROM cnt",
            &SqlQueryOptions {
                max_rows: 10,
                timeout_ms: 50,
                max_cell_chars: 100,
            },
        );
        assert!(timed_out.is_err());
        assert!(timed_out
            .unwrap_err()
            .to_string()
            .contains("timed out after"));
    }

    #[test]
    fn query_sql_uses_isolated_readonly_connection_for_file_db() {
        let tmp = tempfile::NamedTempFile::new().unwrap();
        let mut storage = Storage::open(tmp.path()).unwrap();
        seed_storage(&mut storage);

        let res = storage
            .query_sql(
                "SELECT COUNT(*) AS cnt FROM events",
                &SqlQueryOptions::default(),
            )
            .unwrap();
        assert_eq!(res.row_count, 1);
        assert_eq!(res.rows[0][0], Value::from(5));

        let printf_res = storage.query_sql(
            "SELECT printf('%50000000c', 'a')",
            &SqlQueryOptions {
                timeout_ms: 50,
                ..Default::default()
            },
        );
        match printf_res {
            Ok(out) => {
                assert_eq!(out.rows, vec![vec![Value::Null]]);
                assert!(out.elapsed_ms < 50, "elapsed_ms={}", out.elapsed_ms);
            }
            Err(err) => {
                assert!(
                    err.to_string().contains("too big"),
                    "unexpected error: {}",
                    err
                );
            }
        }

        assert!(storage
            .query_sql("DELETE FROM events", &SqlQueryOptions::default())
            .is_err());
        assert_eq!(storage.stats().unwrap().event_count, 5);
    }

    #[test]
    fn query_sql_in_memory_enforces_and_restores_length_limit() {
        let storage = Storage::open_in_memory().unwrap();
        let before = storage.conn().limit(Limit::SQLITE_LIMIT_LENGTH);
        let err = storage
            .query_sql(
                "SELECT length(zeroblob(50000000))",
                &SqlQueryOptions {
                    timeout_ms: 50,
                    ..Default::default()
                },
            )
            .unwrap_err()
            .to_string();
        assert!(err.contains("too big"), "unexpected error: {}", err);
        assert_eq!(storage.conn().limit(Limit::SQLITE_LIMIT_LENGTH), before);
    }

    #[test]
    fn authorizer_blocks_quoted_pragmas_and_attach_while_allowing_readonly_features() {
        let tmp = tempfile::NamedTempFile::new().unwrap();
        let mut mem_storage = Storage::open_in_memory().unwrap();
        let mut file_storage = Storage::open(tmp.path()).unwrap();
        seed_storage(&mut mem_storage);
        seed_storage(&mut file_storage);

        let blocked_queries = [
            "SELECT * FROM \"pragma_database_list\"",
            "SELECT * FROM `pragma_table_info`('events')",
            "SELECT * FROM [pragma_compile_options]",
            "SELECT * FROM \"PRAGMA_table_list\"",
            "SELECT * FROM \"pragma_data_version\"",
            "ATTACH DATABASE ':memory:' AS extra_db",
        ];

        let allowed_queries = [
            "SELECT COUNT(*) FROM events",
            "WITH RECURSIVE nums(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM nums WHERE n < 5) SELECT SUM(n) FROM nums",
            "EXPLAIN SELECT id FROM events WHERE id = 1",
            "EXPLAIN QUERY PLAN SELECT id FROM events WHERE id = 1",
            "SELECT e.id, bm25(events_fts) AS rank, snippet(events_fts, 0, '[', ']', '...', 8) AS snip FROM events_fts JOIN events e ON e.id = events_fts.rowid WHERE events_fts MATCH '\"SQL_NEEDLE_2\"'",
            "SELECT value FROM json_each('[10, 20, 30]')",
        ];

        for storage in [&mem_storage, &file_storage] {
            for bad in blocked_queries {
                assert!(
                    storage.query_sql(bad, &SqlQueryOptions::default()).is_err(),
                    "expected authorizer/validator to block: {}",
                    bad
                );
            }
            for good in allowed_queries {
                let res = storage.query_sql(good, &SqlQueryOptions::default());
                assert!(
                    res.is_ok(),
                    "expected read-only query to succeed ({}): {:?}",
                    good,
                    res.err()
                );
                assert!(res.unwrap().row_count >= 1, "expected rows for: {}", good);
            }
        }

        // Verify authorizer blocks ATTACH directly even if lexical validation is bypassed.
        let before_attached = mem_storage.conn().limit(Limit::SQLITE_LIMIT_ATTACHED);
        let direct_attach = execute_readonly_query(
            mem_storage.conn(),
            "ATTACH DATABASE ':memory:' AS bypassed",
            10,
            200,
            100,
        );
        assert!(direct_attach.is_err());
        assert_eq!(
            mem_storage.conn().limit(Limit::SQLITE_LIMIT_ATTACHED),
            before_attached
        );

        // Verify in-memory connection properly clears authorizer and query_only after query_sql.
        mem_storage
            .write_batch(
                None,
                &[EventInput {
                    session_id: "sess-sql-1".into(),
                    external_id: "ext-sql-after-readonly".into(),
                    seq: 99,
                    timestamp: "2026-12-01T00:09:00Z".into(),
                    role: Role::User,
                    event_type: EventType::Message,
                    tool_name: None,
                    content: "write after query_sql works".into(),
                    content_size: 27,
                    truncated: false,
                    source_file: None,
                    source_line: None,
                    source_byte_offset: None,
                    metadata_json: None,
                }],
                None,
            )
            .unwrap();
        assert_eq!(mem_storage.stats().unwrap().event_count, 6);
    }
}
