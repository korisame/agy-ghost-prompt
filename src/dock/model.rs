use crate::state::{ActionChip, AttentionKind};
use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock};

pub(super) const FRESH_THRESHOLD_SECS: u64 = 4 * 3600;

#[derive(Debug, Clone)]
pub struct DockItem {
    pub conversation_id: String,
    pub display_title: String,
    pub saved_title: Option<String>,
    pub project_key: Option<String>,
    pub suggestions: Vec<String>,
    pub selected_sug_idx: usize,
    pub actions: Vec<ActionChip>,
    pub selected_action_idx: usize,
    pub last_assistant_snippet: Option<String>,
    pub attention: Option<AttentionKind>,
    pub transcript_path: Option<String>,
    pub is_running: bool,
    pub regenerating: bool,
    pub updated_at: u64,
}

impl DockItem {
    pub fn current_suggestion(&self) -> Option<&str> {
        self.suggestions
            .get(self.selected_sug_idx)
            .or_else(|| self.suggestions.first())
            .map(String::as_str)
    }

    pub fn current_action(&self) -> Option<&ActionChip> {
        self.actions
            .get(self.selected_action_idx)
            .or_else(|| self.actions.first())
    }

    pub fn is_fresh(&self, now: u64) -> bool {
        now.saturating_sub(self.updated_at) <= FRESH_THRESHOLD_SECS
    }

    pub fn cycle_action(&mut self) -> bool {
        if self.actions.len() > 1 {
            self.selected_action_idx = (self.selected_action_idx + 1) % self.actions.len();
            true
        } else {
            false
        }
    }
}

pub fn format_relative_age(updated_at: u64, now: u64) -> String {
    let diff = now.saturating_sub(updated_at);
    if diff < 60 {
        "now".to_string()
    } else if diff < 3600 {
        format!("{}m", diff / 60)
    } else if diff < 86_400 {
        format!("{}h", diff / 3600)
    } else {
        format!("{}d", diff / 86_400)
    }
}

/// Case-insensitive multi-token substring match across title, project key, snippet, and replies.
pub fn fuzzy_matches_dock_item(item: &DockItem, query: &str) -> bool {
    let q = query.trim().to_lowercase();
    if q.is_empty() {
        return true;
    }
    let mut haystack = String::with_capacity(256);
    haystack.push_str(&item.display_title.to_lowercase());
    if let Some(ref pk) = item.project_key {
        haystack.push(' ');
        haystack.push_str(&pk.to_lowercase());
    }
    if let Some(ref snip) = item.last_assistant_snippet {
        haystack.push(' ');
        haystack.push_str(&snip.to_lowercase());
    }
    for s in &item.suggestions {
        haystack.push(' ');
        haystack.push_str(&s.to_lowercase());
    }
    for a in &item.actions {
        haystack.push(' ');
        haystack.push_str(&a.label.to_lowercase());
    }
    q.split_whitespace().all(|tok| haystack.contains(tok))
}

/// Estimates display line count for wrapping suggestion text cleanly inside the expanded row.
pub fn estimate_wrapped_lines(text: &str, chars_per_line: usize, max_lines: usize) -> usize {
    let trimmed = text.trim();
    if trimmed.is_empty() || chars_per_line == 0 {
        return 1;
    }
    let mut lines = 1usize;
    let mut col = 0usize;
    for word in trimmed.split_whitespace() {
        let wlen = word.chars().count();
        if col > 0 && col + 1 + wlen > chars_per_line {
            lines += 1;
            if lines >= max_lines {
                return max_lines;
            }
            col = wlen;
        } else if col > 0 {
            col += 1 + wlen;
        } else {
            col = wlen;
        }
    }
    lines.clamp(1, max_lines)
}

/// Context-aware shortcut legend showing only keys relevant to the current mode and selected row.
pub fn build_context_footer(
    editing: bool,
    searching: bool,
    has_items: bool,
    has_multiple_suggestions: bool,
    action_count: usize,
    can_regen: bool,
) -> String {
    if editing {
        return "↵ Paste edit · ⌥↵ Send · ⌥⇧↵ Send & Next · Esc Cancel edit".to_string();
    }
    if searching {
        return "↑↓ Select · ⇧⇥ Cycle · ↵ Paste · ⌥↵ Send · ⌥⇧↵ Send & Next · Esc Clear"
            .to_string();
    }
    if !has_items {
        return "F Toggle recent · / Search · ⌥P Prefs · Esc Close".to_string();
    }
    let mut parts = vec!["↑↓ Select"];
    if has_multiple_suggestions {
        parts.push("←→ Cycle");
    }
    parts.push("↵ Paste");
    parts.push("⌥↵ Send");
    parts.push("⌥⇧↵ Next");
    parts.push("E Edit");
    if action_count > 1 {
        parts.push("Space View · ⌥O Open · ⌥⇧O File");
    } else if action_count == 1 {
        parts.push("Space View · ⌥O Open");
    }
    if can_regen {
        parts.push("R Regen");
    }
    parts.push("⌫ Dismiss");
    parts.push("/ Find");
    parts.join(" · ")
}

pub fn attention_badge_text(item: &DockItem) -> Option<(&'static str, AttentionBadgeStyle)> {
    if item.is_running {
        return Some(("● Running", AttentionBadgeStyle::Running));
    }
    if item.regenerating {
        return Some(("↻ Updating", AttentionBadgeStyle::Running));
    }
    match item.attention {
        Some(AttentionKind::Error) => Some(("! Error", AttentionBadgeStyle::Error)),
        Some(AttentionKind::Question) => Some(("? Question", AttentionBadgeStyle::Question)),
        Some(AttentionKind::Deliverable) => {
            if item.actions.len() > 1 {
                Some(("↗ Files", AttentionBadgeStyle::Deliverable))
            } else if !item.actions.is_empty() {
                Some(("↗ File", AttentionBadgeStyle::Deliverable))
            } else {
                None
            }
        }
        None => {
            if item.actions.len() > 1 {
                Some(("↗ Files", AttentionBadgeStyle::Deliverable))
            } else if !item.actions.is_empty() {
                Some(("↗ File", AttentionBadgeStyle::Deliverable))
            } else {
                None
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AttentionBadgeStyle {
    Running,
    Error,
    Question,
    Deliverable,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToastKind {
    Success,
    Info,
    Warning,
}

#[derive(Debug, Clone)]
pub enum DockUiEvent {
    ShowToast {
        text: String,
        kind: ToastKind,
    },
    RemoveSent {
        conversation_id: String,
        title: String,
        toast: String,
        stay_open: bool,
    },
    RefocusDockAfterStay {
        toast: String,
        kind: ToastKind,
    },
}

static UI_EVENT_QUEUE: OnceLock<Mutex<VecDeque<DockUiEvent>>> = OnceLock::new();
pub(super) static DOCK_EXEC_IN_FLIGHT: AtomicBool = AtomicBool::new(false);

/// True while a Ghost Dock background switch/insert/submit sequence is posting synthetic events.
/// Prevents `event_tap_callback` from intercepting our own synthetic `Return` during `InsertAndStay`.
pub fn is_exec_in_flight() -> bool {
    DOCK_EXEC_IN_FLIGHT.load(Ordering::Acquire)
}

pub(super) struct ExecInFlightGuard;
impl Drop for ExecInFlightGuard {
    fn drop(&mut self) {
        DOCK_EXEC_IN_FLIGHT.store(false, Ordering::Release);
    }
}

pub(super) fn push_ui_event(ev: DockUiEvent) {
    let q = UI_EVENT_QUEUE.get_or_init(|| Mutex::new(VecDeque::new()));
    if let Ok(mut guard) = q.lock() {
        guard.push_back(ev);
    }
    crate::overlay::wake_main_loop();
}

pub fn drain_ui_events() -> Vec<DockUiEvent> {
    let q = UI_EVENT_QUEUE.get_or_init(|| Mutex::new(VecDeque::new()));
    if let Ok(mut guard) = q.lock() {
        guard.drain(..).collect()
    } else {
        Vec::new()
    }
}

#[derive(Debug, Clone)]
pub enum DockClickAction {
    RowClick(usize),
    HoverEnter(usize),
    HoverExit(usize),
    SelectSuggestion(usize),
    PasteSelected,
    SendSelected,
    SendAndStaySelected,
    EditSelected,
    OpenActionSelected,
    QuickLookSelected,
    DismissSelected,
    ToggleRecentFilter,
    SearchChanged(String),
}

thread_local! {
    static PENDING_CLICK_ACTIONS: RefCell<VecDeque<DockClickAction>> = const { RefCell::new(VecDeque::new()) };
    pub(super) static DOCK_CAN_BECOME_KEY: Cell<bool> = const { Cell::new(false) };
}

pub(super) fn push_click_action(act: DockClickAction) {
    PENDING_CLICK_ACTIONS.with(|c| c.borrow_mut().push_back(act));
    crate::overlay::request_dock_click_dispatch();
}

pub fn take_pending_click_actions() -> Vec<DockClickAction> {
    PENDING_CLICK_ACTIONS.with(|c| c.borrow_mut().drain(..).collect())
}


#[cfg(test)]
mod tests {
    use super::*;

    fn sample_item(title: &str, age_offset: u64) -> DockItem {
        DockItem {
            conversation_id: "conv-1".to_string(),
            display_title: title.to_string(),
            saved_title: None,
            project_key: Some("billing-api".to_string()),
            suggestions: vec![
                "Run webhook idempotency tests".to_string(),
                "Commit the Stripe retry patch".to_string(),
            ],
            selected_sug_idx: 0,
            actions: vec![
                ActionChip {
                    label: "Open bench.pdf".to_string(),
                    path: "/tmp/bench.pdf".to_string(),
                    is_dir: false,
                },
                ActionChip {
                    label: "Open summary.md".to_string(),
                    path: "/tmp/summary.md".to_string(),
                    is_dir: false,
                },
            ],
            selected_action_idx: 0,
            last_assistant_snippet: Some("Should I deploy the retry timer fix now?".to_string()),
            attention: Some(AttentionKind::Question),
            transcript_path: Some("/tmp/t.jsonl".to_string()),
            is_running: false,
            regenerating: false,
            updated_at: 100_000u64.saturating_sub(age_offset),
        }
    }

    #[test]
    fn formats_relative_ages_compactly() {
        assert_eq!(format_relative_age(1000, 1020), "now");
        assert_eq!(format_relative_age(1000, 1180), "3m");
        assert_eq!(format_relative_age(1000, 1000 + 7200), "2h");
        assert_eq!(format_relative_age(1000, 1000 + 172_800), "2d");
    }

    #[test]
    fn fuzzy_matches_across_title_project_snippet_and_replies() {
        let item = sample_item("Stripe webhook retry", 120);
        assert!(fuzzy_matches_dock_item(&item, ""));
        assert!(fuzzy_matches_dock_item(&item, "stripe idempotency"));
        assert!(fuzzy_matches_dock_item(&item, "billing deploy"));
        assert!(fuzzy_matches_dock_item(&item, "bench.pdf"));
        assert!(!fuzzy_matches_dock_item(&item, "stripe android"));
    }

    #[test]
    fn wraps_and_cycles_actions_and_freshness() {
        let mut item = sample_item("Stripe webhook retry", 120);
        assert!(item.is_fresh(100_000));
        item.updated_at = 100_000 - (5 * 3600);
        assert!(!item.is_fresh(100_000));

        assert_eq!(item.current_action().unwrap().label, "Open bench.pdf");
        assert!(item.cycle_action());
        assert_eq!(item.current_action().unwrap().label, "Open summary.md");
        assert!(item.cycle_action());
        assert_eq!(item.current_action().unwrap().label, "Open bench.pdf");

        assert_eq!(estimate_wrapped_lines("short line", 80, 3), 1);
        assert_eq!(
            estimate_wrapped_lines(&"word ".repeat(40), 40, 3),
            3
        );
    }

    #[test]
    fn builds_context_aware_footer_without_dashes() {
        let edit_f = build_context_footer(true, false, true, true, 1, true);
        assert!(edit_f.contains("Cancel edit"));
        let search_f = build_context_footer(false, true, true, true, 0, false);
        assert!(search_f.contains("Esc Clear"));
        let no_file = build_context_footer(false, false, true, false, 0, false);
        assert!(!no_file.contains("⌥O"));
        assert!(!no_file.contains("←→"));
        assert!(!no_file.contains("R Regen"));
        let multi_file = build_context_footer(false, false, true, true, 2, true);
        assert!(multi_file.contains("⌥⇧O File"));
        assert!(multi_file.contains("Space View"));
        assert!(multi_file.contains("R Regen"));
        for s in [&edit_f, &search_f, &no_file, &multi_file] {
            assert!(!s.contains('\u{2014}') && !s.contains('\u{2013}'));
        }
    }

    #[test]
    fn classifies_attention_badges_with_running_priority() {
        let mut item = sample_item("Stripe webhook retry", 10);
        assert_eq!(
            attention_badge_text(&item),
            Some(("? Question", AttentionBadgeStyle::Question))
        );
        item.is_running = true;
        assert_eq!(
            attention_badge_text(&item),
            Some(("● Running", AttentionBadgeStyle::Running))
        );
    }
}
