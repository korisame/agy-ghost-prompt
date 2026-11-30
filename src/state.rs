use crate::config::load_config;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs;
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

pub const MAX_AGE_SECS: u64 = 1800; // default 30 minutes

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SuggestionEntry {
    /// Primary suggestion (always kept in sync with `suggestions[0]` for backward compatibility)
    pub text: String,
    /// Up to 3 ranked follow-up suggestions (most likely first)
    #[serde(default)]
    pub suggestions: Vec<String>,
    pub conversation_id: String,
    pub window_title: Option<String>,
    pub updated_at: u64,
}

impl SuggestionEntry {
    pub fn from_suggestions(
        mut suggestions: Vec<String>,
        conversation_id: String,
        window_title: Option<String>,
        updated_at: u64,
    ) -> Option<Self> {
        suggestions.retain(|s| !s.trim().is_empty());
        suggestions.truncate(3);
        let primary = suggestions.first()?.clone();
        Some(Self {
            text: primary,
            suggestions,
            conversation_id,
            window_title,
            updated_at,
        })
    }

    /// Returns all non-empty suggestions in ranked order (at least 1 if entry is valid).
    pub fn ranked_list(&self) -> Vec<String> {
        if !self.suggestions.is_empty() {
            return self.suggestions.clone();
        }
        if !self.text.trim().is_empty() {
            return vec![self.text.clone()];
        }
        Vec::new()
    }

    pub fn has_suggestions(&self) -> bool {
        !self.suggestions.is_empty() || !self.text.trim().is_empty()
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct GhostState {
    /// Suggestions keyed by normalized Antigravity window title
    #[serde(default)]
    pub by_title: HashMap<String, SuggestionEntry>,
    /// Most recent suggestion overall (fallback if title changed due to auto-rename)
    pub latest: Option<SuggestionEntry>,
}

pub fn cache_dir() -> PathBuf {
    let home = std::env::var("HOME").unwrap_or_else(|_| "/tmp".to_string());
    PathBuf::from(home).join(".cache").join("agy-ghost-prompt")
}

pub fn state_path() -> PathBuf {
    cache_dir().join("state.json")
}

pub fn log_path() -> PathBuf {
    cache_dir().join("daemon.log")
}

pub fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

pub fn normalize_title(title: &str) -> String {
    let t = title.trim();
    let base = t.split(" - ").next().unwrap_or(t).trim();
    base.trim_end_matches("...")
        .trim_end_matches('…')
        .trim()
        .to_lowercase()
}

pub fn titles_match(a: &str, b: &str) -> bool {
    if a.is_empty() || b.is_empty() {
        return false;
    }
    if a == b {
        return true;
    }
    let min_len = a.len().min(b.len());
    min_len >= 8 && (a.starts_with(b) || b.starts_with(a))
}

pub fn load_state() -> GhostState {
    let path = state_path();
    let Ok(bytes) = fs::read(&path) else {
        return GhostState::default();
    };
    serde_json::from_slice(&bytes).unwrap_or_default()
}

fn write_state_atomic(state: &GhostState) -> std::io::Result<()> {
    let dir = cache_dir();
    fs::create_dir_all(&dir)?;
    let tmp = dir.join(format!("state.{}.tmp", std::process::id()));
    let json = serde_json::to_vec_pretty(state).map_err(std::io::Error::other)?;
    fs::write(&tmp, json)?;
    fs::rename(&tmp, state_path())?;
    Ok(())
}

pub fn save_suggestion(entry: SuggestionEntry) -> std::io::Result<()> {
    let mut state = load_state();
    let now = now_secs();
    let max_age = load_config().max_age_secs;
    state
        .by_title
        .retain(|_, v| now.saturating_sub(v.updated_at) <= max_age);

    if let Some(ref title) = entry.window_title {
        let key = normalize_title(title);
        if !key.is_empty() {
            state
                .by_title
                .retain(|k, v| v.conversation_id != entry.conversation_id && !titles_match(k, &key));
            state.by_title.insert(key, entry.clone());
        }
    }
    state.latest = Some(entry);
    write_state_atomic(&state)
}

pub fn clear_suggestion(conversation_id: &str, window_title: Option<&str>) -> std::io::Result<()> {
    let mut state = load_state();
    let key = window_title.map(normalize_title).unwrap_or_default();
    state.by_title.retain(|k, v| {
        let same_conv = !conversation_id.is_empty() && v.conversation_id == conversation_id;
        let same_title = !key.is_empty() && titles_match(k, &key);
        !(same_conv || same_title)
    });
    if let Some(ref latest) = state.latest {
        let same_conv = !conversation_id.is_empty() && latest.conversation_id == conversation_id;
        let same_title = !key.is_empty()
            && latest
                .window_title
                .as_deref()
                .map(|t| titles_match(&normalize_title(t), &key))
                .unwrap_or(false);
        if same_conv || same_title {
            state.latest = None;
        }
    }
    write_state_atomic(&state)
}

pub fn pick_suggestion<'a>(
    state: &'a GhostState,
    window_title: &str,
) -> Option<&'a SuggestionEntry> {
    pick_suggestion_at_with_age(state, window_title, now_secs(), load_config().max_age_secs)
}

#[allow(dead_code)]
pub fn pick_suggestion_at<'a>(
    state: &'a GhostState,
    window_title: &str,
    now: u64,
) -> Option<&'a SuggestionEntry> {
    pick_suggestion_at_with_age(state, window_title, now, MAX_AGE_SECS)
}

pub fn pick_suggestion_at_with_age<'a>(
    state: &'a GhostState,
    window_title: &str,
    now: u64,
    max_age: u64,
) -> Option<&'a SuggestionEntry> {
    let key = normalize_title(window_title);

    if !key.is_empty() {
        let best = state
            .by_title
            .iter()
            .filter(|(k, entry)| {
                now.saturating_sub(entry.updated_at) <= max_age
                    && entry.has_suggestions()
                    && titles_match(k, &key)
            })
            .max_by_key(|(_, entry)| entry.updated_at)
            .map(|(_, entry)| entry);

        if best.is_some() {
            return best;
        }
    }

    if let Some(ref latest) = state.latest {
        if latest.has_suggestions()
            && now.saturating_sub(latest.updated_at) <= 60
            && (latest.window_title.is_none()
                || key.is_empty()
                || key == "antigravity"
                || key == "new conversation")
        {
            return Some(latest);
        }
    }

    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_window_titles() {
        assert_eq!(
            normalize_title("Building AI Follow-Up Pro..."),
            "building ai follow-up pro"
        );
        assert_eq!(
            normalize_title("Custom YouTube Music App - Outside of Project - Antigravity"),
            "custom youtube music app"
        );
        assert_eq!(normalize_title("Title…"), "title");
    }

    #[test]
    fn picks_newest_prefix_match() {
        let mut st = GhostState::default();
        st.by_title.insert(
            "building ai follow-up pro".into(),
            SuggestionEntry::from_suggestions(
                vec!["old".into()],
                "1".into(),
                Some("Building AI Follow-Up Pro...".into()),
                1000,
            )
            .unwrap(),
        );
        st.by_title.insert(
            "building ai follow-up prompts".into(),
            SuggestionEntry::from_suggestions(
                vec!["new 1".into(), "new 2".into(), "new 3".into()],
                "1".into(),
                Some("Building AI Follow-Up Prompts".into()),
                1050,
            )
            .unwrap(),
        );
        let picked = pick_suggestion_at(&st, "Building AI Follow-Up Pro...", 1060).unwrap();
        assert_eq!(picked.text, "new 1");
        assert_eq!(picked.ranked_list(), vec!["new 1", "new 2", "new 3"]);
    }

    #[test]
    fn does_not_cross_contaminate_unrelated_chats() {
        let mut st = GhostState::default();
        st.by_title.insert(
            "building ai follow-up prompts".into(),
            SuggestionEntry::from_suggestions(
                vec!["check logs".into()],
                "1".into(),
                Some("Building AI Follow-Up Prompts".into()),
                1050,
            )
            .unwrap(),
        );
        st.latest = st.by_title.values().next().cloned();
        assert!(pick_suggestion_at(&st, "Design Pendente Personalizzato", 1060).is_none());
    }

    #[test]
    fn backward_compatible_legacy_state_entry() {
        let legacy = r#"{"text":"Run tests","conversation_id":"1","window_title":"Test","updated_at":100}"#;
        let entry: SuggestionEntry = serde_json::from_str(legacy).unwrap();
        assert_eq!(entry.ranked_list(), vec!["Run tests"]);
    }
}
