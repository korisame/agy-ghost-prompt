use serde::{Deserialize, Serialize};
use std::fs;
use std::path::PathBuf;

pub const DEFAULT_MODEL: &str = "gemini-4-hydrogen-low";
pub const DEFAULT_MAX_CHARS: usize = 110;
pub const DEFAULT_MAX_AGE_SECS: u64 = 1800;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct UserConfig {
    pub model: String,
    /// "auto" (follows macOS appearance), "dark", or "light"
    pub theme: String,
    pub max_chars: usize,
    pub max_age_secs: u64,
    pub agy_bin: Option<String>,
}

impl Default for UserConfig {
    fn default() -> Self {
        Self {
            model: DEFAULT_MODEL.to_string(),
            theme: "auto".to_string(),
            max_chars: DEFAULT_MAX_CHARS,
            max_age_secs: DEFAULT_MAX_AGE_SECS,
            agy_bin: None,
        }
    }
}

pub fn config_path() -> PathBuf {
    let home = std::env::var("HOME").unwrap_or_else(|_| "/tmp".to_string());
    PathBuf::from(home)
        .join(".config")
        .join("agy-ghost-prompt")
        .join("config.json")
}

pub fn load_config() -> UserConfig {
    let mut cfg = fs::read(config_path())
        .ok()
        .and_then(|b| serde_json::from_slice::<UserConfig>(&b).ok())
        .unwrap_or_default();

    if let Ok(m) = std::env::var("AGY_GHOST_MODEL") {
        if !m.trim().is_empty() {
            cfg.model = m.trim().to_string();
        }
    }
    if let Ok(b) = std::env::var("AGY_BIN") {
        if !b.trim().is_empty() {
            cfg.agy_bin = Some(b.trim().to_string());
        }
    }
    if cfg.max_chars < 20 {
        cfg.max_chars = DEFAULT_MAX_CHARS;
    }
    if cfg.max_age_secs < 60 {
        cfg.max_age_secs = DEFAULT_MAX_AGE_SECS;
    }
    cfg
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_config_values_are_sensible() {
        let cfg = UserConfig::default();
        assert_eq!(cfg.model, "gemini-4-hydrogen-low");
        assert_eq!(cfg.theme, "auto");
        assert_eq!(cfg.max_chars, 110);
        assert_eq!(cfg.max_age_secs, 1800);
    }
}
