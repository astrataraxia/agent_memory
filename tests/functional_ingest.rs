mod common;

use agent_memory::domain::{SearchQuery, SessionKind};
use agent_memory::ingest;
use agent_memory::ingest::antigravity::read_raw_content_at_line;
use agent_memory::storage::Storage;
use common::{assistant_line, subagent_line, tool_result_line, user_line, FixtureEnv};
use rusqlite::Connection;
use serde_json::json;
use std::fs;
use std::time::Duration;

#[test]
fn incremental_append_and_partial_line_recovery() {
    let env = FixtureEnv::new();
    let sid = "sess-inc-01";
    env.write_session_lines(
        sid,
        &[
            user_line(0, "2026-12-07T01:00:00Z", "초기 대화 시작합니다"),
            assistant_line(1, "2026-12-07T01:00:05Z", Some("첫 번째 응답입니다."), None, vec![]),
        ],
    );

    let mut storage = env.open_storage();
    let r1 = env.sync_all(&mut storage);
    assert_eq!(r1.files_synced, 1);
    assert_eq!(r1.events_inserted, 2);

    // Append an incomplete JSON line (no trailing newline, simulating active write by agent)
    let full_third = assistant_line(
        2,
        "2026-12-07T01:00:10Z",
        Some("지연 완료된 세 번째 응답 키워드: PARTIAL_RECOVERY_OK"),
        None,
        vec![],
    );
    let split_at = full_third.len() / 2;
    env.append_raw_bytes(sid, &full_third.as_bytes()[..split_at]);

    let r2 = env.sync_all(&mut storage);
    assert_eq!(r2.events_inserted, 0);

    // Complete the line with the remaining bytes + newline
    env.append_raw_bytes(sid, &full_third.as_bytes()[split_at..]);
    env.append_raw_bytes(sid, b"\n");

    let r3 = env.sync_all(&mut storage);
    assert_eq!(r3.events_inserted, 1);
    assert_eq!(r3.events_skipped, 0);

    let hits = storage
        .search(&SearchQuery {
            query: "PARTIAL_RECOVERY_OK".into(),
            limit: 10,
            ..Default::default()
        })
        .unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(storage.stats().unwrap().event_count, 3);
}

#[test]
fn file_shrink_rotation_resyncs_safely_without_duplicates() {
    let env = FixtureEnv::new();
    let sid = "sess-shrink-01";
    let padding = "장문패딩텍스트_".repeat(80);

    env.write_session_lines(
        sid,
        &[
            user_line(0, "2026-12-07T02:00:00Z", &format!("첫 질문 {}", padding)),
            assistant_line(1, "2026-12-07T02:00:05Z", Some(&format!("첫 답변 {}", padding)), None, vec![]),
            tool_result_line(2, "2026-12-07T02:00:10Z", &format!("도구 출력 {}", padding)),
        ],
    );

    let mut storage = env.open_storage();
    let r1 = env.sync_all(&mut storage);
    assert_eq!(r1.events_inserted, 3);

    // Overwrite file with a strictly smaller file containing 2 existing steps + 1 brand new step
    env.write_session_lines(
        sid,
        &[
            user_line(0, "2026-12-07T02:00:00Z", &format!("첫 질문 {}", padding)),
            assistant_line(1, "2026-12-07T02:00:05Z", Some("짧은 답변"), None, vec![]),
            assistant_line(3, "2026-12-07T02:01:00Z", Some("로테이션 이후 새 이벤트 ROTATED_NEW_EVENT"), None, vec![]),
        ],
    );

    let r2 = env.sync_all(&mut storage);
    assert_eq!(r2.files_synced, 1);
    assert_eq!(r2.events_inserted, 1);
    assert!(r2.events_skipped >= 2);

    let hits = storage
        .search(&SearchQuery {
            query: "ROTATED_NEW_EVENT".into(),
            limit: 10,
            ..Default::default()
        })
        .unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(storage.stats().unwrap().event_count, 4);
}

#[test]
fn corrupt_completed_line_is_skipped_without_blocking_following_lines() {
    let env = FixtureEnv::new();
    let sid = "sess-corrupt-01";
    env.write_session_lines(
        sid,
        &[
            user_line(0, "2026-12-07T03:00:00Z", "정상 라인 1 BEFORE_CORRUPT"),
            "{corrupt_json_line: [missing_quote".to_string(),
            assistant_line(2, "2026-12-07T03:00:10Z", Some("정상 라인 2 AFTER_CORRUPT"), None, vec![]),
        ],
    );

    let mut storage = env.open_storage();
    let r = env.sync_all(&mut storage);
    assert_eq!(r.events_inserted, 2);

    let hits = storage
        .search(&SearchQuery {
            query: "AFTER_CORRUPT".into(),
            limit: 10,
            ..Default::default()
        })
        .unwrap();
    assert_eq!(hits.len(), 1);
}

#[test]
fn time_budget_sync_stops_cleanly_and_resumes() {
    let env = FixtureEnv::new();
    for i in 1..=3 {
        let sid = format!("sess-budget-{}", i);
        env.write_session_lines(
            &sid,
            &[user_line(0, &format!("2026-12-07T04:0{}:00Z", i), &format!("예산 테스트 {}", i))],
        );
    }

    let mut storage = env.open_storage();
    let adapters = ingest::default_adapters(&env.cfg);

    let r_budget = ingest::sync_all(&mut storage, &adapters, &env.cfg, Some(Duration::ZERO)).unwrap();
    assert!(r_budget.budget_reached);
    assert_eq!(r_budget.files_scanned, 3);
    assert_eq!(r_budget.remaining_files, 3);
    assert_eq!(r_budget.events_inserted, 0);

    let r_full = ingest::sync_all(&mut storage, &adapters, &env.cfg, None).unwrap();
    assert!(!r_full.budget_reached);
    assert_eq!(r_full.remaining_files, 0);
    assert_eq!(r_full.files_synced, 3);
    assert_eq!(r_full.events_inserted, 3);
}

#[test]
fn oversized_16kb_truncation_redaction_and_deleted_source_fallback() {
    let env = FixtureEnv::new();
    let sid = "sess-huge-01";

    let head = "HEAD_ERR sk-proj-secret1234567890abcdefghijklmnop ";
    let mid_pad = "중간로그패딩데이터_".repeat(600);
    let mid_marker = "UNIQUE_MIDDLE_NEEDLE_999";
    let tail = " FINAL_TAIL_EXIT_CODE_42";
    let huge_body = format!("{}{}{}{}{}", head, mid_pad, mid_marker, mid_pad, tail);

    let transcript_path = env.write_session_lines(
        sid,
        &[
            user_line(0, "2026-12-07T05:00:00Z", "대용량 빌드 실행"),
            tool_result_line(1, "2026-12-07T05:00:05Z", &huge_body),
        ],
    );

    let mut storage = env.open_storage();
    let r = env.sync_all(&mut storage);
    assert_eq!(r.events_inserted, 2);

    let hits = storage
        .search(&SearchQuery {
            query: "FINAL_TAIL_EXIT_CODE_42".into(),
            limit: 10,
            ..Default::default()
        })
        .unwrap();
    assert_eq!(hits.len(), 1);
    assert!(hits[0].truncated);

    let ev_id = hits[0].event_id;
    let db_only = storage
        .get_event_detail(ev_id, 0, 64_000, false, |_, _| None)
        .unwrap();
    assert!(!db_only.loaded_from_source);
    assert!(db_only.content.contains("[REDACTED_API_KEY]"));
    assert!(!db_only.content.contains("sk-proj-secret"));
    assert!(!db_only.content.contains(mid_marker));

    // Full read from original transcript file retrieves middle needle (still redacted)
    let from_disk = storage
        .get_event_detail(ev_id, 0, 64_000, true, |file, line| {
            read_raw_content_at_line(file, line, true)
        })
        .unwrap();
    assert!(from_disk.loaded_from_source);
    assert!(from_disk.content.contains(mid_marker));
    assert!(!from_disk.content.contains("sk-proj-secret"));

    // Delete original file on disk -> full=true gracefully falls back to DB Head+Tail
    fs::remove_file(&transcript_path).unwrap();
    let fallback = storage
        .get_event_detail(ev_id, 0, 64_000, true, |file, line| {
            read_raw_content_at_line(file, line, true)
        })
        .unwrap();
    assert!(!fallback.loaded_from_source);
    assert!(fallback.content.contains("FINAL_TAIL_EXIT_CODE_42"));
    assert!(!fallback.content.contains(mid_marker));
}

#[test]
fn session_exclusion_via_config_and_db_plus_unexclude() {
    let mut env = FixtureEnv::new();
    env.cfg.exclude_sessions.insert("sess-cfg-excluded".into());

    env.write_session_lines(
        "sess-cfg-excluded",
        &[user_line(0, "2026-12-07T06:00:00Z", "설정 제외 세션")],
    );
    env.write_session_lines(
        "sess-active",
        &[user_line(0, "2026-12-07T06:05:00Z", "활성 세션 EXCLUDE_TEST_TARGET")],
    );

    let mut storage = env.open_storage();
    let r1 = env.sync_all(&mut storage);
    assert_eq!(r1.events_inserted, 1);
    assert_eq!(storage.stats().unwrap().session_count, 1);

    // Delete + exclude active session
    let deleted = storage.delete_session("sess-active", true, Some("privacy")).unwrap();
    assert_eq!(deleted, 1);
    assert_eq!(storage.stats().unwrap().excluded_session_count, 1);

    // Re-syncing does not bring it back
    let r2 = env.sync_all(&mut storage);
    assert_eq!(r2.events_inserted, 0);

    // Unexclude -> next sync restores it
    assert!(storage.unexclude_session("sess-active").unwrap());
    let r3 = env.sync_all(&mut storage);
    assert_eq!(r3.events_inserted, 1);
    assert_eq!(storage.stats().unwrap().session_count, 1);
}

#[test]
fn ui_only_noise_filtered_and_thinking_excluded_from_fts() {
    let env = FixtureEnv::new();
    let sid = "sess-noise-01";
    env.write_session_lines(
        sid,
        &[
            user_line(0, "2026-12-07T07:00:00Z", "노이즈 필터링 테스트"),
            assistant_line(
                1,
                "2026-12-07T07:00:05Z",
                None,
                Some("HIDDEN_THINKING_TOKEN_XYZ"),
                vec![
                    json!({"name": "update_focus", "args": {"focus": "UI_FOCUS_NOISE"}}),
                    json!({"name": "update_steps", "args": {"steps": []}}),
                    json!({"name": "run_command", "args": {"CommandLine": "cargo check", "Cwd": "/repo/app"}}),
                ],
            ),
            tool_result_line(2, "2026-12-07T07:00:06Z", "OK"),
        ],
    );

    let mut storage = env.open_storage();
    let r = env.sync_all(&mut storage);
    assert_eq!(r.events_inserted, 2); // user message + run_command tool_call

    for noise in ["HIDDEN_THINKING_TOKEN_XYZ", "UI_FOCUS_NOISE"] {
        let hits = storage
            .search(&SearchQuery {
                query: noise.into(),
                limit: 10,
                ..Default::default()
            })
            .unwrap();
        assert!(hits.is_empty(), "noise '{}' should not be indexed", noise);
    }

    let detail = storage
        .get_event_detail(2, 0, 8000, false, |_, _| None)
        .unwrap();
    assert!(detail
        .metadata_json
        .as_deref()
        .unwrap()
        .contains("HIDDEN_THINKING_TOKEN_XYZ"));
}

#[test]
fn subagent_session_linked_to_parent_and_hidden_from_default_sessions() {
    let env = FixtureEnv::new();
    let parent_id = "parent-uuid-1111";
    let sub_id = "sub-uuid-2222";

    env.write_session_lines(
        parent_id,
        &[
            user_line(0, "2026-12-07T11:00:00Z", "메인 사용자 질문입니다"),
            assistant_line(1, "2026-12-07T11:00:05Z", Some("서브에이전트로 조사합니다."), None, vec![]),
        ],
    );
    env.write_session_lines(
        sub_id,
        &[
            subagent_line(0, "2026-12-07T11:00:06Z", parent_id, "코드베이스에서 SUBAGENT_FINDING_KEY 탐색"),
            assistant_line(1, "2026-12-07T11:00:10Z", Some("발견 완료: SUBAGENT_FINDING_KEY"), None, vec![]),
        ],
    );

    let mut storage = env.open_storage();
    let rep = env.sync_all(&mut storage);
    assert_eq!(rep.events_inserted, 4);

    let default_sessions = storage.list_recent_sessions(None, None, false, 10).unwrap();
    assert_eq!(default_sessions.len(), 1);
    assert_eq!(default_sessions[0].session_id, parent_id);
    assert_eq!(default_sessions[0].session_kind, SessionKind::User);

    let all_sessions = storage.list_recent_sessions(None, None, true, 10).unwrap();
    assert_eq!(all_sessions.len(), 2);
    let sub_sess = all_sessions.iter().find(|s| s.session_id == sub_id).unwrap();
    assert_eq!(sub_sess.session_kind, SessionKind::Subagent);
    assert_eq!(sub_sess.parent_session_id.as_deref(), Some(parent_id));
    assert!(sub_sess
        .title
        .as_deref()
        .unwrap()
        .starts_with("[subagent] "));

    let hits = storage
        .search(&SearchQuery {
            query: "SUBAGENT_FINDING_KEY".into(),
            limit: 10,
            ..Default::default()
        })
        .unwrap();
    assert_eq!(hits.len(), 2);
    assert_eq!(hits[0].session_kind, SessionKind::Subagent);
    assert_eq!(hits[0].parent_session_id.as_deref(), Some(parent_id));

    // Excluding subagents in search hides them cleanly
    let user_only_hits = storage
        .search(&SearchQuery {
            query: "SUBAGENT_FINDING_KEY".into(),
            include_subagents: false,
            limit: 10,
            ..Default::default()
        })
        .unwrap();
    assert!(user_only_hits.is_empty());
}

#[test]
fn schema_v1_to_v2_migration_preserves_existing_data() {
    let env = FixtureEnv::new();

    // Manually construct a v1 SQLite database
    {
        let conn = Connection::open(&env.db_path).unwrap();
        conn.execute_batch(
            "
            CREATE TABLE sessions (
                session_id    TEXT PRIMARY KEY,
                source_agent  TEXT NOT NULL,
                project_path  TEXT,
                title         TEXT,
                started_at    TEXT NOT NULL,
                updated_at    TEXT NOT NULL
            );
            CREATE TABLE events (
                id            INTEGER PRIMARY KEY AUTOINCREMENT,
                session_id    TEXT NOT NULL REFERENCES sessions(session_id) ON DELETE CASCADE,
                external_id   TEXT NOT NULL UNIQUE,
                seq           INTEGER NOT NULL,
                timestamp     TEXT NOT NULL,
                role          TEXT NOT NULL,
                event_type    TEXT NOT NULL,
                tool_name     TEXT,
                content       TEXT NOT NULL,
                content_size  INTEGER NOT NULL,
                truncated     INTEGER NOT NULL DEFAULT 0,
                source_file   TEXT,
                source_line   INTEGER,
                metadata_json TEXT
            );
            CREATE VIRTUAL TABLE events_fts USING fts5(content, content='events', content_rowid='id', tokenize='trigram');
            CREATE TABLE ingest_cursors (
                file_path     TEXT PRIMARY KEY,
                source_agent  TEXT NOT NULL,
                session_id    TEXT,
                byte_offset   INTEGER NOT NULL,
                line_number   INTEGER NOT NULL,
                file_mtime_ms INTEGER NOT NULL,
                file_size     INTEGER NOT NULL,
                updated_at    TEXT NOT NULL
            );
            CREATE TABLE excluded_sessions (
                session_id    TEXT PRIMARY KEY,
                reason        TEXT,
                excluded_at   TEXT NOT NULL
            );
            INSERT INTO sessions VALUES ('v1-sess', 'antigravity', 'C:/old/proj', '기존 V1 세션', '2026-12-01T00:00:00Z', '2026-12-01T00:00:00Z');
            INSERT INTO events (session_id, external_id, seq, timestamp, role, event_type, content, content_size)
                VALUES ('v1-sess', 'v1:0', 0, '2026-12-01T00:00:00Z', 'user', 'message', '기존 V1 데이터 보존 테스트', 30);
            INSERT INTO events_fts(rowid, content) VALUES (1, '기존 V1 데이터 보존 테스트');
            PRAGMA user_version = 1;
            ",
        )
        .unwrap();
    }

    // Opening with Storage::open upgrades v1 -> v2 in place without losing data
    let storage = Storage::open(&env.db_path).unwrap();
    let ver: i32 = storage
        .conn()
        .query_row("PRAGMA user_version", [], |r| r.get(0))
        .unwrap();
    assert_eq!(ver, 2);

    let sessions = storage.list_recent_sessions(None, None, false, 10).unwrap();
    assert_eq!(sessions.len(), 1);
    assert_eq!(sessions[0].session_kind, SessionKind::User);
    assert_eq!(sessions[0].title.as_deref(), Some("기존 V1 세션"));

    let hits = storage
        .search(&SearchQuery {
            query: "데이터 보존".into(),
            limit: 10,
            ..Default::default()
        })
        .unwrap();
    assert_eq!(hits.len(), 1);
}
