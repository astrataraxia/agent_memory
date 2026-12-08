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
