mod common;

use agent_memory::domain::{EventType, Role, SearchQuery, SortOrder};
use common::{assistant_line, tool_result_line, user_line, FixtureEnv};
use serde_json::json;

#[test]
fn korean_particles_short_tokens_hybrid_and_quoted_phrases() {
    let env = FixtureEnv::new();
    env.write_session_lines(
        "sess-kor-01",
        &[
            user_line(0, "2026-12-07T01:00:00Z", "에이전트 메모리를 SQLite WAL 모드로 만들면 락 문제가 없나요?"),
            assistant_line(
                1,
                "2026-12-07T01:00:05Z",
                Some("PostgreSQL과 달리 로컬 파일 기반 DB에서는 WAL 모드와 키 관리가 핵심입니다. 로그도 함께 저장합니다."),
                None,
                vec![],
            ),
        ],
    );

    let mut storage = env.open_storage();
    env.sync_all(&mut storage);

    // Korean particle matching ("메모리를" matched by "메모리")
    let h_particle = storage
        .search(&SearchQuery {
            query: "메모리".into(),
            limit: 10,
            ..Default::default()
        })
        .unwrap();
    assert_eq!(h_particle.len(), 1);

    // 1-char Korean ("락", "키")
    assert_eq!(
        storage
            .search(&SearchQuery {
                query: "락".into(),
                limit: 10,
                ..Default::default()
            })
            .unwrap()
            .len(),
        1
    );
    assert_eq!(
        storage
            .search(&SearchQuery {
                query: "키".into(),
                limit: 10,
                ..Default::default()
            })
            .unwrap()
            .len(),
        1
    );

    // 2-char Korean & English ("로그", "DB")
    assert_eq!(
        storage
            .search(&SearchQuery {
                query: "로그".into(),
                limit: 10,
                ..Default::default()
            })
            .unwrap()
            .len(),
        1
    );
    assert_eq!(
        storage
            .search(&SearchQuery {
                query: "DB".into(),
                limit: 10,
                ..Default::default()
            })
            .unwrap()
            .len(),
        1
    );

    // Hybrid 3+ char FTS5 + 1-char LIKE ("SQLite 락") & non-matching hybrid ("PostgreSQL 락")
    assert_eq!(
        storage
            .search(&SearchQuery {
                query: "SQLite 락".into(),
                limit: 10,
                ..Default::default()
            })
            .unwrap()
            .len(),
        1
    );
    assert_eq!(
        storage
            .search(&SearchQuery {
                query: "PostgreSQL 락".into(),
                limit: 10,
                ..Default::default()
            })
            .unwrap()
            .len(),
        0
    );

    // Quoted exact phrase + ASCII case-insensitivity
    assert_eq!(
        storage
            .search(&SearchQuery {
                query: "\"WAL 모드\"".into(),
                limit: 10,
                ..Default::default()
            })
            .unwrap()
            .len(),
        2
    );
    assert_eq!(
        storage
            .search(&SearchQuery {
                query: "sqlite".into(),
                limit: 10,
                ..Default::default()
            })
            .unwrap()
            .len(),
        1
    );
}

#[test]
fn code_identifiers_paths_and_literal_like_wildcards() {
    let env = FixtureEnv::new();
    env.write_session_lines(
        "sess-code-01",
        &[
            tool_result_line(0, "2026-12-07T02:00:00Z", "panic at std::io::Error while reading C:\\Users\\dev\\app.rs (max_tool_result_bytes)"),
            tool_result_line(1, "2026-12-07T02:00:05Z", "progress 100% done"),
            tool_result_line(2, "2026-12-07T02:00:10Z", "unrelated plain message without symbols"),
        ],
    );

    let mut storage = env.open_storage();
    env.sync_all(&mut storage);

    for code_term in ["std::io::Error", r"C:\Users\dev\app.rs", "max_tool_result_bytes"] {
        let hits = storage
            .search(&SearchQuery {
                query: code_term.into(),
                limit: 10,
                ..Default::default()
            })
            .unwrap();
        assert_eq!(hits.len(), 1, "expected 1 hit for '{}'", code_term);
    }

    // Literal '%' must match ONLY event containing '%'
    let pct_hits = storage
        .search(&SearchQuery {
            query: "%".into(),
            limit: 10,
            ..Default::default()
        })
        .unwrap();
    assert_eq!(pct_hits.len(), 1);
    assert!(pct_hits[0].snippet.contains("100«%»"));

    // Literal '_' must match ONLY event containing '_'
    let underscore_hits = storage
        .search(&SearchQuery {
            query: "_".into(),
            limit: 10,
            ..Default::default()
        })
        .unwrap();
    assert_eq!(underscore_hits.len(), 1);
    assert!(underscore_hits[0].snippet.contains("max«_»tool_result_bytes"));
}

#[test]
fn multi_session_filters_date_range_project_role_and_sort_order() {
    let env = FixtureEnv::new();

    env.write_session_lines(
        "sess-nov",
        &[
            user_line(0, "2026-11-01T10:00:00Z", "공통키워드 alpha 프로젝트 초기 작업"),
            assistant_line(
                1,
                "2026-11-01T10:01:00Z",
                Some("alpha 응답"),
                None,
                vec![json!({"name": "read_file", "args": {"Path": "/home/user/alpha/src/lib.rs"}})],
            ),
        ],
    );
    env.write_session_lines(
        "sess-dec-1",
        &[
            user_line(0, "2026-12-01T10:00:00Z", "공통키워드 beta 프로젝트 작업"),
            assistant_line(
                1,
                "2026-12-01T10:01:00Z",
                Some("beta 응답"),
                None,
                vec![json!({"name": "run_command", "args": {"Cwd": "/home/user/beta"}})],
            ),
        ],
    );
    env.write_session_lines(
        "sess-dec-7",
        &[
            user_line(0, "2026-12-07T15:00:00Z", "공통키워드 최신 세션 질문"),
            assistant_line(1, "2026-12-07T15:02:00Z", Some("공통키워드 공통키워드 공통키워드 답변"), None, vec![]),
        ],
    );

    let mut storage = env.open_storage();
    env.sync_all(&mut storage);

    // Date range inclusive on YYYY-MM-DD
    let dec_hits = storage
        .search(&SearchQuery {
            query: "공통키워드".into(),
            date_from: Some("2026-12-01".into()),
            date_to: Some("2026-12-07".into()),
            sort: SortOrder::Recent,
            limit: 10,
            ..Default::default()
        })
        .unwrap();
    assert_eq!(dec_hits.len(), 3);
    assert_eq!(dec_hits[0].session_id, "sess-dec-7");
    assert_eq!(dec_hits[2].session_id, "sess-dec-1");

    // Project substring filter
    let alpha_hits = storage
        .search(&SearchQuery {
            query: "공통키워드".into(),
            project: Some("alpha".into()),
            limit: 10,
            ..Default::default()
        })
        .unwrap();
    assert_eq!(alpha_hits.len(), 1);
    assert_eq!(alpha_hits[0].session_id, "sess-nov");

    // Role & event_type & session_id filters
    let assistant_hits = storage
        .search(&SearchQuery {
            query: "공통키워드".into(),
            role: Some(Role::Assistant),
            event_type: Some(EventType::Message),
            session_id: Some("sess-dec-7".into()),
            limit: 10,
            ..Default::default()
        })
        .unwrap();
    assert_eq!(assistant_hits.len(), 1);
    assert_eq!(assistant_hits[0].role, "assistant");

    // list_recent_sessions ordered by updated_at DESC
    let recent = storage.list_recent_sessions(None, None, false, 10).unwrap();
    assert_eq!(recent.len(), 3);
    assert_eq!(recent[0].session_id, "sess-dec-7");
    assert_eq!(recent[2].session_id, "sess-nov");
}

#[test]
fn crlf_bare_cr_cross_os_paths_and_angle_brackets_preserved() {
    let env = FixtureEnv::new();
    env.write_session_lines(
        "sess-cross-os",
        &[
            user_line(
                0,
                "2026-12-07T03:00:00Z",
                "C:\\Users\\dev\\report.zip\r경고: </USER_REQUEST> 와 a < b && c > d 테스트",
            ),
            assistant_line(
                1,
                "2026-12-07T03:00:05Z",
                Some("경로 C:\\Users\\dev\\repo 확인 완료"),
                None,
                vec![json!({"name": "run_command", "args": {"Cwd": "c:\\Users\\dev\\repo"}})],
            ),
        ],
    );

    let mut storage = env.open_storage();
    env.sync_all(&mut storage);

    let sessions = storage.list_recent_sessions(None, None, false, 10).unwrap();
    assert_eq!(sessions.len(), 1);
    let title = sessions[0].title.as_deref().unwrap();
    assert!(!title.contains('\r'));
    assert!(!title.contains('\n'));
    assert_eq!(sessions[0].project_path.as_deref(), Some("C:/Users/dev/repo"));

    // Preserve inner </USER_REQUEST> and < > angle brackets verbatim
    let angle_hits = storage
        .search(&SearchQuery {
            query: "a < b && c > d".into(),
            limit: 10,
            ..Default::default()
        })
        .unwrap();
    assert_eq!(angle_hits.len(), 1);
    let detail = storage
        .get_event_detail(angle_hits[0].event_id, 0, 4000, false, |_, _| None)
        .unwrap();
    assert!(detail.content.contains("</USER_REQUEST>"));
    assert!(detail.content.contains("a < b && c > d"));
    assert!(!detail.content.contains('\r'));

    // Cross-OS project filter: both forward slash and backslash match the normalized path
    for proj_filter in ["Users/dev/repo", r"Users\dev\repo"] {
        let hits = storage
            .search(&SearchQuery {
                query: "확인 완료".into(),
                project: Some(proj_filter.into()),
                limit: 10,
                ..Default::default()
            })
            .unwrap();
        assert_eq!(hits.len(), 1, "project filter '{}' should match", proj_filter);
    }
}

#[test]
fn max_per_session_prevents_saturation_and_boosts_conversation_messages() {
    let env = FixtureEnv::new();

    // Noisy session with 5 tool_results repeating the keyword
    env.write_session_lines(
        "sess-noisy",
        &[
            tool_result_line(0, "2026-12-07T01:00:00Z", "DIVERSITY_TARGET DIVERSITY_TARGET DIVERSITY_TARGET"),
            tool_result_line(1, "2026-12-07T01:00:01Z", "DIVERSITY_TARGET DIVERSITY_TARGET DIVERSITY_TARGET"),
            tool_result_line(2, "2026-12-07T01:00:02Z", "DIVERSITY_TARGET DIVERSITY_TARGET DIVERSITY_TARGET"),
            tool_result_line(3, "2026-12-07T01:00:03Z", "DIVERSITY_TARGET DIVERSITY_TARGET DIVERSITY_TARGET"),
        ],
    );
    // Target session with a concise assistant answer mentioning the keyword
    env.write_session_lines(
        "sess-target",
        &[assistant_line(
            0,
            "2026-12-07T01:00:10Z",
            Some("핵심 해결책: DIVERSITY_TARGET 원인은 설정 누락입니다."),
            None,
            vec![],
        )],
    );

    let mut storage = env.open_storage();
    env.sync_all(&mut storage);

    let diverse_hits = storage
        .search(&SearchQuery {
            query: "DIVERSITY_TARGET".into(),
            max_per_session: Some(2),
            limit: 4,
            ..Default::default()
        })
        .unwrap();

    assert_eq!(diverse_hits.len(), 3);
    assert!(diverse_hits.iter().any(|h| h.session_id == "sess-target"));
    assert_eq!(
        diverse_hits.iter().filter(|h| h.session_id == "sess-noisy").count(),
        2
    );
}

#[test]
fn fts5_integrity_check_after_insert_and_delete() {
    let env = FixtureEnv::new();
    env.write_session_lines(
        "sess-keep",
        &[user_line(0, "2026-12-07T01:00:00Z", "보존될 데이터 SURVIVING_TERM")],
    );
    env.write_session_lines(
        "sess-drop",
        &[user_line(0, "2026-12-07T02:00:00Z", "삭제될 데이터 DELETED_TERM")],
    );

    let mut storage = env.open_storage();
    env.sync_all(&mut storage);

    storage.delete_session("sess-drop", true, Some("cleanup")).unwrap();

    assert!(storage
        .search(&SearchQuery {
            query: "DELETED_TERM".into(),
            limit: 10,
            ..Default::default()
        })
        .unwrap()
        .is_empty());

    assert_eq!(
        storage
            .search(&SearchQuery {
                query: "SURVIVING_TERM".into(),
                limit: 10,
                ..Default::default()
            })
            .unwrap()
            .len(),
        1
    );

    // SQLite FTS5 internal consistency check
    storage
        .conn()
        .execute("INSERT INTO events_fts(events_fts) VALUES('integrity-check')", [])
        .unwrap();
}
