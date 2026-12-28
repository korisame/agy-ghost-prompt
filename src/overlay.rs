use crate::ax::{self, AXObserverRef, AXUIElementRef, OwnedAXObserver, Rect};
use crate::config::{config_path, load_config, save_config, AcceptKey, UserConfig};
use crate::dock::{self, DockClickAction, DockExecuteMode, DockUI, DockUiEvent, ToastKind, ToastUI};
use crate::learning;
use crate::prefs;
use crate::state::{
    append_rotated_log, cache_dir, is_generic_window_title, load_state, log_path, normalize_title,
    pick_suggestion, pick_suggestion_by_conversation_id, state_path, take_ui_command, ActionChip,
    GhostState, SuggestionEntry,
};
use crate::stats;
use objc2::rc::Retained;
use objc2::runtime::{AnyObject, ProtocolObject};
use objc2::{define_class, msg_send, MainThreadMarker, MainThreadOnly};
use objc2_app_kit::{
    NSAnimationContext, NSAppearanceNameDarkAqua, NSApplication, NSApplicationActivationPolicy,
    NSBackingStoreType, NSBox, NSBoxType, NSButton, NSColor, NSControlStateValueOff,
    NSControlStateValueOn, NSFloatingWindowLevel, NSFont, NSImage, NSLineBreakMode, NSMenu,
    NSMenuDelegate, NSMenuItem, NSPanel, NSScreen, NSStatusBar, NSStatusItem, NSTextAlignment,
    NSTextField, NSVariableStatusItemLength, NSWindowCollectionBehavior, NSWindowStyleMask,
    NSWorkspace, NSWorkspaceActiveSpaceDidChangeNotification,
    NSWorkspaceDidActivateApplicationNotification, NSWorkspaceDidDeactivateApplicationNotification,
    NSWorkspaceDidHideApplicationNotification, NSWorkspaceDidLaunchApplicationNotification,
    NSWorkspaceDidTerminateApplicationNotification, NSWorkspaceDidUnhideApplicationNotification,
    NSWorkspaceDidWakeNotification, NSWorkspaceScreensDidWakeNotification,
};
use objc2_foundation::{
    NSActivityOptions, NSArray, NSNotification, NSObject, NSObjectProtocol, NSPoint, NSProcessInfo,
    NSRect, NSSize, NSString, NSTimer,
};
use std::cell::RefCell;
use std::collections::{HashSet, VecDeque};
use std::ffi::{c_void, CString};
use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::process::Command;
use std::ptr;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime};

static UPDATE_CHECK_IN_FLIGHT: AtomicBool = AtomicBool::new(false);
static UPDATE_IN_PROGRESS: AtomicBool = AtomicBool::new(false);
static MAIN_RL_PTR: AtomicUsize = AtomicUsize::new(0);
static WAKEUP_SRC_PTR: AtomicUsize = AtomicUsize::new(0);
static TAP_CMD_SRC_PTR: AtomicUsize = AtomicUsize::new(0);
static TAP_PORT_PTR: AtomicUsize = AtomicUsize::new(0);
static TAP_REENABLE_PENDING: AtomicBool = AtomicBool::new(false);
static INSERT_IN_FLIGHT: AtomicBool = AtomicBool::new(false);

fn is_insert_in_flight() -> bool {
    INSERT_IN_FLIGHT.load(Ordering::Acquire)
}

struct InsertInFlightGuard;
impl Drop for InsertInFlightGuard {
    fn drop(&mut self) {
        INSERT_IN_FLIGHT.store(false, Ordering::Release);
    }
}

fn try_acquire_insert_guard() -> Option<InsertInFlightGuard> {
    if dock::is_exec_in_flight() {
        return None;
    }
    INSERT_IN_FLIGHT
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .ok()
        .map(|_| InsertInFlightGuard)
}

const K_CG_EVENT_SOURCE_USER_DATA: u32 = 42;
const QOS_CLASS_USER_INTERACTIVE: libc::c_uint = 0x21;
const TAP_CMD_QUEUE_MAX_UNSWALLOWED: usize = 64;
const TAP_TIMEOUT_WINDOW: Duration = Duration::from_secs(10);
const TAP_TIMEOUT_LOG_COOLDOWN: Duration = Duration::from_secs(30);
const TAP_TIMEOUT_BURST_THRESHOLD: usize = 3;
const TAP_TIMEOUT_MAX_BACKOFF_SECS: u64 = 30;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct TapSnapshot {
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
    const fn default_const() -> Self {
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

    fn from_state(st: &DaemonState) -> Self {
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

    fn clear_overlay_optimistically(&mut self) {
        self.ui_visible = false;
        self.picker_visible = false;
        self.active_present = false;
        self.active_inline_mode = false;
        self.active_suggestions_len = 0;
        self.active_has_next_word = false;
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TapDecision {
    PassThroughIgnore,
    PassThroughForward,
    SwallowAndForward,
    SwallowToggleDock,
}

#[derive(Debug)]
enum TapCommand {
    ToggleGhostDock,
    KeyEvent {
        keycode: i64,
        flags: u64,
        swallowed: bool,
    },
    LogMessage(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TapDisableReason {
    Timeout,
    UserInput,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TapReenableAction {
    ReenableNow,
    ReenableAfter(Duration),
}

struct TapTimeoutTracker {
    recent_timeouts: VecDeque<Instant>,
    last_log_at: Option<Instant>,
    suppressed_since_log: u32,
}

impl TapTimeoutTracker {
    fn new() -> Self {
        Self {
            recent_timeouts: VecDeque::new(),
            last_log_at: None,
            suppressed_since_log: 0,
        }
    }

    fn reset_burst(&mut self) {
        self.recent_timeouts.clear();
    }

    fn record(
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

static TAP_SNAPSHOT: Mutex<TapSnapshot> = Mutex::new(TapSnapshot::default_const());
static TAP_CMD_QUEUE: OnceLock<Mutex<VecDeque<TapCommand>>> = OnceLock::new();
static TAP_TIMEOUT_TRACKER: OnceLock<Mutex<TapTimeoutTracker>> = OnceLock::new();

fn publish_tap_snapshot(st: &DaemonState) {
    let snap = TapSnapshot::from_state(st);
    let mut guard = TAP_SNAPSHOT.lock().unwrap_or_else(|e| e.into_inner());
    *guard = snap;
}

fn enqueue_tap_command(cmd: TapCommand) {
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

fn reenable_event_tap_now(reset_burst: bool) {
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

fn schedule_tap_reenable(delay: Duration) {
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
fn decide_tap_event(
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

/// Wakes the daemon's main `CFRunLoop` from any background thread with zero idle polling.
pub fn wake_main_loop() {
    let rl = MAIN_RL_PTR.load(Ordering::Acquire) as CFRunLoopRef;
    let src = WAKEUP_SRC_PTR.load(Ordering::Acquire) as CFRunLoopSourceRef;
    if !rl.is_null() && !src.is_null() {
        unsafe {
            CFRunLoopSourceSignal(src);
            CFRunLoopWakeUp(rl);
        }
    }
}
const WAKE_COOLDOWN: Duration = Duration::from_secs(5);
static LAST_WAKE_AT: OnceLock<Mutex<Option<Instant>>> = OnceLock::new();

fn should_handle_wake(last: &mut Option<Instant>, now: Instant, cooldown: Duration) -> bool {
    if last.is_some_and(|prev| now.saturating_duration_since(prev) < cooldown) {
        return false;
    }
    *last = Some(now);
    true
}

const UPDATE_POLL_INTERVAL_SECS: f64 = 21_600.0; // check cache timestamp every 6h; network at most 1x/24h
const KOFI_URL: &str = "https://ko-fi.com/shaungori";

type CGEventTapProxy = *mut c_void;
type CGEventRef = *mut c_void;
type CFMachPortRef = *mut c_void;
type CFRunLoopSourceRef = *mut c_void;
type CFRunLoopRef = *mut c_void;
type CFStringRef = *const c_void;

const K_CG_SESSION_EVENT_TAP: u32 = 1;
const K_CG_HEAD_INSERT_EVENT_TAP: u32 = 0;
const K_CG_EVENT_TAP_OPTION_DEFAULT: u32 = 0;
const K_CG_EVENT_KEY_DOWN: u32 = 10;
const K_CG_EVENT_TAP_DISABLED_BY_TIMEOUT: u32 = 0xFFFF_FFFE;
const K_CG_EVENT_TAP_DISABLED_BY_USER_INPUT: u32 = 0xFFFF_FFFF;
const K_CG_KEYBOARD_EVENT_KEYCODE: u32 = 9;

const K_CG_EVENT_FLAG_MASK_SHIFT: u64 = 0x0002_0000;
const K_CG_EVENT_FLAG_MASK_CONTROL: u64 = 0x0004_0000;
const K_CG_EVENT_FLAG_MASK_ALTERNATE: u64 = 0x0008_0000;
const K_CG_EVENT_FLAG_MASK_COMMAND: u64 = 0x0010_0000;

const KEYCODE_TAB: i64 = 48;
const KEYCODE_ESCAPE: i64 = 53;
const KEYCODE_RETURN: i64 = 36;
const KEYCODE_KP_ENTER: i64 = 76;
const KEYCODE_BACKSPACE: i64 = 51;
const KEYCODE_FORWARD_DELETE: i64 = 117;
const KEYCODE_LEFT: i64 = 123;
const KEYCODE_RIGHT: i64 = 124;
const KEYCODE_UP: i64 = 126;
const KEYCODE_DOWN: i64 = 125;
const KEYCODE_HOME: i64 = 115;
const KEYCODE_END: i64 = 119;
const KEYCODE_PAGE_UP: i64 = 116;
const KEYCODE_PAGE_DOWN: i64 = 121;
const KEYCODE_D: i64 = 2;
const KEYCODE_F: i64 = 3;
const KEYCODE_H: i64 = 4;
const KEYCODE_G: i64 = 5;
const KEYCODE_Z: i64 = 6;
const KEYCODE_X: i64 = 7;
const KEYCODE_V: i64 = 9;
const KEYCODE_W: i64 = 13;
const KEYCODE_E: i64 = 14;
const KEYCODE_R: i64 = 15;
const KEYCODE_O: i64 = 31;
const KEYCODE_U: i64 = 32;
const KEYCODE_P: i64 = 35;
const KEYCODE_K: i64 = 40;
const KEYCODE_SLASH: i64 = 44;
const KEYCODE_SPACE: i64 = 49;

fn digit_index_from_keycode(keycode: i64) -> Option<usize> {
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

const NARROW_COMPOSER_WIDTH: f64 = 400.0;
const FADE_IN_SECS: f64 = 0.12;
const DELETE_RECHECK_WINDOW_MS: u64 = 800;
const TYPING_RECHECK_WINDOW_MS: u64 = 450;
const TAB_INSERT_SUPPRESS_MS: u64 = 350;
const MIN_LEADIN_PREFIX_CHARS: usize = 2;
const MIN_MID_SENTENCE_CHARS: usize = 4;

fn is_inline_stopword(s: &str) -> bool {
    let low = s.trim().to_ascii_lowercase();
    matches!(
        low.as_str(),
        "per"
            | "che"
            | "con"
            | "non"
            | "una"
            | "uno"
            | "gli"
            | "del"
            | "dei"
            | "nel"
            | "sul"
            | "tra"
            | "fra"
            | "sono"
            | "come"
            | "cosa"
            | "dove"
            | "quando"
            | "quindi"
            | "allora"
            | "anche"
            | "solo"
            | "tutto"
            | "molto"
            | "questo"
            | "questa"
            | "quello"
            | "quella"
            | "perfetto"
            | "ottimo"
            | "grazie"
            | "the"
            | "and"
            | "for"
            | "with"
            | "that"
            | "this"
            | "from"
            | "have"
            | "what"
            | "when"
            | "where"
            | "also"
            | "just"
            | "then"
            | "into"
            | "about"
            | "some"
            | "more"
    )
}

const CONVERSATIONAL_LEAD_INS: &[&str] = &[
    "sounds good, ",
    "va bene, ",
    "perfetto, ",
    "perfetto ",
    "ottimo, ",
    "ottimo ",
    "awesome, ",
    "allora, ",
    "allora ",
    "grazie, ",
    "intanto ",
    "thanks, ",
    "great, ",
    "bene, ",
    "nice, ",
    "sure, ",
    "cool, ",
    "yes, ",
    "ora ",
    "sì, ",
    "si, ",
    "ok, ",
    "ok ",
];

/// Strips up to two conversational openers (e.g. `"Perfetto, ora fai commit"` -> `"fai commit"`)
/// so smart inline completion triggers even when you skip polite lead-ins while typing.
pub fn strip_conversational_lead_in(candidate: &str) -> Option<&str> {
    let mut cur = candidate.trim_start();
    let mut stripped_any = false;
    for _ in 0..2 {
        let lower = cur.to_lowercase();
        let mut matched_len: Option<usize> = None;
        for &prefix in CONVERSATIONAL_LEAD_INS {
            if lower.starts_with(prefix) {
                let p_chars = prefix.chars().count();
                if let Some((byte_idx, _)) = cur.char_indices().nth(p_chars) {
                    matched_len = Some(byte_idx);
                    break;
                }
            }
        }
        if let Some(b) = matched_len {
            cur = cur[b..].trim_start();
            stripped_any = true;
        } else {
            break;
        }
    }
    if stripped_any && !cur.is_empty() {
        Some(cur)
    } else {
        None
    }
}

/// Case-insensitive word-boundary substring matcher inside `candidate`, returning the remaining
/// suffix after `typed` (requires `typed` >= 4 chars, non-stopword, and remaining suffix >= 3 chars).
pub fn match_word_boundary_substring(candidate: &str, typed: &str) -> Option<String> {
    let typed_chars: Vec<char> = typed.chars().collect();
    if typed_chars.len() < MIN_MID_SENTENCE_CHARS
        || typed.trim().is_empty()
        || typed.contains('\n')
        || is_inline_stopword(typed)
    {
        return None;
    }
    let typed_lower: String = typed.to_lowercase();
    let cand_indices: Vec<(usize, char)> = candidate.char_indices().collect();
    if cand_indices.len() <= typed_chars.len() {
        return None;
    }
    // Start at index 1 (index 0 is handled by exact prefix matcher)
    for start in 1..=(cand_indices.len() - typed_chars.len()) {
        let prev = cand_indices[start - 1].1;
        if prev.is_alphanumeric() {
            continue;
        }
        let slice_start = cand_indices[start].0;
        let end_pos = start + typed_chars.len();
        if end_pos >= cand_indices.len() {
            continue;
        }
        let slice_end = cand_indices[end_pos].0;
        if candidate[slice_start..slice_end].to_lowercase() == typed_lower {
            let suffix = &candidate[slice_end..];
            if suffix.trim().chars().count() >= 3 {
                return Some(suffix.to_string());
            }
        }
    }
    None
}

/// Returns the next single word chunk (including leading whitespace, word characters, and up to
/// one trailing space) for `Option+Right` Fish/Cursor-style word-by-word acceptance.
pub fn next_word_chunk(text: &str) -> Option<String> {
    if text.is_empty() {
        return None;
    }
    let mut chars = text.char_indices().peekable();
    let mut end_byte = 0usize;

    // Include any leading whitespace first
    while let Some(&(idx, c)) = chars.peek() {
        if c.is_whitespace() {
            end_byte = idx + c.len_utf8();
            chars.next();
        } else {
            break;
        }
    }
    // Include one contiguous non-whitespace word
    while let Some(&(idx, c)) = chars.peek() {
        if !c.is_whitespace() {
            end_byte = idx + c.len_utf8();
            chars.next();
        } else {
            break;
        }
    }
    // Include a single trailing space so consecutive Option+Right presses read naturally
    if let Some(&(idx, c)) = chars.peek() {
        if c == ' ' {
            end_byte = idx + c.len_utf8();
        }
    }
    if end_byte == 0 {
        None
    } else {
        Some(text[..end_byte].to_string())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrefixMatch {
    pub full_text: String,
    pub suffix: String,
}

/// Unicode-safe, case-insensitive prefix matcher returning the exact remaining suffix of `candidate`
/// after `typed`. Returns `None` if `typed` is empty, whitespace-only, multi-line, doesn't match,
/// or already equals the entire candidate.
pub fn strip_prefix_case_insensitive(candidate: &str, typed: &str) -> Option<String> {
    if typed.is_empty() || typed.trim().is_empty() || typed.contains('\n') {
        return None;
    }
    let typed_chars = typed.chars().count();
    let cand_prefix: String = candidate.chars().take(typed_chars).collect();
    if cand_prefix.chars().count() < typed_chars {
        return None;
    }
    if cand_prefix.to_lowercase() != typed.to_lowercase() {
        return None;
    }
    let byte_offset = candidate.char_indices().nth(typed_chars)?.0;
    let suffix = &candidate[byte_offset..];
    if suffix.is_empty() {
        None
    } else {
        Some(suffix.to_string())
    }
}

/// Smart Fish-shell inline completion scoped strictly to the current turn's chat suggestions
/// (deduplicated, capped at 3):
/// 1. Exact prefix on current chat suggestions (1+ chars)
/// 2. Lead-in-stripped prefix on current chat suggestions (2+ chars, skips "Perfetto, " / "Ok, ")
/// 3. Word-boundary mid-sentence match on current chat suggestions (4+ chars, non-stopword)
pub fn match_prefix_candidates(typed: &str, chat_suggestions: &[String]) -> Vec<PrefixMatch> {
    if typed.is_empty() || typed.trim().is_empty() || typed.contains('\n') || chat_suggestions.is_empty() {
        return Vec::new();
    }
    let typed_len = typed.chars().count();
    let mut out: Vec<PrefixMatch> = Vec::new();

    let push_if_new = |out: &mut Vec<PrefixMatch>, full: &str, suffix: String| {
        if !out.iter().any(|m| m.full_text.eq_ignore_ascii_case(full)) {
            out.push(PrefixMatch {
                full_text: full.to_string(),
                suffix,
            });
        }
    };

    // Tier 1: exact prefix on current chat
    for cand in chat_suggestions {
        if let Some(suffix) = strip_prefix_case_insensitive(cand, typed) {
            push_if_new(&mut out, cand, suffix);
            if out.len() >= 3 {
                return out;
            }
        }
    }

    // Tier 2: lead-in-stripped prefix on current chat (2+ chars)
    if typed_len >= MIN_LEADIN_PREFIX_CHARS {
        for cand in chat_suggestions {
            if let Some(body) = strip_conversational_lead_in(cand) {
                if let Some(suffix) = strip_prefix_case_insensitive(body, typed) {
                    push_if_new(&mut out, cand, suffix);
                    if out.len() >= 3 {
                        return out;
                    }
                }
            }
        }
    }

    // Tier 3: word-boundary mid-sentence match on current chat (4+ chars, non-stopword)
    if typed_len >= MIN_MID_SENTENCE_CHARS {
        for cand in chat_suggestions {
            if let Some(suffix) = match_word_boundary_substring(cand, typed) {
                push_if_new(&mut out, cand, suffix);
                if out.len() >= 3 {
                    return out;
                }
            }
        }
    }

    out
}

const MODEL_PRESETS: &[&str] = &[
    "gemini-4-hydrogen-low",
    "gemini-4-carbon-low",
    "gpt-oss-120b-medium",
    "gemini-3-flash",
];

#[repr(C)]
struct CFRunLoopSourceContext {
    version: isize,
    info: *mut c_void,
    retain: Option<extern "C" fn(*const c_void) -> *const c_void>,
    release: Option<extern "C" fn(*const c_void)>,
    copy_description: Option<extern "C" fn(*const c_void) -> CFStringRef>,
    equal: Option<extern "C" fn(*const c_void, *const c_void) -> u8>,
    hash: Option<extern "C" fn(*const c_void) -> usize>,
    schedule: Option<extern "C" fn(*mut c_void, CFRunLoopRef, CFStringRef)>,
    cancel: Option<extern "C" fn(*mut c_void, CFRunLoopRef, CFStringRef)>,
    perform: Option<extern "C" fn(*mut c_void)>,
}

#[link(name = "CoreGraphics", kind = "framework")]
extern "C" {
    fn CGEventTapCreate(
        tap: u32,
        place: u32,
        options: u32,
        events_of_interest: u64,
        callback: extern "C" fn(CGEventTapProxy, u32, CGEventRef, *mut c_void) -> CGEventRef,
        user_info: *mut c_void,
    ) -> CFMachPortRef;
    fn CGEventTapEnable(tap: CFMachPortRef, enable: bool);
    fn CGEventGetIntegerValueField(event: CGEventRef, field: u32) -> i64;
    fn CGEventGetFlags(event: CGEventRef) -> u64;
}

#[link(name = "CoreFoundation", kind = "framework")]
extern "C" {
    static kCFRunLoopCommonModes: CFStringRef;
    fn CFMachPortCreateRunLoopSource(
        allocator: *const c_void,
        port: CFMachPortRef,
        order: isize,
    ) -> CFRunLoopSourceRef;
    fn CFRunLoopSourceCreate(
        allocator: *const c_void,
        order: isize,
        context: *mut CFRunLoopSourceContext,
    ) -> CFRunLoopSourceRef;
    fn CFRunLoopSourceSignal(source: CFRunLoopSourceRef);
    fn CFRunLoopGetCurrent() -> CFRunLoopRef;
    fn CFRunLoopAddSource(rl: CFRunLoopRef, source: CFRunLoopSourceRef, mode: CFStringRef);
    fn CFRunLoopWakeUp(rl: CFRunLoopRef);
    fn CFRunLoopRun();
    fn CFRelease(cf: *const c_void);
}

extern "C" {
    fn pthread_set_qos_class_self_np(
        qos_class: libc::c_uint,
        relative_priority: libc::c_int,
    ) -> libc::c_int;
}

fn daemon_log(msg: &str) {
    append_rotated_log(&log_path(), msg);
}

pub fn is_dark_mode(mtm: MainThreadMarker) -> bool {
    detect_dark_mode(mtm)
}

fn detect_dark_mode(mtm: MainThreadMarker) -> bool {
    match load_config().theme.as_str() {
        "dark" => return true,
        "light" => return false,
        _ => {}
    }
    let app = NSApplication::sharedApplication(mtm);
    let eff = app.effectiveAppearance();
    let names = unsafe { NSArray::from_slice(&[NSAppearanceNameDarkAqua]) };
    eff.bestMatchFromAppearancesWithNames(&names).is_some()
}

/// Formats the right-hand shortcut pill. Uses a compact badge (`1/3 ⇥`) on narrow split panes
/// (< 400px) so the ghost suggestion gets ~40px more readable room.
fn format_badge(accept_key: AcceptKey, idx: usize, total: usize, overlay_w: f64) -> (String, f64) {
    if overlay_w < NARROW_COMPOSER_WIDTH {
        let glyph = match accept_key {
            AcceptKey::Right => "→",
            AcceptKey::Tab | AcceptKey::Both => "⇥",
        };
        if total > 1 {
            (format!("{}/{} {}", idx + 1, total, glyph), 46.0)
        } else {
            (glyph.to_string(), 26.0)
        }
    } else if total > 1 {
        let label = format!("{}/{} · {}", idx + 1, total, accept_key.badge_text());
        let width = accept_key.badge_width() + 34.0;
        (label, width)
    } else {
        (
            accept_key.badge_text().to_string(),
            accept_key.badge_width(),
        )
    }
}

/// Converts a Quartz/AX global composer rect (origin top-left of primary screen, +Y down) into
/// an AppKit `NSWindow` frame (origin bottom-left of primary screen, +Y up), clamping horizontally
/// within the containing monitor across multi-monitor / HiDPI setups.
fn ax_rect_to_appkit_frame(rect: Rect, primary_h: f64, screen_bounds: &[Rect]) -> Rect {
    let overlay_h = rect.h.clamp(30.0, 40.0);
    let mut overlay_w = rect.w.max(140.0);
    let mut overlay_x = rect.x;
    let overlay_y = primary_h - (rect.y + overlay_h);

    let cx = overlay_x + overlay_w * 0.5;
    let cy = overlay_y + overlay_h * 0.5;
    if let Some(scr) = screen_bounds
        .iter()
        .find(|s| cx >= s.x && cx <= s.x + s.w && cy >= s.y && cy <= s.y + s.h)
    {
        let min_x = scr.x;
        let max_right = scr.x + scr.w;
        if overlay_x < min_x {
            overlay_x = min_x;
        }
        if overlay_x + overlay_w > max_right {
            overlay_w = (max_right - overlay_x).max(120.0);
        }
    }

    Rect {
        x: overlay_x,
        y: overlay_y,
        w: overlay_w,
        h: overlay_h,
    }
}

struct OverlayUI {
    panel: Retained<NSPanel>,
    container: Retained<NSBox>,
    label: Retained<NSTextField>,
    measure_label: Retained<NSTextField>,
    badge_box: Retained<NSBox>,
    badge_label: Retained<NSTextField>,
    visible: bool,
    last_text: String,
    last_badge: String,
    last_rect: Option<Rect>,
    last_inline_mode: bool,
    dark_mode: bool,
}

impl OverlayUI {
    fn new(mtm: MainThreadMarker) -> Self {
        let initial_rect = NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(500.0, 40.0));
        let style = NSWindowStyleMask::Borderless | NSWindowStyleMask::NonactivatingPanel;
        let panel = NSPanel::initWithContentRect_styleMask_backing_defer(
            mtm.alloc::<NSPanel>(),
            initial_rect,
            style,
            NSBackingStoreType::Buffered,
            false,
        );
        panel.setOpaque(false);
        panel.setBackgroundColor(Some(&NSColor::clearColor()));
        panel.setHasShadow(false);
        panel.setIgnoresMouseEvents(true);
        panel.setLevel(NSFloatingWindowLevel);
        panel.setAlphaValue(0.0);
        panel.setCollectionBehavior(
            NSWindowCollectionBehavior::CanJoinAllSpaces
                | NSWindowCollectionBehavior::Transient
                | NSWindowCollectionBehavior::IgnoresCycle,
        );

        let container = NSBox::initWithFrame(mtm.alloc::<NSBox>(), initial_rect);
        container.setBoxType(NSBoxType::Custom);
        container.setBorderWidth(0.0);
        container.setCornerRadius(6.0);
        container.setContentViewMargins(NSSize::new(0.0, 0.0));

        let label = NSTextField::labelWithString(&NSString::from_str(""), mtm);
        label.setBezeled(false);
        label.setDrawsBackground(false);
        label.setEditable(false);
        label.setSelectable(false);
        label.setMaximumNumberOfLines(1);
        label.setLineBreakMode(NSLineBreakMode::ByTruncatingTail);
        label.setFont(Some(&NSFont::systemFontOfSize(15.0)));

        let measure_label = NSTextField::labelWithString(&NSString::from_str(""), mtm);
        measure_label.setBezeled(false);
        measure_label.setDrawsBackground(false);
        measure_label.setEditable(false);
        measure_label.setMaximumNumberOfLines(1);
        measure_label.setFont(Some(&NSFont::systemFontOfSize(15.0)));

        let badge_box = NSBox::initWithFrame(
            mtm.alloc::<NSBox>(),
            NSRect::new(NSPoint::new(430.0, 10.0), NSSize::new(52.0, 20.0)),
        );
        badge_box.setBoxType(NSBoxType::Custom);
        badge_box.setCornerRadius(4.0);
        badge_box.setBorderWidth(1.0);
        badge_box.setContentViewMargins(NSSize::new(0.0, 0.0));

        let badge_label = NSTextField::labelWithString(&NSString::from_str("⇥ Tab"), mtm);
        badge_label.setBezeled(false);
        badge_label.setDrawsBackground(false);
        badge_label.setEditable(false);
        badge_label.setSelectable(false);
        badge_label.setAlignment(NSTextAlignment::Center);
        badge_label.setFont(Some(&NSFont::systemFontOfSize(11.0)));
        badge_label.setFrame(NSRect::new(
            NSPoint::new(0.0, 2.0),
            NSSize::new(52.0, 16.0),
        ));
        badge_box.addSubview(&badge_label);

        container.addSubview(&label);
        container.addSubview(&badge_box);
        panel.setContentView(Some(&container));

        let dark = detect_dark_mode(mtm);
        let mut ui = Self {
            panel,
            container,
            label,
            measure_label,
            badge_box,
            badge_label,
            visible: false,
            last_text: String::new(),
            last_badge: "⇥ Tab".to_string(),
            last_rect: None,
            last_inline_mode: false,
            dark_mode: !dark,
        };
        ui.apply_theme(dark);
        ui
    }

    fn apply_container_fill(&self, inline_mode: bool) {
        if inline_mode {
            // Transparent container in inline mode so the user's typed text and caret are untouched
            self.container.setFillColor(&NSColor::clearColor());
        } else if self.dark_mode {
            // Exact sampled RGB(21,21,26) = #15151a match to Antigravity's dark composer fill
            self.container
                .setFillColor(&NSColor::colorWithSRGBRed_green_blue_alpha(
                    0.0824, 0.0824, 0.1020, 1.0,
                ));
        } else {
            self.container
                .setFillColor(&NSColor::colorWithSRGBRed_green_blue_alpha(
                    0.985, 0.985, 0.99, 1.0,
                ));
        }
    }

    fn measure_text_width(&self, text: &str) -> f64 {
        self.measure_label
            .setStringValue(&NSString::from_str(text));
        // NSTextField::fittingSize includes ~4pt horizontal cell padding
        (self.measure_label.fittingSize().width - 4.0).max(0.0)
    }

    fn apply_theme(&mut self, dark: bool) {
        if self.dark_mode == dark {
            return;
        }
        self.dark_mode = dark;
        self.apply_container_fill(self.last_inline_mode);
        if dark {
            self.label
                .setTextColor(Some(&NSColor::colorWithSRGBRed_green_blue_alpha(
                    0.55, 0.56, 0.60, 0.92,
                )));
            self.badge_box
                .setFillColor(&NSColor::colorWithSRGBRed_green_blue_alpha(
                    0.145, 0.145, 0.175, 0.95,
                ));
            self.badge_box
                .setBorderColor(&NSColor::colorWithSRGBRed_green_blue_alpha(
                    0.26, 0.27, 0.31, 0.85,
                ));
            self.badge_label
                .setTextColor(Some(&NSColor::colorWithSRGBRed_green_blue_alpha(
                    0.66, 0.68, 0.73, 0.92,
                )));
        } else {
            self.label
                .setTextColor(Some(&NSColor::colorWithSRGBRed_green_blue_alpha(
                    0.42, 0.45, 0.50, 0.90,
                )));
            self.badge_box
                .setFillColor(&NSColor::colorWithSRGBRed_green_blue_alpha(
                    0.92, 0.93, 0.95, 0.95,
                ));
            self.badge_box
                .setBorderColor(&NSColor::colorWithSRGBRed_green_blue_alpha(
                    0.78, 0.80, 0.84, 0.90,
                ));
            self.badge_label
                .setTextColor(Some(&NSColor::colorWithSRGBRed_green_blue_alpha(
                    0.38, 0.40, 0.45, 0.90,
                )));
        }
    }

    fn screen_metrics(mtm: MainThreadMarker) -> (f64, Vec<Rect>) {
        let screens = NSScreen::screens(mtm);
        let mut bounds = Vec::with_capacity(screens.len());
        let mut primary_h: Option<f64> = None;

        for scr in screens.iter() {
            let f = scr.frame();
            if f.origin.x.abs() < 0.5 && f.origin.y.abs() < 0.5 {
                primary_h = Some(f.size.height);
            }
            bounds.push(Rect {
                x: f.origin.x,
                y: f.origin.y,
                w: f.size.width,
                h: f.size.height,
            });
        }

        let resolved_primary_h = primary_h
            .or_else(|| screens.firstObject().map(|s| s.frame().size.height))
            .unwrap_or(1080.0);
        (resolved_primary_h, bounds)
    }

    #[allow(clippy::too_many_arguments)]
    fn show(
        &mut self,
        mtm: MainThreadMarker,
        rect: Rect,
        text: &str,
        accept_key: AcceptKey,
        idx: usize,
        total: usize,
        inline_start_x: Option<f64>,
        animate: bool,
    ) -> bool {
        self.apply_theme(detect_dark_mode(mtm));

        let (primary_h, screen_bounds) = Self::screen_metrics(mtm);
        let appkit_frame = ax_rect_to_appkit_frame(rect, primary_h, &screen_bounds);
        let (badge_text, badge_w) = format_badge(accept_key, idx, total, appkit_frame.w);

        let inline_mode = inline_start_x.is_some();
        let (target_frame, label_x) = if let Some(caret_x) = inline_start_x {
            // Offset -2pt so NSTextField's built-in 2pt lineFragmentPadding sits flush with caret
            let panel_x = (caret_x - 2.0).max(appkit_frame.x);
            let panel_w = (appkit_frame.x + appkit_frame.w) - panel_x;
            if panel_w < badge_w + 28.0 {
                self.hide();
                return false;
            }
            (
                Rect {
                    x: panel_x,
                    y: appkit_frame.y,
                    w: panel_w,
                    h: appkit_frame.h,
                },
                0.0,
            )
        } else {
            (appkit_frame, 8.0)
        };

        let overlay_x = target_frame.x;
        let overlay_y = target_frame.y;
        let overlay_w = target_frame.w;
        let overlay_h = target_frame.h;

        let mode_changed = self.last_inline_mode != inline_mode;
        if mode_changed {
            self.last_inline_mode = inline_mode;
            self.apply_container_fill(inline_mode);
        }

        let badge_changed = self.last_badge != badge_text;
        let needs_layout = mode_changed
            || badge_changed
            || self
                .last_rect
                .map(|r| {
                    (r.x - target_frame.x).abs() > 0.5
                        || (r.y - target_frame.y).abs() > 0.5
                        || (r.w - target_frame.w).abs() > 0.5
                        || (r.h - target_frame.h).abs() > 0.5
                })
                .unwrap_or(true);

        if badge_changed {
            self.badge_label
                .setStringValue(&NSString::from_str(&badge_text));
            self.last_badge = badge_text;
        }

        if needs_layout {
            let frame = NSRect::new(
                NSPoint::new(overlay_x, overlay_y),
                NSSize::new(overlay_w, overlay_h),
            );
            self.panel.setFrame_display(frame, true);
            let bounds = NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(overlay_w, overlay_h));
            self.container.setFrame(bounds);

            let badge_h = 20.0;
            let badge_x = (overlay_w - badge_w - 6.0).max(20.0);
            let badge_y = (overlay_h - badge_h) / 2.0;
            self.badge_box.setFrame(NSRect::new(
                NSPoint::new(badge_x, badge_y),
                NSSize::new(badge_w, badge_h),
            ));
            self.badge_label.setFrame(NSRect::new(
                NSPoint::new(0.0, 2.0),
                NSSize::new(badge_w, 16.0),
            ));

            let label_w = (badge_x - label_x - 8.0).max(20.0);
            let label_h = 22.0;
            let label_y = (overlay_h - label_h) / 2.0 - 1.0;
            self.label.setFrame(NSRect::new(
                NSPoint::new(label_x, label_y),
                NSSize::new(label_w, label_h),
            ));
            self.last_rect = Some(target_frame);
        }

        if self.last_text != text {
            self.label.setStringValue(&NSString::from_str(text));
            self.last_text = text.to_string();
        }

        if !self.visible {
            if animate {
                // Synchronously reset animator target to 0.0 so rapid hide->show cycles can never
                // stall with an invisible alpha=0 panel while CoreAnimation thinks target is already 1.0.
                NSAnimationContext::beginGrouping();
                NSAnimationContext::currentContext().setDuration(0.0);
                unsafe {
                    let anim: *mut AnyObject = msg_send![&*self.panel, animator];
                    let _: () = msg_send![anim, setAlphaValue: 0.0_f64];
                }
                NSAnimationContext::endGrouping();
                self.panel.setAlphaValue(0.0);
                self.panel.orderFrontRegardless();
                NSAnimationContext::beginGrouping();
                NSAnimationContext::currentContext().setDuration(FADE_IN_SECS);
                unsafe {
                    let anim: *mut AnyObject = msg_send![&*self.panel, animator];
                    let _: () = msg_send![anim, setAlphaValue: 1.0_f64];
                }
                NSAnimationContext::endGrouping();
            } else {
                NSAnimationContext::beginGrouping();
                NSAnimationContext::currentContext().setDuration(0.0);
                unsafe {
                    let anim: *mut AnyObject = msg_send![&*self.panel, animator];
                    let _: () = msg_send![anim, setAlphaValue: 1.0_f64];
                }
                NSAnimationContext::endGrouping();
                self.panel.setAlphaValue(1.0);
                self.panel.orderFrontRegardless();
            }
            self.visible = true;
            daemon_log(&format!(
                "overlay shown{} [{}/{}] at ({:.0},{:.0},{:.0}x{:.0}): {:?}",
                if inline_mode { " [inline]" } else { "" },
                idx + 1,
                total,
                overlay_x,
                overlay_y,
                overlay_w,
                overlay_h,
                text
            ));
        }
        true
    }

    fn hide(&mut self) {
        if self.visible {
            NSAnimationContext::beginGrouping();
            NSAnimationContext::currentContext().setDuration(0.0);
            unsafe {
                let anim: *mut AnyObject = msg_send![&*self.panel, animator];
                let _: () = msg_send![anim, setAlphaValue: 0.0_f64];
            }
            NSAnimationContext::endGrouping();
            self.panel.setAlphaValue(0.0);
            self.panel.orderOut(None);
            self.visible = false;
        }
    }
}

struct PickerRowUI {
    box_view: Retained<NSBox>,
    num_badge: Retained<NSBox>,
    num_label: Retained<NSTextField>,
    text_label: Retained<NSTextField>,
    hit_button: Retained<NSButton>,
}

/// Compact stacked 3-option floating popover anchored directly above the composer when the
/// user cycles suggestions (`Shift+Tab` / `↑` / `↓`), allowing instant `1`/`2`/`3` or click pick.
struct PickerUI {
    panel: Retained<NSPanel>,
    container: Retained<NSBox>,
    rows: Vec<PickerRowUI>,
    footer_label: Retained<NSTextField>,
    visible: bool,
    current_height: f64,
}

impl PickerUI {
    fn new(mtm: MainThreadMarker, target: &EventTarget) -> Self {
        let init_rect = NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(500.0, 114.0));
        let style = NSWindowStyleMask::Borderless | NSWindowStyleMask::NonactivatingPanel;
        let panel = NSPanel::initWithContentRect_styleMask_backing_defer(
            mtm.alloc::<NSPanel>(),
            init_rect,
            style,
            NSBackingStoreType::Buffered,
            false,
        );
        panel.setOpaque(false);
        panel.setBackgroundColor(Some(&NSColor::clearColor()));
        panel.setHasShadow(true);
        panel.setIgnoresMouseEvents(false);
        panel.setLevel(NSFloatingWindowLevel + 1);
        panel.setCollectionBehavior(
            NSWindowCollectionBehavior::CanJoinAllSpaces
                | NSWindowCollectionBehavior::Transient
                | NSWindowCollectionBehavior::IgnoresCycle,
        );

        let container = NSBox::initWithFrame(mtm.alloc::<NSBox>(), init_rect);
        container.setBoxType(NSBoxType::Custom);
        container.setCornerRadius(9.0);
        container.setBorderWidth(1.0);
        container.setContentViewMargins(NSSize::new(0.0, 0.0));

        let obj: &AnyObject = target;
        let mut rows = Vec::with_capacity(3);
        for i in 0..3 {
            let box_view = NSBox::initWithFrame(
                mtm.alloc::<NSBox>(),
                NSRect::new(NSPoint::new(6.0, 0.0), NSSize::new(488.0, 28.0)),
            );
            box_view.setBoxType(NSBoxType::Custom);
            box_view.setCornerRadius(6.0);
            box_view.setBorderWidth(0.0);
            box_view.setContentViewMargins(NSSize::new(0.0, 0.0));

            let num_badge = NSBox::initWithFrame(
                mtm.alloc::<NSBox>(),
                NSRect::new(NSPoint::new(7.0, 5.0), NSSize::new(18.0, 18.0)),
            );
            num_badge.setBoxType(NSBoxType::Custom);
            num_badge.setCornerRadius(4.0);
            num_badge.setBorderWidth(0.0);
            num_badge.setContentViewMargins(NSSize::new(0.0, 0.0));

            let num_label =
                NSTextField::labelWithString(&NSString::from_str(&format!("{}", i + 1)), mtm);
            num_label.setFont(Some(&NSFont::boldSystemFontOfSize(10.5)));
            num_label.setAlignment(NSTextAlignment::Center);
            num_label.setFrame(NSRect::new(NSPoint::new(0.0, 2.0), NSSize::new(18.0, 14.0)));
            num_badge.addSubview(&num_label);

            let text_label = NSTextField::labelWithString(&NSString::from_str(""), mtm);
            text_label.setFont(Some(&NSFont::systemFontOfSize(12.5)));
            text_label.setMaximumNumberOfLines(1);
            text_label.setLineBreakMode(NSLineBreakMode::ByTruncatingTail);

            let hit_button = NSButton::initWithFrame(
                mtm.alloc::<NSButton>(),
                NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(488.0, 28.0)),
            );
            hit_button.setBordered(false);
            hit_button.setTransparent(true);
            hit_button.setTitle(&NSString::from_str(""));
            hit_button.setTag(i as isize);
            unsafe {
                hit_button.setTarget(Some(obj));
                hit_button.setAction(Some(objc2::sel!(onPickerRowClick:)));
            }

            box_view.addSubview(&num_badge);
            box_view.addSubview(&text_label);
            box_view.addSubview(&hit_button);
            box_view.setHidden(true);
            container.addSubview(&box_view);

            rows.push(PickerRowUI {
                box_view,
                num_badge,
                num_label,
                text_label,
                hit_button,
            });
        }

        let footer_label = NSTextField::labelWithString(&NSString::from_str(""), mtm);
        footer_label.setFont(Some(&NSFont::systemFontOfSize(10.0)));
        footer_label.setAlignment(NSTextAlignment::Right);
        container.addSubview(&footer_label);

        panel.setContentView(Some(&container));
        Self {
            panel,
            container,
            rows,
            footer_label,
            visible: false,
            current_height: 0.0,
        }
    }

    fn show(
        &mut self,
        mtm: MainThreadMarker,
        composer_rect: Rect,
        suggestions: &[String],
        selected_idx: usize,
        inline_mode: bool,
        dark: bool,
    ) {
        let count = suggestions.len().min(3);
        if count <= 1 {
            self.hide();
            return;
        }
        let (primary_h, screen_bounds) = OverlayUI::screen_metrics(mtm);
        let base = ax_rect_to_appkit_frame(composer_rect, primary_h, &screen_bounds);
        let row_h = 28.0;
        let gap = 3.0;
        let footer_h = 18.0;
        let pad = 6.0;
        let total_h = pad * 2.0 + footer_h + (count as f64) * row_h + ((count - 1) as f64) * gap;
        let w = base.w.max(260.0);
        let x = base.x;
        let y = base.y + base.h + 8.0;

        self.panel.setFrame_display(
            NSRect::new(NSPoint::new(x, y), NSSize::new(w, total_h)),
            true,
        );
        self.container
            .setFrame(NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(w, total_h)));

        let bg = if dark {
            NSColor::colorWithSRGBRed_green_blue_alpha(0.095, 0.098, 0.125, 0.97)
        } else {
            NSColor::colorWithSRGBRed_green_blue_alpha(0.985, 0.988, 0.995, 0.98)
        };
        let border = if dark {
            NSColor::colorWithSRGBRed_green_blue_alpha(0.26, 0.275, 0.33, 0.92)
        } else {
            NSColor::colorWithSRGBRed_green_blue_alpha(0.80, 0.82, 0.87, 0.92)
        };
        let fg = if dark {
            NSColor::colorWithSRGBRed_green_blue_alpha(0.92, 0.94, 0.98, 1.0)
        } else {
            NSColor::colorWithSRGBRed_green_blue_alpha(0.12, 0.14, 0.19, 1.0)
        };
        let muted = if dark {
            NSColor::colorWithSRGBRed_green_blue_alpha(0.58, 0.61, 0.68, 1.0)
        } else {
            NSColor::colorWithSRGBRed_green_blue_alpha(0.42, 0.46, 0.53, 1.0)
        };
        self.container.setFillColor(&bg);
        self.container.setBorderColor(&border);

        let hint = if inline_mode {
            "↑↓ Cycle · ⇥ Complete · ⌥→ Word · ⌥⇥ Send · Esc"
        } else {
            "1-3 Pick · ↑↓ Cycle · ⇥ Insert · ⌥→ Word · ⌥⇥ Send · Esc"
        };
        self.footer_label.setStringValue(&NSString::from_str(hint));
        self.footer_label.setTextColor(Some(&muted));
        self.footer_label.setFrame(NSRect::new(
            NSPoint::new(10.0, 4.0),
            NSSize::new((w - 20.0).max(60.0), 14.0),
        ));

        let row_w = (w - pad * 2.0).max(120.0);
        let top_y = total_h - pad;
        for (i, row) in self.rows.iter().enumerate() {
            if i < count {
                let ry = top_y - ((i + 1) as f64) * row_h - (i as f64) * gap;
                row.box_view.setFrame(NSRect::new(
                    NSPoint::new(pad, ry),
                    NSSize::new(row_w, row_h),
                ));
                row.text_label.setFrame(NSRect::new(
                    NSPoint::new(32.0, 5.0),
                    NSSize::new((row_w - 40.0).max(40.0), 17.0),
                ));
                row.hit_button.setFrame(NSRect::new(
                    NSPoint::new(0.0, 0.0),
                    NSSize::new(row_w, row_h),
                ));
                row.text_label
                    .setStringValue(&NSString::from_str(&suggestions[i]));

                let sel = i == selected_idx;
                if sel {
                    if dark {
                        row.box_view
                            .setFillColor(&NSColor::colorWithSRGBRed_green_blue_alpha(
                                0.19, 0.26, 0.40, 0.95,
                            ));
                        row.num_badge
                            .setFillColor(&NSColor::colorWithSRGBRed_green_blue_alpha(
                                0.31, 0.52, 0.94, 1.0,
                            ));
                    } else {
                        row.box_view
                            .setFillColor(&NSColor::colorWithSRGBRed_green_blue_alpha(
                                0.88, 0.93, 0.99, 1.0,
                            ));
                        row.num_badge
                            .setFillColor(&NSColor::colorWithSRGBRed_green_blue_alpha(
                                0.18, 0.45, 0.90, 1.0,
                            ));
                    }
                    row.num_label.setTextColor(Some(&NSColor::whiteColor()));
                    row.text_label.setTextColor(Some(&fg));
                } else {
                    row.box_view.setFillColor(&NSColor::clearColor());
                    if dark {
                        row.num_badge
                            .setFillColor(&NSColor::colorWithSRGBRed_green_blue_alpha(
                                0.18, 0.19, 0.24, 0.95,
                            ));
                    } else {
                        row.num_badge
                            .setFillColor(&NSColor::colorWithSRGBRed_green_blue_alpha(
                                0.88, 0.90, 0.94, 1.0,
                            ));
                    }
                    row.num_label.setTextColor(Some(&muted));
                    row.text_label.setTextColor(Some(&muted));
                }
                row.box_view.setHidden(false);
            } else {
                row.box_view.setHidden(true);
            }
        }

        self.current_height = total_h;
        if !self.visible {
            self.panel.orderFrontRegardless();
            self.visible = true;
        }
    }

    fn hide(&mut self) {
        if self.visible {
            self.panel.orderOut(None);
            self.visible = false;
            self.current_height = 0.0;
        }
    }
}

/// Sleek clickable floating pill (`⌥O · Open <deliverable>`) floating right above the composer's
/// top-right edge so verified generated files/folders open directly with zero AI turns.
struct ActionChipUI {
    panel: Retained<NSPanel>,
    container: Retained<NSBox>,
    label: Retained<NSTextField>,
    hit_button: Retained<NSButton>,
    visible: bool,
    last_label: String,
    last_y: f64,
    last_x: f64,
}

impl ActionChipUI {
    fn new(mtm: MainThreadMarker, target: &EventTarget) -> Self {
        let init_rect = NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(190.0, 24.0));
        let style = NSWindowStyleMask::Borderless | NSWindowStyleMask::NonactivatingPanel;
        let panel = NSPanel::initWithContentRect_styleMask_backing_defer(
            mtm.alloc::<NSPanel>(),
            init_rect,
            style,
            NSBackingStoreType::Buffered,
            false,
        );
        panel.setOpaque(false);
        panel.setBackgroundColor(Some(&NSColor::clearColor()));
        panel.setHasShadow(false);
        panel.setIgnoresMouseEvents(false);
        panel.setLevel(NSFloatingWindowLevel + 1);
        panel.setCollectionBehavior(
            NSWindowCollectionBehavior::CanJoinAllSpaces
                | NSWindowCollectionBehavior::Transient
                | NSWindowCollectionBehavior::IgnoresCycle,
        );

        let container = NSBox::initWithFrame(mtm.alloc::<NSBox>(), init_rect);
        container.setBoxType(NSBoxType::Custom);
        container.setCornerRadius(11.0);
        container.setBorderWidth(1.0);
        container.setContentViewMargins(NSSize::new(0.0, 0.0));

        let label = NSTextField::labelWithString(&NSString::from_str(""), mtm);
        label.setFont(Some(&NSFont::systemFontOfSize(11.0)));
        label.setAlignment(NSTextAlignment::Center);
        label.setMaximumNumberOfLines(1);
        label.setLineBreakMode(NSLineBreakMode::ByTruncatingTail);

        let hit_button = NSButton::initWithFrame(mtm.alloc::<NSButton>(), init_rect);
        hit_button.setBordered(false);
        hit_button.setTransparent(true);
        hit_button.setTitle(&NSString::from_str(""));
        let obj: &AnyObject = target;
        unsafe {
            hit_button.setTarget(Some(obj));
            hit_button.setAction(Some(objc2::sel!(onActionChipClick:)));
        }

        container.addSubview(&label);
        container.addSubview(&hit_button);
        panel.setContentView(Some(&container));
        Self {
            panel,
            container,
            label,
            hit_button,
            visible: false,
            last_label: String::new(),
            last_y: -1.0,
            last_x: -1.0,
        }
    }

    fn show(
        &mut self,
        mtm: MainThreadMarker,
        composer_rect: Rect,
        action: &ActionChip,
        picker_offset_h: f64,
        dark: bool,
    ) {
        let (primary_h, screen_bounds) = OverlayUI::screen_metrics(mtm);
        let base = ax_rect_to_appkit_frame(composer_rect, primary_h, &screen_bounds);
        let text = format!("↗ {} · ⌥O", action.label);
        if self.last_label != text {
            self.label.setStringValue(&NSString::from_str(&text));
            self.last_label = text;
        }
        let chip_h = 23.0;
        let fit_w = (self.label.fittingSize().width + 18.0).clamp(110.0, (base.w - 16.0).max(110.0));
        let x = (base.x + base.w - fit_w - 2.0).max(base.x);
        let extra = if picker_offset_h > 0.0 {
            picker_offset_h + 6.0
        } else {
            0.0
        };
        let y = base.y + base.h + 10.0 + extra;

        if dark {
            self.container
                .setFillColor(&NSColor::colorWithSRGBRed_green_blue_alpha(
                    0.125, 0.14, 0.185, 0.94,
                ));
            self.container
                .setBorderColor(&NSColor::colorWithSRGBRed_green_blue_alpha(
                    0.28, 0.42, 0.66, 0.78,
                ));
            self.label
                .setTextColor(Some(&NSColor::colorWithSRGBRed_green_blue_alpha(
                    0.76, 0.85, 0.98, 0.96,
                )));
        } else {
            self.container
                .setFillColor(&NSColor::colorWithSRGBRed_green_blue_alpha(
                    0.94, 0.96, 1.0, 0.96,
                ));
            self.container
                .setBorderColor(&NSColor::colorWithSRGBRed_green_blue_alpha(
                    0.64, 0.75, 0.92, 0.90,
                ));
            self.label
                .setTextColor(Some(&NSColor::colorWithSRGBRed_green_blue_alpha(
                    0.16, 0.34, 0.66, 0.96,
                )));
        }

        if (self.last_x - x).abs() > 0.5 || (self.last_y - y).abs() > 0.5 || !self.visible {
            self.panel.setFrame_display(
                NSRect::new(NSPoint::new(x, y), NSSize::new(fit_w, chip_h)),
                true,
            );
            self.container.setFrame(NSRect::new(
                NSPoint::new(0.0, 0.0),
                NSSize::new(fit_w, chip_h),
            ));
            self.label.setFrame(NSRect::new(
                NSPoint::new(6.0, 3.0),
                NSSize::new((fit_w - 12.0).max(40.0), 16.0),
            ));
            self.hit_button.setFrame(NSRect::new(
                NSPoint::new(0.0, 0.0),
                NSSize::new(fit_w, chip_h),
            ));
            self.last_x = x;
            self.last_y = y;
        }
        if !self.visible {
            self.panel.orderFrontRegardless();
            self.visible = true;
        }
    }

    fn hide(&mut self) {
        if self.visible {
            self.panel.orderOut(None);
            self.visible = false;
        }
    }
}

struct StatusBarUI {
    item: Retained<NSStatusItem>,
    _menu: Retained<NSMenu>,
}

impl StatusBarUI {
    fn new(
        mtm: MainThreadMarker,
        target: &EventTarget,
        paused: bool,
        update_tag: Option<&str>,
    ) -> Self {
        let bar = NSStatusBar::systemStatusBar();
        let item = bar.statusItemWithLength(NSVariableStatusItemLength);
        let menu = NSMenu::initWithTitle(mtm.alloc::<NSMenu>(), &NSString::from_str("agy-ghost-prompt"));
        let delegate: &ProtocolObject<dyn NSMenuDelegate> = ProtocolObject::from_ref(target);
        menu.setDelegate(Some(delegate));
        item.setMenu(Some(&menu));
        let ui = Self { item, _menu: menu };
        ui.update_icon(mtm, paused, update_tag);
        ui
    }

    fn update_icon(&self, mtm: MainThreadMarker, paused: bool, update_tag: Option<&str>) {
        if let Some(btn) = self.item.button(mtm) {
            let sym_name = NSString::from_str("arrow.right.to.line");
            let desc = NSString::from_str("agy-ghost-prompt");
            if let Some(img) =
                NSImage::imageWithSystemSymbolName_accessibilityDescription(&sym_name, Some(&desc))
            {
                img.setTemplate(true);
                btn.setImage(Some(&img));
                if let Some(tag) = update_tag {
                    btn.setTitle(&NSString::from_str("•"));
                    let tip = format!("agy-ghost-prompt: Update {} available", tag);
                    btn.setToolTip(Some(&NSString::from_str(&tip)));
                } else {
                    btn.setTitle(&NSString::from_str(""));
                    btn.setToolTip(Some(&NSString::from_str("agy-ghost-prompt")));
                }
            } else if let Some(tag) = update_tag {
                btn.setTitle(&NSString::from_str("⇥•"));
                let tip = format!("agy-ghost-prompt: Update {} available", tag);
                btn.setToolTip(Some(&NSString::from_str(&tip)));
            } else {
                btn.setTitle(&NSString::from_str("⇥"));
                btn.setToolTip(Some(&NSString::from_str("agy-ghost-prompt")));
            }
            btn.setAlphaValue(if paused { 0.42 } else { 1.0 });
        }
    }
}

impl Drop for StatusBarUI {
    fn drop(&mut self) {
        NSStatusBar::systemStatusBar().removeStatusItem(&self.item);
    }
}

fn make_menu_item(
    mtm: MainThreadMarker,
    title: &str,
    action: Option<objc2::runtime::Sel>,
    target: Option<&EventTarget>,
    checked: bool,
    represented: Option<&str>,
) -> Retained<NSMenuItem> {
    let item = unsafe {
        NSMenuItem::initWithTitle_action_keyEquivalent(
            mtm.alloc::<NSMenuItem>(),
            &NSString::from_str(title),
            action,
            &NSString::from_str(""),
        )
    };
    if let Some(t) = target {
        let obj: &AnyObject = t;
        unsafe { item.setTarget(Some(obj)) };
    }
    if action.is_none() {
        item.setEnabled(false);
    }
    if checked {
        item.setState(NSControlStateValueOn);
    } else {
        item.setState(NSControlStateValueOff);
    }
    if let Some(rep) = represented {
        let s = NSString::from_str(rep);
        let obj: &AnyObject = &s;
        unsafe {
            let _: () = msg_send![&*item, setRepresentedObject: obj];
        }
    }
    item
}

fn represented_string(item: &NSMenuItem) -> Option<String> {
    let obj = item.representedObject()?;
    let ns: Option<&NSString> = obj.downcast_ref::<NSString>();
    ns.map(|s| s.to_string())
}

fn rebuild_status_menu(mtm: MainThreadMarker, menu: &NSMenu, target: &EventTarget) {
    menu.removeAllItems();
    let cfg = load_config();
    let st = stats::load_stats();

    let header = format!("agy-ghost-prompt v{}", env!("CARGO_PKG_VERSION"));
    menu.addItem(&make_menu_item(mtm, &header, None, None, false, None));

    if UPDATE_IN_PROGRESS.load(Ordering::SeqCst) {
        menu.addItem(&NSMenuItem::separatorItem(mtm));
        menu.addItem(&make_menu_item(
            mtm,
            "Installing update…",
            None,
            None,
            false,
            None,
        ));
    } else if let Some((tag, url)) = crate::update::cached_available_update() {
        menu.addItem(&NSMenuItem::separatorItem(mtm));
        let install_label = format!("Update Available ({}): Install Now", tag);
        menu.addItem(&make_menu_item(
            mtm,
            &install_label,
            Some(objc2::sel!(onInstallUpdate:)),
            Some(target),
            false,
            None,
        ));
        let notes_label = format!("View {} Release Notes…", tag);
        menu.addItem(&make_menu_item(
            mtm,
            &notes_label,
            Some(objc2::sel!(onOpenReleaseNotes:)),
            Some(target),
            false,
            Some(&url),
        ));
    }

    let avg_part = match st.avg_generation_ms() {
        Some(ms) => format!(" · avg {:.1}s", ms as f64 / 1000.0),
        None => String::new(),
    };
    let stats_line = format!(
        "Accepted: {}/{} ({:.0}%){}",
        st.accepted_count,
        st.shown_count,
        st.acceptance_rate_pct(),
        avg_part
    );
    menu.addItem(&make_menu_item(mtm, &stats_line, None, None, false, None));
    menu.addItem(&NSMenuItem::separatorItem(mtm));

    menu.addItem(&make_menu_item(
        mtm,
        "Open Ghost Dock… (⌥⇧G)",
        Some(objc2::sel!(onOpenGhostDock:)),
        Some(target),
        false,
        None,
    ));
    menu.addItem(&make_menu_item(
        mtm,
        "Preferences & Stats…",
        Some(objc2::sel!(onOpenPreferences:)),
        Some(target),
        false,
        None,
    ));
    menu.addItem(&NSMenuItem::separatorItem(mtm));

    let pause_title = if cfg.paused {
        "Resume Ghost Prompts"
    } else {
        "Pause Ghost Prompts"
    };
    menu.addItem(&make_menu_item(
        mtm,
        pause_title,
        Some(objc2::sel!(onTogglePause:)),
        Some(target),
        false,
        None,
    ));

    menu.addItem(&make_menu_item(
        mtm,
        "Option+Tab Accept & Send",
        Some(objc2::sel!(onToggleAcceptAndSend:)),
        Some(target),
        cfg.accept_and_send,
        None,
    ));

    menu.addItem(&make_menu_item(
        mtm,
        "Smart Inline Completion",
        Some(objc2::sel!(onToggleInlineCompletion:)),
        Some(target),
        cfg.inline_completion,
        None,
    ));

    menu.addItem(&make_menu_item(
        mtm,
        "Stacked 3-Option Popover",
        Some(objc2::sel!(onToggleStackedPicker:)),
        Some(target),
        cfg.stacked_picker,
        None,
    ));

    menu.addItem(&make_menu_item(
        mtm,
        "Direct Action Chip (⌥O)",
        Some(objc2::sel!(onToggleDirectActionChip:)),
        Some(target),
        cfg.direct_action_chip,
        None,
    ));

    menu.addItem(&make_menu_item(
        mtm,
        "Multi-Chat Ghost Dock (⌥⇧G)",
        Some(objc2::sel!(onToggleGhostDock:)),
        Some(target),
        cfg.ghost_dock,
        None,
    ));

    menu.addItem(&make_menu_item(
        mtm,
        "Workspace & Git Context",
        Some(objc2::sel!(onToggleWorkspaceContext:)),
        Some(target),
        cfg.workspace_context,
        None,
    ));

    menu.addItem(&make_menu_item(
        mtm,
        "Self-Learning Style Memory",
        Some(objc2::sel!(onTogglePersonalize:)),
        Some(target),
        cfg.personalize_style,
        None,
    ));

    menu.addItem(&make_menu_item(
        mtm,
        "Check for Updates Daily",
        Some(objc2::sel!(onToggleAutoUpdate:)),
        Some(target),
        cfg.auto_check_updates,
        None,
    ));

    menu.addItem(&NSMenuItem::separatorItem(mtm));

    // Model submenu
    let model_item = make_menu_item(mtm, "Model", None, None, false, None);
    model_item.setEnabled(true);
    let model_menu = NSMenu::initWithTitle(mtm.alloc::<NSMenu>(), &NSString::from_str("Model"));
    let mut preset_matched = false;
    for preset in MODEL_PRESETS {
        let active = cfg.model == *preset;
        if active {
            preset_matched = true;
        }
        model_menu.addItem(&make_menu_item(
            mtm,
            preset,
            Some(objc2::sel!(onSelectModel:)),
            Some(target),
            active,
            Some(preset),
        ));
    }
    if !preset_matched && !cfg.model.is_empty() {
        model_menu.addItem(&NSMenuItem::separatorItem(mtm));
        model_menu.addItem(&make_menu_item(
            mtm,
            &cfg.model,
            Some(objc2::sel!(onSelectModel:)),
            Some(target),
            true,
            Some(&cfg.model),
        ));
    }
    model_item.setSubmenu(Some(&model_menu));
    menu.addItem(&model_item);

    // Accept Key submenu
    let key_item = make_menu_item(mtm, "Accept Key", None, None, false, None);
    key_item.setEnabled(true);
    let key_menu = NSMenu::initWithTitle(mtm.alloc::<NSMenu>(), &NSString::from_str("Accept Key"));
    for (label, val) in [
        ("Tab", "tab"),
        ("Right Arrow (→)", "right"),
        ("Both (Tab or →)", "both"),
    ] {
        let active = cfg.accept_key.eq_ignore_ascii_case(val);
        key_menu.addItem(&make_menu_item(
            mtm,
            label,
            Some(objc2::sel!(onSelectAcceptKey:)),
            Some(target),
            active,
            Some(val),
        ));
    }
    key_item.setSubmenu(Some(&key_menu));
    menu.addItem(&key_item);

    // Theme submenu
    let theme_item = make_menu_item(mtm, "Theme", None, None, false, None);
    theme_item.setEnabled(true);
    let theme_menu = NSMenu::initWithTitle(mtm.alloc::<NSMenu>(), &NSString::from_str("Theme"));
    for (label, val) in [("Auto (macOS)", "auto"), ("Dark", "dark"), ("Light", "light")] {
        let active = cfg.theme.eq_ignore_ascii_case(val);
        theme_menu.addItem(&make_menu_item(
            mtm,
            label,
            Some(objc2::sel!(onSelectTheme:)),
            Some(target),
            active,
            Some(val),
        ));
    }
    theme_item.setSubmenu(Some(&theme_menu));
    menu.addItem(&theme_item);

    menu.addItem(&NSMenuItem::separatorItem(mtm));

    menu.addItem(&make_menu_item(
        mtm,
        "Open Config…",
        Some(objc2::sel!(onOpenConfig:)),
        Some(target),
        false,
        None,
    ));
    menu.addItem(&make_menu_item(
        mtm,
        "Open Logs Folder",
        Some(objc2::sel!(onOpenLogs:)),
        Some(target),
        false,
        None,
    ));
    menu.addItem(&make_menu_item(
        mtm,
        "Check for Updates…",
        Some(objc2::sel!(onCheckUpdates:)),
        Some(target),
        false,
        None,
    ));
    menu.addItem(&make_menu_item(
        mtm,
        "Buy Me a Coffee (Ko-fi)…",
        Some(objc2::sel!(onOpenKofi:)),
        Some(target),
        false,
        None,
    ));

    menu.addItem(&NSMenuItem::separatorItem(mtm));

    menu.addItem(&make_menu_item(
        mtm,
        "Hide Menu Bar Icon",
        Some(objc2::sel!(onHideMenuBar:)),
        Some(target),
        false,
        None,
    ));
    menu.addItem(&make_menu_item(
        mtm,
        "Restart Daemon",
        Some(objc2::sel!(onRestartDaemon:)),
        Some(target),
        false,
        None,
    ));
}

fn update_config_live<F: FnOnce(&mut UserConfig)>(mtm: MainThreadMarker, f: F) {
    let mut cfg = load_config();
    f(&mut cfg);
    if let Err(e) = save_config(&cfg) {
        daemon_log(&format!("save_config error: {}", e));
        return;
    }
    STATE.with(|cell| {
        if let Some(ref mut st) = *cell.borrow_mut() {
            st.user_config = cfg.clone();
            st.config_mtime = fs::metadata(config_path()).ok().and_then(|m| m.modified().ok());
            sync_menubar(mtm, st);
            if st.user_config.paused {
                st.ui.hide();
                st.picker_ui.hide();
                st.action_chip_ui.hide();
                st.active = None;
                st.active_action = None;
            }
            publish_tap_snapshot(st);
        }
    });
    prefs::refresh_if_open(mtm);
    schedule_refresh(0.05);
}

/// Checks GitHub Releases in a background thread when due (once per 24h) or when triggered manually.
/// Writes `~/.cache/agy-ghost-prompt/update_check.json` so the existing `kqueue` watcher updates
/// the Menu Bar dot immediately with zero polling, and notifies at most once per release tag.
fn trigger_update_check(force: bool, notify_up_to_date: bool) {
    if !force {
        let cfg = load_config();
        if !cfg.auto_check_updates {
            return;
        }
        let cached = crate::update::load_update_state();
        if !crate::update::should_check_now(&cached, crate::state::now_secs()) {
            return;
        }
    }
    if UPDATE_CHECK_IN_FLIGHT.swap(true, Ordering::SeqCst) {
        return;
    }

    std::thread::spawn(move || {
        match crate::update::check_latest_release() {
            Ok(rel) => {
                let st = crate::update::record_check_result(&rel, crate::state::now_secs());
                let current = env!("CARGO_PKG_VERSION");
                if crate::update::is_newer_version(current, &rel.tag_name) {
                    let should_notify = force
                        || st.notified_tag.as_deref() != Some(rel.tag_name.as_str());
                    if should_notify {
                        crate::update::mark_notified(&rel.tag_name);
                        crate::update::send_macos_notification(
                            "agy-ghost-prompt",
                            &format!(
                                "Update {} available: open the menu bar icon to install, or run `agy-ghost-prompt update`.",
                                rel.tag_name
                            ),
                        );
                    }
                    daemon_log(&format!(
                        "update available: {} (current v{})",
                        rel.tag_name, current
                    ));
                } else if notify_up_to_date {
                    crate::update::send_macos_notification(
                        "agy-ghost-prompt",
                        &format!("You are up to date (v{}).", current),
                    );
                }
            }
            Err(e) => {
                daemon_log(&format!("update check failed: {}", e));
                if notify_up_to_date {
                    crate::update::send_macos_notification(
                        "agy-ghost-prompt",
                        "Update check failed (offline?)",
                    );
                }
            }
        }
        UPDATE_CHECK_IN_FLIGHT.store(false, Ordering::SeqCst);
    });
}

struct ActiveSuggestion {
    pid: i32,
    rect: Rect,
    conversation_id: String,
    project_key: Option<String>,
    /// Full prompt strings (for stats recording & history)
    suggestions: Vec<String>,
    /// Displayed & inserted strings (full text in empty mode; remaining suffix in inline mode)
    insert_texts: Vec<String>,
    /// Exact screen X pixel where inline suffix starts (`None` = full empty-composer overlay)
    inline_start_x: Option<f64>,
    /// Exact typed prefix when in inline mode (used if user presses Esc)
    typed_prefix: String,
    selected_idx: usize,
    key: (u64, String),
    is_test: bool,
}

struct DaemonState {
    ui: OverlayUI,
    picker_ui: PickerUI,
    action_chip_ui: ActionChipUI,
    dock_ui: DockUI,
    toast_ui: ToastUI,
    status_bar: Option<StatusBarUI>,
    ghost_state: GhostState,
    state_mtime: Option<SystemTime>,
    user_config: UserConfig,
    config_mtime: Option<SystemTime>,
    stats_mtime: Option<SystemTime>,
    available_update: Option<(String, String)>,
    update_mtime: Option<SystemTime>,
    ax_observer: Option<OwnedAXObserver>,
    /// Bounded retry counter while Antigravity cold-launches after reboot or reloads its renderer.
    ax_rearm_attempts: u32,
    /// Bounded post-delete settle window so Electron/Lexical DOM updates are always caught
    /// when text is deleted back to empty (zero polling outside this 800ms window).
    delete_recheck_deadline: Option<Instant>,
    /// Bounded post-typing settle window (450ms) so Fish-shell inline completion updates
    /// cleanly on every keystroke even if Chromium drops an AXValueChanged notification.
    typing_recheck_deadline: Option<Instant>,
    /// Short cooldown while plain Tab Unicode chunks are being injected into the composer.
    suppress_until: Option<Instant>,
    /// If the user hits Esc during inline mode, stay hidden for that exact typed text until changed.
    inline_dismissed_text: Option<String>,
    /// Cache of `(normalized_window_title, db_wal_stamp, resolved_conversation_id)` used ONLY
    /// when `pick_suggestion` misses by title (e.g. manual chat rename or first-turn auto-title).
    title_conv_cache: Option<(String, crate::hook::DbFileStamp, Option<String>)>,
    last_window_title: String,
    dismissed: HashSet<(u64, String)>,
    shown_batches: HashSet<(u64, String)>,
    accepted_batches: HashSet<(u64, String)>,
    active: Option<ActiveSuggestion>,
    active_action: Option<(Rect, ActionChip)>,
    event_target: Retained<EventTarget>,
    pending_timer: Option<Retained<NSTimer>>,
    _update_timer: Option<Retained<NSTimer>>,
}

impl DaemonState {
    fn hide_all_composer_overlays(&mut self) {
        self.ui.hide();
        self.picker_ui.hide();
        self.action_chip_ui.hide();
        self.active = None;
        self.active_action = None;
    }
}

pub fn request_manual_update_check() {
    trigger_update_check(true, true);
}

pub fn request_open_dock_from_ui() {
    if let Some(mtm) = MainThreadMarker::new() {
        toggle_ghost_dock(mtm, true);
    }
}

pub fn request_toast_hide() {
    STATE.with(|cell| {
        if let Some(ref mut st) = *cell.borrow_mut() {
            st.toast_ui.hide();
        }
    });
}

pub fn request_dock_click_dispatch() {
    let actions = dock::take_pending_click_actions();
    if actions.is_empty() {
        return;
    }
    let Some(mtm) = MainThreadMarker::new() else {
        return;
    };
    let dark = detect_dark_mode(mtm);
    let mut exec_queue: Vec<(dock::DockItem, DockExecuteMode)> = Vec::new();
    let mut open_paths: Vec<String> = Vec::new();
    let mut toasts: Vec<(String, ToastKind)> = Vec::new();

    STATE.with(|cell| {
        let mut borrow = cell.borrow_mut();
        let Some(ref mut st) = *borrow else {
            return;
        };
        for act in actions {
            match act {
                DockClickAction::HoverEnter(row) => {
                    st.dock_ui.set_hovered_enter(row);
                }
                DockClickAction::HoverExit(row) => {
                    st.dock_ui.set_hovered_exit(row);
                }
                DockClickAction::RowClick(row_idx) => {
                    if row_idx != st.dock_ui.selected_row {
                        st.dock_ui.select_row(mtm, row_idx);
                    } else if let Some(item) = if st.dock_ui.editing {
                        st.dock_ui.take_edited_item(mtm)
                    } else {
                        st.dock_ui.item_at(row_idx)
                    } {
                        st.dock_ui.hide();
                        exec_queue.push((item, DockExecuteMode::Insert));
                    }
                }
                DockClickAction::SelectSuggestion(s_idx) => {
                    st.dock_ui.set_selected_suggestion(mtm, s_idx);
                }
                DockClickAction::PasteSelected => {
                    let item = if st.dock_ui.editing {
                        st.dock_ui.take_edited_item(mtm)
                    } else {
                        st.dock_ui.selected_item()
                    };
                    if let Some(item) = item {
                        st.dock_ui.hide();
                        exec_queue.push((item, DockExecuteMode::Insert));
                    }
                }
                DockClickAction::SendSelected => {
                    let item = if st.dock_ui.editing {
                        st.dock_ui.take_edited_item(mtm)
                    } else {
                        st.dock_ui.selected_item()
                    };
                    if let Some(item) = item {
                        st.dock_ui.hide();
                        exec_queue.push((item, DockExecuteMode::InsertAndSend));
                    }
                }
                DockClickAction::SendAndStaySelected => {
                    let item = if st.dock_ui.editing {
                        st.dock_ui.take_edited_item(mtm)
                    } else {
                        st.dock_ui.selected_item()
                    };
                    if let Some(item) = item {
                        st.dock_ui.suspend_for_dispatch();
                        exec_queue.push((item, DockExecuteMode::InsertAndStay));
                    }
                }
                DockClickAction::EditSelected => {
                    if st.dock_ui.editing {
                        st.dock_ui.exit_edit_mode(mtm, true);
                    } else {
                        let _ = st.dock_ui.enter_edit_mode(mtm);
                    }
                }
                DockClickAction::OpenActionSelected => {
                    if let Some(act) = st
                        .dock_ui
                        .selected_item()
                        .and_then(|i| i.current_action().cloned())
                    {
                        st.dock_ui.hide();
                        open_paths.push(act.path);
                    }
                }
                DockClickAction::QuickLookSelected => {
                    if let Some((opened, label)) = st.dock_ui.toggle_quicklook_selected() {
                        if opened {
                            toasts.push((format!("Previewing {}", label.trim_start_matches("Open ")), ToastKind::Info));
                        }
                    }
                }
                DockClickAction::DismissSelected => {
                    if let Some(title) = st.dock_ui.dismiss_selected(mtm) {
                        st.ghost_state = load_state();
                        st.state_mtime = fs::metadata(state_path())
                            .ok()
                            .and_then(|m| m.modified().ok());
                        toasts.push((format!("Dismissed {}", title), ToastKind::Info));
                    }
                }
                DockClickAction::ToggleRecentFilter => {
                    let recent = st.dock_ui.toggle_recent_filter(mtm);
                    toasts.push((
                        if recent {
                            "Showing chats from last 4h".to_string()
                        } else {
                            "Showing all ready chats".to_string()
                        },
                        ToastKind::Info,
                    ));
                }
                DockClickAction::SearchChanged(q) => {
                    st.dock_ui.update_search_query(mtm, q);
                }
            }
        }
        if let Some((msg, kind)) = toasts.pop() {
            st.toast_ui.show(mtm, &msg, kind, dark);
        }
        publish_tap_snapshot(st);
    });

    for (item, mode) in exec_queue {
        dock::execute_dock_action(item, mode);
    }
    for path in open_paths {
        std::thread::spawn(move || {
            let ok = dock::open_action_path(&path);
            daemon_log(&format!("Direct action open (ok={}): {:?}", ok, path));
        });
    }
}

fn toggle_ghost_dock(mtm: MainThreadMarker, force_open: bool) {
    let opened = STATE.with(|cell| {
        let mut borrow = cell.borrow_mut();
        let Some(ref mut st) = *borrow else {
            return false;
        };
        if st.dock_ui.visible && !force_open {
            st.dock_ui.hide();
            publish_tap_snapshot(st);
            return false;
        }
        // Always refresh state.json when opening Ghost Dock so counts/titles are exact
        st.ghost_state = load_state();
        st.state_mtime = fs::metadata(state_path())
            .ok()
            .and_then(|m| m.modified().ok());
        let dark = detect_dark_mode(mtm);
        st.picker_ui.hide();
        st.dock_ui
            .open(mtm, &st.ghost_state, st.user_config.max_age_secs, dark);
        publish_tap_snapshot(st);
        true
    });
    if opened {
        std::thread::spawn(stats::record_dock_opened);
    }
}

struct AcceptPayload {
    pid: i32,
    insert_text: String,
    full_text: String,
    and_send: bool,
    first_accept: bool,
    conv_id: String,
    project_key: Option<String>,
}

fn accept_active_at_index(
    st: &mut DaemonState,
    idx: usize,
    and_send: bool,
) -> Option<AcceptPayload> {
    let active = st.active.as_ref()?;
    if idx >= active.insert_texts.len() || idx >= active.suggestions.len() {
        return None;
    }
    let inline_mode = active.inline_start_x.is_some();
    let pid = active.pid;
    let insert_text = active.insert_texts[idx].clone();
    let full_text = active.suggestions[idx].clone();
    let conv_id = active.conversation_id.clone();
    let project_key = active.project_key.clone();
    let key = active.key.clone();
    let first_accept = !active.is_test && st.accepted_batches.insert(key.clone());
    if and_send && !inline_mode {
        st.dismissed.insert(key);
    }
    if !and_send {
        st.suppress_until = Some(Instant::now() + Duration::from_millis(TAB_INSERT_SUPPRESS_MS));
    }
    st.delete_recheck_deadline = None;
    st.typing_recheck_deadline = None;
    st.inline_dismissed_text = None;
    st.active = None;
    st.ui.hide();
    st.picker_ui.hide();
    if and_send {
        st.action_chip_ui.hide();
        st.active_action = None;
    } else if let Some((rect, ref chip)) = st.active_action {
        if let Some(mtm) = MainThreadMarker::new() {
            st.action_chip_ui
                .show(mtm, rect, chip, 0.0, detect_dark_mode(mtm));
        }
    }
    Some(AcceptPayload {
        pid,
        insert_text,
        full_text,
        and_send,
        first_accept,
        conv_id,
        project_key,
    })
}

/// Returns true if the keydown event can delete, cut, or undo text back to an empty composer.
fn is_delete_or_undo_key(keycode: i64, flags: u64) -> bool {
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
fn is_noop_on_empty_composer(keycode: i64, flags: u64, accept_key: AcceptKey) -> bool {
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

thread_local! {
    static STATE: RefCell<Option<DaemonState>> = const { RefCell::new(None) };
}

fn sync_menubar(mtm: MainThreadMarker, st: &mut DaemonState) {
    let update_tag = st.available_update.as_ref().map(|(t, _)| t.as_str());
    if st.user_config.show_menubar {
        if let Some(ref sb) = st.status_bar {
            sb.update_icon(mtm, st.user_config.paused, update_tag);
        } else {
            st.status_bar = Some(StatusBarUI::new(
                mtm,
                &st.event_target,
                st.user_config.paused,
                update_tag,
            ));
        }
    } else if st.status_bar.is_some() {
        st.status_bar = None;
    }
}

fn schedule_refresh(delay_secs: f64) {
    STATE.with(|cell| {
        let mut borrow = cell.borrow_mut();
        let Some(ref mut st) = *borrow else {
            return;
        };
        if let Some(old) = st.pending_timer.take() {
            old.invalidate();
        }
        let timer = unsafe {
            NSTimer::scheduledTimerWithTimeInterval_target_selector_userInfo_repeats(
                delay_secs,
                &st.event_target,
                objc2::sel!(onRefreshTimer:),
                None,
                false,
            )
        };
        st.pending_timer = Some(timer);
    });
}

extern "C" fn ax_observer_callback(
    _observer: AXObserverRef,
    _element: AXUIElementRef,
    _notification: CFStringRef,
    _refcon: *mut c_void,
) {
    // Debounce bursty AX notifications (e.g. window drag/resize or React DOM updates)
    let _ = std::panic::catch_unwind(|| {
        schedule_refresh(0.035);
    });
}

extern "C" fn kqueue_wakeup_perform(_info: *mut c_void) {
    let _ = std::panic::catch_unwind(|| {
        schedule_refresh(0.02);
    });
}

extern "C" fn tap_command_wakeup_perform(_info: *mut c_void) {
    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let cmds: Vec<TapCommand> = {
            let Some(q) = TAP_CMD_QUEUE.get() else {
                return;
            };
            let mut guard = q.lock().unwrap_or_else(|e| e.into_inner());
            guard.drain(..).collect()
        };
        if cmds.is_empty() {
            return;
        }
        let Some(mtm) = MainThreadMarker::new() else {
            return;
        };
        for cmd in cmds {
            match cmd {
                TapCommand::LogMessage(msg) => daemon_log(&msg),
                TapCommand::ToggleGhostDock => toggle_ghost_dock(mtm, false),
                TapCommand::KeyEvent { keycode, flags, .. } => {
                    process_key_event_on_main(mtm, keycode, flags);
                }
            }
        }
    }));
}

extern "C" fn event_tap_callback(
    _proxy: CGEventTapProxy,
    event_type: u32,
    event: CGEventRef,
    _user_info: *mut c_void,
) -> CGEventRef {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| -> CGEventRef {
        if event_type == K_CG_EVENT_TAP_DISABLED_BY_TIMEOUT
            || event_type == K_CG_EVENT_TAP_DISABLED_BY_USER_INPUT
        {
            let reason = if event_type == K_CG_EVENT_TAP_DISABLED_BY_TIMEOUT {
                TapDisableReason::Timeout
            } else {
                TapDisableReason::UserInput
            };
            let (action, log_msg) = {
                let tracker =
                    TAP_TIMEOUT_TRACKER.get_or_init(|| Mutex::new(TapTimeoutTracker::new()));
                let mut guard = tracker.lock().unwrap_or_else(|e| e.into_inner());
                guard.record(Instant::now(), reason)
            };
            if let Some(msg) = log_msg {
                enqueue_tap_command(TapCommand::LogMessage(msg));
            }
            match action {
                TapReenableAction::ReenableNow => {
                    let port = TAP_PORT_PTR.load(Ordering::Acquire) as CFMachPortRef;
                    if !port.is_null() {
                        unsafe { CGEventTapEnable(port, true) };
                    }
                }
                TapReenableAction::ReenableAfter(delay) => {
                    schedule_tap_reenable(delay);
                }
            }
            return event;
        }

        if event_type != K_CG_EVENT_KEY_DOWN {
            return event;
        }

        // Never intercept or trigger refreshes on our own synthetic Unicode/Return events
        let user_data = unsafe { CGEventGetIntegerValueField(event, K_CG_EVENT_SOURCE_USER_DATA) };
        if user_data == ax::AGY_SYNTHETIC_EVENT_TAG {
            return event;
        }

        let keycode = unsafe { CGEventGetIntegerValueField(event, K_CG_KEYBOARD_EVENT_KEYCODE) };
        let flags = unsafe { CGEventGetFlags(event) };
        let dock_in_flight = dock::is_exec_in_flight();

        let decision = {
            let mut guard = TAP_SNAPSHOT.lock().unwrap_or_else(|e| e.into_inner());
            decide_tap_event(&mut guard, keycode, flags, dock_in_flight)
        };

        match decision {
            TapDecision::PassThroughIgnore => event,
            TapDecision::PassThroughForward => {
                enqueue_tap_command(TapCommand::KeyEvent {
                    keycode,
                    flags,
                    swallowed: false,
                });
                event
            }
            TapDecision::SwallowAndForward => {
                enqueue_tap_command(TapCommand::KeyEvent {
                    keycode,
                    flags,
                    swallowed: true,
                });
                ptr::null_mut()
            }
            TapDecision::SwallowToggleDock => {
                enqueue_tap_command(TapCommand::ToggleGhostDock);
                ptr::null_mut()
            }
        }
    }))
    .unwrap_or(event)
}

fn spawn_accept_insertion(p: AcceptPayload) {
    let Some(guard) = try_acquire_insert_guard() else {
        daemon_log("Accepted ignored: another insertion is already in flight");
        return;
    };
    let spawned = std::thread::Builder::new()
        .name("agy-ghost-insert".to_string())
        .spawn(move || {
            let _guard = guard;
            if !ax::is_topmost_on_screen_window(p.pid) {
                daemon_log("Accepted aborted: Antigravity is no longer frontmost");
                return;
            }
            let Some(composer) = ax::inspect_composer(p.pid) else {
                daemon_log("Accepted but composer not found");
                return;
            };
            if composer.other_input_focused || !ax::is_topmost_on_screen_window(p.pid) {
                daemon_log("Accepted aborted: focus moved away from Antigravity composer");
                return;
            }
            if p.and_send {
                ax::wait_for_modifiers_release(Duration::from_millis(450));
                if !ax::is_topmost_on_screen_window(p.pid) {
                    daemon_log("Accept & Send aborted: Antigravity lost foreground during modifier release");
                    return;
                }
            }
            let ok = if p.and_send {
                ax::insert_and_submit(&composer, &p.insert_text)
            } else {
                ax::insert_into_composer(&composer, &p.insert_text)
            };
            daemon_log(&format!(
                "Accepted (inserted={}, sent={}): {:?}",
                ok,
                ok && p.and_send,
                p.insert_text
            ));
            if ok && p.first_accept {
                stats::record_accepted(&p.full_text, p.and_send);
                if !p.conv_id.is_empty() && p.conv_id != "test" {
                    learning::record_accepted_offer(
                        &p.conv_id,
                        &p.full_text,
                        p.project_key.as_deref(),
                    );
                }
            }
        });
    if spawned.is_err() {
        daemon_log("ERROR: failed to spawn agy-ghost-insert thread");
    }
}

fn spawn_word_insertion(pid: i32, chunk: String) {
    let Some(guard) = try_acquire_insert_guard() else {
        daemon_log("Word accept ignored: another insertion is already in flight");
        return;
    };
    let spawned = std::thread::Builder::new()
        .name("agy-ghost-word-insert".to_string())
        .spawn(move || {
            let ok = {
                let _guard = guard;
                if !ax::is_topmost_on_screen_window(pid) {
                    daemon_log("Word accept aborted: Antigravity is no longer frontmost");
                    false
                } else if let Some(composer) = ax::inspect_composer(pid) {
                    if composer.other_input_focused || !ax::is_topmost_on_screen_window(pid) {
                        daemon_log("Word accept aborted: focus moved away from Antigravity composer");
                        false
                    } else if ax::insert_into_composer(&composer, &chunk) {
                        daemon_log(&format!("Word accepted: {:?}", chunk));
                        stats::record_word_accepted(&chunk);
                        true
                    } else {
                        false
                    }
                } else {
                    false
                }
            };
            if ok {
                wake_main_loop();
            }
        });
    if spawned.is_err() {
        daemon_log("ERROR: failed to spawn agy-ghost-word-insert thread");
    }
}

fn process_key_event_on_main(mtm: MainThreadMarker, keycode: i64, flags: u64) {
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

    let mut to_insert: Option<AcceptPayload> = None;
    let mut to_insert_word: Option<(i32, String)> = None;
    let mut to_open_action: Option<String> = None;
    let mut dock_exec: Option<(dock::DockItem, DockExecuteMode)> = None;
    let mut dock_toast: Option<(String, ToastKind)> = None;
    let mut open_prefs_now = false;
    let mut dismissed_learning: Option<(String, String, Option<String>)> = None;
    let mut recheck_delay: Option<f64> = None;
    let mut stat_cycled = false;
    let mut stat_dismissed = false;

    STATE.with(|cell| {
        let mut borrow = cell.borrow_mut();
        let Some(ref mut st) = *borrow else {
            return;
        };

        let mut handle = |st: &mut DaemonState| {
        // 1. Multi-Chat Ghost Dock modal navigation (takes priority while open)
        if st.dock_ui.visible {
            // Never intercept our own synthetic Unicode/Return events during InsertAndStay dispatch
            if dock::is_exec_in_flight() {
                return;
            }
            let is_return = keycode == KEYCODE_RETURN || keycode == KEYCODE_KP_ENTER;
            // 1a. Inline quick-edit mode (`E`): let regular typing pass straight to NSTextField
            if st.dock_ui.editing {
                if keycode == KEYCODE_ESCAPE && !has_mods {
                    st.dock_ui.exit_edit_mode(mtm, true);
                } else if is_return && option_shift_only {
                    if let Some(item) = st.dock_ui.take_edited_item(mtm) {
                        st.dock_ui.suspend_for_dispatch();
                        dock_exec = Some((item, DockExecuteMode::InsertAndStay));
                    }
                } else if is_return && option_only {
                    if let Some(item) = st.dock_ui.take_edited_item(mtm) {
                        st.dock_ui.hide();
                        dock_exec = Some((item, DockExecuteMode::InsertAndSend));
                    }
                } else if is_return && !has_mods {
                    if let Some(item) = st.dock_ui.take_edited_item(mtm) {
                        st.dock_ui.hide();
                        dock_exec = Some((item, DockExecuteMode::Insert));
                    }
                }
                return;
            }

            // 1b. Live search filter mode (`/` or `Cmd+F`): let typing hit search NSTextField
            if st.dock_ui.searching {
                if keycode == KEYCODE_ESCAPE && !has_mods {
                    if !st.dock_ui.clear_or_exit_search(mtm) {
                        st.dock_ui.hide();
                    }
                } else if keycode == KEYCODE_DOWN && !has_mods {
                    st.dock_ui.move_selection(mtm, 1);
                } else if keycode == KEYCODE_UP && !has_mods {
                    st.dock_ui.move_selection(mtm, -1);
                } else if keycode == KEYCODE_TAB && shift_only {
                    st.dock_ui.cycle_selected_suggestion(mtm, 1);
                } else if is_return && option_shift_only {
                    if let Some(item) = st.dock_ui.selected_item() {
                        st.dock_ui.suspend_for_dispatch();
                        dock_exec = Some((item, DockExecuteMode::InsertAndStay));
                    }
                } else if is_return && option_only {
                    if let Some(item) = st.dock_ui.selected_item() {
                        st.dock_ui.hide();
                        dock_exec = Some((item, DockExecuteMode::InsertAndSend));
                    }
                } else if is_return && !has_mods {
                    if let Some(item) = st.dock_ui.selected_item() {
                        st.dock_ui.hide();
                        dock_exec = Some((item, DockExecuteMode::Insert));
                    }
                } else if keycode == KEYCODE_TAB && !has_mods {
                    if let Some(item) = st.dock_ui.selected_item() {
                        st.dock_ui.hide();
                        dock_exec = Some((item, DockExecuteMode::FocusOnly));
                    }
                }
                return;
            }

            // 1c. Standard non-activating command palette navigation
            if keycode == KEYCODE_ESCAPE && !has_mods {
                if !st.dock_ui.search_query.is_empty() {
                    let _ = st.dock_ui.clear_or_exit_search(mtm);
                } else {
                    st.dock_ui.hide();
                }
            } else if keycode == KEYCODE_DOWN && !has_mods {
                st.dock_ui.move_selection(mtm, 1);
            } else if keycode == KEYCODE_UP && !has_mods {
                st.dock_ui.move_selection(mtm, -1);
            } else if (keycode == KEYCODE_RIGHT && !has_mods) || (keycode == KEYCODE_TAB && shift_only)
            {
                st.dock_ui.cycle_selected_suggestion(mtm, 1);
            } else if keycode == KEYCODE_LEFT && !has_mods {
                st.dock_ui.cycle_selected_suggestion(mtm, -1);
            } else if is_return && option_shift_only {
                if let Some(item) = st.dock_ui.selected_item() {
                    st.dock_ui.suspend_for_dispatch();
                    dock_exec = Some((item, DockExecuteMode::InsertAndStay));
                }
            } else if is_return && option_only {
                if let Some(item) = st.dock_ui.selected_item() {
                    st.dock_ui.hide();
                    dock_exec = Some((item, DockExecuteMode::InsertAndSend));
                }
            } else if is_return && !has_mods {
                if let Some(item) = st.dock_ui.selected_item() {
                    st.dock_ui.hide();
                    dock_exec = Some((item, DockExecuteMode::Insert));
                }
            } else if keycode == KEYCODE_TAB && !has_mods {
                if let Some(item) = st.dock_ui.selected_item() {
                    st.dock_ui.hide();
                    dock_exec = Some((item, DockExecuteMode::FocusOnly));
                }
            } else if keycode == KEYCODE_E && !has_mods {
                let _ = st.dock_ui.enter_edit_mode(mtm);
            } else if (keycode == KEYCODE_SLASH && !has_mods) || (keycode == KEYCODE_F && cmd_only)
            {
                st.dock_ui.enter_search_mode(mtm);
            } else if keycode == KEYCODE_F && !has_mods {
                let recent = st.dock_ui.toggle_recent_filter(mtm);
                dock_toast = Some((
                    if recent {
                        "Showing chats from last 4h".to_string()
                    } else {
                        "Showing all ready chats".to_string()
                    },
                    ToastKind::Info,
                ));
            } else if keycode == KEYCODE_R && !has_mods {
                match st.dock_ui.regenerate_selected(mtm) {
                    Ok(title) => {
                        dock_toast = Some((format!("Regenerating {}...", title), ToastKind::Info));
                    }
                    Err(err) => {
                        dock_toast = Some((err, ToastKind::Warning));
                    }
                }
            } else if (keycode == KEYCODE_BACKSPACE || keycode == KEYCODE_FORWARD_DELETE)
                && !has_mods
            {
                if let Some(title) = st.dock_ui.dismiss_selected(mtm) {
                    st.ghost_state = load_state();
                    st.state_mtime = fs::metadata(state_path())
                        .ok()
                        .and_then(|m| m.modified().ok());
                    dock_toast = Some((format!("Dismissed {}", title), ToastKind::Info));
                }
            } else if keycode == KEYCODE_SPACE && !has_mods {
                if let Some((opened, label)) = st.dock_ui.toggle_quicklook_selected() {
                    if opened {
                        dock_toast = Some((
                            format!("Previewing {}", label.trim_start_matches("Open ")),
                            ToastKind::Info,
                        ));
                    }
                } else {
                    dock_toast = Some(("No file to preview on this chat".to_string(), ToastKind::Info));
                }
            } else if keycode == KEYCODE_O && option_shift_only {
                if let Some(label) = st.dock_ui.cycle_selected_action(mtm) {
                    dock_toast = Some((format!("Selected {}", label), ToastKind::Info));
                }
            } else if keycode == KEYCODE_O && option_only {
                if let Some(act) = st
                    .dock_ui
                    .selected_item()
                    .and_then(|i| i.current_action().cloned())
                {
                    st.dock_ui.hide();
                    to_open_action = Some(act.path);
                }
            } else if keycode == KEYCODE_P && option_only {
                st.dock_ui.hide();
                open_prefs_now = true;
            } else if !has_mods {
                if let Some(idx) = digit_index_from_keycode(keycode) {
                    if let Some(item) = st.dock_ui.item_at(idx) {
                        st.dock_ui.hide();
                        dock_exec = Some((item, DockExecuteMode::Insert));
                    }
                }
            }
            return;
        }

        // Guard all non-Dock composer/action-chip actions against focus switches that raced ahead
        // of NSWorkspaceDidDeactivateApplicationNotification while main thread was busy.
        if ax::frontmost_antigravity_pid().is_none() {
            st.hide_all_composer_overlays();
            st.last_window_title.clear();
            return;
        }

        // 2. Direct Action Chip hotkey (Option+O opens verified local deliverable with 0 AI turns)
        if option_only && keycode == KEYCODE_O && st.user_config.direct_action_chip {
            if let Some((_, ref chip)) = st.active_action {
                to_open_action = Some(chip.path.clone());
                return;
            }
        }

        if !st.ui.visible {
            // Only act on non-visible keys when Antigravity is actually active
            if !st.last_window_title.is_empty() {
                if (keycode == KEYCODE_RETURN || keycode == KEYCODE_KP_ENTER) && !has_mods {
                    let norm = normalize_title(&st.last_window_title);
                    let cached_cid = st
                        .title_conv_cache
                        .as_ref()
                        .filter(|(n, _, _)| n == &norm)
                        .and_then(|(_, _, id)| id.as_deref());
                    if let Some(entry) = pick_suggestion_with_fallback(
                        &st.ghost_state,
                        &st.last_window_title,
                        cached_cid,
                    ) {
                        let key = (entry.updated_at, entry.text.clone());
                        st.dismissed.insert(key);
                    }
                    st.delete_recheck_deadline = None;
                    st.typing_recheck_deadline = None;
                    st.inline_dismissed_text = None;
                    st.picker_ui.hide();
                } else if is_delete_or_undo_key(keycode, flags) {
                    // Chromium/Lexical often updates its AX placeholder asynchronously after
                    // Backspace/Delete/Cmd+X/Cmd+Z: arm an 800ms settle window (zero idle polling).
                    st.suppress_until = None;
                    st.inline_dismissed_text = None;
                    st.delete_recheck_deadline =
                        Some(Instant::now() + Duration::from_millis(DELETE_RECHECK_WINDOW_MS));
                    recheck_delay = Some(0.055);
                } else if st.user_config.inline_completion
                    && (flags & (K_CG_EVENT_FLAG_MASK_COMMAND | K_CG_EVENT_FLAG_MASK_CONTROL)) == 0
                    && !matches!(keycode, KEYCODE_ESCAPE | KEYCODE_TAB)
                {
                    st.inline_dismissed_text = None;
                    st.typing_recheck_deadline =
                        Some(Instant::now() + Duration::from_millis(TYPING_RECHECK_WINDOW_MS));
                    recheck_delay = Some(0.045);
                }
            }
            return;
        }

        let Some(active) = st.active.as_mut() else {
            return;
        };
        let inline_mode = active.inline_start_x.is_some();

        // Quick 1/2/3 pick while Stacked 3-Option Popover is open on empty composer
        if st.picker_ui.visible && !inline_mode && !has_mods {
            if let Some(idx) = digit_index_from_keycode(keycode) {
                if idx < active.suggestions.len() {
                    if let Some(payload) = accept_active_at_index(st, idx, false) {
                        to_insert = Some(payload);
                        return;
                    }
                }
            }
        }

        let Some(active) = st.active.as_mut() else {
            return;
        };

        // Cycle suggestions: Shift+Tab or Down Arrow -> next; Up Arrow -> previous
        // Also reveals the Stacked 3-Option Popover above the composer (when enabled).
        let cycle_delta: Option<isize> = if active.suggestions.len() > 1 {
            if (keycode == KEYCODE_TAB && shift_only) || (keycode == KEYCODE_DOWN && !has_mods) {
                Some(1)
            } else if keycode == KEYCODE_UP && !has_mods {
                Some(-1)
            } else {
                None
            }
        } else {
            None
        };

        if let Some(delta) = cycle_delta {
            let len = active.suggestions.len();
            active.selected_idx = if delta > 0 {
                (active.selected_idx + 1) % len
            } else {
                (active.selected_idx + len - 1) % len
            };
            let idx = active.selected_idx;
            let text = active.insert_texts[idx].clone();
            let full_list = active.suggestions.clone();
            let rect = active.rect;
            let inline_x = active.inline_start_x;
            let is_test = active.is_test;
            let accept_key = st.user_config.parsed_accept_key();
            let dark = detect_dark_mode(mtm);
            st.ui
                .show(mtm, rect, &text, accept_key, idx, len, inline_x, false);
            if st.user_config.stacked_picker && full_list.len() > 1 {
                st.picker_ui
                    .show(mtm, rect, &full_list, idx, inline_x.is_some(), dark);
                if let Some((chip_rect, ref chip)) = st.active_action {
                    st.action_chip_ui.show(
                        mtm,
                        chip_rect,
                        chip,
                        st.picker_ui.current_height,
                        dark,
                    );
                }
            }
            daemon_log(&format!("cycled [{}/{}]: {:?}", idx + 1, len, text));
            stat_cycled = !is_test;
            return;
        }

        // Option+Right -> word-by-word accept (Fish / Cursor style) in both empty and inline mode!
        if option_only && keycode == KEYCODE_RIGHT {
            let pid = active.pid;
            let remaining = active.insert_texts[active.selected_idx].clone();
            if let Some(chunk) = next_word_chunk(&remaining) {
                st.ui.hide();
                st.picker_ui.hide();
                st.active = None;
                st.inline_dismissed_text = None;
                st.typing_recheck_deadline = Some(
                    Instant::now() + Duration::from_millis(TYPING_RECHECK_WINDOW_MS + 450),
                );
                to_insert_word = Some((pid, chunk));
                return;
            }
        }

        let accept_key = st.user_config.parsed_accept_key();
        let sel_idx = active.selected_idx;

        // Option+Tab -> Accept & Send immediately (when enabled)
        if st.user_config.accept_and_send && keycode == KEYCODE_TAB && option_only {
            if let Some(payload) = accept_active_at_index(st, sel_idx, true) {
                to_insert = Some(payload);
            }
        } else if accept_key.matches_keycode(keycode) && !has_mods {
            // Plain Tab (insert-only): do NOT permanently dismiss, so deleting the inserted text
            // back to empty brings the ghost prompt right back (matching Codex behavior).
            if let Some(payload) = accept_active_at_index(st, sel_idx, false) {
                to_insert = Some(payload);
            }
        } else if keycode == KEYCODE_ESCAPE && !has_mods {
            let key = active.key.clone();
            let is_test = active.is_test;
            let typed_prefix = active.typed_prefix.clone();
            let dismissed_text = active.suggestions[sel_idx].clone();
            let conv_id = active.conversation_id.clone();
            let pkey = active.project_key.clone();
            if inline_mode {
                st.inline_dismissed_text = Some(typed_prefix);
            } else {
                st.dismissed.insert(key);
                if !is_test && st.user_config.personalize_style {
                    dismissed_learning = Some((conv_id, dismissed_text, pkey));
                }
            }
            st.delete_recheck_deadline = None;
            st.typing_recheck_deadline = None;
            st.active = None;
            st.ui.hide();
            st.picker_ui.hide();
            if let Some((chip_rect, ref chip)) = st.active_action {
                st.action_chip_ui
                    .show(mtm, chip_rect, chip, 0.0, detect_dark_mode(mtm));
            }
            stat_dismissed = !is_test;
        } else if inline_mode && (keycode == KEYCODE_RETURN || keycode == KEYCODE_KP_ENTER) && !has_mods {
            st.delete_recheck_deadline = None;
            st.typing_recheck_deadline = None;
            st.inline_dismissed_text = None;
            st.active = None;
            st.ui.hide();
            st.picker_ui.hide();
        } else if inline_mode && is_delete_or_undo_key(keycode, flags) {
            st.ui.hide();
            st.picker_ui.hide();
            st.active = None;
            st.inline_dismissed_text = None;
            st.delete_recheck_deadline =
                Some(Instant::now() + Duration::from_millis(DELETE_RECHECK_WINDOW_MS));
            recheck_delay = Some(0.055);
        } else if cmd_only && keycode == KEYCODE_V {
            st.ui.hide();
            st.picker_ui.hide();
            st.active = None;
            if st.user_config.inline_completion {
                st.typing_recheck_deadline =
                    Some(Instant::now() + Duration::from_millis(TYPING_RECHECK_WINDOW_MS));
                recheck_delay = Some(0.06);
            }
        } else if !inline_mode && is_noop_on_empty_composer(keycode, flags, accept_key) {
            // Keep ghost prompt visible if user taps Backspace/Left/Return on an already-empty box
        } else if (flags & (K_CG_EVENT_FLAG_MASK_COMMAND | K_CG_EVENT_FLAG_MASK_CONTROL)) == 0 {
            st.ui.hide();
            st.picker_ui.hide();
            st.active = None;
            if st.user_config.inline_completion {
                st.inline_dismissed_text = None;
                st.typing_recheck_deadline =
                    Some(Instant::now() + Duration::from_millis(TYPING_RECHECK_WINDOW_MS));
                recheck_delay = Some(0.045);
            }
        }
        };

        handle(st);
        publish_tap_snapshot(st);
    });

    if open_prefs_now {
        prefs::show_preferences(mtm, detect_dark_mode(mtm));
    }
    if let Some((msg, kind)) = dock_toast {
        let dark = detect_dark_mode(mtm);
        STATE.with(|cell| {
            if let Some(ref mut st) = *cell.borrow_mut() {
                st.toast_ui.show(mtm, &msg, kind, dark);
            }
        });
    }
    if let Some((item, mode)) = dock_exec {
        dock::execute_dock_action(item, mode);
    }
    if let Some(path) = to_open_action {
        std::thread::spawn(move || {
            let ok = dock::open_action_path(&path);
            daemon_log(&format!("Direct action open (ok={}): {:?}", ok, path));
        });
    }
    if stat_cycled {
        std::thread::spawn(stats::record_cycled);
    }
    if stat_dismissed {
        std::thread::spawn(stats::record_dismissed);
    }
    if let Some((cid, txt, pk)) = dismissed_learning {
        std::thread::spawn(move || learning::record_dismissed_offer(&cid, &txt, pk.as_deref()));
    }

    if let Some(delay) = recheck_delay {
        schedule_refresh(delay);
    }

    if let Some((pid, chunk)) = to_insert_word {
        spawn_word_insertion(pid, chunk);
    }

    if let Some(p) = to_insert {
        spawn_accept_insertion(p);
    }
}

/// Bounded stepped backoff (seconds, ~18s total) for re-arming `AXObserver` and
/// `AXManualAccessibility` while Antigravity cold-launches after reboot or recreates
/// its Electron renderer. Returns `None` once exhausted so idle CPU stays 0.0%.
fn cold_start_rearm_delay(attempt: u32) -> Option<f64> {
    const DELAYS: &[f64] = &[0.35, 0.5, 0.75, 1.0, 1.25, 1.5, 2.0, 2.0, 2.5, 3.0, 3.0];
    DELAYS.get(attempt as usize).copied()
}

fn schedule_cold_rearm(st: &mut DaemonState, max_attempts: Option<u32>) -> bool {
    if let Some(cap) = max_attempts {
        if st.ax_rearm_attempts >= cap {
            return false;
        }
    }
    let Some(delay) = cold_start_rearm_delay(st.ax_rearm_attempts) else {
        return false;
    };
    st.ax_rearm_attempts += 1;
    if let Some(old) = st.pending_timer.take() {
        old.invalidate();
    }
    let timer = unsafe {
        NSTimer::scheduledTimerWithTimeInterval_target_selector_userInfo_repeats(
            delay,
            &st.event_target,
            objc2::sel!(onRefreshTimer:),
            None,
            false,
        )
    };
    st.pending_timer = Some(timer);
    true
}

fn ensure_observer_attached(st: &mut DaemonState, pid: i32) {
    if st.ax_observer.as_ref().map(|o| o.pid) == Some(pid) {
        return;
    }
    st.ax_observer = ax::attach_ax_observer(pid, ax_observer_callback);
    if let Some(ref obs) = st.ax_observer {
        daemon_log(&format!(
            "AXObserver attached to Antigravity pid={} ({}/{} notifications)",
            pid, obs.registered_count, obs.total_count
        ));
    }
}

/// Resolves `window_title` -> `conversation_id` via Antigravity's `conversation_summaries.db`
/// ONLY when direct title matching misses and suggestions exist, caching by `(normalized_title, db_wal_stamp)`
/// so repeated AX events perform zero SQLite I/O.
fn resolve_fallback_conv_id(st: &mut DaemonState, window_title: &str) -> Option<String> {
    if pick_suggestion(&st.ghost_state, window_title).is_some()
        || is_generic_window_title(window_title)
        || (st.ghost_state.by_title.is_empty() && st.ghost_state.latest.is_none())
    {
        return None;
    }
    let norm = normalize_title(window_title);
    if norm.is_empty() {
        return None;
    }
    let stamp = crate::hook::conversation_summaries_stamp();
    if let Some((ref cached_norm, cached_stamp, ref cached_id)) = st.title_conv_cache {
        if cached_norm == &norm && cached_stamp == stamp {
            return cached_id.clone();
        }
    }
    match crate::hook::resolve_conversation_id_for_window_title(window_title) {
        Ok(resolved) => {
            st.title_conv_cache = Some((norm, stamp, resolved.clone()));
            resolved
        }
        Err(()) => None,
    }
}

fn pick_suggestion_with_fallback<'a>(
    ghost_state: &'a GhostState,
    window_title: &str,
    fallback_conv_id: Option<&str>,
) -> Option<&'a SuggestionEntry> {
    pick_suggestion(ghost_state, window_title).or_else(|| {
        fallback_conv_id.and_then(|cid| pick_suggestion_by_conversation_id(ghost_state, cid))
    })
}

fn refresh_overlay(mtm: MainThreadMarker) {
    // Handle any one-shot CLI IPC commands (`agy-ghost-prompt prefs` / `dock`) delivered via kqueue
    if let Some(cmd) = take_ui_command() {
        match cmd.as_str() {
            "open_prefs" => prefs::show_preferences(mtm, detect_dark_mode(mtm)),
            "open_dock" => toggle_ghost_dock(mtm, true),
            _ => {}
        }
    }

    let mut newly_shown = false;
    let mut refresh_prefs = false;

    STATE.with(|cell| {
        let mut borrow = cell.borrow_mut();
        let Some(ref mut st) = *borrow else {
            return;
        };
        refresh_overlay_inner(mtm, st, &mut newly_shown, &mut refresh_prefs);
        publish_tap_snapshot(st);
    });

    if newly_shown {
        std::thread::spawn(stats::record_shown);
    }
    if refresh_prefs {
        prefs::refresh_if_open(mtm);
    }
}

fn refresh_overlay_inner(
    mtm: MainThreadMarker,
    st: &mut DaemonState,
    newly_shown: &mut bool,
    refresh_prefs: &mut bool,
) {
        st.pending_timer = None;

        // Reload state.json if mtime changed
        let sp = state_path();
        let st_mtime = fs::metadata(&sp).ok().and_then(|m| m.modified().ok());
        let state_changed = st.state_mtime != st_mtime;
        if state_changed {
            st.ghost_state = load_state();
            st.state_mtime = st_mtime;
            if st.dock_ui.visible {
                let dark = detect_dark_mode(mtm);
                let finished = st.dock_ui.reload_preserving_selection(
                    mtm,
                    &st.ghost_state,
                    st.user_config.max_age_secs,
                    dark,
                );
                if let Some(title) = finished.first() {
                    st.toast_ui
                        .show(mtm, &format!("Updated replies for {}", title), ToastKind::Success, dark);
                }
            }
        }

        // Process any cross-thread Ghost Dock UI events (toasts, auto-remove, Send & Stay)
        let pending_events = dock::drain_ui_events();
        if !pending_events.is_empty() {
            let dark = detect_dark_mode(mtm);
            for ev in pending_events {
                match ev {
                    DockUiEvent::ShowToast { text, kind } => {
                        st.toast_ui.show(mtm, &text, kind, dark);
                    }
                    DockUiEvent::RemoveSent {
                        conversation_id,
                        title,
                        toast,
                        stay_open,
                    } => {
                        st.ghost_state = load_state();
                        st.state_mtime = fs::metadata(state_path())
                            .ok()
                            .and_then(|m| m.modified().ok());
                        let rem = st.dock_ui.remove_conversation(mtm, &conversation_id, &title);
                        if stay_open {
                            if rem == 0 {
                                st.dock_ui.hide();
                                st.toast_ui.show(mtm, "All caught up", ToastKind::Success, dark);
                            } else {
                                st.dock_ui.bring_to_front();
                                st.toast_ui.show(
                                    mtm,
                                    &format!("{} ({} left)", toast, rem),
                                    ToastKind::Success,
                                    dark,
                                );
                            }
                        } else {
                            st.toast_ui.show(mtm, &toast, ToastKind::Success, dark);
                        }
                    }
                    DockUiEvent::RefocusDockAfterStay { toast, kind } => {
                        st.dock_ui.bring_to_front();
                        st.toast_ui.show(mtm, &toast, kind, dark);
                    }
                }
            }
        }

        // Reload config.json if mtime changed
        let cp = config_path();
        let cfg_mtime = fs::metadata(&cp).ok().and_then(|m| m.modified().ok());
        if st.config_mtime != cfg_mtime {
            st.user_config = load_config();
            st.config_mtime = cfg_mtime;
            sync_menubar(mtm, st);
            *refresh_prefs = true;
        }

        // Reload stats mtime for Preferences live updates (inline completion never pulls stale history)
        let stp = stats::stats_path();
        let stats_mtime = fs::metadata(&stp).ok().and_then(|m| m.modified().ok());
        if st.stats_mtime != stats_mtime {
            st.stats_mtime = stats_mtime;
            *refresh_prefs = true;
        }

        // Reload cached update availability when update_check.json changes (via kqueue)
        let up = crate::update::update_check_path();
        let update_mtime = fs::metadata(&up).ok().and_then(|m| m.modified().ok());
        if st.update_mtime != update_mtime {
            st.available_update = crate::update::cached_available_update();
            st.update_mtime = update_mtime;
            sync_menubar(mtm, st);
        }

        if st.user_config.paused {
            st.hide_all_composer_overlays();
            st.delete_recheck_deadline = None;
            st.typing_recheck_deadline = None;
            return;
        }

        if is_insert_in_flight() {
            st.ui.hide();
            st.picker_ui.hide();
            st.active = None;
            let timer = unsafe {
                NSTimer::scheduledTimerWithTimeInterval_target_selector_userInfo_repeats(
                    0.06,
                    &st.event_target,
                    objc2::sel!(onRefreshTimer:),
                    None,
                    false,
                )
            };
            st.pending_timer = Some(timer);
            return;
        }

        if let Some(until) = st.suppress_until {
            let now = Instant::now();
            if now < until {
                st.ui.hide();
                st.picker_ui.hide();
                st.active = None;
                let rem = (until - now).as_secs_f64().max(0.05);
                let timer = unsafe {
                    NSTimer::scheduledTimerWithTimeInterval_target_selector_userInfo_repeats(
                        rem,
                        &st.event_target,
                        objc2::sel!(onRefreshTimer:),
                        None,
                        false,
                    )
                };
                st.pending_timer = Some(timer);
                return;
            }
            st.suppress_until = None;
        }

        let Some(pid) = ax::frontmost_antigravity_pid() else {
            st.hide_all_composer_overlays();
            st.delete_recheck_deadline = None;
            st.last_window_title.clear();
            return;
        };

        ensure_observer_attached(st, pid);

        if !ax::is_topmost_on_screen_window(pid) {
            st.hide_all_composer_overlays();
            if st.ax_observer.is_none() {
                schedule_cold_rearm(st, None);
            } else {
                schedule_cold_rearm(st, Some(4));
            }
            return;
        }

        let Some(composer) = ax::inspect_composer(pid) else {
            st.hide_all_composer_overlays();
            let _ = ax::enable_manual_accessibility(pid);
            if st.ax_observer.is_none() || st.ax_rearm_attempts == 2 || st.ax_rearm_attempts == 5 {
                st.ax_observer = None;
                ensure_observer_attached(st, pid);
            }
            schedule_cold_rearm(st, None);
            return;
        };

        if st.ax_observer.is_none() {
            ensure_observer_attached(st, pid);
        }
        st.ax_rearm_attempts = 0;

        st.last_window_title = composer.window_title.clone();

        if composer.other_input_focused
            || st.user_config.is_project_disabled(&[&composer.window_title])
        {
            st.hide_all_composer_overlays();
            st.delete_recheck_deadline = None;
            st.typing_recheck_deadline = None;
            return;
        }

        let dark = detect_dark_mode(mtm);
        let entry_opt = if let Some(ref active_cid) = composer.conversation_id {
            crate::state::pick_suggestion_for_window(
                &st.ghost_state,
                &composer.window_title,
                Some(active_cid.as_str()),
                composer.is_new_conversation,
            )
            .cloned()
        } else if composer.is_new_conversation {
            crate::state::pick_suggestion_for_window(
                &st.ghost_state,
                &composer.window_title,
                None,
                true,
            )
            .cloned()
        } else {
            let fallback_cid = resolve_fallback_conv_id(st, &composer.window_title);
            pick_suggestion_with_fallback(
                &st.ghost_state,
                &composer.window_title,
                fallback_cid.as_deref(),
            )
            .cloned()
        };

        // Sync Direct Action Chip (even for 0ms deliverable-only entries while `agy` thinks!)
        let chip_opt = if st.user_config.direct_action_chip && !st.dock_ui.visible {
            entry_opt.as_ref().and_then(|e| {
                if composer.is_agent_running && e.conversation_id != "test" {
                    None
                } else {
                    e.primary_existing_action().cloned()
                }
            })
        } else {
            None
        };

        if !composer.is_empty {
            if st
                .inline_dismissed_text
                .as_deref()
                .map(|d| d != composer.live_text)
                .unwrap_or(false)
            {
                st.inline_dismissed_text = None;
            }

            let mut shown_inline = false;
            if st.user_config.inline_completion
                && composer.caret_at_end
                && st.inline_dismissed_text.as_deref() != Some(composer.live_text.as_str())
            {
                let (chat_suggestions, batch_key, is_test, conv_id, proj_key) = match entry_opt {
                    Some(ref entry)
                        if (!composer.is_agent_running || entry.conversation_id == "test")
                            && entry.has_text_suggestions()
                            && !st.dismissed.contains(&(entry.updated_at, entry.text.clone())) =>
                    {
                        (
                            entry.ranked_list(),
                            (entry.updated_at, entry.text.clone()),
                            entry.conversation_id == "test",
                            entry.conversation_id.clone(),
                            entry.project_key.clone(),
                        )
                    }
                    _ => (
                        Vec::new(),
                        (0, "history".to_string()),
                        false,
                        String::new(),
                        None,
                    ),
                };

                let matches = if chat_suggestions.is_empty() {
                    Vec::new()
                } else {
                    match_prefix_candidates(&composer.live_text, &chat_suggestions)
                };
                if !matches.is_empty() {
                    let caret_x = composer.text_end_x.unwrap_or_else(|| {
                        composer.rect.x + 10.0 + st.ui.measure_text_width(&composer.live_text)
                    });
                    let suggestions: Vec<String> =
                        matches.iter().map(|m| m.full_text.clone()).collect();
                    let insert_texts: Vec<String> =
                        matches.iter().map(|m| m.suffix.clone()).collect();
                    let selected_idx = st
                        .active
                        .as_ref()
                        .filter(|a| {
                            a.inline_start_x.is_some()
                                && a.typed_prefix == composer.live_text
                                && a.selected_idx < insert_texts.len()
                        })
                        .map(|a| a.selected_idx)
                        .unwrap_or(0);
                    let suffix = insert_texts[selected_idx].clone();
                    let total = insert_texts.len();
                    let accept_key = st.user_config.parsed_accept_key();
                    if st.ui.show(
                        mtm,
                        composer.rect,
                        &suffix,
                        accept_key,
                        selected_idx,
                        total,
                        Some(caret_x),
                        false,
                    ) {
                        if st.picker_ui.visible && st.user_config.stacked_picker && total > 1 {
                            st.picker_ui.show(
                                mtm,
                                composer.rect,
                                &suggestions,
                                selected_idx,
                                true,
                                dark,
                            );
                        } else {
                            st.picker_ui.hide();
                        }
                        st.active = Some(ActiveSuggestion {
                            pid,
                            rect: composer.rect,
                            conversation_id: conv_id,
                            project_key: proj_key,
                            suggestions,
                            insert_texts,
                            inline_start_x: Some(caret_x),
                            typed_prefix: composer.live_text.clone(),
                            selected_idx,
                            key: batch_key,
                            is_test,
                        });
                        shown_inline = true;
                    }
                }
            }

            if !shown_inline {
                st.ui.hide();
                st.picker_ui.hide();
                st.active = None;
            }

            if let Some(chip) = chip_opt {
                st.action_chip_ui
                    .show(mtm, composer.rect, &chip, st.picker_ui.current_height, dark);
                st.active_action = Some((composer.rect, chip));
            } else {
                st.action_chip_ui.hide();
                st.active_action = None;
            }

            let now = Instant::now();
            let active_deadline = st
                .delete_recheck_deadline
                .filter(|&d| now < d)
                .or_else(|| st.typing_recheck_deadline.filter(|&d| now < d));
            if st
                .delete_recheck_deadline
                .map(|d| now >= d)
                .unwrap_or(false)
            {
                st.delete_recheck_deadline = None;
            }
            if st
                .typing_recheck_deadline
                .map(|d| now >= d)
                .unwrap_or(false)
            {
                st.typing_recheck_deadline = None;
            }
            if active_deadline.is_some() && !shown_inline {
                let timer = unsafe {
                    NSTimer::scheduledTimerWithTimeInterval_target_selector_userInfo_repeats(
                        0.10,
                        &st.event_target,
                        objc2::sel!(onRefreshTimer:),
                        None,
                        false,
                    )
                };
                st.pending_timer = Some(timer);
            }
            return;
        }

        st.delete_recheck_deadline = None;
        st.typing_recheck_deadline = None;
        st.inline_dismissed_text = None;

        let Some(entry) = entry_opt else {
            st.hide_all_composer_overlays();
            return;
        };

        if composer.is_agent_running && entry.conversation_id != "test" {
            st.hide_all_composer_overlays();
            return;
        }

        let suggestions = entry.ranked_list();
        let key = (entry.updated_at, entry.text.clone());
        let show_text = !suggestions.is_empty() && !st.dismissed.contains(&key);

        if show_text {
            let selected_idx = st
                .active
                .as_ref()
                .filter(|a| {
                    a.inline_start_x.is_none() && a.key == key && a.selected_idx < suggestions.len()
                })
                .map(|a| a.selected_idx)
                .unwrap_or(0);

            if entry.conversation_id != "test" && st.shown_batches.insert(key.clone()) {
                if st.shown_batches.len() > 256 {
                    st.shown_batches.clear();
                    st.shown_batches.insert(key.clone());
                }
                *newly_shown = true;
            }

            let text = suggestions[selected_idx].clone();
            let total = suggestions.len();
            let accept_key = st.user_config.parsed_accept_key();
            st.ui.show(
                mtm,
                composer.rect,
                &text,
                accept_key,
                selected_idx,
                total,
                None,
                true,
            );
            if st.picker_ui.visible && st.user_config.stacked_picker && total > 1 {
                st.picker_ui
                    .show(mtm, composer.rect, &suggestions, selected_idx, false, dark);
            } else {
                st.picker_ui.hide();
            }
            st.active = Some(ActiveSuggestion {
                pid,
                rect: composer.rect,
                conversation_id: entry.conversation_id.clone(),
                project_key: entry.project_key.clone(),
                insert_texts: suggestions.clone(),
                suggestions,
                inline_start_x: None,
                typed_prefix: String::new(),
                selected_idx,
                key,
                is_test: entry.conversation_id == "test",
            });
        } else {
            st.ui.hide();
            st.picker_ui.hide();
            st.active = None;
        }

        if let Some(chip) = chip_opt {
            st.action_chip_ui
                .show(mtm, composer.rect, &chip, st.picker_ui.current_height, dark);
            st.active_action = Some((composer.rect, chip));
        } else {
            st.action_chip_ui.hide();
            st.active_action = None;
        }
}

/// Zero-CPU kernel kqueue watcher for state.json and config.json directory mutations.
/// Wakes the main CFRunLoop only when a file is actually created/renamed/written.
fn start_kqueue_watcher(main_rl: CFRunLoopRef, wakeup_source: CFRunLoopSourceRef) {
    let rl_addr = main_rl as usize;
    let src_addr = wakeup_source as usize;

    std::thread::spawn(move || {
        let cache = cache_dir();
        let _ = fs::create_dir_all(&cache);
        let cfg_dir = config_path()
            .parent()
            .map(|p| p.to_path_buf())
            .unwrap_or_else(cache_dir);
        let _ = fs::create_dir_all(&cfg_dir);

        let kq = unsafe { libc::kqueue() };
        if kq < 0 {
            daemon_log("kqueue() failed; file watcher disabled");
            return;
        }

        let mut fds = Vec::new();
        for dir in [&cache, &cfg_dir] {
            if let Ok(c_path) = CString::new(dir.as_os_str().as_bytes()) {
                let fd = unsafe { libc::open(c_path.as_ptr(), libc::O_EVTONLY) };
                if fd >= 0 {
                    fds.push(fd);
                    let ev = libc::kevent {
                        ident: fd as usize,
                        filter: libc::EVFILT_VNODE,
                        flags: libc::EV_ADD | libc::EV_ENABLE | libc::EV_CLEAR,
                        fflags: libc::NOTE_WRITE
                            | libc::NOTE_RENAME
                            | libc::NOTE_EXTEND
                            | libc::NOTE_ATTRIB,
                        data: 0,
                        udata: ptr::null_mut(),
                    };
                    unsafe {
                        libc::kevent(kq, &ev, 1, ptr::null_mut(), 0, ptr::null());
                    }
                }
            }
        }

        if fds.is_empty() {
            unsafe { libc::close(kq) };
            return;
        }

        let mut out_ev: libc::kevent = unsafe { std::mem::zeroed() };
        loop {
            let n = unsafe { libc::kevent(kq, ptr::null(), 0, &mut out_ev, 1, ptr::null()) };
            if n > 0 {
                unsafe {
                    CFRunLoopSourceSignal(src_addr as CFRunLoopSourceRef);
                    CFRunLoopWakeUp(rl_addr as CFRunLoopRef);
                }
            } else if n < 0 {
                let err = std::io::Error::last_os_error();
                if err.raw_os_error() == Some(libc::EINTR) {
                    continue;
                }
                break;
            }
        }

        for fd in fds {
            unsafe { libc::close(fd) };
        }
        unsafe { libc::close(kq) };
    });
}

define_class!(
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "AgyGhostEventTarget"]
    struct EventTarget;

    unsafe impl NSObjectProtocol for EventTarget {}

    unsafe impl NSMenuDelegate for EventTarget {
        #[unsafe(method(menuNeedsUpdate:))]
        fn menu_needs_update(&self, menu: &NSMenu) {
            let mtm = MainThreadMarker::from(self);
            rebuild_status_menu(mtm, menu, self);
        }
    }

    impl EventTarget {
        #[unsafe(method(onRefreshTimer:))]
        fn on_refresh_timer(&self, _timer: &NSTimer) {
            let mtm = MainThreadMarker::from(self);
            refresh_overlay(mtm);
        }

        #[unsafe(method(onWorkspaceEvent:))]
        fn on_workspace_event(&self, _notif: &NSNotification) {
            // Immediate pass + bounded cold-launch/Space settle for window activation
            if ax::frontmost_antigravity_pid().is_none() {
                let any_running = ax::any_antigravity_pid().is_some();
                STATE.with(|cell| {
                    if let Some(ref mut st) = *cell.borrow_mut() {
                        st.hide_all_composer_overlays();
                        st.ax_rearm_attempts = 0;
                        st.last_window_title.clear();
                        if !any_running {
                            st.ax_observer = None;
                        }
                        publish_tap_snapshot(st);
                    }
                });
            } else {
                STATE.with(|cell| {
                    if let Some(ref mut st) = *cell.borrow_mut() {
                        st.ax_rearm_attempts = 0;
                        publish_tap_snapshot(st);
                    }
                });
                reenable_event_tap_now(false);
                schedule_refresh(0.06);
            }
        }

        #[unsafe(method(onWake:))]
        fn on_wake(&self, _notif: &NSNotification) {
            let should_run = {
                let lock = LAST_WAKE_AT.get_or_init(|| Mutex::new(None));
                let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
                should_handle_wake(&mut guard, Instant::now(), WAKE_COOLDOWN)
            };
            if !should_run {
                return;
            }
            STATE.with(|cell| {
                if let Some(ref mut st) = *cell.borrow_mut() {
                    // Force fresh AXObserver + AXManualAccessibility after macOS sleep/wake
                    st.ax_observer = None;
                    st.ax_rearm_attempts = 0;
                    st.hide_all_composer_overlays();
                    st.dock_ui.hide();
                    publish_tap_snapshot(st);
                }
            });
            reenable_event_tap_now(true);
            daemon_log("wake detected; re-enabled event tap, reset AXObserver, scheduling worker pre-warm");
            crate::worker::request_wake_recycle();
            std::thread::spawn(|| {
                std::thread::sleep(Duration::from_secs(8));
                trigger_update_check(false, false);
            });
            schedule_refresh(0.45);
        }

        #[unsafe(method(onDailyUpdateTimer:))]
        fn on_daily_update_timer(&self, _timer: &NSTimer) {
            trigger_update_check(false, false);
        }

        #[unsafe(method(onOpenGhostDock:))]
        fn on_open_ghost_dock(&self, _sender: &NSMenuItem) {
            let mtm = MainThreadMarker::from(self);
            toggle_ghost_dock(mtm, true);
        }

        #[unsafe(method(onOpenPreferences:))]
        fn on_open_preferences(&self, _sender: &NSMenuItem) {
            let mtm = MainThreadMarker::from(self);
            prefs::show_preferences(mtm, detect_dark_mode(mtm));
        }

        #[unsafe(method(onPickerRowClick:))]
        fn on_picker_row_click(&self, sender: &NSButton) {
            let tag = sender.tag();
            if tag < 0 {
                return;
            }
            let payload = STATE.with(|cell| {
                let mut borrow = cell.borrow_mut();
                let st = borrow.as_mut()?;
                let p = accept_active_at_index(st, tag as usize, false);
                publish_tap_snapshot(st);
                p
            });
            if let Some(p) = payload {
                spawn_accept_insertion(p);
            }
        }

        #[unsafe(method(onActionChipClick:))]
        fn on_action_chip_click(&self, _sender: &NSButton) {
            let path = STATE.with(|cell| {
                cell.borrow()
                    .as_ref()
                    .and_then(|st| st.active_action.as_ref().map(|(_, c)| c.path.clone()))
            });
            if let Some(p) = path {
                std::thread::spawn(move || {
                    let ok = dock::open_action_path(&p);
                    daemon_log(&format!("Direct action chip clicked (ok={}): {:?}", ok, p));
                });
            }
        }

        #[unsafe(method(onToggleStackedPicker:))]
        fn on_toggle_stacked_picker(&self, _sender: &NSMenuItem) {
            let mtm = MainThreadMarker::from(self);
            update_config_live(mtm, |cfg| cfg.stacked_picker = !cfg.stacked_picker);
        }

        #[unsafe(method(onToggleDirectActionChip:))]
        fn on_toggle_direct_action_chip(&self, _sender: &NSMenuItem) {
            let mtm = MainThreadMarker::from(self);
            update_config_live(mtm, |cfg| cfg.direct_action_chip = !cfg.direct_action_chip);
        }

        #[unsafe(method(onToggleGhostDock:))]
        fn on_toggle_ghost_dock(&self, _sender: &NSMenuItem) {
            let mtm = MainThreadMarker::from(self);
            update_config_live(mtm, |cfg| cfg.ghost_dock = !cfg.ghost_dock);
        }

        #[unsafe(method(onTogglePause:))]
        fn on_toggle_pause(&self, _sender: &NSMenuItem) {
            let mtm = MainThreadMarker::from(self);
            update_config_live(mtm, |cfg| cfg.paused = !cfg.paused);
        }

        #[unsafe(method(onToggleAcceptAndSend:))]
        fn on_toggle_accept_and_send(&self, _sender: &NSMenuItem) {
            let mtm = MainThreadMarker::from(self);
            update_config_live(mtm, |cfg| cfg.accept_and_send = !cfg.accept_and_send);
        }

        #[unsafe(method(onToggleInlineCompletion:))]
        fn on_toggle_inline_completion(&self, _sender: &NSMenuItem) {
            let mtm = MainThreadMarker::from(self);
            update_config_live(mtm, |cfg| cfg.inline_completion = !cfg.inline_completion);
        }

        #[unsafe(method(onToggleWorkspaceContext:))]
        fn on_toggle_workspace_context(&self, _sender: &NSMenuItem) {
            let mtm = MainThreadMarker::from(self);
            update_config_live(mtm, |cfg| cfg.workspace_context = !cfg.workspace_context);
        }

        #[unsafe(method(onTogglePersonalize:))]
        fn on_toggle_personalize(&self, _sender: &NSMenuItem) {
            let mtm = MainThreadMarker::from(self);
            update_config_live(mtm, |cfg| cfg.personalize_style = !cfg.personalize_style);
        }

        #[unsafe(method(onToggleAutoUpdate:))]
        fn on_toggle_auto_update(&self, _sender: &NSMenuItem) {
            let mtm = MainThreadMarker::from(self);
            update_config_live(mtm, |cfg| {
                cfg.auto_check_updates = !cfg.auto_check_updates;
            });
            if load_config().auto_check_updates {
                trigger_update_check(false, false);
            }
        }

        #[unsafe(method(onInstallUpdate:))]
        fn on_install_update(&self, _sender: &NSMenuItem) {
            if UPDATE_IN_PROGRESS.swap(true, Ordering::SeqCst) {
                return;
            }
            match crate::update::spawn_detached_self_update() {
                Ok(()) => {
                    daemon_log("1-click update launched from menu bar");
                    crate::update::send_macos_notification(
                        "agy-ghost-prompt",
                        "Installing update in the background…",
                    );
                }
                Err(e) => {
                    UPDATE_IN_PROGRESS.store(false, Ordering::SeqCst);
                    daemon_log(&format!("failed to launch 1-click update: {}", e));
                    crate::update::send_macos_notification(
                        "agy-ghost-prompt",
                        "Could not start updater: run `agy-ghost-prompt update` in Terminal.",
                    );
                }
            }
        }

        #[unsafe(method(onOpenReleaseNotes:))]
        fn on_open_release_notes(&self, sender: &NSMenuItem) {
            if let Some(url) = represented_string(sender) {
                let target = if crate::update::is_allowed_release_url(&url) {
                    url
                } else {
                    "https://github.com/korisame/agy-ghost-prompt/releases/latest".to_string()
                };
                let _ = Command::new("/usr/bin/open").arg(&target).spawn();
            }
        }

        #[unsafe(method(onSelectModel:))]
        fn on_select_model(&self, sender: &NSMenuItem) {
            let mtm = MainThreadMarker::from(self);
            if let Some(model) = represented_string(sender) {
                update_config_live(mtm, |cfg| cfg.model = model);
            }
        }

        #[unsafe(method(onSelectAcceptKey:))]
        fn on_select_accept_key(&self, sender: &NSMenuItem) {
            let mtm = MainThreadMarker::from(self);
            if let Some(key) = represented_string(sender) {
                update_config_live(mtm, |cfg| cfg.accept_key = key);
            }
        }

        #[unsafe(method(onSelectTheme:))]
        fn on_select_theme(&self, sender: &NSMenuItem) {
            let mtm = MainThreadMarker::from(self);
            if let Some(theme) = represented_string(sender) {
                update_config_live(mtm, |cfg| cfg.theme = theme);
            }
        }

        #[unsafe(method(onOpenConfig:))]
        fn on_open_config(&self, _sender: &NSMenuItem) {
            let path = config_path();
            if !path.exists() {
                let _ = save_config(&load_config());
            }
            let _ = Command::new("/usr/bin/open").arg(&path).spawn();
        }

        #[unsafe(method(onOpenLogs:))]
        fn on_open_logs(&self, _sender: &NSMenuItem) {
            let dir = cache_dir();
            let _ = fs::create_dir_all(&dir);
            let _ = Command::new("/usr/bin/open").arg(&dir).spawn();
        }

        #[unsafe(method(onCheckUpdates:))]
        fn on_check_updates(&self, _sender: &NSMenuItem) {
            trigger_update_check(true, true);
        }

        #[unsafe(method(onOpenKofi:))]
        fn on_open_kofi(&self, _sender: &NSMenuItem) {
            let _ = Command::new("/usr/bin/open").arg(KOFI_URL).spawn();
        }

        #[unsafe(method(onHideMenuBar:))]
        fn on_hide_menubar(&self, _sender: &NSMenuItem) {
            let mtm = MainThreadMarker::from(self);
            update_config_live(mtm, |cfg| cfg.show_menubar = false);
        }

        #[unsafe(method(onRestartDaemon:))]
        fn on_restart_daemon(&self, _sender: &NSMenuItem) {
            daemon_log("restart requested from menu bar; exiting for launchd respawn");
            // LaunchAgent KeepAlive.SuccessfulExit=false restarts cleanly within ThrottleInterval
            std::process::exit(1);
        }
    }
);

impl EventTarget {
    fn new(mtm: MainThreadMarker) -> Retained<Self> {
        unsafe { msg_send![mtm.alloc::<Self>(), init] }
    }
}

/// Runs the global keyboard `CGEventTap` on its own dedicated `CFRunLoop` thread so
/// main-thread AppKit rendering or Accessibility IPC can never stall system-wide key delivery.
fn start_event_tap_thread() -> Result<(), String> {
    let (tx, rx) = std::sync::mpsc::sync_channel::<Result<(), String>>(1);
    std::thread::Builder::new()
        .name("agy-ghost-event-tap".to_string())
        .spawn(move || {
            // Elevate the dedicated CGEventTap thread to UserInteractive QoS so macOS never
            // delays Mach wakeup delivery to background/efficiency scheduling buckets.
            unsafe {
                let _ = pthread_set_qos_class_self_np(QOS_CLASS_USER_INTERACTIVE, 0);
            }
            let mask: u64 = 1u64 << K_CG_EVENT_KEY_DOWN;
            let tap = unsafe {
                CGEventTapCreate(
                    K_CG_SESSION_EVENT_TAP,
                    K_CG_HEAD_INSERT_EVENT_TAP,
                    K_CG_EVENT_TAP_OPTION_DEFAULT,
                    mask,
                    event_tap_callback,
                    ptr::null_mut(),
                )
            };
            if tap.is_null() {
                let _ = tx.send(Err(
                    "CGEventTapCreate returned null (check Accessibility / Input Monitoring)"
                        .to_string(),
                ));
                return;
            }
            let rl = unsafe { CFRunLoopGetCurrent() };
            let src = unsafe { CFMachPortCreateRunLoopSource(ptr::null(), tap, 0) };
            if src.is_null() {
                unsafe { CFRelease(tap as *const c_void) };
                let _ = tx.send(Err(
                    "CFMachPortCreateRunLoopSource returned null".to_string(),
                ));
                return;
            }
            TAP_PORT_PTR.store(tap as usize, Ordering::Release);
            unsafe {
                CFRunLoopAddSource(rl, src, kCFRunLoopCommonModes);
                CGEventTapEnable(tap, true);
                CFRelease(src as *const c_void);
            }
            let _ = tx.send(Ok(()));
            unsafe {
                CFRunLoopRun();
            }
        })
        .map_err(|e| format!("failed to spawn event tap thread: {}", e))?;

    rx.recv()
        .unwrap_or_else(|_| Err("event tap thread exited before reporting status".to_string()))
}

pub fn run_daemon() {
    ax::ensure_global_ax_timeout();

    // Opt out of macOS App Nap Mach-port wakeup coalescing while still allowing normal
    // display/system sleep, so the dedicated CGEventTap thread wakes in microseconds.
    let _nap_activity = NSProcessInfo::processInfo().beginActivityWithOptions_reason(
        NSActivityOptions::UserInitiatedAllowingIdleSystemSleep
            | NSActivityOptions::LatencyCritical,
        &NSString::from_str("Low-latency global CGEventTap delivery"),
    );

    if !ax::prompt_accessibility_if_untrusted() {
        daemon_log(
            "Waiting for macOS Accessibility permission (AXIsProcessTrusted=false, prompted user)...",
        );
        while !ax::is_trusted() {
            std::thread::sleep(std::time::Duration::from_secs(2));
        }
        daemon_log("macOS Accessibility permission granted!");
    }

    let mtm = MainThreadMarker::new().expect("daemon must run on main thread");
    let app = NSApplication::sharedApplication(mtm);
    app.setActivationPolicy(NSApplicationActivationPolicy::Accessory);

    let ui = OverlayUI::new(mtm);

    let main_rl = unsafe { CFRunLoopGetCurrent() };

    // Create CFRunLoopSource (v0) so the kernel kqueue thread wakes the main thread with 0% CPU
    let mut ctx = CFRunLoopSourceContext {
        version: 0,
        info: ptr::null_mut(),
        retain: None,
        release: None,
        copy_description: None,
        equal: None,
        hash: None,
        schedule: None,
        cancel: None,
        perform: Some(kqueue_wakeup_perform),
    };
    let wakeup_src = unsafe { CFRunLoopSourceCreate(ptr::null(), 0, &mut ctx) };
    unsafe {
        CFRunLoopAddSource(main_rl, wakeup_src, kCFRunLoopCommonModes);
    }

    // Create dedicated CFRunLoopSource (v0) so the event-tap thread delivers key/UI actions asynchronously
    let mut tap_cmd_ctx = CFRunLoopSourceContext {
        version: 0,
        info: ptr::null_mut(),
        retain: None,
        release: None,
        copy_description: None,
        equal: None,
        hash: None,
        schedule: None,
        cancel: None,
        perform: Some(tap_command_wakeup_perform),
    };
    let tap_cmd_src = unsafe { CFRunLoopSourceCreate(ptr::null(), 0, &mut tap_cmd_ctx) };
    unsafe {
        CFRunLoopAddSource(main_rl, tap_cmd_src, kCFRunLoopCommonModes);
    }

    MAIN_RL_PTR.store(main_rl as usize, Ordering::Release);
    WAKEUP_SRC_PTR.store(wakeup_src as usize, Ordering::Release);
    TAP_CMD_SRC_PTR.store(tap_cmd_src as usize, Ordering::Release);

    let target = EventTarget::new(mtm);
    let nc = NSWorkspace::sharedWorkspace().notificationCenter();
    unsafe {
        for name in [
            NSWorkspaceDidActivateApplicationNotification,
            NSWorkspaceDidDeactivateApplicationNotification,
            NSWorkspaceActiveSpaceDidChangeNotification,
            NSWorkspaceDidHideApplicationNotification,
            NSWorkspaceDidUnhideApplicationNotification,
            NSWorkspaceDidLaunchApplicationNotification,
            NSWorkspaceDidTerminateApplicationNotification,
        ] {
            nc.addObserver_selector_name_object(
                &target,
                objc2::sel!(onWorkspaceEvent:),
                Some(name),
                None,
            );
        }
        for wake_name in [
            NSWorkspaceDidWakeNotification,
            NSWorkspaceScreensDidWakeNotification,
        ] {
            nc.addObserver_selector_name_object(
                &target,
                objc2::sel!(onWake:),
                Some(wake_name),
                None,
            );
        }
    }

    let initial_state = load_state();
    let initial_mtime = fs::metadata(state_path()).ok().and_then(|m| m.modified().ok());
    let initial_cfg = load_config();
    let initial_cfg_mtime = fs::metadata(config_path()).ok().and_then(|m| m.modified().ok());
    let initial_stats_mtime = fs::metadata(stats::stats_path())
        .ok()
        .and_then(|m| m.modified().ok());
    let initial_available_update = crate::update::cached_available_update();
    let initial_update_mtime = fs::metadata(crate::update::update_check_path())
        .ok()
        .and_then(|m| m.modified().ok());
    let initial_status_bar = if initial_cfg.show_menubar {
        Some(StatusBarUI::new(
            mtm,
            &target,
            initial_cfg.paused,
            initial_available_update.as_ref().map(|(t, _)| t.as_str()),
        ))
    } else {
        None
    };
    let update_timer = unsafe {
        NSTimer::scheduledTimerWithTimeInterval_target_selector_userInfo_repeats(
            UPDATE_POLL_INTERVAL_SECS,
            &target,
            objc2::sel!(onDailyUpdateTimer:),
            None,
            true,
        )
    };
    let initial_observer = ax::any_antigravity_pid().and_then(|pid| {
        let obs = ax::attach_ax_observer(pid, ax_observer_callback);
        if let Some(ref o) = obs {
            daemon_log(&format!(
                "AXObserver attached to Antigravity pid={} ({}/{} notifications)",
                pid, o.registered_count, o.total_count
            ));
        }
        obs
    });

    let dark_initial = ui.dark_mode;
    let picker_ui = PickerUI::new(mtm, &target);
    let action_chip_ui = ActionChipUI::new(mtm, &target);
    let dock_ui = DockUI::new(mtm, dark_initial);
    let toast_ui = ToastUI::new(mtm, dark_initial);

    STATE.with(|cell| {
        *cell.borrow_mut() = Some(DaemonState {
            ui,
            picker_ui,
            action_chip_ui,
            dock_ui,
            toast_ui,
            status_bar: initial_status_bar,
            ghost_state: initial_state,
            state_mtime: initial_mtime,
            user_config: initial_cfg,
            config_mtime: initial_cfg_mtime,
            stats_mtime: initial_stats_mtime,
            available_update: initial_available_update,
            update_mtime: initial_update_mtime,
            ax_observer: initial_observer,
            ax_rearm_attempts: 0,
            delete_recheck_deadline: None,
            typing_recheck_deadline: None,
            suppress_until: None,
            inline_dismissed_text: None,
            title_conv_cache: None,
            last_window_title: String::new(),
            dismissed: HashSet::new(),
            shown_batches: HashSet::new(),
            accepted_batches: HashSet::new(),
            active: None,
            active_action: None,
            event_target: target,
            pending_timer: None,
            _update_timer: Some(update_timer),
        });
        if let Some(ref st) = *cell.borrow() {
            publish_tap_snapshot(st);
        }
    });

    let _ = TAP_CMD_QUEUE.get_or_init(|| Mutex::new(VecDeque::new()));
    let _ = TAP_TIMEOUT_TRACKER.get_or_init(|| Mutex::new(TapTimeoutTracker::new()));

    if let Err(err) = start_event_tap_thread() {
        eprintln!(
            "agy-ghost-prompt: failed to create CGEventTap ({}); exiting so launchd can retry.",
            err
        );
        daemon_log(&format!("ERROR: {}; exiting for launchd respawn", err));
        std::process::exit(1);
    }

    start_kqueue_watcher(main_rl, wakeup_src);
    crate::worker::start_worker_thread();

    // Deferred quiet daily update check (20s after boot so login stays instant)
    std::thread::spawn(|| {
        std::thread::sleep(Duration::from_secs(20));
        trigger_update_check(false, false);
    });

    daemon_log(&format!(
        "daemon started v{} [event-driven AXObserver+kqueue, dedicated event-tap thread] (pid={}, dark_mode={})",
        env!("CARGO_PKG_VERSION"),
        std::process::id(),
        STATE.with(|c| c.borrow().as_ref().map(|s| s.ui.dark_mode).unwrap_or(false))
    ));

    // One initial check on startup (zero repeating timer afterwards)
    schedule_refresh(0.05);

    app.run();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compact_badge_triggers_on_narrow_composer() {
        let (narrow_multi, narrow_w) = format_badge(AcceptKey::Tab, 0, 3, 280.0);
        assert_eq!(narrow_multi, "1/3 ⇥");
        assert!(narrow_w < 50.0);

        let (narrow_single, narrow_sw) = format_badge(AcceptKey::Right, 0, 1, 300.0);
        assert_eq!(narrow_single, "→");
        assert!(narrow_sw < 30.0);

        let (wide_multi, wide_w) = format_badge(AcceptKey::Tab, 1, 3, 758.0);
        assert_eq!(wide_multi, "2/3 · ⇥ Tab");
        assert!(wide_w > 80.0);
    }

    #[test]
    fn converts_ax_rects_across_multi_monitor_layouts() {
        let primary = Rect {
            x: 0.0,
            y: 0.0,
            w: 1512.0,
            h: 982.0,
        };
        let ext_right = Rect {
            x: 1512.0,
            y: 0.0,
            w: 2560.0,
            h: 1440.0,
        };
        let ext_above = Rect {
            x: 0.0,
            y: 982.0,
            w: 2560.0,
            h: 1440.0,
        };
        let screens = [primary, ext_right, ext_above];

        // Primary display composer
        let f1 = ax_rect_to_appkit_frame(
            Rect {
                x: 300.0,
                y: 840.0,
                w: 700.0,
                h: 40.0,
            },
            982.0,
            &screens,
        );
        assert!((f1.x - 300.0).abs() < 0.1);
        assert!((f1.y - 102.0).abs() < 0.1);

        // External display stacked ABOVE primary (negative AX y -> AppKit y > primary_h)
        let f2 = ax_rect_to_appkit_frame(
            Rect {
                x: 400.0,
                y: -200.0,
                w: 700.0,
                h: 40.0,
            },
            982.0,
            &screens,
        );
        assert!((f2.y - 1142.0).abs() < 0.1);

        // External display to the RIGHT, clamped horizontally if overflowing right edge
        let f3 = ax_rect_to_appkit_frame(
            Rect {
                x: 3600.0,
                y: 500.0,
                w: 600.0,
                h: 40.0,
            },
            982.0,
            &screens,
        );
        assert!((f3.x + f3.w - (1512.0 + 2560.0)).abs() < 0.1);
    }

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
    fn fish_style_prefix_completion_is_scoped_to_current_turn_with_unicode() {
        let chat = vec![
            "Fix needless_bool in src/worker.rs and push".to_string(),
            "Fammi vedere il diff completo".to_string(),
            "È pronto il rilascio v0.4.0?".to_string(),
        ];

        // 1-char prefix matches current chat suggestions only
        let m1 = match_prefix_candidates("f", &chat);
        assert_eq!(m1.len(), 2);
        assert_eq!(m1[0].suffix, "ix needless_bool in src/worker.rs and push");
        assert_eq!(m1[1].suffix, "ammi vedere il diff completo");

        // 4+ char prefix matches current chat suggestions without pulling global history
        let m2 = match_prefix_candidates("fix ", &chat);
        assert_eq!(m2.len(), 1);
        assert_eq!(m2[0].suffix, "needless_bool in src/worker.rs and push");

        // Empty chat suggestions (dismissed / agent running / missing entry) never emit stale matches
        assert!(match_prefix_candidates("run cargo", &[]).is_empty());
        assert!(match_prefix_candidates("run", &chat).is_empty());

        // Unicode accented characters slice safely on char boundaries
        let m_uni = match_prefix_candidates("è pr", &chat);
        assert_eq!(m_uni.len(), 1);
        assert_eq!(m_uni[0].suffix, "onto il rilascio v0.4.0?");

        // Full exact match (empty suffix), whitespace-only, and multi-line return empty
        assert!(match_prefix_candidates("Fammi vedere il diff completo", &chat).is_empty());
        assert!(match_prefix_candidates("   ", &chat).is_empty());
        assert!(match_prefix_candidates("fix\nline2", &chat).is_empty());
    }

    #[test]
    fn fallback_lookup_recovers_suggestion_after_chat_rename() {
        let now = crate::state::now_secs();
        let mut st = GhostState::default();
        let entry = SuggestionEntry::from_suggestions(
            vec!["Check the updated release notes".into()],
            "conv-56c49f".into(),
            Some("Building AI Follow-Up Prompts".into()),
            now,
        )
        .unwrap();
        st.by_title
            .insert("building ai follow-up prompts".into(), entry);

        assert!(pick_suggestion_with_fallback(&st, "Ghost prompt - Outside of...", None).is_none());
        assert_eq!(
            pick_suggestion_with_fallback(
                &st,
                "Ghost prompt - Outside of...",
                Some("conv-56c49f")
            )
            .map(|e| e.text.as_str()),
            Some("Check the updated release notes")
        );
        assert!(
            pick_suggestion_with_fallback(&st, "Ghost prompt - Outside of...", Some("conv-other"))
                .is_none()
        );
    }

    #[test]
    fn cold_start_rearm_backoff_is_bounded_for_zero_idle_cpu() {
        let mut total = 0.0;
        let mut count = 0u32;
        while let Some(d) = cold_start_rearm_delay(count) {
            assert!(d > 0.0 && d <= 3.0);
            total += d;
            count += 1;
            assert!(count < 30, "backoff must terminate");
        }
        assert!((8..=15).contains(&count));
        assert!((12.0..=25.0).contains(&total));
        assert!(cold_start_rearm_delay(count).is_none());
    }

    #[test]
    fn smart_inline_strips_lead_ins_matches_keywords_and_blocks_stopwords() {
        let chat = vec![
            "Perfetto, fai commit e push su main per questa release".to_string(),
            "Great, now run cargo clippy --all-targets with strict checks".to_string(),
            "Allora verifica questa configurazione prima del rilascio".to_string(),
        ];

        // Lead-in stripping on 2+ chars ("Perfetto, " skipped!)
        let m1 = match_prefix_candidates("fai ", &chat);
        assert_eq!(m1.len(), 1);
        assert_eq!(m1[0].suffix, "commit e push su main per questa release");

        // Double lead-in stripping
        assert_eq!(
            strip_conversational_lead_in("Perfetto, ora aggiorna Homebrew"),
            Some("aggiorna Homebrew")
        );

        // Word-boundary mid-sentence keyword completion (4+ chars, non-stopword)
        let m2 = match_prefix_candidates("commit", &chat);
        assert_eq!(m2.len(), 1);
        assert_eq!(m2[0].suffix, " e push su main per questa release");

        let m_clippy = match_prefix_candidates("clippy", &chat);
        assert_eq!(m_clippy.len(), 1);
        assert_eq!(m_clippy[0].suffix, " --all-targets with strict checks");

        // Mid-word substring and mid-sentence stopwords MUST NOT falsely trigger
        assert!(match_prefix_candidates("mmit", &chat).is_empty());
        assert!(match_prefix_candidates("with", &chat).is_empty());
        assert!(match_prefix_candidates("questa", &chat).is_empty());
        assert!(
            match_prefix_candidates("per", &["Fai commit per questa release".to_string()])
                .is_empty()
        );
    }

    #[test]
    fn next_word_chunk_walks_unicode_text_smoothly() {
        let mut rest = "Apri così il report finale";
        let mut chunks = Vec::new();
        while let Some(c) = next_word_chunk(rest) {
            rest = &rest[c.len()..];
            chunks.push(c);
        }
        assert_eq!(chunks, vec!["Apri ", "così ", "il ", "report ", "finale"]);
        assert_eq!(next_word_chunk(" e push"), Some(" e ".to_string()));
        assert_eq!(next_word_chunk(""), None);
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

    #[test]
    fn wake_cooldown_suppresses_back_to_back_bursts() {
        let mut last = None;
        let t0 = Instant::now();
        assert!(should_handle_wake(&mut last, t0, WAKE_COOLDOWN));
        assert!(!should_handle_wake(
            &mut last,
            t0 + Duration::from_secs(1),
            WAKE_COOLDOWN
        ));
        assert!(!should_handle_wake(
            &mut last,
            t0 + Duration::from_millis(4900),
            WAKE_COOLDOWN
        ));
        assert!(should_handle_wake(
            &mut last,
            t0 + Duration::from_millis(5100),
            WAKE_COOLDOWN
        ));
    }
}
