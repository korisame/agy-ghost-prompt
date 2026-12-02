use crate::ax::{self, AXObserverRef, AXUIElementRef, OwnedAXObserver, Rect};
use crate::config::{config_path, load_config, AcceptKey, UserConfig};
use crate::state::{
    cache_dir, load_state, log_path, now_secs, pick_suggestion, state_path, GhostState,
};
use objc2::rc::Retained;
use objc2::{define_class, msg_send, MainThreadMarker, MainThreadOnly};
use objc2_app_kit::{
    NSAppearanceNameDarkAqua, NSApplication, NSApplicationActivationPolicy, NSBackingStoreType,
    NSBox, NSBoxType, NSColor, NSFloatingWindowLevel, NSFont, NSLineBreakMode, NSPanel, NSScreen,
    NSTextAlignment, NSTextField, NSWindowCollectionBehavior, NSWindowStyleMask, NSWorkspace,
    NSWorkspaceActiveSpaceDidChangeNotification, NSWorkspaceDidActivateApplicationNotification,
    NSWorkspaceDidDeactivateApplicationNotification, NSWorkspaceDidHideApplicationNotification,
    NSWorkspaceDidLaunchApplicationNotification, NSWorkspaceDidTerminateApplicationNotification,
    NSWorkspaceDidUnhideApplicationNotification, NSWorkspaceDidWakeNotification,
    NSWorkspaceScreensDidWakeNotification,
};
use objc2_foundation::{
    NSArray, NSNotification, NSObject, NSObjectProtocol, NSPoint, NSRect, NSSize, NSString, NSTimer,
};
use std::cell::RefCell;
use std::collections::HashSet;
use std::ffi::{c_void, CString};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::os::unix::ffi::OsStrExt;
use std::ptr;
use std::time::{Duration, Instant, SystemTime};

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
const KEYCODE_UP: i64 = 126;
const KEYCODE_DOWN: i64 = 125;
const KEYCODE_X: i64 = 7;
const KEYCODE_Z: i64 = 6;
const KEYCODE_V: i64 = 9;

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
    fn CFRelease(cf: *const c_void);
}

fn daemon_log(msg: &str) {
    let p = log_path();
    if let Some(parent) = p.parent() {
        let _ = fs::create_dir_all(parent);
    }
    if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(p) {
        let _ = writeln!(f, "[{}] {}", now_secs(), msg);
    }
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

fn format_badge(accept_key: AcceptKey, idx: usize, total: usize) -> (String, f64) {
    if total > 1 {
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

struct OverlayUI {
    panel: Retained<NSPanel>,
    container: Retained<NSBox>,
    label: Retained<NSTextField>,
    badge_box: Retained<NSBox>,
    badge_label: Retained<NSTextField>,
    visible: bool,
    last_text: String,
    last_badge: String,
    last_rect: Option<Rect>,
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
            badge_box,
            badge_label,
            visible: false,
            last_text: String::new(),
            last_badge: "⇥ Tab".to_string(),
            last_rect: None,
            dark_mode: !dark,
        };
        ui.apply_theme(dark);
        ui
    }

    fn apply_theme(&mut self, dark: bool) {
        if self.dark_mode == dark {
            return;
        }
        self.dark_mode = dark;
        if dark {
            // Exact sampled RGB(21,21,26) = #15151a match to Antigravity's dark composer fill
            self.container
                .setFillColor(&NSColor::colorWithSRGBRed_green_blue_alpha(
                    0.0824, 0.0824, 0.1020, 1.0,
                ));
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
            self.container
                .setFillColor(&NSColor::colorWithSRGBRed_green_blue_alpha(
                    0.985, 0.985, 0.99, 1.0,
                ));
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

    fn primary_screen_height(mtm: MainThreadMarker) -> f64 {
        let screens = NSScreen::screens(mtm);
        if let Some(primary) = screens.firstObject() {
            primary.frame().size.height
        } else {
            1080.0
        }
    }

    fn show(
        &mut self,
        mtm: MainThreadMarker,
        rect: Rect,
        text: &str,
        accept_key: AcceptKey,
        idx: usize,
        total: usize,
    ) {
        self.apply_theme(detect_dark_mode(mtm));

        let (badge_text, badge_w) = format_badge(accept_key, idx, total);
        let screen_h = Self::primary_screen_height(mtm);
        let overlay_h = rect.h.clamp(30.0, 40.0);
        let overlay_w = rect.w.max(140.0);
        let overlay_x = rect.x;
        let overlay_y = screen_h - (rect.y + overlay_h);

        let badge_changed = self.last_badge != badge_text;
        let needs_layout = badge_changed
            || self
                .last_rect
                .map(|r| {
                    (r.x - rect.x).abs() > 0.5
                        || (r.y - rect.y).abs() > 0.5
                        || (r.w - rect.w).abs() > 0.5
                        || (r.h - rect.h).abs() > 0.5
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
            let badge_x = (overlay_w - badge_w - 6.0).max(60.0);
            let badge_y = (overlay_h - badge_h) / 2.0;
            self.badge_box.setFrame(NSRect::new(
                NSPoint::new(badge_x, badge_y),
                NSSize::new(badge_w, badge_h),
            ));
            self.badge_label.setFrame(NSRect::new(
                NSPoint::new(0.0, 2.0),
                NSSize::new(badge_w, 16.0),
            ));

            let label_w = (badge_x - 16.0).max(40.0);
            let label_h = 22.0;
            let label_y = (overlay_h - label_h) / 2.0 - 1.0;
            self.label.setFrame(NSRect::new(
                NSPoint::new(8.0, label_y),
                NSSize::new(label_w, label_h),
            ));
            self.last_rect = Some(rect);
        }

        if self.last_text != text {
            self.label.setStringValue(&NSString::from_str(text));
            self.last_text = text.to_string();
        }

        if !self.visible {
            self.panel.orderFrontRegardless();
            self.visible = true;
            daemon_log(&format!(
                "overlay shown [{}/{}] at ({:.0},{:.0},{:.0}x{:.0}): {:?}",
                idx + 1,
                total,
                overlay_x,
                overlay_y,
                overlay_w,
                overlay_h,
                text
            ));
        }
    }

    fn hide(&mut self) {
        if self.visible {
            self.panel.orderOut(None);
            self.visible = false;
        }
    }
}

struct ActiveSuggestion {
    pid: i32,
    rect: Rect,
    suggestions: Vec<String>,
    selected_idx: usize,
    key: (u64, String),
}

struct DaemonState {
    ui: OverlayUI,
    ghost_state: GhostState,
    state_mtime: Option<SystemTime>,
    user_config: UserConfig,
    config_mtime: Option<SystemTime>,
    ax_observer: Option<OwnedAXObserver>,
    last_ax_rearm_at: Option<Instant>,
    last_window_title: String,
    dismissed: HashSet<(u64, String)>,
    active: Option<ActiveSuggestion>,
    tap_port: CFMachPortRef,
    event_target: Retained<EventTarget>,
    pending_timer: Option<Retained<NSTimer>>,
}

thread_local! {
    static STATE: RefCell<Option<DaemonState>> = const { RefCell::new(None) };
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
    schedule_refresh(0.035);
}

extern "C" fn kqueue_wakeup_perform(_info: *mut c_void) {
    schedule_refresh(0.02);
}

extern "C" fn event_tap_callback(
    _proxy: CGEventTapProxy,
    event_type: u32,
    event: CGEventRef,
    _user_info: *mut c_void,
) -> CGEventRef {
    if event_type == K_CG_EVENT_TAP_DISABLED_BY_TIMEOUT
        || event_type == K_CG_EVENT_TAP_DISABLED_BY_USER_INPUT
    {
        STATE.with(|cell| {
            if let Some(ref st) = *cell.borrow() {
                if !st.tap_port.is_null() {
                    unsafe { CGEventTapEnable(st.tap_port, true) };
                }
            }
        });
        return event;
    }

    if event_type != K_CG_EVENT_KEY_DOWN {
        return event;
    }

    let keycode = unsafe { CGEventGetIntegerValueField(event, K_CG_KEYBOARD_EVENT_KEYCODE) };
    let flags = unsafe { CGEventGetFlags(event) };
    let shift_only = (flags & K_CG_EVENT_FLAG_MASK_SHIFT) != 0
        && (flags
            & (K_CG_EVENT_FLAG_MASK_COMMAND
                | K_CG_EVENT_FLAG_MASK_CONTROL
                | K_CG_EVENT_FLAG_MASK_ALTERNATE))
            == 0;
    let cmd_only = (flags & K_CG_EVENT_FLAG_MASK_COMMAND) != 0
        && (flags & (K_CG_EVENT_FLAG_MASK_CONTROL | K_CG_EVENT_FLAG_MASK_ALTERNATE)) == 0;
    let has_mods = (flags
        & (K_CG_EVENT_FLAG_MASK_COMMAND
            | K_CG_EVENT_FLAG_MASK_CONTROL
            | K_CG_EVENT_FLAG_MASK_ALTERNATE
            | K_CG_EVENT_FLAG_MASK_SHIFT))
        != 0;

    let mut swallow = false;
    let mut to_insert: Option<(i32, String)> = None;
    let mut recheck_delay: Option<f64> = None;

    STATE.with(|cell| {
        let mut borrow = cell.borrow_mut();
        let Some(ref mut st) = *borrow else {
            return;
        };

        if !st.ui.visible {
            // Only act on non-visible keys when Antigravity is actually active
            if !st.last_window_title.is_empty() {
                if (keycode == KEYCODE_RETURN || keycode == KEYCODE_KP_ENTER) && !has_mods {
                    if let Some(entry) = pick_suggestion(&st.ghost_state, &st.last_window_title) {
                        st.dismissed.insert((entry.updated_at, entry.text.clone()));
                    }
                } else if keycode == KEYCODE_BACKSPACE
                    || keycode == KEYCODE_FORWARD_DELETE
                    || (cmd_only
                        && matches!(keycode, KEYCODE_X | KEYCODE_Z | KEYCODE_V))
                {
                    // Chromium/Lexical doesn't always fire AXValueChanged when deleted back to empty:
                    // schedule one single 90ms recheck (zero polling when idle).
                    recheck_delay = Some(0.09);
                }
            }
            return;
        }

        let Some(active) = st.active.as_mut() else {
            return;
        };

        // Cycle suggestions: Shift+Tab or Down Arrow -> next; Up Arrow -> previous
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
            let text = active.suggestions[idx].clone();
            let rect = active.rect;
            let accept_key = st.user_config.parsed_accept_key();
            if let Some(mtm) = MainThreadMarker::new() {
                st.ui.show(mtm, rect, &text, accept_key, idx, len);
            }
            daemon_log(&format!("cycled [{}/{}]: {:?}", idx + 1, len, text));
            swallow = true;
            return;
        }

        if st.user_config.parsed_accept_key().matches_keycode(keycode) && !has_mods {
            let pid = active.pid;
            let text = active.suggestions[active.selected_idx].clone();
            let key = active.key.clone();
            st.dismissed.insert(key);
            st.active = None;
            st.ui.hide();
            swallow = true;
            to_insert = Some((pid, text));
        } else if keycode == KEYCODE_ESCAPE && !has_mods {
            let key = active.key.clone();
            st.dismissed.insert(key);
            st.active = None;
            st.ui.hide();
        } else if (flags & (K_CG_EVENT_FLAG_MASK_COMMAND | K_CG_EVENT_FLAG_MASK_CONTROL)) == 0 {
            st.ui.hide();
            st.active = None;
        }
    });

    if let Some(delay) = recheck_delay {
        schedule_refresh(delay);
    }

    if let Some((pid, text)) = to_insert {
        if let Some(composer) = ax::inspect_composer(pid) {
            let ok = ax::insert_into_composer(&composer, &text);
            daemon_log(&format!("Accepted (inserted={}): {:?}", ok, text));
        } else {
            daemon_log("Accepted but composer not found");
        }
    }

    if swallow {
        ptr::null_mut()
    } else {
        event
    }
}

fn ensure_observer_attached(st: &mut DaemonState, pid: i32) {
    if st.ax_observer.as_ref().map(|o| o.pid) == Some(pid) {
        return;
    }
    st.ax_observer = ax::attach_ax_observer(pid, ax_observer_callback);
    if st.ax_observer.is_some() {
        daemon_log(&format!("AXObserver attached to Antigravity pid={}", pid));
    }
}

fn refresh_overlay(mtm: MainThreadMarker) {
    STATE.with(|cell| {
        let mut borrow = cell.borrow_mut();
        let Some(ref mut st) = *borrow else {
            return;
        };
        st.pending_timer = None;

        // Reload state.json if mtime changed
        let sp = state_path();
        let st_mtime = fs::metadata(&sp).ok().and_then(|m| m.modified().ok());
        if st.state_mtime != st_mtime {
            st.ghost_state = load_state();
            st.state_mtime = st_mtime;
        }

        // Reload config.json if mtime changed
        let cp = config_path();
        let cfg_mtime = fs::metadata(&cp).ok().and_then(|m| m.modified().ok());
        if st.config_mtime != cfg_mtime {
            st.user_config = load_config();
            st.config_mtime = cfg_mtime;
        }

        let Some(pid) = ax::frontmost_antigravity_pid() else {
            st.ui.hide();
            st.active = None;
            st.last_window_title.clear();
            return;
        };

        ensure_observer_attached(st, pid);

        if !ax::is_topmost_on_screen_window(pid) {
            st.ui.hide();
            st.active = None;
            return;
        }

        let Some(composer) = ax::inspect_composer(pid) else {
            st.ui.hide();
            st.active = None;
            // Self-heal if Electron recreated its renderer after wake/reload and dropped AXManualAccessibility
            let should_rearm = st
                .last_ax_rearm_at
                .map(|t| t.elapsed() >= Duration::from_secs(3))
                .unwrap_or(true);
            if should_rearm {
                st.last_ax_rearm_at = Some(Instant::now());
                ax::enable_manual_accessibility(pid);
                if let Some(old) = st.pending_timer.take() {
                    old.invalidate();
                }
                let timer = unsafe {
                    NSTimer::scheduledTimerWithTimeInterval_target_selector_userInfo_repeats(
                        0.35,
                        &st.event_target,
                        objc2::sel!(onRefreshTimer:),
                        None,
                        false,
                    )
                };
                st.pending_timer = Some(timer);
            }
            return;
        };

        st.last_window_title = composer.window_title.clone();

        if !composer.is_empty
            || composer.other_input_focused
            || st.user_config.is_project_disabled(&[&composer.window_title])
        {
            st.ui.hide();
            st.active = None;
            return;
        }

        let Some(entry) = pick_suggestion(&st.ghost_state, &composer.window_title) else {
            st.ui.hide();
            st.active = None;
            return;
        };

        if composer.is_agent_running && entry.conversation_id != "test" {
            st.ui.hide();
            st.active = None;
            return;
        }

        let suggestions = entry.ranked_list();
        if suggestions.is_empty() {
            st.ui.hide();
            st.active = None;
            return;
        }

        let key = (entry.updated_at, entry.text.clone());
        if st.dismissed.contains(&key) {
            st.ui.hide();
            st.active = None;
            return;
        }

        // Preserve currently cycled index if the same suggestion batch is still active
        let selected_idx = st
            .active
            .as_ref()
            .filter(|a| a.key == key && a.selected_idx < suggestions.len())
            .map(|a| a.selected_idx)
            .unwrap_or(0);

        let text = suggestions[selected_idx].clone();
        let total = suggestions.len();
        let accept_key = st.user_config.parsed_accept_key();
        st.ui
            .show(mtm, composer.rect, &text, accept_key, selected_idx, total);
        st.active = Some(ActiveSuggestion {
            pid,
            rect: composer.rect,
            suggestions,
            selected_idx,
            key,
        });
    });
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

    impl EventTarget {
        #[unsafe(method(onRefreshTimer:))]
        fn on_refresh_timer(&self, _timer: &NSTimer) {
            let mtm = MainThreadMarker::from(self);
            refresh_overlay(mtm);
        }

        #[unsafe(method(onWorkspaceEvent:))]
        fn on_workspace_event(&self, _notif: &NSNotification) {
            // Immediate pass + settle pass for Space transitions / window activation
            if ax::frontmost_antigravity_pid().is_none() {
                let any_running = ax::any_antigravity_pid().is_some();
                STATE.with(|cell| {
                    if let Some(ref mut st) = *cell.borrow_mut() {
                        st.ui.hide();
                        st.active = None;
                        st.last_window_title.clear();
                        if !any_running {
                            st.ax_observer = None;
                        }
                    }
                });
            } else {
                schedule_refresh(0.06);
            }
        }

        #[unsafe(method(onWake:))]
        fn on_wake(&self, _notif: &NSNotification) {
            STATE.with(|cell| {
                if let Some(ref mut st) = *cell.borrow_mut() {
                    if !st.tap_port.is_null() {
                        unsafe { CGEventTapEnable(st.tap_port, true) };
                    }
                    // Force fresh AXObserver + AXManualAccessibility after macOS sleep/wake
                    st.ax_observer = None;
                    st.last_ax_rearm_at = None;
                    st.ui.hide();
                    st.active = None;
                }
            });
            daemon_log("wake detected; re-enabled event tap and reset AXObserver");
            schedule_refresh(0.45);
        }
    }
);

impl EventTarget {
    fn new(mtm: MainThreadMarker) -> Retained<Self> {
        unsafe { msg_send![mtm.alloc::<Self>(), init] }
    }
}

pub fn run_daemon() {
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
        eprintln!(
            "agy-ghost-prompt: failed to create CGEventTap (check Accessibility / Input Monitoring); exiting so launchd can retry."
        );
        daemon_log("ERROR: CGEventTapCreate returned null; exiting for launchd respawn");
        std::process::exit(1);
    }

    let main_rl = unsafe { CFRunLoopGetCurrent() };
    unsafe {
        let src = CFMachPortCreateRunLoopSource(ptr::null(), tap, 0);
        CFRunLoopAddSource(main_rl, src, kCFRunLoopCommonModes);
        CGEventTapEnable(tap, true);
        CFRelease(src);
    }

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
    let initial_observer = ax::any_antigravity_pid().and_then(|pid| {
        let obs = ax::attach_ax_observer(pid, ax_observer_callback);
        if obs.is_some() {
            daemon_log(&format!("AXObserver attached to Antigravity pid={}", pid));
        }
        obs
    });

    STATE.with(|cell| {
        *cell.borrow_mut() = Some(DaemonState {
            ui,
            ghost_state: initial_state,
            state_mtime: initial_mtime,
            user_config: initial_cfg,
            config_mtime: initial_cfg_mtime,
            ax_observer: initial_observer,
            last_ax_rearm_at: None,
            last_window_title: String::new(),
            dismissed: HashSet::new(),
            active: None,
            tap_port: tap,
            event_target: target,
            pending_timer: None,
        });
    });

    start_kqueue_watcher(main_rl, wakeup_src);
    crate::worker::start_worker_thread();

    daemon_log(&format!(
        "daemon started [event-driven AXObserver+kqueue] (pid={}, dark_mode={})",
        std::process::id(),
        STATE.with(|c| c.borrow().as_ref().map(|s| s.ui.dark_mode).unwrap_or(false))
    ));

    // One initial check on startup (zero repeating timer afterwards)
    schedule_refresh(0.05);

    app.run();
}
