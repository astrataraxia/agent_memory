#![allow(dead_code)]

use agent_memory::config::Config;
use agent_memory::ingest;
use agent_memory::storage::Storage;
use serde_json::{json, Value};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::PathBuf;
use tempfile::TempDir;

pub struct FixtureEnv {
    pub tmp: TempDir,
    pub ag_home: PathBuf,
    pub opencode_home: PathBuf,
    pub db_path: PathBuf,
    pub cfg: Config,
}

impl FixtureEnv {
    pub fn new() -> Self {
        let tmp = TempDir::new().unwrap();
        let ag_home = tmp.path().join("antigravity");
        let opencode_home = tmp.path().join("opencode");
        let db_path = tmp.path().join("memory.db");
        let cfg = Config::for_test(db_path.clone(), ag_home.clone());
        assert_eq!(cfg.opencode_home, opencode_home);
        Self {
            tmp,
            ag_home,
            opencode_home,
            db_path,
            cfg,
        }
    }

    pub fn open_storage(&self) -> Storage {
        Storage::open(&self.db_path).unwrap()
    }

    pub fn opencode_db_path(&self) -> PathBuf {
        self.opencode_home.join("opencode.db")
    }

    pub fn transcript_path(&self, session_id: &str) -> PathBuf {
        self.ag_home
            .join("brain")
            .join(session_id)
            .join(".system_generated")
            .join("logs")
            .join("transcript_full.jsonl")
    }

    pub fn write_session_lines(&self, session_id: &str, lines: &[String]) -> PathBuf {
        let path = self.transcript_path(session_id);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let mut f = fs::File::create(&path).unwrap();
        for line in lines {
            writeln!(f, "{}", line).unwrap();
        }
        path
    }

    pub fn append_raw_bytes(&self, session_id: &str, bytes: &[u8]) {
        let path = self.transcript_path(session_id);
        let mut f = OpenOptions::new().append(true).open(&path).unwrap();
        f.write_all(bytes).unwrap();
        f.flush().unwrap();
    }

    pub fn sync_all(&self, storage: &mut Storage) -> agent_memory::domain::SyncReport {
        let adapters = ingest::default_adapters(&self.cfg);
        ingest::sync_all(storage, &adapters, &self.cfg, None).unwrap()
    }
}

pub fn user_line(step_index: i64, ts: &str, body: &str) -> String {
    json!({
        "step_index": step_index,
        "source": "USER_EXPLICIT",
        "type": "USER_INPUT",
        "status": "DONE",
        "created_at": ts,
        "content": format!("<USER_REQUEST>\n{}\n</USER_REQUEST>\n<ADDITIONAL_METADATA>\ntime={}\n</ADDITIONAL_METADATA>", body, ts)
    })
    .to_string()
}

pub fn assistant_line(
    step_index: i64,
    ts: &str,
    content: Option<&str>,
    thinking: Option<&str>,
    tool_calls: Vec<Value>,
) -> String {
    let mut obj = json!({
        "step_index": step_index,
        "source": "MODEL",
        "type": "PLANNER_RESPONSE",
        "status": "DONE",
        "created_at": ts,
        "model": "gemini-4"
    });
    let map = obj.as_object_mut().unwrap();
    if let Some(c) = content {
        map.insert("content".into(), json!(c));
    }
    if let Some(th) = thinking {
        map.insert("thinking".into(), json!(th));
    }
    if !tool_calls.is_empty() {
        map.insert("tool_calls".into(), json!(tool_calls));
    }
    obj.to_string()
}

pub fn tool_result_line(step_index: i64, ts: &str, body: &str) -> String {
    json!({
        "step_index": step_index,
        "source": "MODEL",
        "type": "GENERIC",
        "status": "DONE",
        "created_at": ts,
        "content": format!("Created At: {}\nCompleted At: {}\n{}", ts, ts, body)
    })
    .to_string()
}

pub fn subagent_line(step_index: i64, ts: &str, parent_session_id: &str, brief: &str) -> String {
    json!({
        "step_index": step_index,
        "source": "SYSTEM",
        "type": "SYSTEM_MESSAGE",
        "status": "DONE",
        "created_at": ts,
        "content": format!(
            "The following is a <SYSTEM_MESSAGE> not actually sent by the user.\n\n<SYSTEM_MESSAGE>\n[Message] timestamp={} sender={} priority=MESSAGE_PRIORITY_HIGH content={}\n</SYSTEM_MESSAGE>",
            ts, parent_session_id, brief
        )
    })
    .to_string()
}
