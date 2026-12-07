use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::env;
use std::fs;
use std::path::{Path, PathBuf};

pub const DEFAULT_MAX_TOOL_RESULT_BYTES: usize = 16 * 1024;
pub const DEFAULT_LAZY_SYNC_BUDGET_MS: u64 = 1500;

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
struct FileConfig {
    db_path: Option<PathBuf>,
    antigravity_home: Option<PathBuf>,
    max_tool_result_bytes: Option<usize>,
    lazy_sync_budget_ms: Option<u64>,
    redact_secrets: Option<bool>,
    exclude_sessions: Option<Vec<String>>,
}

#[derive(Debug, Clone)]
pub struct Config {
    pub db_path: PathBuf,
    pub antigravity_home: PathBuf,
    pub max_tool_result_bytes: usize,
    pub lazy_sync_budget_ms: u64,
    pub redact_secrets: bool,
    pub exclude_sessions: HashSet<String>,
}

impl Config {
    pub fn load(db_override: Option<PathBuf>, antigravity_override: Option<PathBuf>) -> Result<Self> {
        let file_cfg = load_file_config()?;

        let db_path = db_override
            .or_else(|| env::var_os("AGENT_MEMORY_DB").map(PathBuf::from))
            .or(file_cfg.db_path)
            .unwrap_or_else(default_db_path);

        let antigravity_home = antigravity_override
            .or_else(|| env::var_os("ANTIGRAVITY_HOME").map(PathBuf::from))
            .or(file_cfg.antigravity_home)
            .unwrap_or_else(default_antigravity_home);

        let max_tool_result_bytes = env::var("AGENT_MEMORY_MAX_TOOL_BYTES")
            .ok()
            .and_then(|v| v.parse::<usize>().ok())
            .or(file_cfg.max_tool_result_bytes)
            .unwrap_or(DEFAULT_MAX_TOOL_RESULT_BYTES);

        let lazy_sync_budget_ms = env::var("AGENT_MEMORY_SYNC_BUDGET_MS")
            .ok()
            .and_then(|v| v.parse::<u64>().ok())
            .or(file_cfg.lazy_sync_budget_ms)
            .unwrap_or(DEFAULT_LAZY_SYNC_BUDGET_MS);

        let redact_secrets = env::var("AGENT_MEMORY_REDACT_SECRETS")
            .ok()
            .map(|v| !matches!(v.to_ascii_lowercase().as_str(), "0" | "false" | "no"))
            .or(file_cfg.redact_secrets)
            .unwrap_or(true);

        let exclude_sessions = file_cfg
            .exclude_sessions
            .unwrap_or_default()
            .into_iter()
            .collect();

        Ok(Self {
            db_path,
            antigravity_home,
            max_tool_result_bytes,
            lazy_sync_budget_ms,
            redact_secrets,
            exclude_sessions,
        })
    }

    pub fn for_test(db_path: PathBuf, antigravity_home: PathBuf) -> Self {
        Self {
            db_path,
            antigravity_home,
            max_tool_result_bytes: DEFAULT_MAX_TOOL_RESULT_BYTES,
            lazy_sync_budget_ms: DEFAULT_LAZY_SYNC_BUDGET_MS,
            redact_secrets: true,
            exclude_sessions: HashSet::new(),
        }
    }
}

pub fn default_db_path() -> PathBuf {
    if let Some(data_dir) = dirs::data_local_dir() {
        data_dir.join("agent-memory").join("memory.db")
    } else if let Some(home) = dirs::home_dir() {
        home.join(".agent-memory").join("memory.db")
    } else {
        PathBuf::from("memory.db")
    }
}

pub fn default_config_path() -> Option<PathBuf> {
    if let Some(p) = env::var_os("AGENT_MEMORY_CONFIG") {
        return Some(PathBuf::from(p));
    }
    dirs::config_dir().map(|d| d.join("agent-memory").join("config.toml"))
}

pub fn default_antigravity_home() -> PathBuf {
    if let Some(home) = dirs::home_dir() {
        home.join(".gemini").join("antigravity")
    } else {
        PathBuf::from(".gemini").join("antigravity")
    }
}

fn load_file_config() -> Result<FileConfig> {
    let Some(path) = default_config_path() else {
        return Ok(FileConfig::default());
    };
    load_file_config_from(&path)
}

fn load_file_config_from(path: &Path) -> Result<FileConfig> {
    if !path.exists() {
        return Ok(FileConfig::default());
    }
    let raw = fs::read_to_string(path)
        .with_context(|| format!("failed to read config file {}", path.display()))?;
    let parsed: FileConfig = toml::from_str(&raw)
        .with_context(|| format!("failed to parse TOML config {}", path.display()))?;
    Ok(parsed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use tempfile::NamedTempFile;

    #[test]
    fn loads_valid_toml_config() {
        let mut f = NamedTempFile::new().unwrap();
        writeln!(
            f,
            r#"
max_tool_result_bytes = 32768
lazy_sync_budget_ms = 2500
redact_secrets = false
exclude_sessions = ["sess-a", "sess-b"]
"#
        )
        .unwrap();

        let cfg = load_file_config_from(f.path()).unwrap();
        assert_eq!(cfg.max_tool_result_bytes, Some(32_768));
        assert_eq!(cfg.lazy_sync_budget_ms, Some(2500));
        assert_eq!(cfg.redact_secrets, Some(false));
        assert_eq!(
            cfg.exclude_sessions,
            Some(vec!["sess-a".to_string(), "sess-b".to_string()])
        );
    }

    #[test]
    fn missing_config_file_returns_defaults() {
        let missing = PathBuf::from("non_existent_config_file_123456.toml");
        let cfg = load_file_config_from(&missing).unwrap();
        assert!(cfg.db_path.is_none());
        assert!(cfg.max_tool_result_bytes.is_none());
    }

    #[test]
    fn invalid_toml_returns_error() {
        let mut f = NamedTempFile::new().unwrap();
        writeln!(f, "max_tool_result_bytes = [not_a_number").unwrap();
        assert!(load_file_config_from(f.path()).is_err());
    }
}
