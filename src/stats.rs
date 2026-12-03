use crate::state::cache_dir;
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};

const MAX_RECENT_ACCEPTED: usize = 24;
const MAX_STYLE_SNIPPET_CHARS: usize = 95;

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct LocalStats {
    pub shown_count: u64,
    pub accepted_count: u64,
    pub accepted_and_sent_count: u64,
    pub cycled_count: u64,
    pub dismissed_count: u64,
    pub generation_count: u64,
    pub total_generation_ms: u64,
    /// Ring buffer of the user's most recently accepted prompts (100% local, used for tone/brevity matching)
    pub recent_accepted: Vec<String>,
}

impl LocalStats {
    pub fn acceptance_rate_pct(&self) -> f64 {
        if self.shown_count == 0 {
            0.0
        } else {
            (self.accepted_count as f64 / self.shown_count as f64) * 100.0
        }
    }

    pub fn avg_generation_ms(&self) -> Option<u64> {
        self.total_generation_ms.checked_div(self.generation_count)
    }

    pub fn push_accepted(&mut self, text: &str, sent: bool) {
        self.accepted_count = self.accepted_count.saturating_add(1);
        if sent {
            self.accepted_and_sent_count = self.accepted_and_sent_count.saturating_add(1);
        }
        let cleaned = text.trim();
        if cleaned.is_empty() {
            return;
        }
        let clipped: String = cleaned.chars().take(MAX_STYLE_SNIPPET_CHARS).collect();
        self.recent_accepted
            .retain(|existing| !existing.eq_ignore_ascii_case(&clipped));
        self.recent_accepted.push(clipped);
        if self.recent_accepted.len() > MAX_RECENT_ACCEPTED {
            let excess = self.recent_accepted.len() - MAX_RECENT_ACCEPTED;
            self.recent_accepted.drain(..excess);
        }
    }
}

pub fn stats_path() -> PathBuf {
    cache_dir().join("stats.json")
}

pub fn load_stats_from(path: &Path) -> LocalStats {
    let Ok(bytes) = fs::read(path) else {
        return LocalStats::default();
    };
    serde_json::from_slice(&bytes).unwrap_or_default()
}

pub fn load_stats() -> LocalStats {
    load_stats_from(&stats_path())
}

fn save_stats_to(path: &Path, stats: &LocalStats) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let tmp = path.with_extension(format!("json.{}.tmp", std::process::id()));
    let json = serde_json::to_vec_pretty(stats).map_err(std::io::Error::other)?;
    fs::write(&tmp, json)?;
    fs::rename(&tmp, path)?;
    Ok(())
}

fn mutate_stats<F: FnOnce(&mut LocalStats)>(f: F) {
    let path = stats_path();
    let mut st = load_stats_from(&path);
    f(&mut st);
    let _ = save_stats_to(&path, &st);
}

pub fn record_shown() {
    mutate_stats(|st| {
        st.shown_count = st.shown_count.saturating_add(1);
    });
}

pub fn record_accepted(text: &str, sent: bool) {
    mutate_stats(|st| {
        st.push_accepted(text, sent);
    });
}

pub fn record_cycled() {
    mutate_stats(|st| {
        st.cycled_count = st.cycled_count.saturating_add(1);
    });
}

pub fn record_dismissed() {
    mutate_stats(|st| {
        st.dismissed_count = st.dismissed_count.saturating_add(1);
    });
}

pub fn record_generation(duration_ms: u64) {
    mutate_stats(|st| {
        st.generation_count = st.generation_count.saturating_add(1);
        st.total_generation_ms = st.total_generation_ms.saturating_add(duration_ms);
    });
}

pub fn reset_stats() -> std::io::Result<()> {
    let path = stats_path();
    if path.exists() {
        fs::remove_file(&path)?;
    }
    Ok(())
}

/// Returns recently accepted prompts newest-first (for Fish-shell inline prefix completion).
pub fn recent_accepted_prompts() -> Vec<String> {
    let mut items = load_stats().recent_accepted;
    items.reverse();
    items
}

pub fn recent_style_examples(limit: usize) -> Vec<String> {
    let st = load_stats();
    let len = st.recent_accepted.len();
    if len < 2 || limit == 0 {
        return Vec::new();
    }
    let start = len.saturating_sub(limit);
    st.recent_accepted[start..].to_vec()
}

pub fn print_stats() {
    let st = load_stats();
    println!("Stats file: {}", stats_path().display());
    println!("Suggestions shown:     {}", st.shown_count);
    println!(
        "Suggestions accepted:  {} ({:.1}%)",
        st.accepted_count,
        st.acceptance_rate_pct()
    );
    println!("  Accepted & sent:     {}", st.accepted_and_sent_count);
    println!("Suggestions cycled:    {}", st.cycled_count);
    println!("Suggestions dismissed: {}", st.dismissed_count);
    match st.avg_generation_ms() {
        Some(ms) => println!(
            "Avg generation time:   {:.2}s ({} runs)",
            ms as f64 / 1000.0,
            st.generation_count
        ),
        None => println!("Avg generation time:   n/a"),
    }
    if !st.recent_accepted.is_empty() {
        println!("Recent accepted style anchors:");
        for (i, item) in st.recent_accepted.iter().rev().enumerate() {
            println!("  {}. {:?}", i + 1, item);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::now_secs;

    #[test]
    fn stats_ring_buffer_dedup_and_rates() {
        let mut st = LocalStats {
            shown_count: 10,
            ..Default::default()
        };
        let total = MAX_RECENT_ACCEPTED + 4;
        for i in 0..total {
            st.push_accepted(&format!("Prompt {}", i), i % 2 == 0);
        }
        let last_label = format!("prompt {}", total - 1);
        st.push_accepted(&last_label, false); // duplicate case-insensitive -> moves to end without dup

        assert_eq!(st.accepted_count, (total + 1) as u64);
        assert_eq!(st.recent_accepted.len(), MAX_RECENT_ACCEPTED);
        assert_eq!(
            st.recent_accepted.last().map(String::as_str),
            Some(last_label.as_str())
        );
    }

    #[test]
    fn stats_roundtrip_on_disk() {
        let path = std::env::temp_dir().join(format!(
            "agy-ghost-stats-test-{}-{}.json",
            std::process::id(),
            now_secs()
        ));
        let mut st = LocalStats {
            shown_count: 4,
            generation_count: 2,
            total_generation_ms: 3400,
            ..Default::default()
        };
        st.push_accepted("Run cargo test", true);
        save_stats_to(&path, &st).unwrap();
        let loaded = load_stats_from(&path);
        assert_eq!(loaded, st);
        assert_eq!(loaded.avg_generation_ms(), Some(1700));
        let _ = fs::remove_file(&path);
    }
}
