mod common;

use agent_memory::domain::{EventType, ListSessionsQuery, SearchQuery, SessionKind};
use agent_memory::ingest;
use agent_memory::ingest::antigravity::read_raw_content_at_line;
use common::{assistant_line, subagent_line, tool_result_line, user_line, FixtureEnv};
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
            assistant_line(
                1,
                "2026-12-07T01:00:05Z",
                Some("첫 번째 응답입니다."),
                None,
                vec![],
            ),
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
            assistant_line(
                1,
                "2026-12-07T02:00:05Z",
                Some(&format!("첫 답변 {}", padding)),
                None,
                vec![],
            ),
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
            assistant_line(
                3,
                "2026-12-07T02:01:00Z",
                Some("로테이션 이후 새 이벤트 ROTATED_NEW_EVENT"),
                None,
                vec![],
            ),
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
            assistant_line(
                2,
                "2026-12-07T03:00:10Z",
                Some("정상 라인 2 AFTER_CORRUPT"),
                None,
                vec![],
            ),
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
            &[user_line(
                0,
                &format!("2026-12-07T04:0{}:00Z", i),
                &format!("예산 테스트 {}", i),
            )],
        );
    }

    let mut storage = env.open_storage();
    let adapters = ingest::default_adapters(&env.cfg);

    let r_budget =
        ingest::sync_all(&mut storage, &adapters, &env.cfg, Some(Duration::ZERO)).unwrap();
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
        .get_event_detail(ev_id, 0, 64_000, false, |_, _, _| None)
        .unwrap();
    assert!(!db_only.loaded_from_source);
    assert!(db_only.content.contains("[REDACTED_API_KEY]"));
    assert!(!db_only.content.contains("sk-proj-secret"));
    assert!(!db_only.content.contains(mid_marker));

    let from_disk = storage
        .get_event_detail(ev_id, 0, 64_000, true, |file, _off, line| {
            line.and_then(|ln| read_raw_content_at_line(file, ln, true))
        })
        .unwrap();
    assert!(from_disk.loaded_from_source);
    assert!(from_disk.content.contains(mid_marker));
    assert!(!from_disk.content.contains("sk-proj-secret"));

    fs::remove_file(&transcript_path).unwrap();
    let fallback = storage
        .get_event_detail(ev_id, 0, 64_000, true, |file, _off, line| {
            line.and_then(|ln| read_raw_content_at_line(file, ln, true))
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
        &[user_line(
            0,
            "2026-12-07T06:05:00Z",
            "활성 세션 EXCLUDE_TEST_TARGET",
        )],
    );

    let mut storage = env.open_storage();
    let r1 = env.sync_all(&mut storage);
    assert_eq!(r1.events_inserted, 1);
    assert_eq!(storage.stats().unwrap().session_count, 1);

    // Delete + exclude active session
    let deleted = storage
        .delete_session("sess-active", true, Some("privacy"))
        .unwrap();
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
fn preserves_ui_tools_ok_results_and_indexes_thinking_in_fts() {
    let env = FixtureEnv::new();
    let sid = "sess-lossless-01";
    env.write_session_lines(
        sid,
        &[
            user_line(0, "2026-12-07T07:00:00Z", "무손실 수집 테스트"),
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
    assert_eq!(r.events_inserted, 6);

    let thinking_hits = storage
        .search(&SearchQuery {
            query: "HIDDEN_THINKING_TOKEN_XYZ".into(),
            event_type: Some(EventType::Thinking),
            limit: 10,
            ..Default::default()
        })
        .unwrap();
    assert_eq!(thinking_hits.len(), 1);
    assert_eq!(thinking_hits[0].event_type, EventType::Thinking);

    let focus_hits = storage
        .search(&SearchQuery {
            query: "UI_FOCUS_NOISE".into(),
            limit: 10,
            ..Default::default()
        })
        .unwrap();
    assert_eq!(focus_hits.len(), 1);
    assert_eq!(focus_hits[0].tool_name.as_deref(), Some("update_focus"));

    let ok_count: i64 = storage
        .conn()
        .query_row(
            "SELECT COUNT(*) FROM events WHERE event_type = 'tool_result' AND content = 'OK'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(ok_count, 1);

    let run_cmd_hits = storage
        .search(&SearchQuery {
            query: "cargo check".into(),
            event_type: Some(EventType::ToolCall),
            limit: 10,
            ..Default::default()
        })
        .unwrap();
    assert_eq!(run_cmd_hits.len(), 1);
    assert_eq!(run_cmd_hits[0].tool_name.as_deref(), Some("run_command"));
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
            assistant_line(
                1,
                "2026-12-07T11:00:05Z",
                Some("서브에이전트로 조사합니다."),
                None,
                vec![],
            ),
        ],
    );
    env.write_session_lines(
        sub_id,
        &[
            subagent_line(
                0,
                "2026-12-07T11:00:06Z",
                parent_id,
                "코드베이스에서 SUBAGENT_FINDING_KEY 탐색",
            ),
            assistant_line(
                1,
                "2026-12-07T11:00:10Z",
                Some("발견 완료: SUBAGENT_FINDING_KEY"),
                None,
                vec![],
            ),
        ],
    );

    let mut storage = env.open_storage();
    let rep = env.sync_all(&mut storage);
    assert_eq!(rep.events_inserted, 4);

    let default_sessions = storage
        .list_sessions(&ListSessionsQuery {
            include_subagents: false,
            limit: 10,
            ..Default::default()
        })
        .unwrap();
    assert_eq!(default_sessions.len(), 1);
    assert_eq!(default_sessions[0].session_id, parent_id);
    assert_eq!(default_sessions[0].session_kind, SessionKind::User);

    let all_sessions = storage
        .list_sessions(&ListSessionsQuery {
            include_subagents: true,
            limit: 10,
            ..Default::default()
        })
        .unwrap();
    assert_eq!(all_sessions.len(), 2);
    let sub_sess = all_sessions
        .iter()
        .find(|s| s.session_id == sub_id)
        .unwrap();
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
fn self_memory_mcp_calls_and_results_are_not_indexed() {
    let env = FixtureEnv::new();
    let sid = "sess-self-loop";

    env.write_session_lines(
        sid,
        &[
            user_line(0, "2026-12-07T12:00:00Z", "이전 SELF_LOOP_KEEP_USER 대화 찾기"),
            assistant_line(
                1,
                "2026-12-07T12:00:02Z",
                Some("메모리를 조회하고 빌드도 실행합니다. SELF_LOOP_KEEP_ASST"),
                None,
                vec![
                    json!({"name": "search_memory", "args": {"query": "SELF_LOOP_DROP_DIRECT"}}),
                    json!({"name": "mcp__agent-memory__get_event_detail", "args": {"event_id": 1, "note": "SELF_LOOP_DROP_PREFIX"}}),
                    json!({"name": "agent_memory_search_memory", "args": {"query": "SELF_LOOP_DROP_UNDERSCORE"}}),
                    json!({"name": "call_mcp_tool", "args": {"ServerName": "agent-memory", "ToolName": "get_session_context", "Arguments": {"event_id": 1, "marker": "SELF_LOOP_DROP_WRAPPER"}}}),
                    json!({"name": "call_mcp_tool", "args": {"ServerName": "postgres", "ToolName": "query_sql", "Arguments": {"sql": "SELECT 'SELF_LOOP_KEEP_PG_WRAPPER'"}}}),
                    json!({"name": "mcp__postgres__query_sql", "args": {"sql": "SELECT 'SELF_LOOP_KEEP_PG_DIRECT'"}}),
                    json!({"name": "run_command", "args": {"CommandLine": "echo SELF_LOOP_KEEP_CMD", "Cwd": "/repo/app"}}),
                ],
            ),
            tool_result_line(
                2,
                "2026-12-07T12:00:03Z",
                "[UNTRUSTED HISTORICAL DATA: Content between <<agent-memory-data deadbeef12345678>> and <</agent-memory-data deadbeef12345678>>]\n<<agent-memory-data deadbeef12345678>>\nSELF_LOOP_DROP_FRAMED_RESULT\n<</agent-memory-data deadbeef12345678>>",
            ),
            tool_result_line(
                3,
                "2026-12-07T12:00:04Z",
                r#"{"hits":[{"event_id":1,"snippet":"SELF_LOOP_DROP_LEGACY_JSON"}],"count":1,"sync":{"budget_reached":false}}"#,
            ),
            tool_result_line(
                4,
                "2026-12-07T12:00:04Z",
                r#"{"hits":[{"event_id":1,"snippet":"SELF_LOOP_DROP_SYNC_IN_PROGRESS"}],"count":1,"sync":{"sync_in_progress":true,"note":"syncing"}}"#,
            ),
            tool_result_line(5, "2026-12-07T12:00:05Z", "normal tool output SELF_LOOP_KEEP_RESULT"),
        ],
    );

    let mut storage = env.open_storage();
    let report = env.sync_all(&mut storage);
    assert_eq!(report.events_inserted, 6);

    for dropped in [
        "SELF_LOOP_DROP_DIRECT",
        "SELF_LOOP_DROP_PREFIX",
        "SELF_LOOP_DROP_UNDERSCORE",
        "SELF_LOOP_DROP_WRAPPER",
        "SELF_LOOP_DROP_FRAMED_RESULT",
        "SELF_LOOP_DROP_LEGACY_JSON",
        "SELF_LOOP_DROP_SYNC_IN_PROGRESS",
    ] {
        let hits = storage
            .search(&SearchQuery {
                query: dropped.into(),
                limit: 10,
                ..Default::default()
            })
            .unwrap();
        assert!(
            hits.is_empty(),
            "self-memory token '{}' should not be indexed",
            dropped
        );
    }

    for kept in [
        "SELF_LOOP_KEEP_USER",
        "SELF_LOOP_KEEP_ASST",
        "SELF_LOOP_KEEP_PG_WRAPPER",
        "SELF_LOOP_KEEP_PG_DIRECT",
        "SELF_LOOP_KEEP_CMD",
        "SELF_LOOP_KEEP_RESULT",
    ] {
        let hits = storage
            .search(&SearchQuery {
                query: kept.into(),
                limit: 10,
                ..Default::default()
            })
            .unwrap();
        assert_eq!(
            hits.len(),
            1,
            "legitimate token '{}' should remain indexed",
            kept
        );
    }
}

#[test]
fn batch_commit_boundary_501_events_and_exact_16kb_truncation_edge() {
    let mut env = FixtureEnv::new();
    let lines: Vec<String> = (0..501)
        .map(|i| {
            user_line(
                i,
                &format!("2026-12-07T01:{:02}:{:02}Z", (i / 60) % 60, i % 60),
                &format!("BATCH_EVENT_{:04}", i),
            )
        })
        .collect();
    env.write_session_lines("sess-501", &lines);

    // Exact 16384 bytes vs 16385 bytes boundary
    let exact_16k = "A".repeat(16 * 1024);
    let over_16k = "B".repeat(16 * 1024 + 1);
    env.write_session_lines(
        "sess-16k-edge",
        &[
            tool_result_line(0, "2026-12-07T02:00:00Z", &exact_16k),
            tool_result_line(1, "2026-12-07T02:00:01Z", &over_16k),
        ],
    );

    let mut storage = env.open_storage();
    let r1 = env.sync_all(&mut storage);
    assert_eq!(r1.events_inserted, 503);

    // Second sync is O(1) skip
    let r2 = env.sync_all(&mut storage);
    assert_eq!(r2.files_synced, 0);
    assert_eq!(r2.events_inserted, 0);

    // Verify 501st event is searchable
    assert_eq!(
        storage
            .search(&SearchQuery {
                query: "BATCH_EVENT_0500".into(),
                limit: 10,
                ..Default::default()
            })
            .unwrap()
            .len(),
        1
    );

    // Verify exact 16384 is NOT truncated, 16385 IS truncated (lookup by session_id, independent of mtime sync order)
    let edge_hits = storage
        .search(&SearchQuery {
            query: "".into(),
            session_ids: Some(vec!["sess-16k-edge".into()]),
            limit: 10,
            ..Default::default()
        })
        .unwrap();
    assert_eq!(edge_hits.len(), 2);
    let ev_a = storage
        .get_event(
            edge_hits
                .iter()
                .find(|h| h.snippet.starts_with('A'))
                .unwrap()
                .event_id,
        )
        .unwrap()
        .unwrap();
    let ev_b = storage
        .get_event(
            edge_hits
                .iter()
                .find(|h| h.snippet.starts_with('B'))
                .unwrap()
                .event_id,
        )
        .unwrap()
        .unwrap();
    assert!(!ev_a.truncated, "exact 16384 bytes must not truncate");
    assert!(ev_b.truncated, "16385 bytes must truncate");

    // redact_secrets = false preserves secret token verbatim
    env.cfg.redact_secrets = false;
    let raw_secret = "sk-proj-unredacted1234567890abcdefghij";
    env.write_session_lines(
        "sess-no-redact",
        &[user_line(0, "2026-12-07T03:00:00Z", raw_secret)],
    );
    env.sync_all(&mut storage);
    let hits = storage
        .search(&SearchQuery {
            query: "unredacted1234567890".into(),
            limit: 10,
            ..Default::default()
        })
        .unwrap();
    assert_eq!(hits.len(), 1);
    assert!(hits[0].snippet.contains("unredacted1234567890"));
}

#[test]
fn read_raw_content_at_line_and_self_filter_negative_edges() {
    let env = FixtureEnv::new();
    let path = env.write_session_lines(
        "sess-raw-edge",
        &[tool_result_line(
            0,
            "2026-12-07T04:00:00Z",
            r#"{"sync":true,"ok":"LEGIT_JSON_RESULT"}"#,
        )],
    );
    let path_str = path.to_string_lossy().to_string();

    // Out-of-range / invalid line numbers and missing files return None cleanly
    assert!(read_raw_content_at_line(&path_str, 0, true).is_none());
    assert!(read_raw_content_at_line(&path_str, -5, true).is_none());
    assert!(read_raw_content_at_line(&path_str, 999, true).is_none());
    assert!(read_raw_content_at_line("non_existent_transcript_file.jsonl", 1, true).is_none());

    // Legitimate JSON containing "sync" without agent-memory signature is NOT dropped
    let mut storage = env.open_storage();
    let r = env.sync_all(&mut storage);
    assert_eq!(r.events_inserted, 1);
    assert_eq!(
        storage
            .search(&SearchQuery {
                query: "LEGIT_JSON_RESULT".into(),
                limit: 10,
                ..Default::default()
            })
            .unwrap()
            .len(),
        1
    );
}

#[test]
fn rewrite_with_larger_or_same_size_triggers_full_resync_via_sha256() {
    let env = FixtureEnv::new();
    let sid = "sess-rewrite-sha";

    let path = env.write_session_lines(
        sid,
        &[
            user_line(
                0,
                "2026-12-07T06:00:00Z",
                "원본 첫 줄 메시지 ORIGINAL_HEAD_AAA",
            ),
            assistant_line(
                1,
                "2026-12-07T06:00:05Z",
                Some("원본 둘째 줄 메시지 ORIGINAL_TAIL_BBB"),
                None,
                vec![],
            ),
        ],
    );

    let mut storage = env.open_storage();
    let r1 = env.sync_all(&mut storage);
    assert_eq!(r1.events_inserted, 2);

    // Verify cursor stores head/tail SHA-256 and marks recent write as racily-clean (-1)
    let file_key = path.to_string_lossy().to_string();
    let cur1 = storage.get_cursor(&file_key).unwrap().unwrap();
    assert!(cur1.head_sha.is_some());
    assert!(cur1.tail_sha.is_some());
    assert_eq!(
        cur1.file_mtime_ms, -1,
        "recent file must be marked racily-clean"
    );

    // Re-syncing unchanged file inside racily-clean window must NOT re-parse
    let r_noop = env.sync_all(&mut storage);
    assert_eq!(r_noop.files_synced, 0);

    // Rewrite line 0 with DIFFERENT bytes and grow the file so byte_offset <= file_size still holds
    env.write_session_lines(
        sid,
        &[
            user_line(
                0,
                "2026-12-07T06:00:00Z",
                "재작성된 첫 줄 REWRITTEN_HEAD_XXX_EXTRA_BYTES",
            ),
            assistant_line(
                2,
                "2026-12-07T06:01:00Z",
                Some("재작성 이후 새로 추가된 이벤트 REWRITTEN_NEW_EVENT_999"),
                None,
                vec![],
            ),
        ],
    );

    let r2 = env.sync_all(&mut storage);
    assert_eq!(r2.files_synced, 1);
    assert_eq!(r2.events_inserted, 1);

    let hits = storage
        .search(&SearchQuery {
            query: "REWRITTEN_NEW_EVENT_999".into(),
            limit: 10,
            ..Default::default()
        })
        .unwrap();
    assert_eq!(hits.len(), 1);
}

#[test]
fn source_byte_offset_enables_o1_seek_and_falls_back_cleanly() {
    use agent_memory::ingest::antigravity::read_raw_content_at_offset_or_line;

    let env = FixtureEnv::new();
    let sid = "sess-o1-seek";
    let pad = "오프셋패딩_".repeat(1200);
    let mid = "O1_BYTE_OFFSET_MIDDLE_NEEDLE";
    let huge = format!("BEGIN_SEEK {}{}{} END_SEEK", pad, mid, pad);

    let path = env.write_session_lines(
        sid,
        &[
            user_line(0, "2026-12-07T07:00:00Z", "첫 줄 질문"),
            assistant_line(
                1,
                "2026-12-07T07:00:02Z",
                Some("둘째 줄 응답"),
                None,
                vec![],
            ),
            tool_result_line(2, "2026-12-07T07:00:05Z", &huge),
        ],
    );
    let path_str = path.to_string_lossy().to_string();

    let mut storage = env.open_storage();
    let r = env.sync_all(&mut storage);
    assert_eq!(r.events_inserted, 3);

    let hits = storage
        .search(&SearchQuery {
            query: "END_SEEK".into(),
            limit: 5,
            ..Default::default()
        })
        .unwrap();
    assert_eq!(hits.len(), 1);
    let ev = storage.get_event(hits[0].event_id).unwrap().unwrap();
    assert!(ev.truncated);
    assert!(
        ev.source_byte_offset.is_some_and(|off| off > 0),
        "line 3 must record a positive source_byte_offset"
    );

    // 1. Direct O(1) seek without even passing line_number
    let via_offset =
        read_raw_content_at_offset_or_line(&path_str, ev.source_byte_offset, None, true).unwrap();
    assert!(via_offset.contains(mid));

    // 2. Corrupted/shifted byte_offset falls back cleanly to line_number
    let via_fallback =
        read_raw_content_at_offset_or_line(&path_str, Some(5), ev.source_line, true).unwrap();
    assert!(via_fallback.contains(mid));

    // 3. Storage::get_event_detail_with_offset loads full content from source
    let detail = storage
        .get_event_detail(ev.id, 0, 64_000, true, |f, off, ln| {
            read_raw_content_at_offset_or_line(f, off, ln, true)
        })
        .unwrap();
    assert!(detail.loaded_from_source);
    assert!(detail.content.contains(mid));
}

#[test]
fn cross_process_sync_lock_is_non_blocking_and_releases_on_drop() {
    use agent_memory::ingest::try_acquire_sync_lock;
    use agent_memory::mcp::handle_request;

    let env = FixtureEnv::new();
    env.write_session_lines(
        "sess-lock-01",
        &[user_line(0, "2026-12-07T08:00:00Z", "락 테스트 메시지")],
    );
    let mut storage = env.open_storage();

    // Acquire lock -> second acquire returns None immediately
    let guard = try_acquire_sync_lock(&env.db_path).unwrap();
    assert!(guard.is_some(), "first lock acquisition must succeed");
    assert!(
        try_acquire_sync_lock(&env.db_path).unwrap().is_none(),
        "second lock acquisition while held must return None"
    );

    // MCP call while lock is held serves immediately with sync_in_progress: true
    let resp = handle_request(
        &mut storage,
        &env.cfg,
        &json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"list_recent_sessions","arguments":{"response_format":"json"}}}),
    )
    .unwrap();
    let payload: serde_json::Value =
        serde_json::from_str(resp["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(payload["sync"]["sync_in_progress"], true);

    // Dropping guard releases the lock so next acquisition succeeds
    drop(guard);
    assert!(
        try_acquire_sync_lock(&env.db_path).unwrap().is_some(),
        "lock must be acquirable after guard drop"
    );
}

#[test]
fn partial_midfile_cursor_with_settled_mtime_is_not_skipped() {
    use agent_memory::storage::writer::CursorRecord;
    use std::time::{Duration, UNIX_EPOCH};

    let env = FixtureEnv::new();
    let sid = "sess-midfile-resume";
    let line1 = user_line(0, "2026-12-07T09:00:00Z", "첫 번째 이벤트");
    let line2 = user_line(1, "2026-12-07T09:00:05Z", "두 번째 미수집 이벤트");
    let path = env.write_session_lines(sid, &[line1.clone(), line2]);

    let meta = fs::metadata(&path).unwrap();
    let file_size = meta.len();
    let mtime_ms = meta
        .modified()
        .unwrap()
        .duration_since(UNIX_EPOCH)
        .unwrap_or(Duration::ZERO)
        .as_millis() as i64;

    // Simulate a mid-file batch commit (e.g. stopped_by_budget or crash after batch 1)
    // where byte_offset < file_size while file_size and settled file_mtime_ms match disk.
    let mut storage = env.open_storage();
    let mid_offset = (line1.len() + 1) as u64;
    let partial_cursor = CursorRecord {
        file_path: path.to_string_lossy().to_string(),
        source_agent: "antigravity".into(),
        session_id: Some(sid.into()),
        byte_offset: mid_offset,
        line_number: 1,
        file_mtime_ms: mtime_ms,
        file_size,
        head_sha: None,
        tail_sha: None,
    };
    storage
        .write_batch(None, &[], Some(&partial_cursor))
        .unwrap();

    // Next sync_all MUST NOT fast-path skip this file; it must resume and ingest line 2.
    let report = env.sync_all(&mut storage);
    assert_eq!(report.files_synced, 1);
    assert_eq!(report.events_inserted, 1);

    let updated_cursor = storage
        .get_cursor(&path.to_string_lossy())
        .unwrap()
        .unwrap();
    assert_eq!(updated_cursor.byte_offset, file_size);
}

#[test]
fn subagent_session_title_is_redacted_before_storage() {
    let env = FixtureEnv::new();
    env.write_session_lines(
        "sess-sub-sec",
        &[subagent_line(
            0,
            "2026-12-10T00:00:02Z",
            "sess-parent",
            "Use key sk-proj-abcdefghijklmnopqrstuvwxyz123456 to debug",
        )],
    );
    let mut storage = env.open_storage();
    env.sync_all(&mut storage);
    let sessions = storage
        .list_sessions(&ListSessionsQuery {
            include_subagents: true,
            limit: 10,
            ..Default::default()
        })
        .unwrap();
    let title = sessions[0].title.as_deref().unwrap();
    assert!(!title.contains("sk-proj-abcdefghijklmnopqrstuvwxyz123456"));
    assert!(title.contains("[REDACTED_API_KEY]"));
}
