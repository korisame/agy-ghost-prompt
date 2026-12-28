use crate::config::{load_config, DEFAULT_MAX_AGE_SECS};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::os::fd::AsRawFd;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

static TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

pub const MAX_AGE_SECS: u64 = DEFAULT_MAX_AGE_SECS; // default 7 days
const MAX_BY_TITLE_ENTRIES: usize = 100;
#[cfg(not(test))]
pub const MAX_LOG_BYTES: u64 = 512 * 1024; // 512 KB cap per log file
#[cfg(not(test))]
const LOG_KEEP_BYTES: usize = 256 * 1024; // keep newest 256 KB on rotation

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ActionChip {
    /// Compact label displayed on the chip (e.g. "Open report-v4.md")
    pub label: String,
    /// Verified existing absolute local path to open with `/usr/bin/open`
    pub path: String,
    #[serde(default)]
    pub is_dir: bool,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum AttentionKind {
    Error,
    Question,
    Deliverable,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SuggestionEntry {
    /// Primary suggestion (always kept in sync with `suggestions[0]` for backward compatibility)
    pub text: String,
    /// Up to 3 ranked follow-up suggestions (most likely first)
    #[serde(default)]
    pub suggestions: Vec<String>,
    /// Optional verified local files/folders mentioned in the latest reply (0-turn Option+O open)
    #[serde(default)]
    pub actions: Vec<ActionChip>,
    /// Optional project bucket key used by the local self-learning feedback loop
    #[serde(default)]
    pub project_key: Option<String>,
    /// Optional compact 1-2 line summary of the assistant's latest reply (shown in Ghost Dock)
    #[serde(default)]
    pub last_assistant_snippet: Option<String>,
    /// Optional lightweight attention badge (`error`, `question`, `deliverable`)
    #[serde(default)]
    pub attention: Option<AttentionKind>,
    /// Optional source transcript path (enables instant in-place `R` regeneration in Ghost Dock)
    #[serde(default)]
    pub transcript_path: Option<String>,
    /// Monotonic user turn counter at generation time (prevents stale turns from surviving)
    #[serde(default)]
    pub user_turn_count: usize,
    pub conversation_id: String,
    pub window_title: Option<String>,
    pub updated_at: u64,
}

impl SuggestionEntry {
    pub fn from_suggestions(
        suggestions: Vec<String>,
        conversation_id: String,
        window_title: Option<String>,
        updated_at: u64,
    ) -> Option<Self> {
        Self::from_parts(suggestions, Vec::new(), None, conversation_id, window_title, updated_at)
    }

    pub fn from_parts(
        mut suggestions: Vec<String>,
        mut actions: Vec<ActionChip>,
        project_key: Option<String>,
        conversation_id: String,
        window_title: Option<String>,
        updated_at: u64,
    ) -> Option<Self> {
        suggestions.retain(|s| !s.trim().is_empty());
        suggestions.truncate(3);
        actions.retain(|a| !a.path.trim().is_empty() && !a.label.trim().is_empty());
        actions.truncate(3);
        if suggestions.is_empty() && actions.is_empty() {
            return None;
        }
        let primary = suggestions.first().cloned().unwrap_or_default();
        Some(Self {
            text: primary,
            suggestions,
            actions,
            project_key,
            last_assistant_snippet: None,
            attention: None,
            transcript_path: None,
            user_turn_count: 0,
            conversation_id,
            window_title,
            updated_at,
        })
    }

    pub fn with_context(
        mut self,
        last_assistant_snippet: Option<String>,
        attention: Option<AttentionKind>,
        transcript_path: Option<String>,
    ) -> Self {
        self.last_assistant_snippet = last_assistant_snippet
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        self.attention = attention;
        self.transcript_path = transcript_path
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        self
    }

    pub fn with_turn_count(mut self, user_turn_count: usize) -> Self {
        self.user_turn_count = user_turn_count;
        self
    }

    /// Returns all non-empty suggestions in ranked order (at least 1 if entry has text suggestions).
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
        !self.suggestions.is_empty() || !self.text.trim().is_empty() || !self.actions.is_empty()
    }

    pub fn has_text_suggestions(&self) -> bool {
        !self.suggestions.is_empty() || !self.text.trim().is_empty()
    }

    pub fn primary_existing_action(&self) -> Option<&ActionChip> {
        self.actions.iter().find(|a| Path::new(&a.path).exists())
    }

    pub fn existing_actions(&self) -> Vec<ActionChip> {
        self.actions
            .iter()
            .filter(|a| Path::new(&a.path).exists())
            .cloned()
            .collect()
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

pub fn ui_command_path() -> PathBuf {
    cache_dir().join("ui_command.json")
}

pub fn ensure_private_dir(dir: &Path) -> std::io::Result<()> {
    fs::create_dir_all(dir)?;
    fs::set_permissions(dir, fs::Permissions::from_mode(0o700))
}

fn ensure_parent_dir(path: &Path) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        if parent == cache_dir() {
            ensure_private_dir(parent)?;
        } else {
            fs::create_dir_all(parent)?;
        }
    }
    Ok(())
}

/// Enforces private owner-only permissions on the cache directory (0700) and its
/// sensitive state, log, and socket files (0600).
pub fn harden_cache_permissions() {
    let dir = cache_dir();
    let _ = ensure_private_dir(&dir);
    for name in [
        "state.json",
        "learning.json",
        "stats.json",
        "update_check.json",
        "daemon.log",
        "hook.log",
        "worker.sock",
    ] {
        let p = dir.join(name);
        if let Err(e) = fs::set_permissions(&p, fs::Permissions::from_mode(0o600)) {
            if e.kind() != std::io::ErrorKind::NotFound {
                let _ = e;
            }
        }
    }
}

/// Writes `bytes` atomically to `path` using a unique sibling temp file created exclusively
/// with `mode` permissions (`O_CREAT | O_EXCL`), preventing intra-process temp collisions.
pub fn write_file_atomic(path: &Path, bytes: &[u8], mode: u32) -> std::io::Result<()> {
    ensure_parent_dir(path)?;
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("file");
    let pid = std::process::id();

    let mut last_err = None;
    let mut opened = None;
    for _ in 0..8 {
        let seq = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let tmp = parent.join(format!(".{}.{}.{}.tmp", name, pid, seq));
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(mode)
            .open(&tmp)
        {
            Ok(file) => {
                opened = Some((tmp, file));
                break;
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                last_err = Some(e);
            }
            Err(e) => return Err(e),
        }
    }
    let (tmp, mut file) = opened.ok_or_else(|| {
        last_err.unwrap_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::AlreadyExists,
                "failed to allocate unique temp file",
            )
        })
    })?;

    let write_res = (|| -> std::io::Result<()> {
        file.write_all(bytes)?;
        file.flush()?;
        Ok(())
    })();
    drop(file);
    if let Err(e) = write_res {
        let _ = fs::remove_file(&tmp);
        return Err(e);
    }
    if let Err(e) = fs::rename(&tmp, path) {
        let _ = fs::remove_file(&tmp);
        return Err(e);
    }
    Ok(())
}

/// Runs `f` while holding an exclusive BSD `flock` on a persistent sibling `.lock` file.
/// On macOS, `flock` locks per open file description, serializing both threads in the same
/// daemon and separate CLI/hook processes cleanly without lost updates.
pub fn with_file_lock<T, F: FnOnce() -> std::io::Result<T>>(
    target_path: &Path,
    f: F,
) -> std::io::Result<T> {
    ensure_parent_dir(target_path)?;
    let parent = target_path.parent().unwrap_or_else(|| Path::new("."));
    let name = target_path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("file");
    let lock_path = parent.join(format!(".{}.lock", name));
    let lock_file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(&lock_path)?;
    let fd = lock_file.as_raw_fd();
    loop {
        let rc = unsafe { libc::flock(fd, libc::LOCK_EX) };
        if rc == 0 {
            break;
        }
        let err = std::io::Error::last_os_error();
        if err.raw_os_error() == Some(libc::EINTR) {
            continue;
        }
        return Err(err);
    }
    // Dropping `lock_file` releases the flock automatically even on error/early return.
    let res = f();
    drop(lock_file);
    res
}

/// Sends a lightweight one-shot UI command (`"open_prefs"` / `"open_dock"`) to the running
/// daemon by atomically writing `~/.cache/agy-ghost-prompt/ui_command.json`, waking its
/// existing kernel `kqueue` watcher in <20ms with zero polling.
pub fn send_ui_command(cmd: &str) -> std::io::Result<()> {
    let payload = serde_json::json!({ "cmd": cmd, "ts": now_secs() }).to_string();
    write_file_atomic(&ui_command_path(), payload.as_bytes(), 0o600)
}

/// Consumes any pending UI command written by CLI helpers (`prefs` / `dock`).
pub fn take_ui_command() -> Option<String> {
    let path = ui_command_path();
    let bytes = fs::read(&path).ok()?;
    let _ = fs::remove_file(&path);
    let val: serde_json::Value = serde_json::from_slice(&bytes).ok()?;
    let ts = val.get("ts").and_then(|v| v.as_u64()).unwrap_or(0);
    if now_secs().saturating_sub(ts) > 15 {
        return None;
    }
    val.get("cmd")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from)
}

/// Returns unexpired suggestion entries deduplicated by `conversation_id`, sorted newest-first
/// (used by the Multi-Chat Ghost Dock triage palette).
pub fn active_entries_sorted(state: &GhostState, now: u64, max_age: u64) -> Vec<SuggestionEntry> {
    let mut by_conv: HashMap<String, SuggestionEntry> = HashMap::new();
    let mut unnamed: Vec<SuggestionEntry> = Vec::new();
    for entry in state.by_title.values() {
        if now.saturating_sub(entry.updated_at) > max_age || !entry.has_suggestions() {
            continue;
        }
        if entry.conversation_id == "test" {
            continue;
        }
        if entry.conversation_id.is_empty() {
            unnamed.push(entry.clone());
        } else {
            let replace = by_conv
                .get(&entry.conversation_id)
                .map(|cur| entry.updated_at > cur.updated_at)
                .unwrap_or(true);
            if replace {
                by_conv.insert(entry.conversation_id.clone(), entry.clone());
            }
        }
    }
    if let Some(ref latest) = state.latest {
        if now.saturating_sub(latest.updated_at) <= max_age
            && latest.has_suggestions()
            && latest.conversation_id != "test"
            && !latest.conversation_id.is_empty()
            && !by_conv.contains_key(&latest.conversation_id)
        {
            by_conv.insert(latest.conversation_id.clone(), latest.clone());
        }
    }
    let mut out: Vec<SuggestionEntry> = by_conv.into_values().chain(unnamed).collect();
    out.sort_by_key(|a| std::cmp::Reverse(a.updated_at));
    out
}

/// Appends a single timestamped line to `path`, rotating cleanly when the file exceeds `MAX_LOG_BYTES`
/// by keeping the newest `LOG_KEEP_BYTES` aligned to a newline boundary.
pub fn append_rotated_log_with_cap(path: &Path, msg: &str, max_bytes: u64, keep_bytes: usize) {
    let _ = with_file_lock(path, || {
        if let Ok(meta) = fs::metadata(path) {
            if meta.len() >= max_bytes {
                if let Ok(bytes) = fs::read(path) {
                    let start = bytes.len().saturating_sub(keep_bytes);
                    let aligned = bytes[start..]
                        .iter()
                        .position(|&b| b == b'\n')
                        .map(|p| start + p + 1)
                        .unwrap_or(start);
                    let _ = write_file_atomic(path, &bytes[aligned..], 0o600);
                }
            }
        }
        if let Ok(mut f) = OpenOptions::new()
            .create(true)
            .append(true)
            .mode(0o600)
            .open(path)
        {
            let _ = writeln!(f, "[{}] {}", now_secs(), msg);
        }
        Ok(())
    });
}

pub fn append_rotated_log(path: &Path, msg: &str) {
    #[cfg(test)]
    {
        let _ = (path, msg);
    }
    #[cfg(not(test))]
    {
        append_rotated_log_with_cap(path, msg, MAX_LOG_BYTES, LOG_KEEP_BYTES);
    }
}

pub fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

pub fn is_truncated_title(title: &str) -> bool {
    let t = title.trim();
    let base = t.split(" - ").next().unwrap_or(t).trim();
    base.ends_with("...") || base.ends_with('…')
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
    min_len >= 16 && (a.starts_with(b) || b.starts_with(a))
}

/// Matches a normalized stored title key against a raw Antigravity window title,
/// allowing shorter prefix matches (down to 8 chars) ONLY when the window title
/// was explicitly truncated with `...` / `…` by Antigravity's header bar.
pub fn titles_match_window(stored_key: &str, raw_window_title: &str) -> bool {
    let key = normalize_title(raw_window_title);
    if stored_key.is_empty() || key.is_empty() {
        return false;
    }
    if titles_match(stored_key, &key) {
        return true;
    }
    is_truncated_title(raw_window_title) && key.len() >= 8 && stored_key.starts_with(&key)
}

pub fn load_state() -> GhostState {
    let path = state_path();
    let Ok(bytes) = fs::read(&path) else {
        return GhostState::default();
    };
    serde_json::from_slice(&bytes).unwrap_or_default()
}

fn write_state_atomic(state: &GhostState) -> std::io::Result<()> {
    let json = serde_json::to_vec_pretty(state).map_err(std::io::Error::other)?;
    write_file_atomic(&state_path(), &json, 0o600)
}

pub fn is_generic_window_title(title: &str) -> bool {
    let key = normalize_title(title);
    matches!(
        key.as_str(),
        "" | "antigravity"
            | "new conversation"
            | "nuova conversazione"
            | "nouvelle conversation"
            | "neue unterhaltung"
            | "nueva conversación"
            | "nova conversa"
    )
}

pub fn known_title_for_conversation(state: &GhostState, conversation_id: &str) -> Option<String> {
    if conversation_id.is_empty() {
        return None;
    }
    state
        .by_title
        .values()
        .filter(|e| e.conversation_id == conversation_id)
        .max_by_key(|e| e.updated_at)
        .and_then(|e| e.window_title.clone())
        .or_else(|| {
            state
                .latest
                .as_ref()
                .filter(|e| e.conversation_id == conversation_id)
                .and_then(|e| e.window_title.clone())
        })
}

pub fn title_belongs_to_other_conversation(
    state: &GhostState,
    window_title: &str,
    conversation_id: &str,
) -> bool {
    if conversation_id.is_empty() || is_generic_window_title(window_title) {
        return false;
    }
    state.by_title.iter().any(|(k, v)| {
        titles_match_window(k, window_title)
            && !v.conversation_id.is_empty()
            && v.conversation_id != conversation_id
    })
}

/// Saves `entry` into `state` enforcing monotonic `user_turn_count` per `conversation_id`.
/// Returns `false` if a strictly newer turn for the same conversation is already stored.
pub fn save_suggestion_to_state(
    state: &mut GhostState,
    entry: SuggestionEntry,
    now: u64,
    max_age: u64,
) -> bool {
    state
        .by_title
        .retain(|_, v| now.saturating_sub(v.updated_at) <= max_age);

    if entry.user_turn_count > 0 && !entry.conversation_id.is_empty() {
        let newer_in_by_title = state.by_title.values().any(|existing| {
            existing.conversation_id == entry.conversation_id
                && existing.user_turn_count > entry.user_turn_count
        });
        let newer_in_latest = state.latest.as_ref().is_some_and(|existing| {
            existing.conversation_id == entry.conversation_id
                && existing.user_turn_count > entry.user_turn_count
        });
        if newer_in_by_title || newer_in_latest {
            return false;
        }
    }

    if let Some(ref title) = entry.window_title {
        let key = normalize_title(title);
        if !key.is_empty() {
            state
                .by_title
                .retain(|k, v| v.conversation_id != entry.conversation_id && !titles_match(k, &key));
            state.by_title.insert(key, entry.clone());
        }
    }

    if state.by_title.len() > MAX_BY_TITLE_ENTRIES {
        let mut by_age: Vec<(String, u64)> = state
            .by_title
            .iter()
            .map(|(k, v)| (k.clone(), v.updated_at))
            .collect();
        by_age.sort_by_key(|(_, ts)| *ts);
        let to_drop = state.by_title.len().saturating_sub(MAX_BY_TITLE_ENTRIES);
        for (k, _) in by_age.into_iter().take(to_drop) {
            state.by_title.remove(&k);
        }
    }

    state.latest = Some(entry);
    true
}

pub fn save_suggestion(entry: SuggestionEntry) -> std::io::Result<()> {
    with_file_lock(&state_path(), || {
        let mut state = load_state();
        let now = now_secs();
        let max_age = load_config().max_age_secs;
        if !save_suggestion_to_state(&mut state, entry, now, max_age) {
            return Ok(());
        }
        write_state_atomic(&state)
    })
}

fn is_stale_for_turn(existing: &SuggestionEntry, conversation_id: &str, new_turn_count: usize) -> bool {
    if conversation_id.is_empty() || existing.conversation_id != conversation_id {
        return false;
    }
    (existing.user_turn_count > 0 && existing.user_turn_count < new_turn_count)
        || (existing.user_turn_count == 0 && new_turn_count > 1)
}

/// Clears suggestions belonging to an older turn for `conversation_id`, while preserving
/// entries from the same turn (so Ghost Dock `R` regeneration stays flicker-free).
pub fn clear_stale_turn_in_state(
    state: &mut GhostState,
    conversation_id: &str,
    new_turn_count: usize,
    window_title: Option<&str>,
) -> bool {
    let mut removed = false;
    state.by_title.retain(|k, v| {
        let stale_conv = is_stale_for_turn(v, conversation_id, new_turn_count);
        let stale_title = window_title
            .map(|t| titles_match_window(k, t) && is_stale_for_turn(v, conversation_id, new_turn_count))
            .unwrap_or(false);
        if stale_conv || stale_title {
            removed = true;
            false
        } else {
            true
        }
    });
    if let Some(ref latest) = state.latest {
        if is_stale_for_turn(latest, conversation_id, new_turn_count) {
            state.latest = None;
            removed = true;
        }
    }
    removed
}

pub fn clear_stale_turn_for_conversation(
    conversation_id: &str,
    new_turn_count: usize,
    window_title: Option<&str>,
) -> std::io::Result<bool> {
    if conversation_id.is_empty() || new_turn_count == 0 {
        return Ok(false);
    }
    with_file_lock(&state_path(), || {
        let mut state = load_state();
        if clear_stale_turn_in_state(&mut state, conversation_id, new_turn_count, window_title) {
            write_state_atomic(&state)?;
            Ok(true)
        } else {
            Ok(false)
        }
    })
}

pub fn clear_suggestion(conversation_id: &str, window_title: Option<&str>) -> std::io::Result<()> {
    with_file_lock(&state_path(), || {
        let mut state = load_state();
        state.by_title.retain(|k, v| {
            let same_conv = !conversation_id.is_empty() && v.conversation_id == conversation_id;
            let same_title = window_title
                .map(|t| titles_match_window(k, t))
                .unwrap_or(false);
            !(same_conv || same_title)
        });
        if let Some(ref latest) = state.latest {
            let same_conv = !conversation_id.is_empty() && latest.conversation_id == conversation_id;
            let same_title = window_title
                .and_then(|wt| {
                    latest
                        .window_title
                        .as_deref()
                        .map(|lt| titles_match_window(&normalize_title(lt), wt))
                })
                .unwrap_or(false);
            if same_conv || same_title {
                state.latest = None;
            }
        }
        write_state_atomic(&state)
    })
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
                    && titles_match_window(k, window_title)
            })
            .max_by_key(|(_, entry)| entry.updated_at)
            .map(|(_, entry)| entry);

        if best.is_some() {
            return best;
        }
    }

    if let Some(ref latest) = state.latest {
        let latest_is_untitled = latest
            .window_title
            .as_deref()
            .map(is_generic_window_title)
            .unwrap_or(true);
        if latest.has_suggestions()
            && now.saturating_sub(latest.updated_at) <= 60
            && is_generic_window_title(window_title)
            && latest_is_untitled
        {
            return Some(latest);
        }
    }

    None
}

/// Fallback lookup by exact `conversation_id` when a chat was manually renamed
/// or auto-titled after its suggestions were saved under a previous title.
pub fn pick_suggestion_by_conversation_id<'a>(
    state: &'a GhostState,
    conversation_id: &str,
) -> Option<&'a SuggestionEntry> {
    pick_suggestion_by_conversation_id_at_with_age(
        state,
        conversation_id,
        now_secs(),
        load_config().max_age_secs,
    )
}

#[allow(dead_code)]
pub fn pick_suggestion_by_conversation_id_at<'a>(
    state: &'a GhostState,
    conversation_id: &str,
    now: u64,
) -> Option<&'a SuggestionEntry> {
    pick_suggestion_by_conversation_id_at_with_age(state, conversation_id, now, MAX_AGE_SECS)
}

pub fn pick_suggestion_by_conversation_id_at_with_age<'a>(
    state: &'a GhostState,
    conversation_id: &str,
    now: u64,
    max_age: u64,
) -> Option<&'a SuggestionEntry> {
    if conversation_id.is_empty() {
        return None;
    }

    let best_by_title = state
        .by_title
        .values()
        .filter(|entry| {
            entry.conversation_id == conversation_id
                && now.saturating_sub(entry.updated_at) <= max_age
                && entry.has_suggestions()
        })
        .max_by_key(|entry| entry.updated_at);

    let best_latest = state.latest.as_ref().filter(|entry| {
        entry.conversation_id == conversation_id
            && now.saturating_sub(entry.updated_at) <= max_age
            && entry.has_suggestions()
    });

    match (best_by_title, best_latest) {
        (Some(a), Some(b)) => Some(if b.updated_at > a.updated_at { b } else { a }),
        (Some(a), None) => Some(a),
        (None, Some(b)) => Some(b),
        (None, None) => None,
    }
}

/// Locale-agnostic lookup using Antigravity's `AXURL` metadata (`conversation_id` and
/// `is_new_conversation`) when available, falling back safely to title matching.
pub fn pick_suggestion_for_window<'a>(
    state: &'a GhostState,
    window_title: &str,
    active_conv_id: Option<&str>,
    is_new_conversation: bool,
) -> Option<&'a SuggestionEntry> {
    pick_suggestion_for_window_at_with_age(
        state,
        window_title,
        active_conv_id,
        is_new_conversation,
        now_secs(),
        load_config().max_age_secs,
    )
}

pub fn pick_suggestion_for_window_at_with_age<'a>(
    state: &'a GhostState,
    window_title: &str,
    active_conv_id: Option<&str>,
    is_new_conversation: bool,
    now: u64,
    max_age: u64,
) -> Option<&'a SuggestionEntry> {
    if let Some(cid) = active_conv_id.filter(|c| !c.is_empty()) {
        if let Some(entry) = pick_suggestion_by_conversation_id_at_with_age(state, cid, now, max_age)
        {
            return Some(entry);
        }
        return pick_suggestion_at_with_age(state, window_title, now, max_age).filter(|entry| {
            entry.conversation_id.is_empty()
                || entry.conversation_id == "test"
                || entry.conversation_id == cid
        });
    }

    if is_new_conversation {
        if let Some(ref latest) = state.latest {
            let latest_is_untitled = latest
                .window_title
                .as_deref()
                .map(is_generic_window_title)
                .unwrap_or(true);
            if latest.has_suggestions()
                && now.saturating_sub(latest.updated_at) <= 60
                && latest_is_untitled
            {
                return Some(latest);
            }
        }
    }

    pick_suggestion_at_with_age(state, window_title, now, max_age)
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

    #[test]
    fn keeps_suggestions_across_overnight_breaks() {
        let mut st = GhostState::default();
        st.by_title.insert(
            "building ai follow-up prompts".into(),
            SuggestionEntry::from_suggestions(
                vec!["Update my X banner too".into()],
                "conv-a".into(),
                Some("Building AI Follow-Up Prompts".into()),
                1_000_000,
            )
            .unwrap(),
        );
        // 19 hours later: still valid
        let picked = pick_suggestion_at(&st, "Building AI Follow-Up Prompts", 1_000_000 + 19 * 3600);
        assert_eq!(picked.map(|e| e.text.as_str()), Some("Update my X banner too"));

        // 8 days later: expired
        let expired =
            pick_suggestion_at(&st, "Building AI Follow-Up Prompts", 1_000_000 + 8 * 86_400);
        assert!(expired.is_none());
    }

    #[test]
    fn known_title_and_foreign_title_detection() {
        let mut st = GhostState::default();
        st.by_title.insert(
            "analisi b2b graziella pontevecchio".into(),
            SuggestionEntry::from_suggestions(
                vec!["Verifica il sito".into()],
                "conv-b2b".into(),
                Some("Analisi B2B Graziella Pontevecchio".into()),
                2000,
            )
            .unwrap(),
        );

        assert_eq!(
            known_title_for_conversation(&st, "conv-b2b").as_deref(),
            Some("Analisi B2B Graziella Pontevecchio")
        );
        assert!(title_belongs_to_other_conversation(
            &st,
            "Analisi B2B Graziella Pon...",
            "conv-followups"
        ));
        assert!(!title_belongs_to_other_conversation(
            &st,
            "Analisi B2B Graziella Pon...",
            "conv-b2b"
        ));
        assert!(!title_belongs_to_other_conversation(
            &st,
            "New Conversation",
            "conv-followups"
        ));
    }

    #[test]
    fn untitled_latest_does_not_leak_onto_titled_chat() {
        let st = GhostState {
            latest: SuggestionEntry::from_suggestions(
                vec!["Fresh chat reply".into()],
                "conv-new".into(),
                None,
                5000,
            ),
            ..Default::default()
        };
        assert!(pick_suggestion_at(&st, "New Conversation", 5010).is_some());
        assert!(pick_suggestion_at(&st, "Antigravity", 5010).is_some());
        assert!(pick_suggestion_at(&st, "Building AI Follow-Up Prompts", 5010).is_none());
    }

    #[test]
    fn titled_latest_does_not_leak_into_new_conversation() {
        let entry = SuggestionEntry::from_suggestions(
            vec!["Sistema il bug di SmartLB".into()],
            "conv-smartlb".into(),
            Some("Mi Controlly Smartlb Setup".into()),
            5000,
        )
        .unwrap();
        let mut st = GhostState::default();
        st.by_title
            .insert("mi controlly smartlb setup".into(), entry.clone());
        st.latest = Some(entry);

        // Must match its own chat, but NEVER leak into a fresh "New Conversation"
        assert!(pick_suggestion_at(&st, "Mi Controlly Smartlb Setup", 5010).is_some());
        assert!(pick_suggestion_at(&st, "New Conversation", 5010).is_none());
        assert!(pick_suggestion_at(&st, "Antigravity", 5010).is_none());
    }

    #[test]
    fn short_non_truncated_titles_do_not_collide_while_truncated_matches() {
        let mut st = GhostState::default();
        st.by_title.insert(
            "fix auth token refresh".into(),
            SuggestionEntry::from_suggestions(
                vec!["Run auth tests".into()],
                "conv-auth".into(),
                Some("Fix Auth Token Refresh".into()),
                5000,
            )
            .unwrap(),
        );
        // Distinct short non-truncated chat title must NOT collide
        assert!(pick_suggestion_at(&st, "Fix Auth", 5010).is_none());
        assert!(pick_suggestion_at(&st, "Fix Auth Flow", 5010).is_none());
        // Narrow header truncation with explicit ellipsis MUST still match
        assert_eq!(
            pick_suggestion_at(&st, "Fix Auth...", 5010).map(|e| e.text.as_str()),
            Some("Run auth tests")
        );
    }

    #[test]
    fn picks_renamed_chat_by_conversation_id_and_respects_expiry() {
        let mut st = GhostState::default();
        let entry = SuggestionEntry::from_suggestions(
            vec!["Show the new CHANGELOG.md".into()],
            "conv-renamed".into(),
            Some("Building AI Follow-Up Prompts".into()),
            10_000,
        )
        .unwrap();
        st.by_title
            .insert("building ai follow-up prompts".into(), entry);

        // Title lookup misses once the user renames the chat to "Ghost prompt"
        assert!(pick_suggestion_at(&st, "Ghost prompt - Outside of...", 10_500).is_none());

        // Conversation ID fallback still finds the unexpired suggestion
        assert_eq!(
            pick_suggestion_by_conversation_id_at(&st, "conv-renamed", 10_500)
                .map(|e| e.text.as_str()),
            Some("Show the new CHANGELOG.md")
        );
        // Unrelated conversation IDs never match
        assert!(pick_suggestion_by_conversation_id_at(&st, "conv-other", 10_500).is_none());
        // Expired entries are still ignored
        assert!(
            pick_suggestion_by_conversation_id_at(&st, "conv-renamed", 10_000 + MAX_AGE_SECS + 1)
                .is_none()
        );

        // Auto-titled first turn saved only in `latest` (window_title: None) also resolves
        let st_latest = GhostState {
            latest: SuggestionEntry::from_suggestions(
                vec!["Run cargo test".into()],
                "conv-fresh".into(),
                None,
                20_000,
            ),
            ..Default::default()
        };
        assert!(pick_suggestion_at(&st_latest, "Fix Docker Build", 20_010).is_none());
        assert_eq!(
            pick_suggestion_by_conversation_id_at(&st_latest, "conv-fresh", 20_010)
                .map(|e| e.text.as_str()),
            Some("Run cargo test")
        );
    }

    #[test]
    fn rotates_logs_when_exceeding_cap() {
        let path = std::env::temp_dir().join(format!(
            "agy-ghost-log-rotate-{}-{}.log",
            std::process::id(),
            now_secs()
        ));
        let _ = fs::remove_file(&path);
        for i in 0..40 {
            append_rotated_log_with_cap(&path, &format!("entry-{:03}-payload-data", i), 256, 128);
        }
        let content = fs::read_to_string(&path).unwrap();
        assert!(content.len() < 320, "log should stay bounded, got {} bytes", content.len());
        assert!(content.contains("entry-039-payload-data"));
        assert!(!content.contains("entry-000-payload-data"));
        let _ = fs::remove_file(&path);
    }

    #[test]
    fn enforces_monotonic_user_turn_count_and_clears_stale_turns_only() {
        let mut st = GhostState::default();
        let t5 = SuggestionEntry::from_suggestions(
            vec!["Turn 5 prompt".into()],
            "conv-long".into(),
            Some("Long Session".into()),
            1000,
        )
        .unwrap()
        .with_turn_count(5);
        assert!(save_suggestion_to_state(&mut st, t5, 1000, MAX_AGE_SECS));

        // Older turn 4 arriving late must be rejected
        let t4 = SuggestionEntry::from_suggestions(
            vec!["Stale turn 4 prompt".into()],
            "conv-long".into(),
            Some("Long Session".into()),
            1010,
        )
        .unwrap()
        .with_turn_count(4);
        assert!(!save_suggestion_to_state(&mut st, t4, 1010, MAX_AGE_SECS));
        assert_eq!(st.by_title["long session"].text, "Turn 5 prompt");

        // Same-turn R regeneration does NOT clear turn 5
        assert!(!clear_stale_turn_in_state(&mut st, "conv-long", 5, Some("Long Session")));
        assert!(st.by_title.contains_key("long session"));

        // Advancing to turn 6 clears stale turn 5 immediately
        assert!(clear_stale_turn_in_state(&mut st, "conv-long", 6, Some("Long Session")));
        assert!(!st.by_title.contains_key("long session"));
        assert!(st.latest.is_none());

        // Legacy turn=0 entry is also cleared when conversation is past turn 1
        let legacy = SuggestionEntry::from_suggestions(
            vec!["Legacy prompt".into()],
            "conv-legacy".into(),
            Some("Legacy Chat".into()),
            1000,
        )
        .unwrap();
        assert!(save_suggestion_to_state(&mut st, legacy, 1000, MAX_AGE_SECS));
        assert!(clear_stale_turn_in_state(&mut st, "conv-legacy", 3, Some("Legacy Chat")));
        assert!(!st.by_title.contains_key("legacy chat"));
    }

    #[test]
    fn recognizes_localized_generic_window_titles() {
        assert!(is_generic_window_title("New Conversation"));
        assert!(is_generic_window_title("Nuova conversazione"));
        assert!(is_generic_window_title("Nouvelle conversation - Antigravity"));
        assert!(!is_generic_window_title("Sample Chat"));

        let entry = SuggestionEntry::from_suggestions(
            vec!["Run checks".into()],
            "conv-titled".into(),
            Some("Sample Chat".into()),
            5000,
        )
        .unwrap();
        let mut st = GhostState::default();
        st.by_title.insert("sample chat".into(), entry.clone());
        st.latest = Some(entry);
        assert!(pick_suggestion_at(&st, "Nuova conversazione", 5010).is_none());
    }

    #[test]
    fn picks_suggestion_by_active_url_conv_id_and_unlisted_new_chat_locale() {
        let mut st = GhostState::default();
        let renamed = SuggestionEntry::from_suggestions(
            vec!["Deploy canary".into()],
            "conv-renamed-uuid".into(),
            Some("Old English Title".into()),
            5000,
        )
        .unwrap();
        st.by_title.insert("old english title".into(), renamed);

        // Matches renamed chat with zero title overlap when AXURL gives conversation_id
        assert_eq!(
            pick_suggestion_for_window_at_with_age(
                &st,
                "全く別のタイトル - Antigravity",
                Some("conv-renamed-uuid"),
                false,
                5010,
                MAX_AGE_SECS
            )
            .map(|e| e.text.as_str()),
            Some("Deploy canary")
        );

        // Never leaks another chat's title entry when active_conv_id differs
        assert!(pick_suggestion_for_window_at_with_age(
            &st,
            "Old English Title - Antigravity",
            Some("conv-different-uuid"),
            false,
            5010,
            MAX_AGE_SECS
        )
        .is_none());

        // Still allows synthetic `test` suggestion written by `agy-ghost-prompt test`
        let test_entry = SuggestionEntry::from_suggestions(
            vec!["Test ghost prompt".into()],
            "test".into(),
            Some("Active Window".into()),
            5005,
        )
        .unwrap();
        st.by_title.insert("active window".into(), test_entry);
        assert_eq!(
            pick_suggestion_for_window_at_with_age(
                &st,
                "Active Window - Antigravity",
                Some("conv-different-uuid"),
                false,
                5010,
                MAX_AGE_SECS
            )
            .map(|e| e.text.as_str()),
            Some("Test ghost prompt")
        );

        // Matches untitled `latest` within 60s when is_new_conversation=true in any unlisted locale
        let untitled = SuggestionEntry::from_suggestions(
            vec!["Follow up on new chat".into()],
            "conv-new-1".into(),
            None,
            5000,
        )
        .unwrap();
        st.latest = Some(untitled);
        for title in [
            "新しい会話 - Antigravity",
            "Nowa rozmowa - Antigravity",
            "Yeni sohbet - Antigravity",
        ] {
            assert_eq!(
                pick_suggestion_for_window_at_with_age(&st, title, None, true, 5020, MAX_AGE_SECS)
                    .map(|e| e.text.as_str()),
                Some("Follow up on new chat"),
                "title={}",
                title
            );
        }
        // Expired untitled latest (>60s) is not shown
        assert!(pick_suggestion_for_window_at_with_age(
            &st,
            "新しい会話 - Antigravity",
            None,
            true,
            5100,
            MAX_AGE_SECS
        )
        .is_none());
    }

    #[test]
    fn ensure_private_dir_sets_mode_0700() {
        let dir = std::env::temp_dir().join(format!(
            "agy-ghost-privdir-test-{}-{}",
            std::process::id(),
            now_secs()
        ));
        let _ = fs::remove_dir_all(&dir);
        ensure_private_dir(&dir).unwrap();
        let mode = fs::metadata(&dir).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o700);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn concurrent_locked_writes_preserve_every_update() {
        let dir = std::env::temp_dir().join(format!(
            "agy-ghost-lock-test-{}-{}",
            std::process::id(),
            now_secs()
        ));
        let _ = fs::remove_dir_all(&dir);
        ensure_private_dir(&dir).unwrap();
        let target = dir.join("counter.json");
        write_file_atomic(&target, b"0", 0o600).unwrap();

        let mut handles = Vec::new();
        for _ in 0..8 {
            let p = target.clone();
            handles.push(std::thread::spawn(move || {
                for _ in 0..25 {
                    with_file_lock(&p, || {
                        let raw = fs::read_to_string(&p).unwrap_or_else(|_| "0".into());
                        let n: u64 = raw.trim().parse().unwrap_or(0);
                        write_file_atomic(&p, (n + 1).to_string().as_bytes(), 0o600)
                    })
                    .unwrap();
                }
            }));
        }
        for h in handles {
            h.join().unwrap();
        }

        let final_val: u64 = fs::read_to_string(&target).unwrap().trim().parse().unwrap();
        assert_eq!(final_val, 200);
        let mode = fs::metadata(&target).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        let leftovers: Vec<_> = fs::read_dir(&dir)
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().ends_with(".tmp"))
            .collect();
        assert!(leftovers.is_empty(), "leftover tmp files: {:?}", leftovers);
        let _ = fs::remove_dir_all(&dir);
    }
}
