use crate::state::cache_dir;
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{mpsc, OnceLock};
use std::time::Duration;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StatsEvent {
    Shown,
    Cycled,
    Dismissed,
    DockOpened,
    ActionOpened,
}

const STATS_CHANNEL_CAP: usize = 128;
const STATS_COALESCE_WINDOW_MS: u64 = 400;
static ASYNC_STATS_TX: OnceLock<mpsc::SyncSender<StatsEvent>> = OnceLock::new();

fn apply_event(st: &mut LocalStats, ev: StatsEvent) {
    match ev {
        StatsEvent::Shown => st.shown_count = st.shown_count.saturating_add(1),
        StatsEvent::Cycled => st.cycled_count = st.cycled_count.saturating_add(1),
        StatsEvent::Dismissed => st.dismissed_count = st.dismissed_count.saturating_add(1),
        StatsEvent::DockOpened => st.dock_opened_count = st.dock_opened_count.saturating_add(1),
        StatsEvent::ActionOpened => {
            st.action_opened_count = st.action_opened_count.saturating_add(1);
        }
    }
}

fn async_stats_sender() -> &'static mpsc::SyncSender<StatsEvent> {
    ASYNC_STATS_TX.get_or_init(|| {
        let (tx, rx) = mpsc::sync_channel::<StatsEvent>(STATS_CHANNEL_CAP);
        let _ = std::thread::Builder::new()
            .name("agy-ghost-stats".to_string())
            .spawn(move || {
                let mut batch: Vec<StatsEvent> = Vec::with_capacity(16);
                while let Ok(first) = rx.recv() {
                    batch.clear();
                    batch.push(first);
                    let deadline = std::time::Instant::now()
                        + Duration::from_millis(STATS_COALESCE_WINDOW_MS);
                    while batch.len() < 64 {
                        let rem = deadline.saturating_duration_since(std::time::Instant::now());
                        if rem.is_zero() {
                            break;
                        }
                        match rx.recv_timeout(rem) {
                            Ok(ev) => batch.push(ev),
                            Err(_) => break,
                        }
                    }
                    mutate_stats(|st| {
                        for &ev in &batch {
                            apply_event(st, ev);
                        }
                    });
                }
            });
        tx
    })
}

pub fn record_async(ev: StatsEvent) {
    let _ = async_stats_sender().try_send(ev);
}

pub fn record_shown_async() {
    record_async(StatsEvent::Shown);
}

pub fn record_cycled_async() {
    record_async(StatsEvent::Cycled);
}

pub fn record_dismissed_async() {
    record_async(StatsEvent::Dismissed);
}

pub fn record_dock_opened_async() {
    record_async(StatsEvent::DockOpened);
}

pub fn record_action_opened_async() {
    record_async(StatsEvent::ActionOpened);
}

const MAX_RECENT_ACCEPTED: usize = 24;
const MAX_RECENT_LATENCIES: usize = 48;
const MAX_STYLE_SNIPPET_CHARS: usize = 95;

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct LocalStats {
    pub shown_count: u64,
    pub accepted_count: u64,
    pub accepted_and_sent_count: u64,
    pub word_accepted_count: u64,
    pub action_opened_count: u64,
    pub dock_opened_count: u64,
    pub cycled_count: u64,
    pub dismissed_count: u64,
    pub generation_count: u64,
    pub total_generation_ms: u64,
    pub timeout_count: u64,
    pub cancelled_count: u64,
    pub total_accepted_chars: u64,
    /// Rolling window of recent generation durations in milliseconds (for Preferences chart)
    pub recent_latencies_ms: Vec<u64>,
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

    /// Returns `(p50_ms, p95_ms)` from the rolling latency ring buffer.
    pub fn latency_percentiles_ms(&self) -> Option<(u64, u64)> {
        if self.recent_latencies_ms.is_empty() {
            return None;
        }
        let mut sorted = self.recent_latencies_ms.clone();
        sorted.sort_unstable();
        let n = sorted.len();
        let p50 = sorted[(n - 1) / 2];
        let p95_idx = ((n - 1) * 95).div_ceil(100).min(n - 1);
        let p95 = sorted[p95_idx];
        Some((p50, p95))
    }

    /// Conservative estimate of seconds saved: ~5 chars/sec typing + ~8s per zero-turn direct open.
    pub fn estimated_secs_saved(&self) -> u64 {
        let chars = if self.total_accepted_chars > 0 {
            self.total_accepted_chars
        } else {
            self.accepted_count.saturating_mul(42)
        };
        (chars / 5).saturating_add(self.action_opened_count.saturating_mul(8))
    }

    pub fn push_latency(&mut self, duration_ms: u64) {
        self.generation_count = self.generation_count.saturating_add(1);
        self.total_generation_ms = self.total_generation_ms.saturating_add(duration_ms);
        self.recent_latencies_ms.push(duration_ms);
        if self.recent_latencies_ms.len() > MAX_RECENT_LATENCIES {
            let excess = self.recent_latencies_ms.len() - MAX_RECENT_LATENCIES;
            self.recent_latencies_ms.drain(..excess);
        }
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
        self.total_accepted_chars = self
            .total_accepted_chars
            .saturating_add(cleaned.chars().count() as u64);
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
    let json = serde_json::to_vec_pretty(stats).map_err(std::io::Error::other)?;
    crate::state::write_file_atomic(path, &json, 0o600)
}

fn mutate_stats<F: FnOnce(&mut LocalStats)>(f: F) {
    let path = stats_path();
    let _ = crate::state::with_file_lock(&path, || {
        let mut st = load_stats_from(&path);
        f(&mut st);
        save_stats_to(&path, &st)
    });
}

pub fn record_accepted(text: &str, sent: bool) {
    mutate_stats(|st| {
        st.push_accepted(text, sent);
    });
}

pub fn record_word_accepted(chunk: &str) {
    let len = chunk.chars().count() as u64;
    mutate_stats(|st| {
        st.word_accepted_count = st.word_accepted_count.saturating_add(1);
        st.total_accepted_chars = st.total_accepted_chars.saturating_add(len);
    });
}

pub fn record_timeout() {
    mutate_stats(|st| {
        st.timeout_count = st.timeout_count.saturating_add(1);
    });
}

pub fn record_cancelled() {
    mutate_stats(|st| {
        st.cancelled_count = st.cancelled_count.saturating_add(1);
    });
}

pub fn record_generation(duration_ms: u64) {
    mutate_stats(|st| {
        st.push_latency(duration_ms);
    });
}

pub fn reset_stats() -> std::io::Result<()> {
    let path = stats_path();
    crate::state::with_file_lock(&path, || {
        if path.exists() {
            fs::remove_file(&path)?;
        }
        Ok(())
    })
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
    println!("  Words accepted:      {}", st.word_accepted_count);
    println!("Direct actions opened: {}", st.action_opened_count);
    println!("Ghost Dock opens:      {}", st.dock_opened_count);
    println!("Suggestions cycled:    {}", st.cycled_count);
    println!("Suggestions dismissed: {}", st.dismissed_count);
    println!(
        "Worker reliability:    {} timeouts, {} cancelled",
        st.timeout_count, st.cancelled_count
    );
    match st.avg_generation_ms() {
        Some(ms) => {
            if let Some((p50, p95)) = st.latency_percentiles_ms() {
                println!(
                    "Avg generation time:   {:.2}s ({} runs, recent p50 {:.2}s / p95 {:.2}s)",
                    ms as f64 / 1000.0,
                    st.generation_count,
                    p50 as f64 / 1000.0,
                    p95 as f64 / 1000.0
                );
            } else {
                println!(
                    "Avg generation time:   {:.2}s ({} runs)",
                    ms as f64 / 1000.0,
                    st.generation_count
                );
            }
        }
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

    #[test]
    fn apply_event_updates_all_async_counters() {
        let mut st = LocalStats::default();
        apply_event(&mut st, StatsEvent::Shown);
        apply_event(&mut st, StatsEvent::Shown);
        apply_event(&mut st, StatsEvent::Cycled);
        apply_event(&mut st, StatsEvent::Dismissed);
        apply_event(&mut st, StatsEvent::DockOpened);
        apply_event(&mut st, StatsEvent::ActionOpened);
        assert_eq!(st.shown_count, 2);
        assert_eq!(st.cycled_count, 1);
        assert_eq!(st.dismissed_count, 1);
        assert_eq!(st.dock_opened_count, 1);
        assert_eq!(st.action_opened_count, 1);
    }
}
