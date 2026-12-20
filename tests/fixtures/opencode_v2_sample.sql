-- Anonymized minimal OpenCode V2 SQLite fixture.
-- Mirrors the tables consumed by src/ingest/opencode.rs.
CREATE TABLE project (
    id TEXT PRIMARY KEY,
    worktree TEXT NOT NULL
);

CREATE TABLE session_v2 (
    id TEXT PRIMARY KEY,
    project_id TEXT NOT NULL,
    parent_id TEXT,
    directory TEXT NOT NULL,
    title TEXT,
    time_created INTEGER NOT NULL,
    time_updated INTEGER NOT NULL
);

CREATE TABLE session_message (
    id TEXT PRIMARY KEY,
    session_id TEXT NOT NULL,
    type TEXT NOT NULL,
    seq INTEGER NOT NULL,
    time_created INTEGER NOT NULL,
    time_updated INTEGER NOT NULL,
    data TEXT NOT NULL
);

CREATE TABLE session_part (
    message_id TEXT NOT NULL,
    session_id TEXT NOT NULL,
    ordinal INTEGER NOT NULL,
    type TEXT NOT NULL,
    call_id TEXT,
    time_created INTEGER NOT NULL,
    time_updated INTEGER NOT NULL,
    data TEXT NOT NULL,
    PRIMARY KEY (message_id, ordinal)
);

INSERT INTO project (id, worktree) VALUES ('proj_fixture', '/work/demo');

INSERT INTO session_v2
    (id, project_id, parent_id, directory, title, time_created, time_updated)
VALUES
    ('ses_parent', 'proj_fixture', NULL, '/work/demo', 'OpenCode fixture session', 1700000000000, 1700000005000),
    ('ses_child', 'proj_fixture', 'ses_parent', '/work/demo', NULL, 1700000004000, 1700000004500);

INSERT INTO session_message
    (id, session_id, type, seq, time_created, time_updated, data)
VALUES
    ('msg_user', 'ses_parent', 'user', 1, 1700000001000, 1700000001000, '{"metadata":{"agent":"build","model":{"providerID":"opencode","modelID":"fixture-model","variant":"high"}},"time":{"created":1700000001000},"text":"사용자 질문 OPENCODE_FIXTURE_USER"}'),
    ('msg_tool', 'ses_parent', 'assistant', 2, 1700000002000, 1700000002500, '{"time":{"created":1700000002000,"completed":1700000002500},"agent":"build","model":{"id":"fixture-model","providerID":"opencode","variant":"high"},"content":[],"finish":"tool-calls","rawFinish":"tool_calls","cost":0.01,"tokens":{"input":120,"output":40,"reasoning":25,"cache":{"read":10,"write":5}}}'),
    ('msg_text', 'ses_parent', 'assistant', 3, 1700000003000, 1700000003500, '{"time":{"created":1700000003000,"completed":1700000003500},"agent":"build","model":{"id":"fixture-model","providerID":"opencode"},"content":[],"finish":"stop","rawFinish":"stop","cost":0.005,"tokens":{"input":80,"output":30,"reasoning":0}}'),
    ('msg_child', 'ses_child', 'user', 1, 1700000004000, 1700000004000, '{"metadata":{"agent":"explore","model":{"providerID":"opencode","modelID":"fixture-model"}},"time":{"created":1700000004000},"text":"하위 에이전트 OPENCODE_FIXTURE_CHILD"}');

INSERT INTO session_part
    (message_id, session_id, ordinal, type, call_id, time_created, time_updated, data)
VALUES
    ('msg_tool', 'ses_parent', 0, 'reasoning', NULL, 1700000002100, 1700000002100,
     '{"type":"reasoning","text":"OPENCODE_FIXTURE_THINKING internal reasoning"}'),
    ('msg_tool', 'ses_parent', 1, 'tool', 'call_shell', 1700000002200, 1700000002400,
     '{"type":"tool","id":"call_shell","name":"shell","state":{"status":"completed","input":{"command":"echo OPENCODE_FIXTURE_TOOL"},"content":[{"type":"text","text":"HEAD TOOL OUTPUT sk-proj-secret1234567890abcdefghijklmnop 중간툴패딩데이터_중간툴패딩데이터_중간툴패딩데이터_중간툴패딩데이터_중간툴패딩데이터_중간툴패딩데이터_중간툴패딩데이터_중간툴패딩데이터_중간툴패딩데이터_중간툴패딩데이터_중간툴패딩데이터_중간툴패딩데이터_중간툴패딩데이터_중간툴패딩데이터_중간툴패딩데이터_중간툴패딩데이터_중간툴패딩데이터_중간툴패딩데이터_중간툴패딩데이터_중간툴패딩데이터_중간툴패딩데이터_중간툴패딩데이터_중간툴패딩데이터_중간툴패딩데이터_중간툴패딩데이터_중간툴패딩데이터_중간툴패딩데이터_중간툴패딩데이터_중간툴패딩데이터_중간툴패딩데이터_ OPENCODE_FIXTURE_TOOL_MIDDLE 중간툴패딩데이터_중간툴패딩데이터_중간툴패딩데이터_중간툴패딩데이터_중간툴패딩데이터_중간툴패딩데이터_중간툴패딩데이터_중간툴패딩데이터_중간툴패딩데이터_중간툴패딩데이터_중간툴패딩데이터_중간툴패딩데이터_중간툴패딩데이터_중간툴패딩데이터_중간툴패딩데이터_중간툴패딩데이터_중간툴패딩데이터_중간툴패딩데이터_중간툴패딩데이터_중간툴패딩데이터_중간툴패딩데이터_중간툴패딩데이터_중간툴패딩데이터_중간툴패딩데이터_중간툴패딩데이터_중간툴패딩데이터_중간툴패딩데이터_중간툴패딩데이터_중간툴패딩데이터_중간툴패딩데이터_ OPENCODE_FIXTURE_TOOL_TAIL"}]}}'),
    ('msg_tool', 'ses_parent', 2, 'tool', 'call_self', 1700000002300, 1700000002300,
     '{"type":"tool","id":"call_self","name":"agent-memory_search_memory","state":{"status":"completed","input":{"query":"OPENCODE_SELF_MEMORY_QUERY"},"content":[{"type":"text","text":"{\"hits\":[]}"}]}}'),
    ('msg_text', 'ses_parent', 0, 'text', NULL, 1700000003200, 1700000003400,
     '{"type":"text","text":"최종 응답 OPENCODE_FIXTURE_ASSISTANT"}');
