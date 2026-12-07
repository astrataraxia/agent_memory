mod common;

use agent_memory::mcp::handle_request;
use common::{assistant_line, tool_result_line, user_line, FixtureEnv};
use serde_json::{json, Value};
use std::io::Write;
use std::process::{Command, Stdio};

#[test]
fn mcp_jsonrpc_protocol_errors_and_notifications() {
    let env = FixtureEnv::new();
    let mut storage = env.open_storage();

    // initialize
    let init = handle_request(
        &mut storage,
        &env.cfg,
        &json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2024-11-05"}}),
    )
    .unwrap();
    assert_eq!(init["result"]["serverInfo"]["name"], "agent-memory");
    assert_eq!(init["result"]["protocolVersion"], "2024-11-05");

    // notifications/initialized -> None
    assert!(handle_request(
        &mut storage,
        &env.cfg,
        &json!({"jsonrpc":"2.0","method":"notifications/initialized"}),
    )
    .is_none());

    // ping
    let ping = handle_request(
        &mut storage,
        &env.cfg,
        &json!({"jsonrpc":"2.0","id":2,"method":"ping"}),
    )
    .unwrap();
    assert_eq!(ping["result"], json!({}));

    // unknown method -> -32601
    let unknown_method = handle_request(
        &mut storage,
        &env.cfg,
        &json!({"jsonrpc":"2.0","id":3,"method":"resources/list"}),
    )
    .unwrap();
    assert_eq!(unknown_method["error"]["code"], -32601);

    // missing tool name -> -32602
    let missing_name = handle_request(
        &mut storage,
        &env.cfg,
        &json!({"jsonrpc":"2.0","id":4,"method":"tools/call","params":{}}),
    )
    .unwrap();
    assert_eq!(missing_name["error"]["code"], -32602);

    // unknown tool -> isError: true
    let unknown_tool = handle_request(
        &mut storage,
        &env.cfg,
        &json!({"jsonrpc":"2.0","id":5,"method":"tools/call","params":{"name":"no_such_tool","arguments":{}}}),
    )
    .unwrap();
    assert_eq!(unknown_tool["result"]["isError"], true);

    // missing required argument -> isError: true
    let missing_arg = handle_request(
        &mut storage,
        &env.cfg,
        &json!({"jsonrpc":"2.0","id":6,"method":"tools/call","params":{"name":"search_memory","arguments":{}}}),
    )
    .unwrap();
    assert_eq!(missing_arg["result"]["isError"], true);

    // invalid role or event_type -> strict boundary rejection (isError: true)
    let invalid_role = handle_request(
        &mut storage,
        &env.cfg,
        &json!({"jsonrpc":"2.0","id":7,"method":"tools/call","params":{"name":"search_memory","arguments":{"query":"test","role":"bogus"}}}),
    )
    .unwrap();
    assert_eq!(invalid_role["result"]["isError"], true);

    let invalid_event_type = handle_request(
        &mut storage,
        &env.cfg,
        &json!({"jsonrpc":"2.0","id":8,"method":"tools/call","params":{"name":"search_memory","arguments":{"query":"test","event_type":"bogus"}}}),
    )
    .unwrap();
    assert_eq!(invalid_event_type["result"]["isError"], true);
}

#[test]
fn mcp_four_tool_agent_workflow() {
    let env = FixtureEnv::new();
    let sid = "sess-mcp-flow";
    let pad = "패딩로그_".repeat(1200);
    let mid = "MCP_WORKFLOW_MIDDLE_SECRET";
    let huge = format!("BEGIN_LOG {}{}{} END_MARKER_99", pad, mid, pad);

    env.write_session_lines(
        sid,
        &[
            user_line(0, "2026-12-07T08:00:00Z", "빌드 에러 해결 흐름을 기억해줘"),
            tool_result_line(1, "2026-12-07T08:00:05Z", &huge),
            assistant_line(2, "2026-12-07T08:00:10Z", Some("END_MARKER_99 원인은 경로 설정이었습니다."), None, vec![]),
        ],
    );

    let mut storage = env.open_storage();

    // 1. list_recent_sessions (also triggers lazy sync!)
    let list_res = handle_request(
        &mut storage,
        &env.cfg,
        &json!({"jsonrpc":"2.0","id":10,"method":"tools/call","params":{"name":"list_recent_sessions","arguments":{"limit":5}}}),
    )
    .unwrap();
    let list_json: Value =
        serde_json::from_str(list_res["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(list_json["count"], 1);
    assert_eq!(list_json["sessions"][0]["session_id"], sid);

    // 2. search_memory
    let search_res = handle_request(
        &mut storage,
        &env.cfg,
        &json!({"jsonrpc":"2.0","id":11,"method":"tools/call","params":{"name":"search_memory","arguments":{"query":"END_MARKER_99","event_type":"tool_result"}}}),
    )
    .unwrap();
    let search_json: Value =
        serde_json::from_str(search_res["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(search_json["count"], 1);
    let event_id = search_json["hits"][0]["event_id"].as_i64().unwrap();

    // 3. get_session_context
    let ctx_res = handle_request(
        &mut storage,
        &env.cfg,
        &json!({"jsonrpc":"2.0","id":12,"method":"tools/call","params":{"name":"get_session_context","arguments":{"event_id":event_id,"before":1,"after":1}}}),
    )
    .unwrap();
    let ctx_json: Value =
        serde_json::from_str(ctx_res["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(ctx_json["events"].as_array().unwrap().len(), 3);

    // 4. get_event_detail with full=true
    let detail_res = handle_request(
        &mut storage,
        &env.cfg,
        &json!({"jsonrpc":"2.0","id":13,"method":"tools/call","params":{"name":"get_event_detail","arguments":{"event_id":event_id,"full":true,"limit":64000}}}),
    )
    .unwrap();
    let detail_json: Value =
        serde_json::from_str(detail_res["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(detail_json["loaded_from_source"], true);
    assert!(detail_json["content"].as_str().unwrap().contains(mid));
}

#[test]
fn mcp_subprocess_stdio_contract_and_parse_error() {
    let env = FixtureEnv::new();
    env.write_session_lines(
        "sess-stdio-01",
        &[user_line(0, "2026-12-07T09:00:00Z", "서브프로세스 MCP 한국어 테스트")],
    );

    let bin = env!("CARGO_BIN_EXE_agent-memory");
    let mut child = Command::new(bin)
        .arg("--db")
        .arg(&env.db_path)
        .arg("--antigravity-home")
        .arg(&env.ag_home)
        .arg("mcp")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();

    {
        let stdin = child.stdin.as_mut().unwrap();
        let payload = concat!(
            "{not valid json\n",
            r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2024-11-05"}}"#, "\n",
            r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#, "\n",
            r#"{"jsonrpc":"2.0","id":2,"method":"tools/list"}"#, "\n",
            r#"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"search_memory","arguments":{"query":"한국어 테스트"}}}"#, "\n"
        );
        stdin.write_all(payload.as_bytes()).unwrap();
        stdin.flush().unwrap();
    }

    let output = child.wait_with_output().unwrap();
    assert!(
        output.status.success(),
        "mcp process failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let stdout = String::from_utf8(output.stdout).unwrap();
    let lines: Vec<Value> = stdout
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();

    assert_eq!(lines.len(), 4);
    assert_eq!(lines[0]["error"]["code"], -32700);
    assert_eq!(lines[1]["id"], 1);
    assert_eq!(lines[1]["result"]["serverInfo"]["name"], "agent-memory");
    assert_eq!(lines[2]["id"], 2);
    assert_eq!(lines[2]["result"]["tools"].as_array().unwrap().len(), 4);
    assert_eq!(lines[3]["id"], 3);
    assert_eq!(lines[3]["result"]["isError"], false);
    let text = lines[3]["result"]["content"][0]["text"].as_str().unwrap();
    assert!(text.contains("서브프로세스 MCP"));
}
