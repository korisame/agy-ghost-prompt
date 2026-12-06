use serde::{Deserialize, Serialize};
use std::fs;
use std::path::PathBuf;

pub const DEFAULT_MODEL: &str = "gemini-4-hydrogen-low";
pub const DEFAULT_MAX_CHARS: usize = 110;
/// 7 days: suggestions are already cleared on reply (PreInvocation), Enter, Tab, or Esc,
/// so keeping unused suggestions across breaks and overnight avoids silent disappearance.
pub const DEFAULT_MAX_AGE_SECS: u64 = 604_800;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AcceptKey {
    Tab,
    Right,
    Both,
}

impl AcceptKey {
    pub fn parse(raw: &str) -> Self {
        match raw.trim().to_lowercase().as_str() {
            "right" | "right_arrow" | "rightarrow" | "arrow_right" => Self::Right,
            "both" => Self::Both,
            _ => Self::Tab,
        }
    }

    pub fn matches_keycode(self, keycode: i64) -> bool {
        const KEYCODE_TAB: i64 = 48;
        const KEYCODE_RIGHT: i64 = 124;
        match self {
            Self::Tab => keycode == KEYCODE_TAB,
            Self::Right => keycode == KEYCODE_RIGHT,
            Self::Both => keycode == KEYCODE_TAB || keycode == KEYCODE_RIGHT,
        }
    }

    pub fn badge_text(self) -> &'static str {
        match self {
            Self::Tab => "⇥ Tab",
            Self::Right => "→ Right",
            Self::Both => "⇥ Tab",
        }
    }

    pub fn badge_width(self) -> f64 {
        match self {
            Self::Tab | Self::Both => 52.0,
            Self::Right => 60.0,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct UserConfig {
    pub model: String,
    /// "auto" (follows macOS appearance), "dark", or "light"
    pub theme: String,
    pub max_chars: usize,
    pub max_age_secs: u64,
    /// "tab" (default), "right" (Right Arrow), or "both"
    pub accept_key: String,
    /// Enable Option+Tab to accept and immediately press Return to send
    pub accept_and_send: bool,
    /// Fish-shell style inline suffix completion while typing a matching prefix or keyword
    pub inline_completion: bool,
    /// Show stacked 3-option popover above composer when cycling suggestions (1/2/3 quick pick)
    pub stacked_picker: bool,
    /// Show direct action chip (Option+O) to open created local files/folders without an AI turn
    pub direct_action_chip: bool,
    /// Enable Multi-Chat Ghost Dock triage palette (Option+Shift+G)
    pub ghost_dock: bool,
    /// Include compact Git repo status + recent tool failure pulse (<10ms) in prompt context
    pub workspace_context: bool,
    /// Show minimal macOS Menu Bar status icon (zero Dock icon, 0.0% idle CPU)
    pub show_menubar: bool,
    /// Quietly check GitHub Releases once every 24 hours and show a Menu Bar badge when an update is ready
    pub auto_check_updates: bool,
    /// Use your last few locally accepted prompts to match phrasing/brevity style
    pub personalize_style: bool,
    /// Temporarily pause ghost suggestions (toggleable from Menu Bar or config.json)
    pub paused: bool,
    /// Project IDs, workspace folder paths, or folder names where ghost suggestions are disabled
    pub disabled_projects: Vec<String>,
    pub agy_bin: Option<String>,
}

impl Default for UserConfig {
    fn default() -> Self {
        Self {
            model: DEFAULT_MODEL.to_string(),
            theme: "auto".to_string(),
            max_chars: DEFAULT_MAX_CHARS,
            max_age_secs: DEFAULT_MAX_AGE_SECS,
            accept_key: "tab".to_string(),
            accept_and_send: true,
            inline_completion: true,
            stacked_picker: true,
            direct_action_chip: true,
            ghost_dock: true,
            workspace_context: true,
            show_menubar: true,
            auto_check_updates: true,
            personalize_style: true,
            paused: false,
            disabled_projects: Vec::new(),
            agy_bin: None,
        }
    }
}

impl UserConfig {
    pub fn parsed_accept_key(&self) -> AcceptKey {
        AcceptKey::parse(&self.accept_key)
    }

    /// Returns true if any non-empty `disabled_projects` entry matches one of the candidate
    /// paths, workspace URIs, project IDs, or conversation titles (case-insensitive).
    pub fn is_project_disabled(&self, candidates: &[&str]) -> bool {
        if self.disabled_projects.is_empty() {
            return false;
        }
        let home = std::env::var("HOME").unwrap_or_default();
        for pattern in &self.disabled_projects {
            let p = pattern.trim();
            if p.is_empty() {
                continue;
            }
            let expanded = if let Some(rest) = p.strip_prefix("~/") {
                if !home.is_empty() {
                    format!("{}/{}", home, rest)
                } else {
                    p.to_string()
                }
            } else {
                p.to_string()
            };
            let needle = expanded.to_lowercase();
            for cand in candidates {
                let hay = cand.trim().to_lowercase();
                if hay.is_empty() {
                    continue;
                }
                if hay == needle || hay.contains(&needle) {
                    return true;
                }
            }
        }
        false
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

pub fn save_config(cfg: &UserConfig) -> std::io::Result<()> {
    let path = config_path();
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let tmp = path.with_extension(format!("json.{}.tmp", std::process::id()));
    let pretty = serde_json::to_string_pretty(cfg).map_err(std::io::Error::other)?;
    fs::write(&tmp, format!("{}\n", pretty))?;
    fs::rename(&tmp, &path)?;
    Ok(())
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
        assert_eq!(cfg.max_age_secs, 604_800);
        assert_eq!(cfg.parsed_accept_key(), AcceptKey::Tab);
        assert!(cfg.disabled_projects.is_empty());
    }

    #[test]
    fn accept_key_parsing_and_matching() {
        assert_eq!(AcceptKey::parse("tab"), AcceptKey::Tab);
        assert_eq!(AcceptKey::parse("right"), AcceptKey::Right);
        assert_eq!(AcceptKey::parse("RightArrow"), AcceptKey::Right);
        assert_eq!(AcceptKey::parse("both"), AcceptKey::Both);
        assert!(AcceptKey::Tab.matches_keycode(48));
        assert!(!AcceptKey::Tab.matches_keycode(124));
        assert!(AcceptKey::Right.matches_keycode(124));
        assert!(!AcceptKey::Right.matches_keycode(48));
        assert!(AcceptKey::Both.matches_keycode(48));
        assert!(AcceptKey::Both.matches_keycode(124));
    }

    #[test]
    fn disabled_projects_matching() {
        let cfg = UserConfig {
            disabled_projects: vec!["secret-repo".into(), "/work/private".into()],
            ..UserConfig::default()
        };
        assert!(cfg.is_project_disabled(&["/Users/dev/secret-repo"]));
        assert!(cfg.is_project_disabled(&["file:///work/private/app"]));
        assert!(cfg.is_project_disabled(&["Secret-Repo"]));
        assert!(!cfg.is_project_disabled(&["/Users/dev/public-repo"]));
    }
}
