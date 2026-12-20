use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::env;
use std::fs;
use std::path::{Path, PathBuf};

pub const DEFAULT_MAX_TOOL_RESULT_BYTES: usize = 16 * 1024;
pub const DEFAULT_LAZY_SYNC_BUDGET_MS: u64 = 1500;
pub const DEFAULT_AUTO_CURATE_LIMIT: usize = 50;

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
struct FileConfig {
    db_path: Option<PathBuf>,
    antigravity_home: Option<PathBuf>,
    opencode_home: Option<PathBuf>,
    max_tool_result_bytes: Option<usize>,
    lazy_sync_budget_ms: Option<u64>,
    redact_secrets: Option<bool>,
    usage_metrics: Option<bool>,
    auto_curate: Option<bool>,
    auto_curate_limit: Option<usize>,
    curation_model_dir: Option<PathBuf>,
    exclude_sessions: Option<Vec<String>>,
}

#[derive(Debug, Clone)]
pub struct Config {
    pub db_path: PathBuf,
    pub antigravity_home: PathBuf,
    pub opencode_home: PathBuf,
    pub max_tool_result_bytes: usize,
    pub lazy_sync_budget_ms: u64,
    pub redact_secrets: bool,
    pub usage_metrics: bool,
    pub auto_curate: bool,
    pub auto_curate_limit: usize,
    pub curation_model_dir: Option<PathBuf>,
    pub exclude_sessions: HashSet<String>,
}

impl Config {
    pub fn load(
        db_override: Option<PathBuf>,
        antigravity_override: Option<PathBuf>,
    ) -> Result<Self> {
        Self::load_with_opencode(db_override, antigravity_override, None)
    }

    pub fn load_with_opencode(
        db_override: Option<PathBuf>,
        antigravity_override: Option<PathBuf>,
        opencode_override: Option<PathBuf>,
    ) -> Result<Self> {
        Self::load_with_env_and_opencode(
            db_override,
            antigravity_override,
            opencode_override,
            |key| env::var(key).ok(),
        )
    }

    #[cfg(test)]
    fn load_with_env<F>(
        db_override: Option<PathBuf>,
        antigravity_override: Option<PathBuf>,
        get_env: F,
    ) -> Result<Self>
    where
        F: Fn(&str) -> Option<String>,
    {
        Self::load_with_env_and_opencode(db_override, antigravity_override, None, get_env)
    }

    fn load_with_env_and_opencode<F>(
        db_override: Option<PathBuf>,
        antigravity_override: Option<PathBuf>,
        opencode_override: Option<PathBuf>,
        get_env: F,
    ) -> Result<Self>
    where
        F: Fn(&str) -> Option<String>,
    {
        let cfg_path = get_env("AGENT_MEMORY_CONFIG")
            .map(PathBuf::from)
            .or_else(default_config_path_without_env);
        let file_cfg = match cfg_path {
            Some(path) => load_file_config_from(&path)?,
            None => FileConfig::default(),
        };

        let db_path = db_override
            .or_else(|| get_env("AGENT_MEMORY_DB").map(PathBuf::from))
            .or(file_cfg.db_path)
            .unwrap_or_else(default_db_path);

        let antigravity_home = antigravity_override
            .or_else(|| get_env("ANTIGRAVITY_HOME").map(PathBuf::from))
            .or(file_cfg.antigravity_home)
            .unwrap_or_else(default_antigravity_home);

        let opencode_home = opencode_override
            .or_else(|| get_env("OPENCODE_HOME").map(PathBuf::from))
            .or(file_cfg.opencode_home)
            .unwrap_or_else(default_opencode_home);

        let max_tool_result_bytes = get_env("AGENT_MEMORY_MAX_TOOL_BYTES")
            .and_then(|v| v.parse::<usize>().ok())
            .or(file_cfg.max_tool_result_bytes)
            .unwrap_or(DEFAULT_MAX_TOOL_RESULT_BYTES);

        let lazy_sync_budget_ms = get_env("AGENT_MEMORY_SYNC_BUDGET_MS")
            .and_then(|v| v.parse::<u64>().ok())
            .or(file_cfg.lazy_sync_budget_ms)
            .unwrap_or(DEFAULT_LAZY_SYNC_BUDGET_MS);

        let redact_secrets = get_env("AGENT_MEMORY_REDACT_SECRETS")
            .and_then(|v| parse_env_bool(&v))
            .or(file_cfg.redact_secrets)
            .unwrap_or(true);

        let usage_metrics = get_env("AGENT_MEMORY_USAGE_METRICS")
            .and_then(|v| parse_env_bool(&v))
            .or(file_cfg.usage_metrics)
            .unwrap_or(true);

        let auto_curate = get_env("AGENT_MEMORY_AUTO_CURATE")
            .and_then(|v| parse_env_bool(&v))
            .or(file_cfg.auto_curate)
            .unwrap_or(true);

        let auto_curate_limit = get_env("AGENT_MEMORY_AUTO_CURATE_LIMIT")
            .and_then(|v| v.parse::<usize>().ok())
            .or(file_cfg.auto_curate_limit)
            .unwrap_or(DEFAULT_AUTO_CURATE_LIMIT);

        let curation_model_dir = get_env("AGENT_MEMORY_CURATION_MODEL_DIR")
            .filter(|v| !v.trim().is_empty())
            .map(PathBuf::from)
            .or(file_cfg.curation_model_dir);

        let exclude_sessions = file_cfg
            .exclude_sessions
            .unwrap_or_default()
            .into_iter()
            .collect();

        Ok(Self {
            db_path,
            antigravity_home,
            opencode_home,
            max_tool_result_bytes,
            lazy_sync_budget_ms,
            redact_secrets,
            usage_metrics,
            auto_curate,
            auto_curate_limit,
            curation_model_dir,
            exclude_sessions,
        })
    }

    pub fn for_test(db_path: PathBuf, antigravity_home: PathBuf) -> Self {
        let opencode_home = antigravity_home
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .map(|p| p.join("opencode"))
            .unwrap_or_else(|| PathBuf::from("__missing_opencode_home__"));
        Self {
            db_path,
            antigravity_home,
            opencode_home,
            max_tool_result_bytes: DEFAULT_MAX_TOOL_RESULT_BYTES,
            lazy_sync_budget_ms: DEFAULT_LAZY_SYNC_BUDGET_MS,
            redact_secrets: true,
            usage_metrics: true,
            auto_curate: false,
            auto_curate_limit: DEFAULT_AUTO_CURATE_LIMIT,
            curation_model_dir: None,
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
    default_config_path_without_env()
}

fn default_config_path_without_env() -> Option<PathBuf> {
    dirs::config_dir().map(|d| d.join("agent-memory").join("config.toml"))
}

pub fn default_antigravity_home() -> PathBuf {
    if let Some(home) = dirs::home_dir() {
        home.join(".gemini").join("antigravity")
    } else {
        PathBuf::from(".gemini").join("antigravity")
    }
}

pub fn default_opencode_home() -> PathBuf {
    if let Some(data_dir) = dirs::data_local_dir() {
        data_dir.join("opencode")
    } else if let Some(home) = dirs::home_dir() {
        home.join(".local").join("share").join("opencode")
    } else {
        PathBuf::from("opencode")
    }
}

fn parse_env_bool(raw: &str) -> Option<bool> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" | "on" => Some(true),
        "0" | "false" | "no" | "off" => Some(false),
        _ => None,
    }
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

    #[test]
    fn load_precedence_cli_over_env_over_file_over_defaults() {
        use std::collections::HashMap;

        let mut f = NamedTempFile::new().unwrap();
        writeln!(
            f,
            r#"
db_path = "file_db.sqlite"
antigravity_home = "file_ag"
opencode_home = "file_oc"
max_tool_result_bytes = 2048
lazy_sync_budget_ms = 2222
redact_secrets = false
exclude_sessions = ["s1"]
"#
        )
        .unwrap();

        let cfg_path = f.path().to_string_lossy().into_owned();

        // 1. File values used when env/CLI absent
        let env_file: HashMap<&str, String> =
            HashMap::from([("AGENT_MEMORY_CONFIG", cfg_path.clone())]);
        let c1 = Config::load_with_env(None, None, |k| env_file.get(k).cloned()).unwrap();
        assert_eq!(c1.db_path, PathBuf::from("file_db.sqlite"));
        assert_eq!(c1.antigravity_home, PathBuf::from("file_ag"));
        assert_eq!(c1.opencode_home, PathBuf::from("file_oc"));
        assert_eq!(c1.max_tool_result_bytes, 2048);
        assert_eq!(c1.lazy_sync_budget_ms, 2222);
        assert!(!c1.redact_secrets);
        assert!(c1.exclude_sessions.contains("s1"));

        // 2. Env overrides file; invalid numbers fall back to file
        let env_override: HashMap<&str, String> = HashMap::from([
            ("AGENT_MEMORY_CONFIG", cfg_path.clone()),
            ("AGENT_MEMORY_DB", "env_db.sqlite".into()),
            ("ANTIGRAVITY_HOME", "env_ag".into()),
            ("OPENCODE_HOME", "env_oc".into()),
            ("AGENT_MEMORY_MAX_TOOL_BYTES", "not_a_num".into()),
            ("AGENT_MEMORY_SYNC_BUDGET_MS", "4500".into()),
            ("AGENT_MEMORY_REDACT_SECRETS", "true".into()),
        ]);
        let c2 = Config::load_with_env(None, None, |k| env_override.get(k).cloned()).unwrap();
        assert_eq!(c2.db_path, PathBuf::from("env_db.sqlite"));
        assert_eq!(c2.antigravity_home, PathBuf::from("env_ag"));
        assert_eq!(c2.opencode_home, PathBuf::from("env_oc"));
        assert_eq!(c2.max_tool_result_bytes, 2048);
        assert_eq!(c2.lazy_sync_budget_ms, 4500);
        assert!(c2.redact_secrets);

        // 3. CLI overrides env; redact_secrets false variants ("0", "false", "no")
        for falsy in ["0", "FALSE", "no"] {
            let env_falsy: HashMap<&str, String> = HashMap::from([
                ("AGENT_MEMORY_CONFIG", "non_existent_cfg_999.toml".into()),
                ("AGENT_MEMORY_DB", "env_db.sqlite".into()),
                ("AGENT_MEMORY_REDACT_SECRETS", falsy.into()),
            ]);
            let c3 = Config::load_with_env_and_opencode(
                Some(PathBuf::from("cli_db.sqlite")),
                Some(PathBuf::from("cli_ag")),
                Some(PathBuf::from("cli_oc")),
                |k| env_falsy.get(k).cloned(),
            )
            .unwrap();
            assert_eq!(c3.db_path, PathBuf::from("cli_db.sqlite"));
            assert_eq!(c3.antigravity_home, PathBuf::from("cli_ag"));
            assert_eq!(c3.opencode_home, PathBuf::from("cli_oc"));
            assert_eq!(c3.max_tool_result_bytes, DEFAULT_MAX_TOOL_RESULT_BYTES);
            assert_eq!(c3.lazy_sync_budget_ms, DEFAULT_LAZY_SYNC_BUDGET_MS);
            assert!(!c3.redact_secrets, "expected false for '{}'", falsy);
        }

        // 4. Default paths when no CLI/env/file
        let env_missing: HashMap<&str, String> =
            HashMap::from([("AGENT_MEMORY_CONFIG", "non_existent_cfg_999.toml".into())]);
        let c4 = Config::load_with_env(None, None, |k| env_missing.get(k).cloned()).unwrap();
        assert_eq!(c4.db_path, default_db_path());
        assert_eq!(c4.antigravity_home, default_antigravity_home());
        assert_eq!(c4.opencode_home, default_opencode_home());
        assert!(c4.redact_secrets);
        assert!(c4.usage_metrics);
    }

    #[test]
    fn usage_metrics_respects_toml_and_env_override() {
        use std::collections::HashMap;

        let mut f = NamedTempFile::new().unwrap();
        writeln!(f, "usage_metrics = false").unwrap();
        let cfg_path = f.path().to_string_lossy().into_owned();

        let env_file: HashMap<&str, String> =
            HashMap::from([("AGENT_MEMORY_CONFIG", cfg_path.clone())]);
        let c1 = Config::load_with_env(None, None, |k| env_file.get(k).cloned()).unwrap();
        assert!(!c1.usage_metrics);

        let env_override: HashMap<&str, String> = HashMap::from([
            ("AGENT_MEMORY_CONFIG", cfg_path),
            ("AGENT_MEMORY_USAGE_METRICS", "true".into()),
        ]);
        let c2 = Config::load_with_env(None, None, |k| env_override.get(k).cloned()).unwrap();
        assert!(c2.usage_metrics);
    }

    #[test]
    fn auto_curate_options_respect_toml_and_env_override() {
        use std::collections::HashMap;

        let mut f = NamedTempFile::new().unwrap();
        writeln!(
            f,
            r#"
auto_curate = false
auto_curate_limit = 25
curation_model_dir = "/tmp/custom-curation-model"
"#
        )
        .unwrap();
        let cfg_path = f.path().to_string_lossy().into_owned();

        let env_file: HashMap<&str, String> =
            HashMap::from([("AGENT_MEMORY_CONFIG", cfg_path.clone())]);
        let c1 = Config::load_with_env(None, None, |k| env_file.get(k).cloned()).unwrap();
        assert!(!c1.auto_curate);
        assert_eq!(c1.auto_curate_limit, 25);
        assert_eq!(
            c1.curation_model_dir,
            Some(PathBuf::from("/tmp/custom-curation-model"))
        );

        let env_override: HashMap<&str, String> = HashMap::from([
            ("AGENT_MEMORY_CONFIG", cfg_path),
            ("AGENT_MEMORY_AUTO_CURATE", "true".into()),
            ("AGENT_MEMORY_AUTO_CURATE_LIMIT", "12".into()),
            (
                "AGENT_MEMORY_CURATION_MODEL_DIR",
                "/tmp/env-curation-model".into(),
            ),
        ]);
        let c2 = Config::load_with_env(None, None, |k| env_override.get(k).cloned()).unwrap();
        assert!(c2.auto_curate);
        assert_eq!(c2.auto_curate_limit, 12);
        assert_eq!(
            c2.curation_model_dir,
            Some(PathBuf::from("/tmp/env-curation-model"))
        );

        // Invalid or empty env bool values must fall back to file config (not silently become true)
        for bogus in ["", "   ", "typo", "maybe"] {
            let env_bogus: HashMap<&str, String> = HashMap::from([
                (
                    "AGENT_MEMORY_CONFIG",
                    f.path().to_string_lossy().into_owned(),
                ),
                ("AGENT_MEMORY_AUTO_CURATE", bogus.into()),
            ]);
            let c_fallback =
                Config::load_with_env(None, None, |k| env_bogus.get(k).cloned()).unwrap();
            assert!(
                !c_fallback.auto_curate,
                "bogus env '{}' must fall back to file's false",
                bogus
            );
        }
        assert_eq!(parse_env_bool("off"), Some(false));
        assert_eq!(parse_env_bool("ON"), Some(true));
    }
}
