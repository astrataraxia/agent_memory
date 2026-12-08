mod common;

use agent_memory::domain::{SearchQuery, SortOrder};
use common::{assistant_line, tool_result_line, user_line, FixtureEnv};
use serde_json::json;

fn tool_call(name: &str, args: serde_json::Value) -> serde_json::Value {
    json!({"name": name, "args": args})
}

struct EvalCase {
    name: &'static str,
    query: &'static str,
    boost_project: Option<&'static str>,
    expected_session: &'static str,
    expected_substring: &'static str,
}

#[test]
fn search_quality_eval_harness_recall_and_mrr() {
    let env = FixtureEnv::new();

    // 1. SQLite WAL locking fix (recent, agent_memory project)
    env.write_session_lines(
        "eval-sqlite-wal",
        &[
            user_line(
                0,
                "2026-12-07T09:00:00Z",
                "SQLite database is locked 에러가 동시 쓰기에서 발생합니다. 해결 방법이 뭔가요?",
            ),
            assistant_line(
                1,
                "2026-12-07T09:01:00Z",
                Some("PRAGMA journal_mode = WAL 과 busy_timeout = 5000 설정을 적용하면 동시 읽기/쓰기 락 충돌을 방지할 수 있습니다."),
                None,
                vec![tool_call(
                    "read_file",
                    json!({"Path": "C:/workspace/agent_memory/src/storage/mod.rs"}),
                )],
            ),
        ],
    );

    // 2. Older SQLite mention in another project (should rank lower than recent + boosted project)
    env.write_session_lines(
        "eval-sqlite-old",
        &[
            user_line(
                0,
                "2026-09-01T09:00:00Z",
                "SQLite 파일 백업 스크립트를 cron으로 돌리고 싶습니다.",
            ),
            assistant_line(
                1,
                "2026-09-01T09:01:00Z",
                Some("sqlite3 .backup 명령으로 안전하게 스냅샷을 떠서 아카이브하세요."),
                None,
                vec![tool_call(
                    "read_file",
                    json!({"Path": "C:/workspace/legacy_ops/scripts/backup.sh"}),
                )],
            ),
        ],
    );

    // 3. Rust MSVC linker LNK1181 issue
    env.write_session_lines(
        "eval-msvc-linker",
        &[
            user_line(
                0,
                "2026-12-06T14:00:00Z",
                "Windows에서 cargo test 실행 시 LINK : fatal error LNK1181: cannot open input file 'advapi32.lib'가 납니다.",
            ),
            tool_result_line(
                1,
                "2026-12-06T14:00:10Z",
                "error: linking with `link.exe` failed: exit code: 1181\nLINK : fatal error LNK1181: cannot open input file 'advapi32.lib'",
            ),
            assistant_line(
                2,
                "2026-12-06T14:01:00Z",
                Some("Windows SDK의 LIB 환경변수에 um\\x64와 ucrt\\x64 경로를 추가하면 LNK1181 링크 에러가 해결됩니다."),
                None,
                vec![tool_call(
                    "read_file",
                    json!({"Path": "C:/workspace/agent_memory/Cargo.toml"}),
                )],
            ),
        ],
    );

    // 4. Kubernetes OOMKilled troubleshooting
    env.write_session_lines(
        "eval-k8s-oom",
        &[
            user_line(
                0,
                "2026-12-05T11:00:00Z",
                "결제 워커 파드가 계속 OOMKilled (Exit Code 137)로 재시작됩니다.",
            ),
            assistant_line(
                1,
                "2026-12-05T11:02:00Z",
                Some("JVM 힙 상한(-XX:MaxRAMPercentage=70.0)을 명시하고 k8s memory limit을 2Gi로 상향 조정하세요."),
                None,
                vec![tool_call(
                    "read_file",
                    json!({"Path": "C:/workspace/billing_service/k8s/deployment.yaml"}),
                )],
            ),
        ],
    );

    // 5. React useEffect infinite loop
    env.write_session_lines(
        "eval-react-loop",
        &[
            user_line(
                0,
                "2026-12-04T16:00:00Z",
                "대시보드 컴포넌트에서 useEffect가 무한 렌더링 루프에 빠집니다.",
            ),
            assistant_line(
                1,
                "2026-12-04T16:01:00Z",
                Some("의존성 배열에 매 렌더마다 새로 생성되는 filterOptions 객체를 넣어서 발생했습니다. useMemo로 참조를 안정화하세요."),
                None,
                vec![tool_call(
                    "read_file",
                    json!({"Path": "C:/workspace/web_console/src/Dashboard.tsx"}),
                )],
            ),
        ],
    );

    // 6. Auth JWT refresh token rotation
    env.write_session_lines(
        "eval-jwt-refresh",
        &[
            user_line(
                0,
                "2026-12-03T10:00:00Z",
                "리프레시 토큰 재사용 감지(Refresh Token Reuse Detection)를 Redis로 구현하는 패턴을 알려줘.",
            ),
            assistant_line(
                1,
                "2026-12-03T10:02:00Z",
                Some("토큰 패밀리 ID(family_id) 단위로 회전 이력을 저장하고, 이미 소비된 토큰이 다시 들어오면 해당 패밀리 전체를 즉시 무효화합니다."),
                None,
                vec![tool_call(
                    "read_file",
                    json!({"Path": "C:/workspace/auth_gateway/src/token.rs"}),
                )],
            ),
        ],
    );

    // 7. FTS5 trigram + short-token Korean search architecture
    env.write_session_lines(
        "eval-fts5-korean",
        &[
            user_line(
                0,
                "2026-12-07T08:00:00Z",
                "한국어 1~2글자 키워드(예: 락, 훅)도 FTS5 trigram에서 검색되게 하려면 어떻게 하나요?",
            ),
            assistant_line(
                1,
                "2026-12-07T08:01:00Z",
                Some("3글자 이상 토큰은 FTS5 trigram 인덱스로 좁히고, 1~2글자 짧은 토큰은 LIKE ESCAPE 조건으로 하이브리드 결합하면 정확도와 속도를 모두 챙깁니다."),
                None,
                vec![tool_call(
                    "read_file",
                    json!({"Path": "C:/workspace/agent_memory/src/storage/query.rs"}),
                )],
            ),
        ],
    );

    // 8. MCP stdio framing & nonce prompt injection defense
    env.write_session_lines(
        "eval-mcp-nonce",
        &[
            user_line(
                0,
                "2026-12-07T10:00:00Z",
                "과거 대화 로그에 프롬프트 인젝션이 섞여 있을 때 MCP 응답을 어떻게 격리하나요?",
            ),
            assistant_line(
                1,
                "2026-12-07T10:01:00Z",
                Some("매 응답마다 랜덤 16자 nonce를 생성해 <<agent-memory-data nonce>> 경계 태그로 감싸고 신뢰할 수 없는 과거 데이터 프리앰블을 붙입니다."),
                None,
                vec![tool_call(
                    "read_file",
                    json!({"Path": "C:/workspace/agent_memory/src/mcp/format.rs"}),
                )],
            ),
        ],
    );

    let mut storage = env.open_storage();
    let rep = env.sync_all(&mut storage);
    assert_eq!(rep.files_synced, 8);

    let cases = vec![
        EvalCase {
            name: "korean_sqlite_wal_lock",
            query: "SQLite 락 충돌",
            boost_project: Some("agent_memory"),
            expected_session: "eval-sqlite-wal",
            expected_substring: "WAL",
        },
        EvalCase {
            name: "code_identifier_busy_timeout",
            query: "busy_timeout",
            boost_project: None,
            expected_session: "eval-sqlite-wal",
            expected_substring: "busy_timeout",
        },
        EvalCase {
            name: "msvc_linker_error_code",
            query: "LNK1181 advapi32.lib",
            boost_project: None,
            expected_session: "eval-msvc-linker",
            expected_substring: "LNK1181",
        },
        EvalCase {
            name: "k8s_oomkilled_exit_137",
            query: "OOMKilled 137",
            boost_project: None,
            expected_session: "eval-k8s-oom",
            expected_substring: "OOMKilled",
        },
        EvalCase {
            name: "jvm_heap_flag",
            query: "MaxRAMPercentage",
            boost_project: None,
            expected_session: "eval-k8s-oom",
            expected_substring: "MaxRAMPercentage",
        },
        EvalCase {
            name: "react_useeffect_loop",
            query: "useEffect 무한 렌더링",
            boost_project: None,
            expected_session: "eval-react-loop",
            expected_substring: "useEffect",
        },
        EvalCase {
            name: "jwt_reuse_detection",
            query: "리프레시 토큰 family_id",
            boost_project: None,
            expected_session: "eval-jwt-refresh",
            expected_substring: "family_id",
        },
        EvalCase {
            name: "korean_short_token_hybrid",
            query: "trigram 훅",
            boost_project: None,
            expected_session: "eval-fts5-korean",
            expected_substring: "trigram",
        },
        EvalCase {
            name: "prompt_injection_nonce_framing",
            query: "프롬프트 인젝션 nonce",
            boost_project: None,
            expected_session: "eval-mcp-nonce",
            expected_substring: "nonce",
        },
        EvalCase {
            name: "negation_disambiguates_sqlite_backup",
            query: "SQLite -WAL -락",
            boost_project: None,
            expected_session: "eval-sqlite-old",
            expected_substring: "backup",
        },
        EvalCase {
            name: "or_fallback_recovers_partial_terms",
            query: "OOMKilled 존재하지않는키워드XYZ",
            boost_project: None,
            expected_session: "eval-k8s-oom",
            expected_substring: "OOMKilled",
        },
        EvalCase {
            name: "project_boost_prefers_current_workspace",
            query: "SQLite",
            boost_project: Some("agent_memory"),
            expected_session: "eval-sqlite-wal",
            expected_substring: "SQLite",
        },
    ];

    let total = cases.len() as f64;
    let mut hit_at_1 = 0usize;
    let mut hit_at_3 = 0usize;
    let mut hit_at_5 = 0usize;
    let mut mrr_sum = 0.0f64;

    for case in &cases {
        let hits = storage
            .search(&SearchQuery {
                query: case.query.to_string(),
                boost_project: case.boost_project.map(str::to_string),
                max_per_session: Some(2),
                sort: SortOrder::Relevance,
                limit: 5,
                ..Default::default()
            })
            .unwrap();

        let rank = hits
            .iter()
            .position(|h| {
                h.session_id == case.expected_session
                    && h.snippet
                        .to_ascii_lowercase()
                        .contains(&case.expected_substring.to_ascii_lowercase())
            })
            .or_else(|| {
                hits.iter()
                    .position(|h| h.session_id == case.expected_session)
            });

        match rank {
            Some(0) => {
                hit_at_1 += 1;
                hit_at_3 += 1;
                hit_at_5 += 1;
                mrr_sum += 1.0;
            }
            Some(r) if r < 3 => {
                hit_at_3 += 1;
                hit_at_5 += 1;
                mrr_sum += 1.0 / (r as f64 + 1.0);
            }
            Some(r) if r < 5 => {
                hit_at_5 += 1;
                mrr_sum += 1.0 / (r as f64 + 1.0);
            }
            _ => {
                panic!(
                    "eval case '{}' missed completely; got sessions: {:?}",
                    case.name,
                    hits.iter().map(|h| &h.session_id).collect::<Vec<_>>()
                );
            }
        }
    }

    let recall_at_1 = hit_at_1 as f64 / total;
    let recall_at_3 = hit_at_3 as f64 / total;
    let recall_at_5 = hit_at_5 as f64 / total;
    let mrr = mrr_sum / total;

    eprintln!(
        "[eval_search] cases={} | Recall@1={:.3} | Recall@3={:.3} | Recall@5={:.3} | MRR={:.3}",
        cases.len(),
        recall_at_1,
        recall_at_3,
        recall_at_5,
        mrr
    );

    assert!(
        recall_at_1 >= 0.75,
        "Recall@1 regressed: {:.3} < 0.75",
        recall_at_1
    );
    assert!(
        recall_at_3 >= 0.90,
        "Recall@3 regressed: {:.3} < 0.90",
        recall_at_3
    );
    assert!(
        recall_at_5 >= 0.95,
        "Recall@5 regressed: {:.3} < 0.95",
        recall_at_5
    );
    assert!(mrr >= 0.85, "MRR regressed: {:.3} < 0.85", mrr);
}
