mod common;

use agent_memory::domain::{EventType, ListSessionsQuery, Role, SearchQuery, SortOrder};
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

    for code_term in [
        "std::io::Error",
        r"C:\Users\dev\app.rs",
        "max_tool_result_bytes",
    ] {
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
    assert!(underscore_hits[0]
        .snippet
        .contains("max«_»tool_result_bytes"));
}

#[test]
fn multi_session_filters_date_range_project_role_and_sort_order() {
    let env = FixtureEnv::new();

    env.write_session_lines(
        "sess-nov",
        &[
            user_line(
                0,
                "2026-11-01T10:00:00Z",
                "공통키워드 alpha 프로젝트 초기 작업",
            ),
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
            assistant_line(
                1,
                "2026-12-07T15:02:00Z",
                Some("공통키워드 공통키워드 공통키워드 답변"),
                None,
                vec![],
            ),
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

    let assistant_hits = storage
        .search(&SearchQuery {
            query: "공통키워드".into(),
            role: Some(Role::Assistant),
            event_type: Some(EventType::Message),
            session_ids: Some(vec!["sess-dec-7".into()]),
            limit: 10,
            ..Default::default()
        })
        .unwrap();
    assert_eq!(assistant_hits.len(), 1);
    assert_eq!(assistant_hits[0].role, Role::Assistant);

    let recent = storage
        .list_sessions(&ListSessionsQuery {
            include_subagents: false,
            limit: 10,
            ..Default::default()
        })
        .unwrap();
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

    let sessions = storage
        .list_sessions(&ListSessionsQuery {
            include_subagents: false,
            limit: 10,
            ..Default::default()
        })
        .unwrap();
    assert_eq!(sessions.len(), 1);
    let title = sessions[0].title.as_deref().unwrap();
    assert!(!title.contains('\r'));
    assert!(!title.contains('\n'));
    assert_eq!(
        sessions[0].project_path.as_deref(),
        Some("C:/Users/dev/repo")
    );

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
        .get_event_detail(angle_hits[0].event_id, 0, 4000, false, |_, _, _| None)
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
        assert_eq!(
            hits.len(),
            1,
            "project filter '{}' should match",
            proj_filter
        );
    }
}

#[test]
fn max_per_session_prevents_saturation_and_boosts_conversation_messages() {
    let env = FixtureEnv::new();

    // Noisy session with 5 tool_results repeating the keyword
    env.write_session_lines(
        "sess-noisy",
        &[
            tool_result_line(
                0,
                "2026-12-07T01:00:00Z",
                "DIVERSITY_TARGET DIVERSITY_TARGET DIVERSITY_TARGET",
            ),
            tool_result_line(
                1,
                "2026-12-07T01:00:01Z",
                "DIVERSITY_TARGET DIVERSITY_TARGET DIVERSITY_TARGET",
            ),
            tool_result_line(
                2,
                "2026-12-07T01:00:02Z",
                "DIVERSITY_TARGET DIVERSITY_TARGET DIVERSITY_TARGET",
            ),
            tool_result_line(
                3,
                "2026-12-07T01:00:03Z",
                "DIVERSITY_TARGET DIVERSITY_TARGET DIVERSITY_TARGET",
            ),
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
        diverse_hits
            .iter()
            .filter(|h| h.session_id == "sess-noisy")
            .count(),
        2
    );

    // Equal-content comparison: conversation message must score strictly higher than tool_result (1.35x)
    env.write_session_lines(
        "sess-boost-cmp",
        &[
            tool_result_line(
                0,
                "2026-12-07T02:00:00Z",
                "EQUAL_BOOST_PROBE 동일한 텍스트 길이",
            ),
            assistant_line(
                1,
                "2026-12-07T02:00:00Z",
                Some("EQUAL_BOOST_PROBE 동일한 텍스트 길이"),
                None,
                vec![],
            ),
        ],
    );
    env.sync_all(&mut storage);

    let boost_hits = storage
        .search(&SearchQuery {
            query: "EQUAL_BOOST_PROBE".into(),
            limit: 10,
            ..Default::default()
        })
        .unwrap();
    assert_eq!(boost_hits.len(), 2);
    assert_eq!(boost_hits[0].event_type, EventType::Message);
    assert_eq!(boost_hits[1].event_type, EventType::ToolResult);
    assert!(
        boost_hits[0].score > boost_hits[1].score,
        "message score {} should strictly exceed tool_result score {}",
        boost_hits[0].score,
        boost_hits[1].score
    );
}

#[test]
fn fts5_integrity_check_after_insert_and_delete() {
    let env = FixtureEnv::new();
    env.write_session_lines(
        "sess-keep",
        &[user_line(
            0,
            "2026-12-07T01:00:00Z",
            "보존될 데이터 SURVIVING_TERM",
        )],
    );
    env.write_session_lines(
        "sess-drop",
        &[user_line(
            0,
            "2026-12-07T02:00:00Z",
            "삭제될 데이터 DELETED_TERM",
        )],
    );

    let mut storage = env.open_storage();
    env.sync_all(&mut storage);

    storage
        .delete_session("sess-drop", true, Some("cleanup"))
        .unwrap();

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
        .execute(
            "INSERT INTO events_fts(events_fts) VALUES('integrity-check')",
            [],
        )
        .unwrap();
}

#[test]
fn or_fallback_triggers_on_zero_hit_multi_term_query() {
    let env = FixtureEnv::new();
    env.write_session_lines(
        "sess-or-01",
        &[
            user_line(
                0,
                "2026-12-07T10:00:00Z",
                "SQLite WAL 모드로 트랜잭션을 처리합니다",
            ),
            assistant_line(
                1,
                "2026-12-07T10:00:05Z",
                Some("PostgreSQL과 MySQL의 차이점은 없습니다."),
                None,
                vec![],
            ),
        ],
    );

    let mut storage = env.open_storage();
    env.sync_all(&mut storage);

    // Strict AND succeeds -> relaxed_or is false
    let strict = storage
        .search_with_meta(&SearchQuery {
            query: "SQLite WAL".into(),
            limit: 10,
            ..Default::default()
        })
        .unwrap();
    assert!(!strict.relaxed_or);
    assert_eq!(strict.hits.len(), 1);

    // Multi-term AND returns 0 -> OR fallback triggers
    let relaxed = storage
        .search_with_meta(&SearchQuery {
            query: "SQLite 존재하지않는키워드".into(),
            limit: 10,
            ..Default::default()
        })
        .unwrap();
    assert!(relaxed.relaxed_or);
    assert_eq!(relaxed.hits.len(), 1);
    assert!(relaxed.hits[0].score < strict.hits[0].score);
}

#[test]
fn negation_excludes_matching_events_and_lone_flag_still_searches() {
    let env = FixtureEnv::new();
    env.write_session_lines(
        "sess-neg-01",
        &[
            user_line(0, "2026-12-07T10:00:00Z", "SQLite 로컬 캐시 설계"),
            user_line(1, "2026-12-07T10:01:00Z", "SQLite 및 PostgreSQL 비교 분석"),
            tool_result_line(2, "2026-12-07T10:02:00Z", "running rm -rf ./build"),
        ],
    );

    let mut storage = env.open_storage();
    env.sync_all(&mut storage);

    let filtered = storage
        .search(&SearchQuery {
            query: "SQLite -PostgreSQL".into(),
            limit: 10,
            ..Default::default()
        })
        .unwrap();
    assert_eq!(filtered.len(), 1);
    assert!(filtered[0].snippet.contains("로컬 캐시"));

    let lone_flag = storage
        .search(&SearchQuery {
            query: "-rf".into(),
            limit: 10,
            ..Default::default()
        })
        .unwrap();
    assert_eq!(lone_flag.len(), 1);
    assert!(lone_flag[0].snippet.contains("rm"));
}

#[test]
fn recency_and_boost_project_influence_ranking() {
    let env = FixtureEnv::new();
    env.write_session_lines(
        "sess-old-alpha",
        &[
            user_line(0, "2026-01-01T10:00:00Z", "RANKING_PROBE 공통 패턴 점검"),
            assistant_line(
                1,
                "2026-01-01T10:01:00Z",
                Some("alpha 확인"),
                None,
                vec![json!({"name": "run_command", "args": {"Cwd": "/work/alpha"}})],
            ),
        ],
    );
    env.write_session_lines(
        "sess-new-beta",
        &[
            user_line(0, "2026-12-07T10:00:00Z", "RANKING_PROBE 공통 패턴 점검"),
            assistant_line(
                1,
                "2026-12-07T10:01:00Z",
                Some("beta 확인"),
                None,
                vec![json!({"name": "run_command", "args": {"Cwd": "/work/beta"}})],
            ),
        ],
    );

    let mut storage = env.open_storage();
    env.sync_all(&mut storage);

    // Without boost_project, newer session ranks first due to recency
    let default_order = storage
        .search(&SearchQuery {
            query: "RANKING_PROBE".into(),
            limit: 10,
            ..Default::default()
        })
        .unwrap();
    assert_eq!(default_order.len(), 2);
    assert_eq!(default_order[0].session_id, "sess-new-beta");

    // With boost_project="alpha", alpha rises above beta without excluding beta
    let boosted = storage
        .search(&SearchQuery {
            query: "RANKING_PROBE".into(),
            boost_project: Some("alpha".into()),
            limit: 10,
            ..Default::default()
        })
        .unwrap();
    assert_eq!(boosted.len(), 2);
    assert_eq!(boosted[0].session_id, "sess-old-alpha");
}

#[test]
fn or_fallback_short_only_and_mixed_3_token_queries() {
    let env = FixtureEnv::new();
    env.write_session_lines(
        "sess-or-mix",
        &[
            user_line(0, "2026-12-07T10:00:00Z", "SQLite 락 문제를 해결했습니다"),
            assistant_line(
                1,
                "2026-12-07T10:01:00Z",
                Some("키 관리도 중요합니다"),
                None,
                vec![],
            ),
        ],
    );
    let mut storage = env.open_storage();
    env.sync_all(&mut storage);

    // Short-only 3 tokens (!use_fts) -> strict AND is 0 -> OR fallback matches both
    let short_or = storage
        .search_with_meta(&SearchQuery {
            query: "락 키 꽝".into(),
            limit: 10,
            ..Default::default()
        })
        .unwrap();
    assert!(short_or.relaxed_or);
    assert_eq!(short_or.hits.len(), 2);

    // Mixed 3 tokens (2 FTS + 1 short) -> strict AND is 0 -> OR fallback triggers
    let mixed_or = storage
        .search_with_meta(&SearchQuery {
            query: "SQLite 락 존재하지않는키워드".into(),
            limit: 10,
            ..Default::default()
        })
        .unwrap();
    assert!(mixed_or.relaxed_or);
    assert_eq!(mixed_or.hits.len(), 1);
}

#[test]
fn negation_quoted_phrase_korean_short_and_edge_syntax() {
    let env = FixtureEnv::new();
    env.write_session_lines(
        "sess-neg-edge",
        &[
            user_line(0, "2026-12-07T10:00:00Z", "SQLite 로컬 캐시 설계"),
            user_line(1, "2026-12-07T10:01:00Z", "SQLite 비교 분석 보고서"),
            user_line(2, "2026-12-07T10:02:00Z", "SQLite 락 충돌 이슈"),
        ],
    );
    let mut storage = env.open_storage();
    env.sync_all(&mut storage);

    // Quoted phrase negation + 1-char Korean negation together
    let hits = storage
        .search(&SearchQuery {
            query: "SQLite -\"비교 분석\" -락".into(),
            limit: 10,
            ..Default::default()
        })
        .unwrap();
    assert_eq!(hits.len(), 1);
    assert!(hits[0].snippet.contains("로컬 캐시"));

    // Standalone '-' and unclosed negated quote must never error
    for tricky in ["-", "-\"unclosed", "SQLite -"] {
        assert!(storage
            .search(&SearchQuery {
                query: tricky.into(),
                limit: 10,
                ..Default::default()
            })
            .is_ok());
    }
}

#[test]
fn search_edge_boundaries_date_inversion_project_override_and_offset_overflow() {
    let env = FixtureEnv::new();
    env.write_session_lines(
        "sess-bound-a",
        &[
            user_line(0, "2026-12-07T10:00:00Z", "BOUNDARY_TOKEN alpha 내용"),
            assistant_line(
                1,
                "2026-12-07T10:01:00Z",
                Some("ok"),
                None,
                vec![json!({"name": "run_command", "args": {"Cwd": "/repo/alpha"}})],
            ),
        ],
    );
    env.write_session_lines(
        "sess-bound-b",
        &[
            user_line(0, "2026-12-07T10:00:00Z", "BOUNDARY_TOKEN beta 내용"),
            assistant_line(
                1,
                "2026-12-07T10:01:00Z",
                Some("ok"),
                None,
                vec![json!({"name": "run_command", "args": {"Cwd": "/repo/beta"}})],
            ),
        ],
    );
    let mut storage = env.open_storage();
    env.sync_all(&mut storage);

    // Inverted date range -> 0 hits
    let inverted = storage
        .search(&SearchQuery {
            query: "BOUNDARY_TOKEN".into(),
            date_from: Some("2026-12-10".into()),
            date_to: Some("2026-12-01".into()),
            limit: 10,
            ..Default::default()
        })
        .unwrap();
    assert!(inverted.is_empty());

    // Hard project filter overrides boost_project
    let hard = storage
        .search(&SearchQuery {
            query: "BOUNDARY_TOKEN".into(),
            project: Some("beta".into()),
            boost_project: Some("alpha".into()),
            limit: 10,
            ..Default::default()
        })
        .unwrap();
    assert_eq!(hard.len(), 1);
    assert_eq!(hard[0].session_id, "sess-bound-b");

    // get_event_detail with offset beyond total_chars returns empty slice cleanly
    let detail = storage
        .get_event_detail(hard[0].event_id, 99_999, 1000, false, |_, _, _| None)
        .unwrap();
    assert!(detail.content.is_empty());
    assert_eq!(detail.returned_chars, 0);
    assert!(!detail.has_more);
}

#[test]
fn search_and_sessions_support_session_ids_date_range_and_offset() {
    use agent_memory::domain::ListSessionsQuery;

    let env = FixtureEnv::new();
    for (sid, ts, text) in [
        ("sess-p1", "2026-12-01T10:00:00Z", "PAGINATE_KEY first"),
        ("sess-p2", "2026-12-02T10:00:00Z", "PAGINATE_KEY second"),
        ("sess-p3", "2026-12-03T10:00:00Z", "PAGINATE_KEY third"),
    ] {
        env.write_session_lines(sid, &[user_line(0, ts, text)]);
    }

    let mut storage = env.open_storage();
    env.sync_all(&mut storage);

    // Search with session_ids + offset (with per-session cap active)
    let page = storage
        .search(&SearchQuery {
            query: "PAGINATE_KEY".into(),
            session_ids: Some(vec!["sess-p1".into(), "sess-p2".into(), "sess-p3".into()]),
            sort: SortOrder::Recent,
            max_per_session: Some(1),
            offset: 1,
            limit: 1,
            ..Default::default()
        })
        .unwrap();
    assert_eq!(page.len(), 1);
    assert_eq!(page[0].session_id, "sess-p2");

    // ListSessionsQuery with date range + session_ids + offset
    let sessions = storage
        .list_sessions(&ListSessionsQuery {
            session_ids: Some(vec!["sess-p1".into(), "sess-p2".into()]),
            date_from: Some("2026-12-01".into()),
            date_to: Some("2026-12-02".into()),
            include_subagents: false,
            offset: 1,
            limit: 10,
            ..Default::default()
        })
        .unwrap();
    assert_eq!(sessions.len(), 1);
    assert_eq!(sessions[0].session_id, "sess-p1");
}

#[test]
fn max_per_session_never_starves_rare_session_and_mixed_or_keeps_short_tokens() {
    let env = FixtureEnv::new();
    let noisy_lines: Vec<String> = (0..70)
        .map(|i| {
            user_line(
                i,
                &format!("2026-12-15T00:{:02}:{:02}Z", i / 60, i % 60),
                &format!("STARVE_TOKEN noisy event {} {}", i, "X".repeat(200)),
            )
        })
        .collect();
    env.write_session_lines("sess-noisy", &noisy_lines);
    env.write_session_lines(
        "sess-other",
        &[user_line(
            0,
            "2026-12-01T00:00:00Z",
            "STARVE_TOKEN rare session 락 키",
        )],
    );

    let mut storage = env.open_storage();
    env.sync_all(&mut storage);

    let hits = storage
        .search(&SearchQuery {
            query: "STARVE_TOKEN".into(),
            max_per_session: Some(2),
            limit: 10,
            ..Default::default()
        })
        .unwrap();
    let sessions: std::collections::BTreeSet<&str> =
        hits.iter().map(|h| h.session_id.as_str()).collect();
    assert!(
        sessions.contains("sess-noisy") && sessions.contains("sess-other"),
        "expected both sessions, got {:?}",
        sessions
    );

    let mixed_or = storage
        .search_with_meta(&SearchQuery {
            query: "존재하지않는단어 락 키".into(),
            limit: 10,
            ..Default::default()
        })
        .unwrap();
    assert!(mixed_or.relaxed_or);
    assert_eq!(mixed_or.hits.len(), 1);
    assert_eq!(mixed_or.hits[0].session_id, "sess-other");
}

#[test]
fn explicit_or_queries_handle_hybrid_grouped_negation_and_literal() {
    let env = FixtureEnv::new();
    env.write_session_lines(
        "sess-or",
        &[
            user_line(
                0,
                "2026-12-22T00:00:00Z",
                "Configuring skill directory layout",
            ),
            user_line(1, "2026-12-22T00:01:00Z", "스킬 문서 위치 확인"),
            user_line(
                2,
                "2026-12-22T00:02:00Z",
                "Gemini Web MCP Project Design overview",
            ),
            user_line(3, "2026-12-22T00:03:00Z", "gemini-web daemon restart steps"),
            user_line(4, "2026-12-22T00:04:00Z", "unrelated daemon status only"),
            user_line(5, "2026-12-22T00:05:00Z", "네트워크 설정 최적화"),
            user_line(6, "2026-12-22T00:06:00Z", "logical OR operator literal"),
        ],
    );
    let mut storage = env.open_storage();
    env.sync_all(&mut storage);

    let search = |q: &str| {
        storage
            .search_with_meta(&SearchQuery {
                query: q.into(),
                max_per_session: None,
                limit: 10,
                ..Default::default()
            })
            .unwrap()
    };

    let hybrid = search("skill OR 스킬");
    assert!(!hybrid.relaxed_or);
    assert_eq!(hybrid.hits.len(), 2);

    let grouped = search("\"Gemini Web MCP Project Design\" OR \"gemini-web\" daemon");
    assert!(!grouped.relaxed_or);
    assert_eq!(grouped.hits.len(), 2);
    assert!(grouped
        .hits
        .iter()
        .all(|h| !h.snippet.contains("unrelated daemon")));

    let multi =
        search("internet OR network OR sysctl OR bbr OR dns OR optimize OR 인터넷 OR 네트워크");
    assert!(!multi.relaxed_or);
    assert_eq!(multi.hits.len(), 1);
    assert!(multi.hits[0].snippet.contains("네트워크"));

    let negated = search("skill OR 스킬 -layout");
    assert!(!negated.relaxed_or);
    assert_eq!(negated.hits.len(), 1);
    assert!(negated.hits[0].snippet.contains("스킬"));

    assert!(search("\"OR\"")
        .hits
        .iter()
        .any(|h| h.snippet.contains("operator")));
    assert!(search("OR")
        .hits
        .iter()
        .any(|h| h.snippet.contains("operator")));
}

#[test]
fn explicit_or_hybrid_prevents_bm25_leak_and_supports_mixed_branch_and_title_boost() {
    let env = FixtureEnv::new();
    env.write_session_lines(
        "sess-leak",
        &[
            user_line(0, "2026-12-22T00:00:00Z", "skill and 스킬 both present"),
            user_line(1, "2026-12-22T00:00:00Z", "스킬 only present"),
            user_line(2, "2026-12-22T00:00:00Z", "skill only without match"),
            user_line(3, "2026-12-22T00:00:00Z", "lock alone must not match"),
            user_line(4, "2026-12-22T00:00:00Z", "db lock should match"),
        ],
    );
    env.write_session_lines(
        "sess-title-ko",
        &[user_line(0, "2026-12-22T00:00:00Z", "스킬 테스트")],
    );
    env.write_session_lines(
        "sess-title-plain",
        &[user_line(0, "2026-12-22T00:00:00Z", "스킬 테스트")],
    );
    let mut storage = env.open_storage();
    env.sync_all(&mut storage);
    storage
        .conn()
        .execute(
            "UPDATE sessions SET title = '스킬 정리' WHERE session_id = 'sess-title-ko'",
            [],
        )
        .unwrap();
    storage
        .conn()
        .execute(
            "UPDATE sessions SET title = '일반 세션' WHERE session_id = 'sess-title-plain'",
            [],
        )
        .unwrap();

    // Failed FTS branch ("skill nonmatch_xyz") must NOT leak BM25 into "skill and 스킬"
    let leak = storage
        .search_with_meta(&SearchQuery {
            query: "skill nonmatch_xyz OR 스킬".into(),
            session_ids: Some(vec!["sess-leak".into()]),
            max_per_session: None,
            limit: 10,
            ..Default::default()
        })
        .unwrap();
    assert!(!leak.relaxed_or);
    assert_eq!(leak.hits.len(), 2);
    assert!(
        (leak.hits[0].score - leak.hits[1].score).abs() < 1e-9,
        "failed FTS branch leaked BM25: {:?}",
        leak.hits
            .iter()
            .map(|h| (h.event_id, h.score))
            .collect::<Vec<_>>()
    );

    // Mixed branch ("db lock") requires both "db" and "lock"
    let mixed = storage
        .search_with_meta(&SearchQuery {
            query: "db lock OR 스킬".into(),
            session_ids: Some(vec!["sess-leak".into()]),
            max_per_session: None,
            limit: 10,
            ..Default::default()
        })
        .unwrap();
    assert!(!mixed.relaxed_or);
    assert_eq!(mixed.hits.len(), 3);
    assert!(mixed.hits.iter().all(|h| !h.snippet.contains("lock alone")));

    // Symmetric title boost applies to non-first OR branches ("스킬 정리" > "일반 세션")
    let titled = storage
        .search_with_meta(&SearchQuery {
            query: "skill OR 스킬".into(),
            session_ids: Some(vec!["sess-title-ko".into(), "sess-title-plain".into()]),
            max_per_session: None,
            limit: 10,
            ..Default::default()
        })
        .unwrap();
    assert_eq!(titled.hits.len(), 2);
    assert_eq!(titled.hits[0].session_id, "sess-title-ko");
    assert!(titled.hits[0].score > titled.hits[1].score);
}

#[test]
fn non_or_multi_term_query_applies_symmetric_title_boost() {
    let env = FixtureEnv::new();
    env.write_session_lines(
        "sess-title-second",
        &[user_line(0, "2026-12-22T00:00:00Z", "alpha beta notes")],
    );
    env.write_session_lines(
        "sess-title-none",
        &[user_line(0, "2026-12-22T00:00:00Z", "alpha beta notes")],
    );
    let mut storage = env.open_storage();
    env.sync_all(&mut storage);
    storage
        .conn()
        .execute(
            "UPDATE sessions SET title = 'beta tuning' WHERE session_id = 'sess-title-second'",
            [],
        )
        .unwrap();
    storage
        .conn()
        .execute(
            "UPDATE sessions SET title = 'general chat' WHERE session_id = 'sess-title-none'",
            [],
        )
        .unwrap();

    let res = storage
        .search_with_meta(&SearchQuery {
            query: "alpha beta".into(),
            session_ids: Some(vec!["sess-title-second".into(), "sess-title-none".into()]),
            max_per_session: None,
            limit: 10,
            ..Default::default()
        })
        .unwrap();
    assert!(!res.relaxed_or);
    assert_eq!(res.hits.len(), 2);
    assert_eq!(res.hits[0].session_id, "sess-title-second");
    assert!(res.hits[0].score > res.hits[1].score);
}
