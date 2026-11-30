use crate::config::load_config;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs;
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

pub const MAX_AGE_SECS: u64 = 1800; // default 30 minutes

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SuggestionEntry {
    pub text: String,
    pub conversation_id: String,
    pub window_title: Option<String>,
    pub updated_at: u64,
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
    // Antigravity window titles look like:
    //   "My Chat Title - Project - Antigravity"
    //   "Building AI Follow-Up Pro..."
    //   "Building AI Follow-Up Prompts"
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
    // Handle ellipsis truncation in macOS window titles (e.g., "building ai follow-up pro" vs "building ai follow-up prompts")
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
            // Remove older truncated/duplicate keys belonging to the same conversation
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
        // Pick the newest matching entry across exact + prefix-truncated keys
        let best = state
            .by_title
            .iter()
            .filter(|(k, entry)| {
                now.saturating_sub(entry.updated_at) <= max_age
                    && !entry.text.is_empty()
                    && titles_match(k, &key)
            })
            .max_by_key(|(_, entry)| entry.updated_at)
            .map(|(_, entry)| entry);

        if best.is_some() {
            return best;
        }
    }

    // Fallback to latest only if generated very recently (within 60s) and title is generic/unknown
    if let Some(ref latest) = state.latest {
        if !latest.text.is_empty()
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
            SuggestionEntry {
                text: "old".into(),
                conversation_id: "1".into(),
                window_title: Some("Building AI Follow-Up Pro...".into()),
                updated_at: 1000,
            },
        );
        st.by_title.insert(
            "building ai follow-up prompts".into(),
            SuggestionEntry {
                text: "new".into(),
                conversation_id: "1".into(),
                window_title: Some("Building AI Follow-Up Prompts".into()),
                updated_at: 1050,
            },
        );
        let picked = pick_suggestion_at(&st, "Building AI Follow-Up Pro...", 1060).unwrap();
        assert_eq!(picked.text, "new");
    }

    #[test]
    fn does_not_cross_contaminate_unrelated_chats() {
        let mut st = GhostState::default();
        st.by_title.insert(
            "building ai follow-up prompts".into(),
            SuggestionEntry {
                text: "check logs".into(),
                conversation_id: "1".into(),
                window_title: Some("Building AI Follow-Up Prompts".into()),
                updated_at: 1050,
            },
        );
        st.latest = st.by_title.values().next().cloned();
        assert!(pick_suggestion_at(&st, "Design Pendente Personalizzato", 1060).is_none());
    }
}
