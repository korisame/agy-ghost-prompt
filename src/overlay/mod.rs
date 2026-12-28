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
use objc2::{define_class, msg_send, MainThreadMarker, MainThreadOnly};
use objc2_app_kit::{
    NSApplication, NSApplicationActivationPolicy, NSButton, NSMenu, NSMenuDelegate, NSMenuItem,
    NSWorkspace, NSWorkspaceActiveSpaceDidChangeNotification,
    NSWorkspaceDidActivateApplicationNotification, NSWorkspaceDidDeactivateApplicationNotification,
    NSWorkspaceDidHideApplicationNotification, NSWorkspaceDidLaunchApplicationNotification,
    NSWorkspaceDidTerminateApplicationNotification, NSWorkspaceDidUnhideApplicationNotification,
    NSWorkspaceDidWakeNotification, NSWorkspaceScreensDidWakeNotification,
};
use objc2_foundation::{
    NSActivityOptions, NSNotification, NSObject, NSObjectProtocol, NSProcessInfo, NSString,
    NSTimer,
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

mod inline;
mod menubar;
mod tap;
mod ui;

use inline::{match_prefix_candidates, next_word_chunk};
pub use ui::is_dark_mode;
use menubar::{rebuild_status_menu, represented_string, StatusBarUI, KOFI_URL};
use tap::{
    decide_tap_event, digit_index_from_keycode, enqueue_tap_command, is_delete_or_undo_key,
    is_insert_in_flight, is_noop_on_empty_composer, publish_tap_snapshot, reenable_event_tap_now,
    schedule_tap_reenable, try_acquire_insert_guard, TapCommand, TapDecision, TapDisableReason,
    TapReenableAction, TapTimeoutTracker, KEYCODE_BACKSPACE, KEYCODE_DOWN, KEYCODE_E,
    KEYCODE_ESCAPE, KEYCODE_F, KEYCODE_FORWARD_DELETE, KEYCODE_KP_ENTER, KEYCODE_LEFT, KEYCODE_O,
    KEYCODE_P, KEYCODE_R, KEYCODE_RETURN, KEYCODE_RIGHT, KEYCODE_SLASH, KEYCODE_SPACE, KEYCODE_TAB,
    KEYCODE_UP, KEYCODE_V, K_CG_EVENT_FLAG_MASK_ALTERNATE, K_CG_EVENT_FLAG_MASK_COMMAND,
    K_CG_EVENT_FLAG_MASK_CONTROL, K_CG_EVENT_FLAG_MASK_SHIFT, K_CG_EVENT_KEY_DOWN,
    K_CG_EVENT_SOURCE_USER_DATA, K_CG_EVENT_TAP_DISABLED_BY_TIMEOUT,
    K_CG_EVENT_TAP_DISABLED_BY_USER_INPUT, K_CG_EVENT_TAP_OPTION_DEFAULT,
    K_CG_HEAD_INSERT_EVENT_TAP, K_CG_KEYBOARD_EVENT_KEYCODE, K_CG_SESSION_EVENT_TAP,
    QOS_CLASS_USER_INTERACTIVE, TAP_CMD_QUEUE, TAP_SNAPSHOT, TAP_TIMEOUT_TRACKER,
};
use ui::{detect_dark_mode, ActionChipUI, OverlayUI, PickerUI};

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


type CGEventTapProxy = *mut c_void;
type CGEventRef = *mut c_void;
type CFMachPortRef = *mut c_void;
type CFRunLoopSourceRef = *mut c_void;
type CFRunLoopRef = *mut c_void;
type CFStringRef = *const c_void;

const DELETE_RECHECK_WINDOW_MS: u64 = 800;
const TYPING_RECHECK_WINDOW_MS: u64 = 450;
const TAB_INSERT_SUPPRESS_MS: u64 = 350;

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



fn update_config_live<F: FnOnce(&mut UserConfig)>(mtm: MainThreadMarker, f: F) {
    let mut cfg = load_config();
    f(&mut cfg);
    if let Err(e) = save_config(&cfg) {
        daemon_log(&format!("save_config error: {}", e));
        return;
    }
    STATE.with(|cell| {
        let Ok(mut borrow) = cell.try_borrow_mut() else {
            return;
        };
        if let Some(ref mut st) = *borrow {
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
    /// Rate-limits Accessibility/AXObserver warning logs so repeated failures never spam daemon.log.
    last_ax_warn_at: Option<Instant>,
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
        if let Ok(mut borrow) = cell.try_borrow_mut() {
            if let Some(ref mut st) = *borrow {
                st.toast_ui.hide();
            }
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
        let Ok(mut borrow) = cell.try_borrow_mut() else {
            return;
        };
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
        let Ok(mut borrow) = cell.try_borrow_mut() else {
            return false;
        };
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
        stats::record_dock_opened_async();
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
        let Ok(mut borrow) = cell.try_borrow_mut() else {
            return;
        };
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
        let Ok(mut borrow) = cell.try_borrow_mut() else {
            return;
        };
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
            if let Ok(mut borrow) = cell.try_borrow_mut() {
                if let Some(ref mut st) = *borrow {
                    st.toast_ui.show(mtm, &msg, kind, dark);
                }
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
        stats::record_cycled_async();
    }
    if stat_dismissed {
        stats::record_dismissed_async();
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

/// Bounded stepped backoff (seconds, ~61.6s total) for re-arming `AXObserver` and
/// `AXManualAccessibility` while Antigravity cold-launches after reboot or recreates
/// its Electron renderer. Returns `None` once exhausted so idle CPU stays 0.0%.
fn cold_start_rearm_delay(attempt: u32) -> Option<f64> {
    const DELAYS: &[f64] = &[
        0.35, 0.5, 0.75, 1.0, 1.5, 2.0, 2.5, 3.0, 4.0, 5.0, 5.0, 6.0, 8.0, 10.0, 12.0,
    ];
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

fn should_reattach_observer(
    current_pid: Option<i32>,
    registered: usize,
    total: usize,
    target_pid: i32,
) -> bool {
    current_pid != Some(target_pid) || registered < total
}

fn should_log_ax_warning(last: &mut Option<Instant>, now: Instant) -> bool {
    const COOLDOWN: Duration = Duration::from_secs(60);
    if last.is_some_and(|prev| now.saturating_duration_since(prev) < COOLDOWN) {
        return false;
    }
    *last = Some(now);
    true
}

fn ensure_observer_attached(st: &mut DaemonState, pid: i32) {
    let needs_attach = st
        .ax_observer
        .as_ref()
        .map(|o| should_reattach_observer(Some(o.pid), o.registered_count, o.total_count, pid))
        .unwrap_or(true);
    if !needs_attach {
        return;
    }
    if st.ax_observer.as_ref().map(|o| o.pid) != Some(pid) {
        st.ax_rearm_attempts = 0;
    }
    st.ax_observer = None;
    st.ax_observer = ax::attach_ax_observer(pid, ax_observer_callback);
    if let Some(ref obs) = st.ax_observer {
        st.last_ax_warn_at = None;
        daemon_log(&format!(
            "AXObserver attached to Antigravity pid={} ({}/{} notifications)",
            pid, obs.registered_count, obs.total_count
        ));
    } else if should_log_ax_warning(&mut st.last_ax_warn_at, Instant::now()) {
        daemon_log(&format!(
            "WARNING: AXObserver attach failed for Antigravity pid={} (AXIsProcessTrusted={})",
            pid,
            ax::is_trusted()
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

    let mut busy = false;
    STATE.with(|cell| {
        let Ok(mut borrow) = cell.try_borrow_mut() else {
            busy = true;
            return;
        };
        let Some(ref mut st) = *borrow else {
            return;
        };
        refresh_overlay_inner(mtm, st, &mut newly_shown, &mut refresh_prefs);
        publish_tap_snapshot(st);
    });
    if busy {
        schedule_refresh(0.02);
        return;
    }

    if newly_shown {
        stats::record_shown_async();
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
            if st.ax_observer.is_none() || st.active.is_none() {
                st.ax_rearm_attempts = 0;
            }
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
            if !ax::is_trusted() && should_log_ax_warning(&mut st.last_ax_warn_at, Instant::now())
            {
                daemon_log(&format!(
                    "WARNING: AXIsProcessTrusted=false while inspecting Antigravity pid={}; re-grant Accessibility or restart daemon",
                    pid
                ));
            }
            if st.ax_observer.is_none() || st.ax_rearm_attempts <= 3 {
                let _ = ax::enable_manual_accessibility(pid);
            }
            ensure_observer_attached(st, pid);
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
                let mut busy = false;
                STATE.with(|cell| {
                    let Ok(mut borrow) = cell.try_borrow_mut() else {
                        busy = true;
                        return;
                    };
                    if let Some(ref mut st) = *borrow {
                        st.hide_all_composer_overlays();
                        st.ax_rearm_attempts = 0;
                        st.last_window_title.clear();
                        if !any_running {
                            st.ax_observer = None;
                        }
                        publish_tap_snapshot(st);
                    }
                });
                if busy {
                    schedule_refresh(0.02);
                }
            } else {
                let mut busy = false;
                STATE.with(|cell| {
                    let Ok(mut borrow) = cell.try_borrow_mut() else {
                        busy = true;
                        return;
                    };
                    if let Some(ref mut st) = *borrow {
                        st.ax_rearm_attempts = 0;
                        publish_tap_snapshot(st);
                    }
                });
                reenable_event_tap_now(false);
                schedule_refresh(if busy { 0.02 } else { 0.06 });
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
            let mut busy = false;
            STATE.with(|cell| {
                let Ok(mut borrow) = cell.try_borrow_mut() else {
                    busy = true;
                    return;
                };
                if let Some(ref mut st) = *borrow {
                    // Force fresh AXObserver + AXManualAccessibility after macOS sleep/wake
                    st.ax_observer = None;
                    st.ax_rearm_attempts = 0;
                    st.hide_all_composer_overlays();
                    st.dock_ui.hide();
                    publish_tap_snapshot(st);
                }
            });
            reenable_event_tap_now(true);
            if busy {
                schedule_refresh(0.02);
                return;
            }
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
                let Ok(mut borrow) = cell.try_borrow_mut() else {
                    return None;
                };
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
                cell.try_borrow()
                    .ok()
                    .and_then(|b| b.as_ref().and_then(|st| st.active_action.as_ref().map(|(_, c)| c.path.clone())))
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
            last_ax_warn_at: None,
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
            assert!(d > 0.0 && d <= 12.0);
            total += d;
            count += 1;
            assert!(count < 30, "backoff must terminate");
        }
        assert!((12..=20).contains(&count));
        assert!((45.0..=75.0).contains(&total));
        assert!(cold_start_rearm_delay(count).is_none());
    }

    #[test]
    fn should_reattach_observer_preserves_healthy_same_pid_observer() {
        assert!(!should_reattach_observer(Some(1234), 10, 10, 1234));
    }

    #[test]
    fn should_reattach_observer_reattaches_on_pid_change_or_partial_registration() {
        assert!(should_reattach_observer(None, 0, 10, 1234));
        assert!(should_reattach_observer(Some(1234), 10, 10, 5678));
        assert!(should_reattach_observer(Some(1234), 7, 10, 1234));
    }

    #[test]
    fn ax_warning_cooldown_rate_limits_repeated_failures() {
        let mut last = None;
        let t0 = Instant::now();
        assert!(should_log_ax_warning(&mut last, t0));
        assert!(!should_log_ax_warning(&mut last, t0 + Duration::from_secs(10)));
        assert!(!should_log_ax_warning(&mut last, t0 + Duration::from_secs(59)));
        assert!(should_log_ax_warning(&mut last, t0 + Duration::from_secs(60)));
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
