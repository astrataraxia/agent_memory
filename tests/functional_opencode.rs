mod common;

use agent_memory::domain::{EventType, ListSessionsQuery, SearchQuery, SessionKind};
use agent_memory::ingest;
use common::FixtureEnv;
use rusqlite::{params, Connection};
use serde_json::json;
use std::fs;

fn seed_opencode_fixture(env: &FixtureEnv) -> Connection {
    fs::create_dir_all(&env.opencode_home).unwrap();
    let conn = Connection::open(env.opencode_db_path()).unwrap();
    conn.execute_batch(include_str!("fixtures/opencode_v2_sample.sql"))
        .unwrap();
    conn
}

fn search_ids(storage: &agent_memory::storage::Storage, query: &str) -> Vec<i64> {
    storage
        .search(&SearchQuery {
            query: query.into(),
            limit: 20,
            ..Default::default()
        })
        .unwrap()
        .into_iter()
        .map(|hit| hit.event_id)
        .collect()
}

#[test]
fn opencode_sqlite_ingest_metadata_filtering_and_mutable_updates() {
    let mut env = FixtureEnv::new();
    env.cfg.max_tool_result_bytes = 256;
    let conn = seed_opencode_fixture(&env);

    let mut storage = env.open_storage();
    let r1 = env.sync_all(&mut storage);
    assert_eq!(r1.files_scanned, 2);
    assert_eq!(r1.files_synced, 2);
    assert_eq!(r1.events_inserted, 6);
    assert_eq!(r1.events_skipped, 0);

    // Sessions: parent user session + linked subagent with normalized project path.
    let sessions = storage
        .list_sessions(&ListSessionsQuery {
            source_agent: Some("opencode".into()),
            include_subagents: true,
            limit: 10,
            ..Default::default()
        })
        .unwrap();
    assert_eq!(sessions.len(), 2);
    let parent = sessions
        .iter()
        .find(|s| s.session_id == "ses_parent")
        .unwrap();
    assert_eq!(parent.source_agent, "opencode");
    assert_eq!(parent.session_kind, SessionKind::User);
    assert_eq!(parent.parent_session_id, None);
    assert_eq!(parent.project_path.as_deref(), Some("/work/demo"));
    assert_eq!(parent.title.as_deref(), Some("OpenCode fixture session"));
    assert_eq!(parent.started_at, "2023-11-14T22:13:20Z");
    assert_eq!(parent.updated_at, "2023-11-14T22:13:25Z");
    assert_eq!(parent.event_count, 5);

    let child = sessions
        .iter()
        .find(|s| s.session_id == "ses_child")
        .unwrap();
    assert_eq!(child.session_kind, SessionKind::Subagent);
    assert_eq!(child.parent_session_id.as_deref(), Some("ses_parent"));
    assert_eq!(
        child.title.as_deref(),
        Some("하위 에이전트 OPENCODE_FIXTURE_CHILD")
    );

    let user_only = storage
        .list_sessions(&ListSessionsQuery {
            source_agent: Some("opencode".into()),
            include_subagents: false,
            limit: 10,
            ..Default::default()
        })
        .unwrap();
    assert_eq!(user_only.len(), 1);
    assert_eq!(user_only[0].session_id, "ses_parent");

    // Reasonings are indexed as dedicated thinking events; self-memory tool calls/results are skipped.
    let thinking_hits = storage
        .search(&SearchQuery {
            query: "OPENCODE_FIXTURE_THINKING".into(),
            event_type: Some(EventType::Thinking),
            limit: 10,
            ..Default::default()
        })
        .unwrap();
    assert_eq!(thinking_hits.len(), 1);
    assert_eq!(thinking_hits[0].source_agent, "opencode");
    assert_eq!(thinking_hits[0].event_type, EventType::Thinking);
    assert!(search_ids(&storage, "OPENCODE_SELF_MEMORY_QUERY").is_empty());
    assert_eq!(search_ids(&storage, "OPENCODE_FIXTURE_USER").len(), 1);
    assert_eq!(search_ids(&storage, "OPENCODE_FIXTURE_CHILD").len(), 1);
    assert_eq!(search_ids(&storage, "OPENCODE_FIXTURE_ASSISTANT").len(), 1);

    let tool_call_hits = storage
        .search(&SearchQuery {
            query: "OPENCODE_FIXTURE_TOOL".into(),
            event_type: Some(EventType::ToolCall),
            limit: 10,
            ..Default::default()
        })
        .unwrap();
    assert_eq!(tool_call_hits.len(), 1);
    let tool_call = storage
        .get_event_detail(tool_call_hits[0].event_id, 0, 8_000, false, |_, _, _| None)
        .unwrap();
    assert_eq!(tool_call.source_agent, "opencode");
    assert_eq!(tool_call.tool_name.as_deref(), Some("shell"));
    let metadata = tool_call.metadata_json.as_deref().unwrap();
    assert!(!metadata.contains("OPENCODE_FIXTURE_THINKING"));
    assert!(metadata.contains("opencode/fixture-model"));
    assert!(metadata.contains("\"input_tokens\":120"));
    assert!(metadata.contains("\"cache_read_tokens\":10"));

    // Oversized tool results are redacted, truncated in DB, and recoverable from SQLite.
    assert!(search_ids(&storage, "OPENCODE_FIXTURE_TOOL_MIDDLE").is_empty());
    let tail_hits = search_ids(&storage, "OPENCODE_FIXTURE_TOOL_TAIL");
    assert_eq!(tail_hits.len(), 1);
    let tool_event_id = tail_hits[0];

    let db_only = storage
        .get_event_detail(tool_event_id, 0, 64_000, false, |_, _, _| None)
        .unwrap();
    assert!(db_only.truncated_in_db);
    assert!(!db_only.loaded_from_source);
    assert!(
        db_only.metadata_json.is_none(),
        "tool_result should not duplicate assistant thinking/token metadata"
    );
    assert!(db_only.content.contains("[REDACTED_API_KEY]"));
    assert!(!db_only.content.contains("sk-proj-secret"));
    assert!(!db_only.content.contains("OPENCODE_FIXTURE_TOOL_MIDDLE"));

    let redact = env.cfg.redact_secrets;
    let full = storage
        .get_event_detail(tool_event_id, 0, 64_000, true, |file, byte_offset, line| {
            ingest::read_raw_content_from_source(file, byte_offset, line, redact)
        })
        .unwrap();
    assert!(full.loaded_from_source);
    assert!(full.content.contains("OPENCODE_FIXTURE_TOOL_MIDDLE"));
    assert!(full.content.contains("[REDACTED_API_KEY]"));
    assert!(!full.content.contains("sk-proj-secret"));
    assert_eq!(full.source_agent, "opencode");

    // Mutating a part row in place (streaming text / tool completion) updates the indexed event.
    let updated_text = json!({
        "type": "text",
        "text": "수정된 응답 OPENCODE_FIXTURE_UPDATED"
    })
    .to_string();
    conn.execute(
        "UPDATE session_part
         SET time_updated = 1700000006000, data = ?1
         WHERE message_id = 'msg_text' AND ordinal = 0",
        params![updated_text],
    )
    .unwrap();
    conn.execute(
        "UPDATE session_message SET time_updated = 1700000006000 WHERE id = 'msg_text'",
        [],
    )
    .unwrap();
    drop(conn);

    let r2 = env.sync_all(&mut storage);
    assert_eq!(r2.files_synced, 1);
    assert_eq!(r2.events_inserted, 1);
    assert_eq!(r2.events_skipped, 4);
    assert!(search_ids(&storage, "OPENCODE_FIXTURE_ASSISTANT").is_empty());
    assert_eq!(search_ids(&storage, "OPENCODE_FIXTURE_UPDATED").len(), 1);
    assert_eq!(storage.stats().unwrap().event_count, 6);

    // Cursor fingerprint makes an unchanged resync a no-op.
    let r3 = env.sync_all(&mut storage);
    assert_eq!(r3.files_synced, 0);
    assert_eq!(r3.events_inserted, 0);

    // Updating a session's generated title, inserting an internal system instruction notice,
    // and deleting a part (e.g. /undo) updates title, ignores internal notice, and prunes orphans.
    let conn = Connection::open(env.opencode_db_path()).unwrap();
    conn.execute(
        "UPDATE session_v2 SET title = '자동 생성된 하위 세션 제목', time_updated = 1700000007000
         WHERE id = 'ses_child'",
        [],
    )
    .unwrap();
    let notice_data = json!({
        "metadata": {
            "notice": "instructions",
            "instructionSources": ["core/mcp-guidance"]
        },
        "text": "New MCP server instructions are available: OPENCODE_INTERNAL_NOTICE_NOISE"
    })
    .to_string();
    conn.execute(
        "INSERT INTO session_message (id, session_id, type, seq, time_created, time_updated, data)
         VALUES ('msg_sys_notice', 'ses_parent', 'system', 4, 1700000007100, 1700000007100, ?1)",
        params![notice_data],
    )
    .unwrap();
    conn.execute(
        "DELETE FROM session_part WHERE message_id = 'msg_text' AND ordinal = 0",
        [],
    )
    .unwrap();
    conn.execute(
        "UPDATE session_v2 SET time_updated = 1700000007200 WHERE id = 'ses_parent'",
        [],
    )
    .unwrap();
    drop(conn);

    let r4 = env.sync_all(&mut storage);
    assert_eq!(r4.files_synced, 2);

    let updated_sessions = storage
        .list_sessions(&ListSessionsQuery {
            source_agent: Some("opencode".into()),
            include_subagents: true,
            limit: 10,
            ..Default::default()
        })
        .unwrap();
    let updated_child = updated_sessions
        .iter()
        .find(|s| s.session_id == "ses_child")
        .unwrap();
    assert_eq!(
        updated_child.title.as_deref(),
        Some("자동 생성된 하위 세션 제목")
    );
    assert!(search_ids(&storage, "OPENCODE_INTERNAL_NOTICE_NOISE").is_empty());
    assert!(search_ids(&storage, "OPENCODE_FIXTURE_UPDATED").is_empty());
    assert_eq!(storage.stats().unwrap().event_count, 5);

    // FTS5 integrity check passes after updates and orphan pruning.
    storage
        .conn()
        .execute(
            "INSERT INTO events_fts(events_fts) VALUES('integrity-check')",
            [],
        )
        .unwrap();
}

#[test]
fn opencode_missing_database_is_a_noop() {
    let env = FixtureEnv::new();
    let mut storage = env.open_storage();
    let report = env.sync_all(&mut storage);
    assert_eq!(report.files_scanned, 0);
    assert_eq!(report.files_synced, 0);
    assert_eq!(report.events_inserted, 0);
}

#[test]
fn opencode_redacts_session_title_and_keeps_thinking_metadata_with_self_memory_tool() {
    let env = FixtureEnv::new();
    fs::create_dir_all(&env.opencode_home).unwrap();
    let conn = Connection::open(env.opencode_db_path()).unwrap();
    conn.execute_batch(
        r#"
        CREATE TABLE project (id TEXT PRIMARY KEY, worktree TEXT);
        CREATE TABLE session_v2 (id TEXT PRIMARY KEY, parent_id TEXT, project_id TEXT, directory TEXT, title TEXT, time_created INTEGER, time_updated INTEGER);
        CREATE TABLE session_message (id TEXT PRIMARY KEY, session_id TEXT, type TEXT, seq INTEGER, time_created INTEGER, time_updated INTEGER, data TEXT);
        CREATE TABLE session_part (id TEXT PRIMARY KEY, session_id TEXT, message_id TEXT, ordinal INTEGER, type TEXT, time_updated INTEGER, data TEXT);
        INSERT INTO session_v2 VALUES ('oc_meta', NULL, NULL, '/work/app', 'Debug sk-proj-abcdefghijklmnopqrstuvwxyz123456 token', 1700000000000, 1700000001000);
        INSERT INTO session_message VALUES ('m1', 'oc_meta', 'assistant', 0, 1700000000000, 1700000000000, '{"model":"anthropic/claude-4","tokens":{"input":150,"output":40}}');
        INSERT INTO session_part VALUES ('p0', 'oc_meta', 'm1', 0, 'reasoning', 1700000000000, '{"text":"Let me check memory first"}');
        INSERT INTO session_part VALUES ('p1', 'oc_meta', 'm1', 1, 'tool', 1700000000000, '{"name":"search_memory","state":{"input":{"query":"foo"},"output":"bar"}}');
        INSERT INTO session_part VALUES ('p2', 'oc_meta', 'm1', 2, 'tool', 1700000000000, '{"name":"cache_recall","state":{"input":{"k":"KEEP_CACHE_RECALL"},"output":"ok"}}');
        "#,
    )
    .unwrap();
    drop(conn);

    let mut storage = env.open_storage();
    env.sync_all(&mut storage);

    let sessions = storage
        .list_sessions(&ListSessionsQuery {
            source_agent: Some("opencode".into()),
            limit: 10,
            ..Default::default()
        })
        .unwrap();
    let title = sessions[0].title.as_deref().unwrap();
    assert!(!title.contains("sk-proj-abcdefghijklmnopqrstuvwxyz123456"));
    assert!(title.contains("[REDACTED_API_KEY]"));

    assert_eq!(search_ids(&storage, "KEEP_CACHE_RECALL").len(), 1);

    let conn2 = Connection::open(env.opencode_db_path()).unwrap();
    conn2
        .execute_batch(
            r#"
            INSERT INTO session_v2 VALUES ('oc_only_self', NULL, NULL, '/work/app', 'Only self', 1700000000000, 1700000002000);
            INSERT INTO session_message VALUES ('m2', 'oc_only_self', 'assistant', 0, 1700000000000, 1700000000000, '{"model":"anthropic/claude-4","tokens":{"input":99,"output":12}}');
            INSERT INTO session_part VALUES ('p20', 'oc_only_self', 'm2', 0, 'reasoning', 1700000000000, '{"text":"ONLY_SELF_THINKING"}');
            INSERT INTO session_part VALUES ('p21', 'oc_only_self', 'm2', 1, 'tool', 1700000000000, '{"name":"search_memory","state":{"input":{"query":"foo"},"output":"bar"}}');
            "#,
        )
        .unwrap();
    drop(conn2);

    env.sync_all(&mut storage);
    let hits = search_ids(&storage, "ONLY_SELF_THINKING");
    assert_eq!(hits.len(), 1);
    let detail = storage
        .get_event_detail(hits[0], 0, 8_000, false, |_, _, _| None)
        .unwrap();
    let meta = detail.metadata_json.as_deref().unwrap();
    assert!(meta.contains("anthropic/claude-4"));
    assert!(meta.contains("\"input_tokens\":99"));
}

#[test]
fn opencode_detects_same_millisecond_in_place_part_edit() {
    let env = FixtureEnv::new();
    let conn = seed_opencode_fixture(&env);
    let mut storage = env.open_storage();

    let r1 = env.sync_all(&mut storage);
    assert_eq!(r1.files_synced, 2);
    assert_eq!(search_ids(&storage, "OPENCODE_FIXTURE_ASSISTANT").len(), 1);

    // Update part content in place without bumping time_updated on any table.
    let updated_text = json!({
        "type": "text",
        "text": "SAME_MS_EDIT_OPENCODE_LONGER_PAYLOAD"
    })
    .to_string();
    conn.execute(
        "UPDATE session_part SET data = ?1 WHERE message_id = 'msg_text' AND ordinal = 0",
        params![updated_text],
    )
    .unwrap();
    drop(conn);

    let r2 = env.sync_all(&mut storage);
    assert_eq!(r2.files_synced, 1);
    assert!(search_ids(&storage, "OPENCODE_FIXTURE_ASSISTANT").is_empty());
    assert_eq!(
        search_ids(&storage, "SAME_MS_EDIT_OPENCODE_LONGER_PAYLOAD").len(),
        1
    );

    let r3 = env.sync_all(&mut storage);
    assert_eq!(r3.files_synced, 0);
}
