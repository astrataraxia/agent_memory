mod common;

use common::{assistant_line, tool_result_line, user_line, FixtureEnv};
use serde_json::Value;
use std::process::Command;

fn run_cli(env: &FixtureEnv, args: &[&str]) -> (bool, String, String) {
    let bin = env!("CARGO_BIN_EXE_agent-memory");
    let out = Command::new(bin)
        .arg("--db")
        .arg(&env.db_path)
        .arg("--antigravity-home")
        .arg(&env.ag_home)
        .arg("--opencode-home")
        .arg(&env.opencode_home)
        .args(args)
        .output()
        .unwrap();

    (
        out.status.success(),
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

#[test]
fn cli_full_lifecycle_subcommands() {
    let env = FixtureEnv::new();
    let sid = "sess-cli-01";
    let pad = "빌드출력패딩_".repeat(1200);
    let mid_needle = "CLI_FULL_SOURCE_NEEDLE";
    let huge = format!("START_ERR {}{}{} END_CLI_MARKER", pad, mid_needle, pad);

    env.write_session_lines(
        sid,
        &[
            user_line(0, "2026-12-07T10:00:00Z", "메모리 락 이슈 분석해줘"),
            tool_result_line(1, "2026-12-07T10:00:05Z", &huge),
            assistant_line(
                2,
                "2026-12-07T10:00:10Z",
                Some("WAL 모드로 메모리 락을 해결했습니다."),
                None,
                vec![],
            ),
        ],
    );

    // 1. sync --json
    let (ok, out, err) = run_cli(&env, &["--json", "sync"]);
    assert!(ok, "sync failed: {}", err);
    let sync1: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(sync1["files_synced"], 1);
    assert_eq!(sync1["events_inserted"], 3);

    // 2. second sync --json (O(1) skip)
    let (ok, out, err) = run_cli(&env, &["--json", "sync"]);
    assert!(ok, "second sync failed: {}", err);
    let sync2: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(sync2["files_synced"], 0);

    // 3. stats --json
    let (ok, out, err) = run_cli(&env, &["--json", "stats"]);
    assert!(ok, "stats failed: {}", err);
    let stats1: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(stats1["session_count"], 1);
    assert_eq!(stats1["event_count"], 3);

    // 4. sessions --json
    let (ok, out, err) = run_cli(&env, &["--json", "sessions", "--no-sync"]);
    assert!(ok, "sessions failed: {}", err);
    let sessions: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(sessions.as_array().unwrap().len(), 1);

    // 5. search "메모리 락" --json
    let (ok, out, err) = run_cli(&env, &["--json", "search", "메모리 락", "--no-sync"]);
    assert!(ok, "search failed: {}", err);
    let hits: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(hits.as_array().unwrap().len(), 2);

    // 6. search "END_CLI_MARKER" --json to get truncated tool_result event_id
    let (ok, out, err) = run_cli(&env, &["--json", "search", "END_CLI_MARKER", "--no-sync"]);
    assert!(ok, "search marker failed: {}", err);
    let marker_hits: Value = serde_json::from_str(&out).unwrap();
    let tool_ev_id = marker_hits[0]["event_id"].as_i64().unwrap().to_string();

    // 7. context <id> --json
    let (ok, out, err) = run_cli(&env, &["--json", "context", &tool_ev_id]);
    assert!(ok, "context failed: {}", err);
    let ctx: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(ctx["events"].as_array().unwrap().len(), 3);

    // 8. detail <id> --full --json
    let (ok, out, err) = run_cli(
        &env,
        &[
            "--json",
            "detail",
            &tool_ev_id,
            "--full",
            "--limit",
            "64000",
        ],
    );
    assert!(ok, "detail failed: {}", err);
    let detail: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(detail["loaded_from_source"], true);
    assert!(detail["content"].as_str().unwrap().contains(mid_needle));

    // 9. human-readable search, sessions, context, detail, stats, compact exit 0
    let (ok, out, err) = run_cli(&env, &["search", "메모리 락", "--no-sync"]);
    assert!(ok, "human search failed: {}", err);
    assert!(out.contains("antigravity"));

    let (ok, out, err) = run_cli(&env, &["sessions", "--no-sync"]);
    assert!(ok, "human sessions failed: {}", err);
    assert!(out.contains("3 events"));

    let (ok, out, err) = run_cli(&env, &["context", &tool_ev_id]);
    assert!(ok, "human context failed: {}", err);
    assert!(out.contains(&format!(">>> [#{}]", tool_ev_id)));

    let (ok, out, err) = run_cli(&env, &["detail", &tool_ev_id, "--full", "--limit", "64000"]);
    assert!(ok, "human detail failed: {}", err);
    assert!(out.contains("[loaded from original transcript]"));
    assert!(out.contains(mid_needle));

    let (ok, out, err) = run_cli(&env, &["stats"]);
    assert!(ok, "human stats failed: {}", err);
    assert!(out.contains("Events   : 3"));

    let (ok, out, err) = run_cli(&env, &["compact"]);
    assert!(ok, "human compact failed: {}", err);
    assert!(out.contains("Compacted "));

    // 10. compact --json preserves search integrity
    let (ok, out, err) = run_cli(&env, &["--json", "compact"]);
    assert!(ok, "compact failed: {}", err);
    let compact: Value = serde_json::from_str(&out).unwrap();
    assert!(compact["before_bytes"].as_u64().unwrap() > 0);
    assert!(compact["after_bytes"].as_u64().unwrap() > 0);

    let (ok, out, err) = run_cli(&env, &["--json", "search", "메모리 락", "--no-sync"]);
    assert!(ok, "post-compact search failed: {}", err);
    assert_eq!(
        serde_json::from_str::<Value>(&out)
            .unwrap()
            .as_array()
            .unwrap()
            .len(),
        2
    );

    // 11. delete-session --exclude
    let (ok, _, err) = run_cli(
        &env,
        &["delete-session", sid, "--exclude", "--reason", "cli-test"],
    );
    assert!(ok, "delete-session failed: {}", err);

    let (ok, out, err) = run_cli(&env, &["--json", "stats"]);
    assert!(ok, "final stats failed: {}", err);
    let stats2: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(stats2["session_count"], 0);
    assert_eq!(stats2["excluded_session_count"], 1);
}

#[test]
fn cli_negative_errors_force_sync_and_empty_db() {
    let env = FixtureEnv::new();

    // Empty DB search and sessions exit 0 cleanly
    let (ok, out, err) = run_cli(&env, &["search", "nothing", "--no-sync"]);
    assert!(ok, "empty search failed: {}", err);
    assert!(out.contains("No matches found."));

    let (ok, out, err) = run_cli(&env, &["sessions", "--no-sync"]);
    assert!(ok, "empty sessions failed: {}", err);
    assert!(out.contains("No sessions indexed yet."));

    // Invalid --role returns non-zero exit code
    let (ok, _, err) = run_cli(&env, &["search", "test", "--role", "bogus", "--no-sync"]);
    assert!(!ok, "invalid --role should fail");
    assert!(err.contains("invalid role"));

    // sync --force rebuilds synced rows while preserving excluded_sessions
    env.write_session_lines(
        "sess-keep-force",
        &[user_line(0, "2026-12-07T10:00:00Z", "FORCE_SYNC_KEEP")],
    );
    env.write_session_lines(
        "sess-drop-force",
        &[user_line(0, "2026-12-07T10:01:00Z", "FORCE_SYNC_EXCLUDED")],
    );
    let (ok, _, err) = run_cli(&env, &["sync"]);
    assert!(ok, "initial sync failed: {}", err);
    let (ok, _, err) = run_cli(&env, &["delete-session", "sess-drop-force", "--exclude"]);
    assert!(ok, "delete-session failed: {}", err);

    let (ok, out, err) = run_cli(&env, &["--json", "sync", "--force"]);
    assert!(ok, "force sync failed: {}", err);
    let rep: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(rep["events_inserted"], 1);

    let (ok, out, _) = run_cli(&env, &["--json", "stats"]);
    assert!(ok);
    let stats: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(stats["session_count"], 1);
    assert_eq!(stats["excluded_session_count"], 1);
}

#[test]
fn cli_usage_records_search_context_and_respects_opt_out() {
    let env = FixtureEnv::new();
    env.write_session_lines(
        "sess-cli-usage",
        &[
            user_line(0, "2026-12-07T10:00:00Z", "CLI_USAGE_NEEDLE 질문"),
            assistant_line(
                1,
                "2026-12-07T10:01:00Z",
                Some("CLI_USAGE_NEEDLE 답변"),
                None,
                vec![],
            ),
        ],
    );

    let (ok, _, err) = run_cli(&env, &["sync"]);
    assert!(ok, "sync failed: {}", err);

    let (ok, out, err) = run_cli(&env, &["--json", "search", "CLI_USAGE_NEEDLE", "--no-sync"]);
    assert!(ok, "search failed: {}", err);
    let hits: Vec<Value> = serde_json::from_str(&out).unwrap();
    let first_id = hits[0]["event_id"].as_i64().unwrap().to_string();

    let (ok, _, err) = run_cli(&env, &["context", &first_id]);
    assert!(ok, "context failed: {}", err);

    // Search with usage metrics disabled should NOT add a row
    let bin = env!("CARGO_BIN_EXE_agent-memory");
    let disabled_out = Command::new(bin)
        .env("AGENT_MEMORY_USAGE_METRICS", "false")
        .arg("--db")
        .arg(&env.db_path)
        .arg("--antigravity-home")
        .arg(&env.ag_home)
        .arg("--opencode-home")
        .arg(&env.opencode_home)
        .args(["search", "CLI_USAGE_NEEDLE", "--no-sync"])
        .output()
        .unwrap();
    assert!(disabled_out.status.success());

    let (ok, out, err) = run_cli(&env, &["--json", "usage", "--since", "7d"]);
    assert!(ok, "usage failed: {}", err);
    let summary: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(summary["total_calls"], 2);
    assert_eq!(summary["search_calls"], 1);
    assert_eq!(summary["followed_up_searches"], 1);
    assert!((summary["follow_up_rate"].as_f64().unwrap() - 1.0).abs() < 1e-6);
    assert!((summary["follow_up_mrr"].as_f64().unwrap() - 1.0).abs() < 1e-6);
}

#[test]
fn cli_curation_filters_sync_no_curate_and_weird_inputs() {
    use agent_memory::decision::CurationPrediction;
    use agent_memory::domain::CurationKind;
    use std::collections::BTreeMap;

    let env = FixtureEnv::new();
    env.write_session_lines(
        "sess-cli-edge",
        &[
            user_line(0, "2026-12-07T10:00:00Z", "CLI_EDGE_KEY 단순 잡담"),
            assistant_line(
                1,
                "2026-12-07T10:01:00Z",
                Some("CLI_EDGE_KEY 아키텍처 결정 사항입니다."),
                None,
                vec![],
            ),
        ],
    );

    // 1. sync --no-curate --json must skip auto-curation (events_curated == 0)
    let (ok, out, err) = run_cli(&env, &["--json", "sync", "--no-curate"]);
    assert!(ok, "sync --no-curate failed: {}", err);
    let rep: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(rep["events_inserted"], 2);
    assert_eq!(rep["events_curated"], 0);

    // Seed curation labels directly so test does not depend on external ONNX model files
    {
        let storage = env.open_storage();
        let rows = storage.list_uncurated_events(10, true).unwrap();
        assert_eq!(rows.len(), 2);
        storage
            .upsert_event_curation(
                rows[0].0,
                &CurationPrediction {
                    kind: CurationKind::Decision,
                    confidence: 0.94,
                    worth_saving_prob: 0.94,
                    worth_saving: true,
                    probs: BTreeMap::new(),
                },
                "test",
            )
            .unwrap();
        storage
            .upsert_event_curation(
                rows[1].0,
                &CurationPrediction {
                    kind: CurationKind::Noise,
                    confidence: 0.99,
                    worth_saving_prob: 0.01,
                    worth_saving: false,
                    probs: BTreeMap::new(),
                },
                "test",
            )
            .unwrap();
    }

    // 2. search --curated-only & --kind decision
    let (ok, out, err) = run_cli(
        &env,
        &[
            "--json",
            "search",
            "CLI_EDGE_KEY",
            "--curated-only",
            "--no-sync",
        ],
    );
    assert!(ok, "search --curated-only failed: {}", err);
    let curated_hits: Vec<Value> = serde_json::from_str(&out).unwrap();
    assert_eq!(curated_hits.len(), 1);
    let ev_id = curated_hits[0]["event_id"].as_i64().unwrap().to_string();

    let (ok, out, err) = run_cli(
        &env,
        &[
            "--json",
            "search",
            "CLI_EDGE_KEY",
            "--kind",
            "NOISE",
            "--no-sync",
        ],
    );
    assert!(ok, "search --kind NOISE failed: {}", err);
    let noise_hits: Vec<Value> = serde_json::from_str(&out).unwrap();
    assert_eq!(noise_hits.len(), 1);
    assert_ne!(noise_hits[0]["event_id"], curated_hits[0]["event_id"]);

    // 3. Invalid --kind, invalid --since, missing IDs, missing model dir -> non-zero exit
    let (ok, _, err) = run_cli(
        &env,
        &["search", "CLI_EDGE_KEY", "--kind", "bogus", "--no-sync"],
    );
    assert!(!ok, "invalid --kind must fail");
    assert!(err.contains("invalid curation_kind"));

    let (ok, _, err) = run_cli(&env, &["usage", "--since", "not_a_window"]);
    assert!(!ok, "invalid --since must fail");
    assert!(!err.is_empty());

    let (ok, _, _) = run_cli(&env, &["context", "999999"]);
    assert!(!ok, "missing context event_id must fail");

    let (ok, _, _) = run_cli(&env, &["detail", "999999"]);
    assert!(!ok, "missing detail event_id must fail");

    let (ok, _, _) = run_cli(
        &env,
        &["curate", "--model-dir", "/non_existent_model_dir_xyz"],
    );
    assert!(!ok, "curate with missing model dir must fail");

    // 4. detail with offset past end of content returns empty slice cleanly
    let (ok, out, err) = run_cli(&env, &["--json", "detail", &ev_id, "--offset", "999999"]);
    assert!(ok, "detail past offset failed: {}", err);
    let detail: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(detail["returned_chars"], 0);
    assert_eq!(detail["has_more"], false);

    // 5. delete-session for non-existent session succeeds with 0 events
    let (ok, out, err) = run_cli(&env, &["delete-session", "no-such-session-id"]);
    assert!(ok, "delete non-existent session failed: {}", err);
    assert!(out.contains("0 events"));

    // 6. human-readable usage output formatting (with calls & empty DB n/a MRR)
    let (ok, out, err) = run_cli(&env, &["usage", "--since", "all"]);
    assert!(ok, "human usage failed: {}", err);
    assert!(out.contains("Usage summary (since all):"));
    assert!(out.contains("By tool:"));
    assert!(out.contains("By agent:"));

    let empty_env = FixtureEnv::new();
    let (ok, out, err) = run_cli(&empty_env, &["usage"]);
    assert!(ok, "empty usage failed: {}", err);
    assert!(out.contains("Follow-up MRR:    n/a"));
}

#[test]
fn report_generates_self_contained_html_and_json() {
    let env = FixtureEnv::new();
    env.write_session_lines(
        "sess-cli-report",
        &[
            common::user_line(
                0,
                "2026-12-15T10:00:00Z",
                "CLI_REPORT_MARKER 결정 사항 기록",
            ),
            common::assistant_line(
                1,
                "2026-12-15T10:00:05Z",
                Some("CLI_REPORT_MARKER 내용을 저장했습니다."),
                None,
                vec![],
            ),
        ],
    );

    let (ok, _, err) = run_cli(&env, &["sync"]);
    assert!(ok, "sync failed: {}", err);

    // Trigger both a matching search and a zero-result search so usage sections are populated.
    let (ok, _, err) = run_cli(&env, &["search", "CLI_REPORT_MARKER", "--no-sync"]);
    assert!(ok, "search hit failed: {}", err);
    let (ok, _, err) = run_cli(&env, &["search", "NO_SUCH_TERM_XYZ_999", "--no-sync"]);
    assert!(ok, "search miss failed: {}", err);

    // 1. Write HTML file to disk
    let report_path = env.tmp.path().join("nested").join("memory-report.html");
    let report_path_str = report_path.to_str().unwrap().to_string();
    let (ok, out, err) = run_cli(
        &env,
        &["report", "--out", &report_path_str, "--since", "all"],
    );
    assert!(ok, "report --out failed: {}", err);
    assert!(out.contains("Wrote HTML report to"));
    let html = std::fs::read_to_string(&report_path).unwrap();
    assert!(html.contains("<!DOCTYPE html>"));
    assert!(html.contains("agent-memory Report"));
    assert!(html.contains("NO_SUCH_TERM_XYZ_999"));
    assert!(html.contains("sess-cli-report"));

    // 2. Write HTML to stdout via --out -
    let (ok, out, err) = run_cli(&env, &["report", "--out", "-", "--since", "all"]);
    assert!(ok, "report --out - failed: {}", err);
    assert!(out.starts_with("<!DOCTYPE html>"));
    assert!(out.contains("NO_SUCH_TERM_XYZ_999"));

    // 3. JSON output mode
    let (ok, out, err) = run_cli(&env, &["--json", "report", "--since", "all"]);
    assert!(ok, "report --json failed: {}", err);
    let data: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(data["stats"]["session_count"], 1);
    assert_eq!(data["stats"]["event_count"], 2);
    assert_eq!(data["usage"]["zero_result_searches"], 1);
    assert_eq!(
        data["zero_result_queries"][0]["query"],
        "NO_SUCH_TERM_XYZ_999"
    );
    assert_eq!(data["sessions"][0]["session_id"], "sess-cli-report");

    // 4. Invalid --since fails cleanly
    let (ok, _, err) = run_cli(&env, &["report", "--since", "bad_window"]);
    assert!(!ok, "invalid --since should fail");
    assert!(!err.is_empty());
}
