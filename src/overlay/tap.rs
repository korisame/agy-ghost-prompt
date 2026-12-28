//! Pure CGEventTap decision state machine, keycodes, and insertion guards.

use super::{
    dock, next_word_chunk, AcceptKey, CFMachPortRef, CFRunLoopRef, CFRunLoopSourceRef,
    CFRunLoopSourceSignal, CFRunLoopWakeUp, CGEventTapEnable, DaemonState, MAIN_RL_PTR,
    TAP_CMD_SRC_PTR, TAP_PORT_PTR,
};
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

pub(super) static TAP_REENABLE_PENDING: AtomicBool = AtomicBool::new(false);
pub(super) static INSERT_IN_FLIGHT: AtomicBool = AtomicBool::new(false);

pub(super) fn is_insert_in_flight() -> bool {
    INSERT_IN_FLIGHT.load(Ordering::Acquire)
}

pub(super) struct InsertInFlightGuard;
impl Drop for InsertInFlightGuard {
    fn drop(&mut self) {
        INSERT_IN_FLIGHT.store(false, Ordering::Release);
    }
}

pub(super) fn try_acquire_insert_guard() -> Option<InsertInFlightGuard> {
    if dock::is_exec_in_flight() {
        return None;
    }
    INSERT_IN_FLIGHT
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .ok()
        .map(|_| InsertInFlightGuard)
}

pub(super) const K_CG_EVENT_SOURCE_USER_DATA: u32 = 42;
pub(super) const QOS_CLASS_USER_INTERACTIVE: libc::c_uint = 0x21;
const TAP_CMD_QUEUE_MAX_UNSWALLOWED: usize = 64;
const TAP_TIMEOUT_WINDOW: Duration = Duration::from_secs(10);
const TAP_TIMEOUT_LOG_COOLDOWN: Duration = Duration::from_secs(30);
const TAP_TIMEOUT_BURST_THRESHOLD: usize = 3;
const TAP_TIMEOUT_MAX_BACKOFF_SECS: u64 = 30;


#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct TapSnapshot {
    ghost_dock_enabled: bool,
    dock_visible: bool,
    dock_editing: bool,
    dock_searching: bool,
    dock_has_search_query: bool,
    dock_item_count: usize,
    dock_selected_has_action: bool,
    direct_action_chip_enabled: bool,
    has_active_action: bool,
    ui_visible: bool,
    antigravity_active: bool,
    inline_completion_enabled: bool,
    stacked_picker_enabled: bool,
    picker_visible: bool,
    active_present: bool,
    active_inline_mode: bool,
    active_suggestions_len: usize,
    active_has_next_word: bool,
    accept_key: AcceptKey,
    accept_and_send_enabled: bool,
}

impl TapSnapshot {
    pub(super) const fn default_const() -> Self {
        Self {
            ghost_dock_enabled: false,
            dock_visible: false,
            dock_editing: false,
            dock_searching: false,
            dock_has_search_query: false,
            dock_item_count: 0,
            dock_selected_has_action: false,
            direct_action_chip_enabled: false,
            has_active_action: false,
            ui_visible: false,
            antigravity_active: false,
            inline_completion_enabled: false,
            stacked_picker_enabled: false,
            picker_visible: false,
            active_present: false,
            active_inline_mode: false,
            active_suggestions_len: 0,
            active_has_next_word: false,
            accept_key: AcceptKey::Tab,
            accept_and_send_enabled: false,
        }
    }

    pub(super) fn from_state(st: &DaemonState) -> Self {
        let (active_present, active_inline_mode, active_suggestions_len, active_has_next_word) =
            match st.active.as_ref() {
                Some(active) => {
                    let has_word = active
                        .insert_texts
                        .get(active.selected_idx)
                        .and_then(|s| next_word_chunk(s))
                        .is_some();
                    (
                        true,
                        active.inline_start_x.is_some(),
                        active.suggestions.len(),
                        has_word,
                    )
                }
                None => (false, false, 0, false),
            };
        Self {
            ghost_dock_enabled: st.user_config.ghost_dock,
            dock_visible: st.dock_ui.visible,
            dock_editing: st.dock_ui.editing,
            dock_searching: st.dock_ui.searching,
            dock_has_search_query: !st.dock_ui.search_query.is_empty(),
            dock_item_count: st.dock_ui.visible_item_count(),
            dock_selected_has_action: st.dock_ui.selected_has_action(),
            direct_action_chip_enabled: st.user_config.direct_action_chip,
            has_active_action: st.active_action.is_some(),
            ui_visible: st.ui.visible,
            antigravity_active: !st.last_window_title.is_empty(),
            inline_completion_enabled: st.user_config.inline_completion,
            stacked_picker_enabled: st.user_config.stacked_picker,
            picker_visible: st.picker_ui.visible,
            active_present,
            active_inline_mode,
            active_suggestions_len,
            active_has_next_word,
            accept_key: st.user_config.parsed_accept_key(),
            accept_and_send_enabled: st.user_config.accept_and_send,
        }
    }

    pub(super) fn clear_overlay_optimistically(&mut self) {
        self.ui_visible = false;
        self.picker_visible = false;
        self.active_present = false;
        self.active_inline_mode = false;
        self.active_suggestions_len = 0;
        self.active_has_next_word = false;
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum TapDecision {
    PassThroughIgnore,
    PassThroughForward,
    SwallowAndForward,
    SwallowToggleDock,
}

#[derive(Debug)]
pub(super) enum TapCommand {
    ToggleGhostDock,
    KeyEvent {
        keycode: i64,
        flags: u64,
        swallowed: bool,
    },
    LogMessage(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum TapDisableReason {
    Timeout,
    UserInput,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum TapReenableAction {
    ReenableNow,
    ReenableAfter(Duration),
}

pub(super) struct TapTimeoutTracker {
    recent_timeouts: VecDeque<Instant>,
    last_log_at: Option<Instant>,
    suppressed_since_log: u32,
}

impl TapTimeoutTracker {
    pub(super) fn new() -> Self {
        Self {
            recent_timeouts: VecDeque::new(),
            last_log_at: None,
            suppressed_since_log: 0,
        }
    }

    pub(super) fn reset_burst(&mut self) {
        self.recent_timeouts.clear();
    }

    pub(super) fn record(
        &mut self,
        now: Instant,
        reason: TapDisableReason,
    ) -> (TapReenableAction, Option<String>) {
        let (action, detail) = match reason {
            TapDisableReason::UserInput => (
                TapReenableAction::ReenableNow,
                "event tap disabled by user input; re-enabling".to_string(),
            ),
            TapDisableReason::Timeout => {
                while let Some(&front) = self.recent_timeouts.front() {
                    if now.saturating_duration_since(front) > TAP_TIMEOUT_WINDOW {
                        self.recent_timeouts.pop_front();
                    } else {
                        break;
                    }
                }
                self.recent_timeouts.push_back(now);
                let burst = self.recent_timeouts.len();
                if burst < TAP_TIMEOUT_BURST_THRESHOLD {
                    (
                        TapReenableAction::ReenableNow,
                        format!(
                            "event tap disabled by timeout (burst={}/10s); re-enabling immediately",
                            burst
                        ),
                    )
                } else {
                    let shift = (burst - TAP_TIMEOUT_BURST_THRESHOLD).min(5) as u32;
                    let delay_secs = (1u64 << shift).min(TAP_TIMEOUT_MAX_BACKOFF_SECS);
                    (
                        TapReenableAction::ReenableAfter(Duration::from_secs(delay_secs)),
                        format!(
                            "event tap disabled by timeout (burst={}/10s); backing off {}s before re-enabling",
                            burst, delay_secs
                        ),
                    )
                }
            }
        };

        let should_log = self
            .last_log_at
            .map(|t| now.saturating_duration_since(t) >= TAP_TIMEOUT_LOG_COOLDOWN)
            .unwrap_or(true);
        let log_msg = if should_log {
            let suppressed = self.suppressed_since_log;
            self.suppressed_since_log = 0;
            self.last_log_at = Some(now);
            if suppressed > 0 {
                Some(format!("{} (+{} suppressed)", detail, suppressed))
            } else {
                Some(detail)
            }
        } else {
            self.suppressed_since_log = self.suppressed_since_log.saturating_add(1);
            None
        };

        (action, log_msg)
    }
}

pub(super) static TAP_SNAPSHOT: Mutex<TapSnapshot> = Mutex::new(TapSnapshot::default_const());
pub(super) static TAP_CMD_QUEUE: OnceLock<Mutex<VecDeque<TapCommand>>> = OnceLock::new();
pub(super) static TAP_TIMEOUT_TRACKER: OnceLock<Mutex<TapTimeoutTracker>> = OnceLock::new();

pub(super) fn publish_tap_snapshot(st: &DaemonState) {
    let snap = TapSnapshot::from_state(st);
    let mut guard = TAP_SNAPSHOT.lock().unwrap_or_else(|e| e.into_inner());
    *guard = snap;
}

pub(super) fn enqueue_tap_command(cmd: TapCommand) {
    let q = TAP_CMD_QUEUE.get_or_init(|| Mutex::new(VecDeque::new()));
    {
        let mut guard = q.lock().unwrap_or_else(|e| e.into_inner());
        if guard.len() >= TAP_CMD_QUEUE_MAX_UNSWALLOWED
            && matches!(cmd, TapCommand::KeyEvent { swallowed: false, .. })
        {
            return;
        }
        guard.push_back(cmd);
    }
    let rl = MAIN_RL_PTR.load(Ordering::Acquire) as CFRunLoopRef;
    let src = TAP_CMD_SRC_PTR.load(Ordering::Acquire) as CFRunLoopSourceRef;
    if !rl.is_null() && !src.is_null() {
        unsafe {
            CFRunLoopSourceSignal(src);
            CFRunLoopWakeUp(rl);
        }
    }
}

pub(super) fn reenable_event_tap_now(reset_burst: bool) {
    if reset_burst {
        let tracker = TAP_TIMEOUT_TRACKER.get_or_init(|| Mutex::new(TapTimeoutTracker::new()));
        let mut guard = tracker.lock().unwrap_or_else(|e| e.into_inner());
        guard.reset_burst();
    }
    let port = TAP_PORT_PTR.load(Ordering::Acquire) as CFMachPortRef;
    if !port.is_null() {
        unsafe { CGEventTapEnable(port, true) };
    }
}

pub(super) fn schedule_tap_reenable(delay: Duration) {
    if TAP_REENABLE_PENDING
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        return;
    }
    let spawned = std::thread::Builder::new()
        .name("agy-ghost-tap-reenable".to_string())
        .spawn(move || {
            std::thread::sleep(delay);
            TAP_REENABLE_PENDING.store(false, Ordering::Release);
            let port = TAP_PORT_PTR.load(Ordering::Acquire) as CFMachPortRef;
            if !port.is_null() {
                unsafe { CGEventTapEnable(port, true) };
            }
        });
    if spawned.is_err() {
        TAP_REENABLE_PENDING.store(false, Ordering::Release);
        reenable_event_tap_now(false);
    }
}

/// Pure, lock-free-compatible event decision executed on the dedicated `CGEventTap` thread.
/// Performs zero AppKit, AX IPC, file I/O, sleep, or `CGEventPost` work.
pub(super) fn decide_tap_event(
    snap: &mut TapSnapshot,
    keycode: i64,
    flags: u64,
    dock_exec_in_flight: bool,
) -> TapDecision {
    let shift_only = (flags & K_CG_EVENT_FLAG_MASK_SHIFT) != 0
        && (flags
            & (K_CG_EVENT_FLAG_MASK_COMMAND
                | K_CG_EVENT_FLAG_MASK_CONTROL
                | K_CG_EVENT_FLAG_MASK_ALTERNATE))
            == 0;
    let option_only = (flags & K_CG_EVENT_FLAG_MASK_ALTERNATE) != 0
        && (flags
            & (K_CG_EVENT_FLAG_MASK_COMMAND
                | K_CG_EVENT_FLAG_MASK_CONTROL
                | K_CG_EVENT_FLAG_MASK_SHIFT))
            == 0;
    let option_shift_only = (flags & (K_CG_EVENT_FLAG_MASK_ALTERNATE | K_CG_EVENT_FLAG_MASK_SHIFT))
        == (K_CG_EVENT_FLAG_MASK_ALTERNATE | K_CG_EVENT_FLAG_MASK_SHIFT)
        && (flags & (K_CG_EVENT_FLAG_MASK_COMMAND | K_CG_EVENT_FLAG_MASK_CONTROL)) == 0;
    let cmd_only = (flags & K_CG_EVENT_FLAG_MASK_COMMAND) != 0
        && (flags & (K_CG_EVENT_FLAG_MASK_CONTROL | K_CG_EVENT_FLAG_MASK_ALTERNATE)) == 0;
    let has_mods = (flags
        & (K_CG_EVENT_FLAG_MASK_COMMAND
            | K_CG_EVENT_FLAG_MASK_CONTROL
            | K_CG_EVENT_FLAG_MASK_ALTERNATE
            | K_CG_EVENT_FLAG_MASK_SHIFT))
        != 0;

    // Global Multi-Chat Ghost Dock hotkey: Option+Shift+G
    if option_shift_only && keycode == KEYCODE_G && snap.ghost_dock_enabled {
        snap.dock_visible = !snap.dock_visible;
        snap.dock_editing = false;
        snap.dock_searching = false;
        snap.dock_has_search_query = false;
        return TapDecision::SwallowToggleDock;
    }

    // 1. Multi-Chat Ghost Dock modal navigation
    if snap.dock_visible {
        if dock_exec_in_flight {
            return TapDecision::PassThroughIgnore;
        }
        let is_return = keycode == KEYCODE_RETURN || keycode == KEYCODE_KP_ENTER;
        if snap.dock_editing {
            if keycode == KEYCODE_ESCAPE && !has_mods {
                snap.dock_editing = false;
                return TapDecision::SwallowAndForward;
            }
            if is_return && (option_shift_only || option_only || !has_mods) {
                snap.dock_editing = false;
                if !option_shift_only {
                    snap.dock_visible = false;
                }
                return TapDecision::SwallowAndForward;
            }
            return TapDecision::PassThroughIgnore;
        }
        if snap.dock_searching {
            if keycode == KEYCODE_ESCAPE && !has_mods {
                // Mirrors DockUI::clear_or_exit_search: while searching, Esc exits search mode
                // and keeps Ghost Dock visible even when search_query is empty.
                snap.dock_has_search_query = false;
                snap.dock_searching = false;
                return TapDecision::SwallowAndForward;
            }
            if ((keycode == KEYCODE_DOWN || keycode == KEYCODE_UP) && !has_mods)
                || (keycode == KEYCODE_TAB && shift_only)
            {
                return TapDecision::SwallowAndForward;
            }
            if is_return && option_shift_only {
                return TapDecision::SwallowAndForward;
            }
            if (is_return && (option_only || !has_mods)) || (keycode == KEYCODE_TAB && !has_mods) {
                if snap.dock_item_count > 0 {
                    snap.dock_searching = false;
                    snap.dock_visible = false;
                }
                return TapDecision::SwallowAndForward;
            }
            return TapDecision::PassThroughIgnore;
        }
        if keycode == KEYCODE_ESCAPE && !has_mods {
            if snap.dock_has_search_query {
                snap.dock_has_search_query = false;
            } else {
                snap.dock_visible = false;
            }
            return TapDecision::SwallowAndForward;
        }
        if ((keycode == KEYCODE_DOWN
            || keycode == KEYCODE_UP
            || keycode == KEYCODE_RIGHT
            || keycode == KEYCODE_LEFT)
            && !has_mods)
            || (keycode == KEYCODE_TAB && shift_only)
        {
            return TapDecision::SwallowAndForward;
        }
        if is_return && option_shift_only {
            return TapDecision::SwallowAndForward;
        }
        if (is_return && (option_only || !has_mods)) || (keycode == KEYCODE_TAB && !has_mods) {
            if snap.dock_item_count > 0 {
                snap.dock_visible = false;
            }
            return TapDecision::SwallowAndForward;
        }
        if keycode == KEYCODE_E && !has_mods {
            if snap.dock_item_count > 0 {
                snap.dock_editing = true;
            }
            return TapDecision::SwallowAndForward;
        }
        if (keycode == KEYCODE_SLASH && !has_mods) || (keycode == KEYCODE_F && cmd_only) {
            snap.dock_searching = true;
            return TapDecision::SwallowAndForward;
        }
        if matches!(
            keycode,
            KEYCODE_F
                | KEYCODE_R
                | KEYCODE_BACKSPACE
                | KEYCODE_FORWARD_DELETE
                | KEYCODE_SPACE
        ) && !has_mods
        {
            return TapDecision::SwallowAndForward;
        }
        if keycode == KEYCODE_O && option_shift_only {
            return TapDecision::SwallowAndForward;
        }
        if keycode == KEYCODE_O && option_only {
            if snap.dock_selected_has_action {
                snap.dock_visible = false;
            }
            return TapDecision::SwallowAndForward;
        }
        if keycode == KEYCODE_P && option_only {
            snap.dock_visible = false;
            return TapDecision::SwallowAndForward;
        }
        if !has_mods {
            if let Some(idx) = digit_index_from_keycode(keycode) {
                if idx < snap.dock_item_count {
                    snap.dock_visible = false;
                    return TapDecision::SwallowAndForward;
                }
            }
        }
        return TapDecision::PassThroughIgnore;
    }

    // 2. Direct Action Chip hotkey (Option+O)
    if option_only
        && keycode == KEYCODE_O
        && snap.direct_action_chip_enabled
        && snap.has_active_action
    {
        return TapDecision::SwallowAndForward;
    }

    // 3. No overlay visible: zero-work fast path when Antigravity is not active
    if !snap.ui_visible {
        if !snap.antigravity_active {
            return TapDecision::PassThroughIgnore;
        }
        if (keycode == KEYCODE_RETURN || keycode == KEYCODE_KP_ENTER) && !has_mods {
            return TapDecision::PassThroughForward;
        }
        if is_delete_or_undo_key(keycode, flags) {
            return TapDecision::PassThroughForward;
        }
        if snap.inline_completion_enabled
            && (flags & (K_CG_EVENT_FLAG_MASK_COMMAND | K_CG_EVENT_FLAG_MASK_CONTROL)) == 0
            && !matches!(keycode, KEYCODE_ESCAPE | KEYCODE_TAB)
        {
            return TapDecision::PassThroughForward;
        }
        return TapDecision::PassThroughIgnore;
    }

    if !snap.active_present {
        return TapDecision::PassThroughIgnore;
    }

    // 4a. Quick 1/2/3 pick while Stacked 3-Option Popover is open on empty composer
    if snap.picker_visible && !snap.active_inline_mode && !has_mods {
        if let Some(idx) = digit_index_from_keycode(keycode) {
            if idx < snap.active_suggestions_len {
                snap.clear_overlay_optimistically();
                return TapDecision::SwallowAndForward;
            }
        }
    }

    // 4b. Cycle suggestions
    if snap.active_suggestions_len > 1
        && ((keycode == KEYCODE_TAB && shift_only)
            || ((keycode == KEYCODE_DOWN || keycode == KEYCODE_UP) && !has_mods))
    {
        if snap.stacked_picker_enabled {
            snap.picker_visible = true;
        }
        return TapDecision::SwallowAndForward;
    }

    // 4c. Option+Right word-by-word accept
    if option_only && keycode == KEYCODE_RIGHT && snap.active_has_next_word {
        snap.clear_overlay_optimistically();
        return TapDecision::SwallowAndForward;
    }

    // 4d. Option+Tab Accept & Send
    if snap.accept_and_send_enabled && keycode == KEYCODE_TAB && option_only {
        snap.clear_overlay_optimistically();
        snap.has_active_action = false;
        return TapDecision::SwallowAndForward;
    }

    // 4e. Plain Accept key
    if snap.accept_key.matches_keycode(keycode) && !has_mods {
        snap.clear_overlay_optimistically();
        return TapDecision::SwallowAndForward;
    }

    // 4f. Escape dismiss (passes through while hiding overlay)
    if keycode == KEYCODE_ESCAPE && !has_mods {
        snap.clear_overlay_optimistically();
        return TapDecision::PassThroughForward;
    }

    // 4g. Inline Return / Delete / Cmd+V
    if (snap.active_inline_mode
        && (keycode == KEYCODE_RETURN || keycode == KEYCODE_KP_ENTER)
        && !has_mods)
        || (snap.active_inline_mode && is_delete_or_undo_key(keycode, flags))
        || (cmd_only && keycode == KEYCODE_V)
    {
        snap.clear_overlay_optimistically();
        return TapDecision::PassThroughForward;
    }

    // 4h. No-op keys on empty composer keep overlay visible
    if !snap.active_inline_mode && is_noop_on_empty_composer(keycode, flags, snap.accept_key) {
        return TapDecision::PassThroughIgnore;
    }

    // 4i. Typing hides overlay (and arms inline completion check)
    if (flags & (K_CG_EVENT_FLAG_MASK_COMMAND | K_CG_EVENT_FLAG_MASK_CONTROL)) == 0 {
        snap.clear_overlay_optimistically();
        return TapDecision::PassThroughForward;
    }

    // 4j. Global Cmd/Ctrl shortcuts pass through untouched
    TapDecision::PassThroughIgnore
}



pub(super) const K_CG_SESSION_EVENT_TAP: u32 = 1;
pub(super) const K_CG_HEAD_INSERT_EVENT_TAP: u32 = 0;
pub(super) const K_CG_EVENT_TAP_OPTION_DEFAULT: u32 = 0;
pub(super) const K_CG_EVENT_KEY_DOWN: u32 = 10;
pub(super) const K_CG_EVENT_TAP_DISABLED_BY_TIMEOUT: u32 = 0xFFFF_FFFE;
pub(super) const K_CG_EVENT_TAP_DISABLED_BY_USER_INPUT: u32 = 0xFFFF_FFFF;
pub(super) const K_CG_KEYBOARD_EVENT_KEYCODE: u32 = 9;

pub(super) const K_CG_EVENT_FLAG_MASK_SHIFT: u64 = 0x0002_0000;
pub(super) const K_CG_EVENT_FLAG_MASK_CONTROL: u64 = 0x0004_0000;
pub(super) const K_CG_EVENT_FLAG_MASK_ALTERNATE: u64 = 0x0008_0000;
pub(super) const K_CG_EVENT_FLAG_MASK_COMMAND: u64 = 0x0010_0000;

pub(super) const KEYCODE_TAB: i64 = 48;
pub(super) const KEYCODE_ESCAPE: i64 = 53;
pub(super) const KEYCODE_RETURN: i64 = 36;
pub(super) const KEYCODE_KP_ENTER: i64 = 76;
pub(super) const KEYCODE_BACKSPACE: i64 = 51;
pub(super) const KEYCODE_FORWARD_DELETE: i64 = 117;
pub(super) const KEYCODE_LEFT: i64 = 123;
pub(super) const KEYCODE_RIGHT: i64 = 124;
pub(super) const KEYCODE_UP: i64 = 126;
pub(super) const KEYCODE_DOWN: i64 = 125;
pub(super) const KEYCODE_HOME: i64 = 115;
pub(super) const KEYCODE_END: i64 = 119;
pub(super) const KEYCODE_PAGE_UP: i64 = 116;
pub(super) const KEYCODE_PAGE_DOWN: i64 = 121;
pub(super) const KEYCODE_D: i64 = 2;
pub(super) const KEYCODE_F: i64 = 3;
pub(super) const KEYCODE_H: i64 = 4;
pub(super) const KEYCODE_G: i64 = 5;
pub(super) const KEYCODE_Z: i64 = 6;
pub(super) const KEYCODE_X: i64 = 7;
pub(super) const KEYCODE_V: i64 = 9;
pub(super) const KEYCODE_W: i64 = 13;
pub(super) const KEYCODE_E: i64 = 14;
pub(super) const KEYCODE_R: i64 = 15;
pub(super) const KEYCODE_O: i64 = 31;
pub(super) const KEYCODE_U: i64 = 32;
pub(super) const KEYCODE_P: i64 = 35;
pub(super) const KEYCODE_K: i64 = 40;
pub(super) const KEYCODE_SLASH: i64 = 44;
pub(super) const KEYCODE_SPACE: i64 = 49;

pub(super) fn digit_index_from_keycode(keycode: i64) -> Option<usize> {
    match keycode {
        18 => Some(0), // 1
        19 => Some(1), // 2
        20 => Some(2), // 3
        21 => Some(3), // 4
        23 => Some(4), // 5
        22 => Some(5), // 6
        26 => Some(6), // 7
        28 => Some(7), // 8
        25 => Some(8), // 9
        _ => None,
    }
}

/// Returns true if the keydown event can delete, cut, or undo text back to an empty composer.
pub(super) fn is_delete_or_undo_key(keycode: i64, flags: u64) -> bool {
    if keycode == KEYCODE_BACKSPACE || keycode == KEYCODE_FORWARD_DELETE {
        return true;
    }
    let cmd_only = (flags & K_CG_EVENT_FLAG_MASK_COMMAND) != 0
        && (flags & (K_CG_EVENT_FLAG_MASK_CONTROL | K_CG_EVENT_FLAG_MASK_ALTERNATE)) == 0;
    if cmd_only && matches!(keycode, KEYCODE_X | KEYCODE_Z | KEYCODE_V) {
        return true;
    }
    let ctrl_only = (flags & K_CG_EVENT_FLAG_MASK_CONTROL) != 0
        && (flags & (K_CG_EVENT_FLAG_MASK_COMMAND | K_CG_EVENT_FLAG_MASK_ALTERNATE)) == 0;
    ctrl_only
        && matches!(
            keycode,
            KEYCODE_H | KEYCODE_D | KEYCODE_K | KEYCODE_U | KEYCODE_W
        )
}

/// Returns true if pressing this key on an already-empty composer should NOT hide the ghost prompt
/// (e.g. Backspace/Delete on empty, cursor navigation keys, or Return on empty).
pub(super) fn is_noop_on_empty_composer(keycode: i64, flags: u64, accept_key: AcceptKey) -> bool {
    let has_cmd_or_ctrl =
        (flags & (K_CG_EVENT_FLAG_MASK_COMMAND | K_CG_EVENT_FLAG_MASK_CONTROL)) != 0;
    if has_cmd_or_ctrl {
        return false;
    }
    if matches!(
        keycode,
        KEYCODE_BACKSPACE
            | KEYCODE_FORWARD_DELETE
            | KEYCODE_LEFT
            | KEYCODE_HOME
            | KEYCODE_END
            | KEYCODE_PAGE_UP
            | KEYCODE_PAGE_DOWN
            | KEYCODE_RETURN
            | KEYCODE_KP_ENTER
    ) {
        return true;
    }
    if keycode == KEYCODE_RIGHT && !accept_key.matches_keycode(KEYCODE_RIGHT) {
        return true;
    }
    false
}


#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recognizes_delete_cut_undo_and_noop_keys() {
        // Delete / Backspace / Forward Delete (plain, Opt, Cmd)
        assert!(is_delete_or_undo_key(KEYCODE_BACKSPACE, 0));
        assert!(is_delete_or_undo_key(KEYCODE_BACKSPACE, K_CG_EVENT_FLAG_MASK_ALTERNATE));
        assert!(is_delete_or_undo_key(KEYCODE_BACKSPACE, K_CG_EVENT_FLAG_MASK_COMMAND));
        assert!(is_delete_or_undo_key(KEYCODE_FORWARD_DELETE, 0));

        // Cmd+X / Cmd+Z / Cmd+Shift+Z / Ctrl+H / Ctrl+W / Ctrl+U
        assert!(is_delete_or_undo_key(KEYCODE_X, K_CG_EVENT_FLAG_MASK_COMMAND));
        assert!(is_delete_or_undo_key(KEYCODE_Z, K_CG_EVENT_FLAG_MASK_COMMAND));
        assert!(is_delete_or_undo_key(
            KEYCODE_Z,
            K_CG_EVENT_FLAG_MASK_COMMAND | K_CG_EVENT_FLAG_MASK_SHIFT
        ));
        assert!(is_delete_or_undo_key(KEYCODE_H, K_CG_EVENT_FLAG_MASK_CONTROL));
        assert!(is_delete_or_undo_key(KEYCODE_W, K_CG_EVENT_FLAG_MASK_CONTROL));
        assert!(is_delete_or_undo_key(KEYCODE_U, K_CG_EVENT_FLAG_MASK_CONTROL));

        // Regular letter 'a' (keycode 0) is NOT a delete key
        assert!(!is_delete_or_undo_key(0, 0));

        // No-op keys on empty composer should keep overlay visible
        assert!(is_noop_on_empty_composer(KEYCODE_BACKSPACE, 0, AcceptKey::Tab));
        assert!(is_noop_on_empty_composer(KEYCODE_LEFT, 0, AcceptKey::Tab));
        assert!(is_noop_on_empty_composer(KEYCODE_RIGHT, 0, AcceptKey::Tab));
        assert!(!is_noop_on_empty_composer(KEYCODE_RIGHT, 0, AcceptKey::Right));
        assert!(!is_noop_on_empty_composer(0, 0, AcceptKey::Tab));
    }


    #[test]
    fn maps_macos_ansi_digit_keycodes_correctly() {
        let mapped: Vec<usize> = [18, 19, 20, 21, 23, 22, 26, 28, 25]
            .into_iter()
            .map(|k| digit_index_from_keycode(k).unwrap())
            .collect();
        assert_eq!(mapped, vec![0, 1, 2, 3, 4, 5, 6, 7, 8]);
        assert!(digit_index_from_keycode(99).is_none());
    }

    #[test]
    fn tap_decision_fast_path_ignores_global_shortcuts_outside_antigravity() {
        let mut snap = TapSnapshot::default_const();
        snap.ghost_dock_enabled = true;
        snap.inline_completion_enabled = true;

        // Global shortcuts & typing outside Antigravity must never wake main thread or swallow
        assert_eq!(
            decide_tap_event(&mut snap, KEYCODE_W, K_CG_EVENT_FLAG_MASK_COMMAND, false),
            TapDecision::PassThroughIgnore
        );
        assert_eq!(
            decide_tap_event(&mut snap, KEYCODE_TAB, 0, false),
            TapDecision::PassThroughIgnore
        );
        assert_eq!(
            decide_tap_event(&mut snap, 0, 0, false),
            TapDecision::PassThroughIgnore
        );

        // Option+Shift+G global Ghost Dock hotkey works from any app
        let opt_shift = K_CG_EVENT_FLAG_MASK_ALTERNATE | K_CG_EVENT_FLAG_MASK_SHIFT;
        assert_eq!(
            decide_tap_event(&mut snap, KEYCODE_G, opt_shift, false),
            TapDecision::SwallowToggleDock
        );
        assert!(snap.dock_visible);

        // Pressing Option+Shift+G again toggles closed
        assert_eq!(
            decide_tap_event(&mut snap, KEYCODE_G, opt_shift, false),
            TapDecision::SwallowToggleDock
        );
        assert!(!snap.dock_visible);
    }

    #[test]
    fn tap_decision_overlay_accept_optimistically_prevents_double_fire() {
        let mut snap = TapSnapshot::default_const();
        snap.antigravity_active = true;
        snap.ui_visible = true;
        snap.active_present = true;
        snap.active_suggestions_len = 3;
        snap.active_has_next_word = true;
        snap.accept_and_send_enabled = true;
        snap.picker_visible = true;

        // Cmd+W passes through untouched even with overlay visible
        assert_eq!(
            decide_tap_event(&mut snap, KEYCODE_W, K_CG_EVENT_FLAG_MASK_COMMAND, false),
            TapDecision::PassThroughIgnore
        );
        assert!(snap.ui_visible);

        // Shift+Tab cycles suggestions without clearing overlay
        assert_eq!(
            decide_tap_event(&mut snap, KEYCODE_TAB, K_CG_EVENT_FLAG_MASK_SHIFT, false),
            TapDecision::SwallowAndForward
        );
        assert!(snap.ui_visible);

        // Plain Tab swallows & optimistically clears so immediate repeat doesn't double-swallow
        assert_eq!(
            decide_tap_event(&mut snap, KEYCODE_TAB, 0, false),
            TapDecision::SwallowAndForward
        );
        assert!(!snap.ui_visible);
        assert!(!snap.active_present);
        assert_eq!(
            decide_tap_event(&mut snap, KEYCODE_TAB, 0, false),
            TapDecision::PassThroughIgnore
        );

        // Picker digit 2 (keycode 19 -> idx 1) swallows when picker visible; digit 9 (idx 8) does not
        snap.ui_visible = true;
        snap.active_present = true;
        snap.picker_visible = true;
        snap.active_suggestions_len = 3;
        assert_eq!(
            decide_tap_event(&mut snap, 25, 0, false), // '9' -> idx 8 >= 3, normal typing
            TapDecision::PassThroughForward
        );
        snap.ui_visible = true;
        snap.active_present = true;
        snap.picker_visible = true;
        snap.active_suggestions_len = 3;
        assert_eq!(
            decide_tap_event(&mut snap, 19, 0, false), // '2' -> idx 1 < 3
            TapDecision::SwallowAndForward
        );
        assert!(!snap.ui_visible);
    }

    #[test]
    fn tap_decision_dock_modes_match_editing_searching_and_stay() {
        let mut snap = TapSnapshot::default_const();
        snap.dock_visible = true;
        snap.dock_item_count = 2;

        // Synthetic events during InsertAndStay dispatch are never intercepted
        assert_eq!(
            decide_tap_event(&mut snap, KEYCODE_RETURN, 0, true),
            TapDecision::PassThroughIgnore
        );

        // Option+Shift+Return (InsertAndStay) keeps dock_visible=true
        let opt_shift = K_CG_EVENT_FLAG_MASK_ALTERNATE | K_CG_EVENT_FLAG_MASK_SHIFT;
        assert_eq!(
            decide_tap_event(&mut snap, KEYCODE_RETURN, opt_shift, false),
            TapDecision::SwallowAndForward
        );
        assert!(snap.dock_visible);

        // Enter edit mode ('E'): regular typing passes straight to NSTextField
        assert_eq!(
            decide_tap_event(&mut snap, KEYCODE_E, 0, false),
            TapDecision::SwallowAndForward
        );
        assert!(snap.dock_editing);
        assert_eq!(
            decide_tap_event(&mut snap, 0, 0, false), // 'a'
            TapDecision::PassThroughIgnore
        );
        assert_eq!(
            decide_tap_event(&mut snap, KEYCODE_ESCAPE, 0, false),
            TapDecision::SwallowAndForward
        );
        assert!(!snap.dock_editing);
        assert!(snap.dock_visible);

        // Search mode: first Esc clears query, second closes dock
        snap.dock_searching = true;
        snap.dock_has_search_query = true;
        assert_eq!(
            decide_tap_event(&mut snap, KEYCODE_ESCAPE, 0, false),
            TapDecision::SwallowAndForward
        );
        assert!(snap.dock_visible);
        assert!(!snap.dock_has_search_query);
        assert_eq!(
            decide_tap_event(&mut snap, KEYCODE_ESCAPE, 0, false),
            TapDecision::SwallowAndForward
        );
        assert!(!snap.dock_visible);

        // Digit bounds: idx 1 (< 2) swallows and hides; idx 2 (>= 2) passes through
        snap.dock_visible = true;
        assert_eq!(
            decide_tap_event(&mut snap, 20, 0, false), // '3' -> idx 2
            TapDecision::PassThroughIgnore
        );
        assert!(snap.dock_visible);
        assert_eq!(
            decide_tap_event(&mut snap, 19, 0, false), // '2' -> idx 1
            TapDecision::SwallowAndForward
        );
        assert!(!snap.dock_visible);
    }

    #[test]
    fn tap_timeout_tracker_rate_limits_logs_and_applies_bounded_backoff() {
        let mut tracker = TapTimeoutTracker::new();
        let t0 = Instant::now();

        let (a1, l1) = tracker.record(t0, TapDisableReason::Timeout);
        assert_eq!(a1, TapReenableAction::ReenableNow);
        assert!(l1.is_some());

        // Second timeout within cooldown: immediate re-enable, log suppressed
        let (a2, l2) = tracker.record(t0 + Duration::from_secs(1), TapDisableReason::Timeout);
        assert_eq!(a2, TapReenableAction::ReenableNow);
        assert!(l2.is_none());

        // Third/fourth/fifth timeouts in 10s window trigger exponential backoff 1s, 2s, 4s
        let (a3, l3) = tracker.record(t0 + Duration::from_secs(2), TapDisableReason::Timeout);
        assert_eq!(a3, TapReenableAction::ReenableAfter(Duration::from_secs(1)));
        assert!(l3.is_none());

        let (a4, _) = tracker.record(t0 + Duration::from_secs(3), TapDisableReason::Timeout);
        assert_eq!(a4, TapReenableAction::ReenableAfter(Duration::from_secs(2)));

        let (a5, _) = tracker.record(t0 + Duration::from_secs(4), TapDisableReason::Timeout);
        assert_eq!(a5, TapReenableAction::ReenableAfter(Duration::from_secs(4)));

        // After log cooldown (30s) and window expiry (>10s), burst resets and suppressed count logs
        let (a_later, l_later) =
            tracker.record(t0 + Duration::from_secs(35), TapDisableReason::Timeout);
        assert_eq!(a_later, TapReenableAction::ReenableNow);
        assert!(l_later.as_deref().unwrap().contains("+4 suppressed"));

        // UserInput always re-enables immediately
        let (a_user, _) =
            tracker.record(t0 + Duration::from_secs(36), TapDisableReason::UserInput);
        assert_eq!(a_user, TapReenableAction::ReenableNow);
    }

    #[test]
    fn tap_decision_handles_empty_search_esc_empty_dock_and_picker_optimistic_open() {
        let mut snap = TapSnapshot::default_const();
        snap.ghost_dock_enabled = true;
        snap.dock_visible = true;
        snap.dock_searching = true;
        snap.dock_has_search_query = false;
        snap.dock_item_count = 0;

        // 1. Search mode with empty query: Esc exits search mode and keeps Ghost Dock visible
        //    (matching DockUI::clear_or_exit_search), then second Esc closes Ghost Dock.
        assert_eq!(
            decide_tap_event(&mut snap, KEYCODE_ESCAPE, 0, false),
            TapDecision::SwallowAndForward
        );
        assert!(!snap.dock_searching);
        assert!(snap.dock_visible);
        assert_eq!(
            decide_tap_event(&mut snap, KEYCODE_ESCAPE, 0, false),
            TapDecision::SwallowAndForward
        );
        assert!(!snap.dock_visible);

        // 2. Empty Ghost Dock (0 items): Return/Tab must keep dock_visible=true (matches selected_item()==None)
        snap.dock_visible = true;
        snap.dock_searching = true;
        snap.dock_item_count = 0;
        assert_eq!(
            decide_tap_event(&mut snap, KEYCODE_RETURN, 0, false),
            TapDecision::SwallowAndForward
        );
        assert!(snap.dock_visible);
        assert!(snap.dock_searching);
        snap.dock_searching = false;
        assert_eq!(
            decide_tap_event(&mut snap, KEYCODE_TAB, 0, false),
            TapDecision::SwallowAndForward
        );
        assert!(snap.dock_visible);

        // 3. Option+Shift+G toggle clears stale dock_has_search_query
        snap.dock_has_search_query = true;
        let opt_shift = K_CG_EVENT_FLAG_MASK_ALTERNATE | K_CG_EVENT_FLAG_MASK_SHIFT;
        assert_eq!(
            decide_tap_event(&mut snap, KEYCODE_G, opt_shift, false),
            TapDecision::SwallowToggleDock
        );
        assert!(!snap.dock_visible);
        assert!(!snap.dock_has_search_query);

        // 4. Cycling with stacked_picker_enabled optimistically marks picker_visible so rapid digit pick swallows
        snap.antigravity_active = true;
        snap.ui_visible = true;
        snap.active_present = true;
        snap.active_suggestions_len = 3;
        snap.stacked_picker_enabled = true;
        snap.picker_visible = false;
        assert_eq!(
            decide_tap_event(&mut snap, KEYCODE_DOWN, 0, false),
            TapDecision::SwallowAndForward
        );
        assert!(snap.picker_visible);
        assert_eq!(
            decide_tap_event(&mut snap, 19, 0, false), // '2' -> idx 1
            TapDecision::SwallowAndForward
        );
        assert!(!snap.ui_visible);

        // 5. Option+Tab (Accept & Send) clears has_active_action optimistically
        snap.ui_visible = true;
        snap.active_present = true;
        snap.accept_and_send_enabled = true;
        snap.has_active_action = true;
        assert_eq!(
            decide_tap_event(&mut snap, KEYCODE_TAB, K_CG_EVENT_FLAG_MASK_ALTERNATE, false),
            TapDecision::SwallowAndForward
        );
        assert!(!snap.ui_visible);
        assert!(!snap.has_active_action);
    }


    #[test]
    fn insert_in_flight_guard_serializes_and_releases_on_drop() {
        assert!(!is_insert_in_flight());
        {
            let guard = try_acquire_insert_guard().expect("first acquire succeeds");
            assert!(is_insert_in_flight());
            assert!(
                try_acquire_insert_guard().is_none(),
                "second concurrent acquire must be rejected"
            );
            drop(guard);
        }
        assert!(!is_insert_in_flight());
        let _guard2 = try_acquire_insert_guard().expect("re-acquire succeeds after drop");
    }

}
