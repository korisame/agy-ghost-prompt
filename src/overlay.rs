use crate::ax::{self, Rect};
use crate::config::{config_path, load_config, AcceptKey, UserConfig};
use crate::state::{load_state, log_path, now_secs, pick_suggestion, state_path, GhostState};
use objc2::rc::Retained;
use objc2::{define_class, msg_send, MainThreadMarker, MainThreadOnly};
use objc2_app_kit::{
    NSAppearanceNameDarkAqua, NSApplication, NSApplicationActivationPolicy, NSBackingStoreType,
    NSBox, NSBoxType, NSColor, NSFloatingWindowLevel, NSFont, NSLineBreakMode, NSPanel, NSScreen,
    NSTextAlignment, NSTextField, NSWindowCollectionBehavior, NSWindowStyleMask,
};
use objc2_foundation::{
    NSArray, NSObject, NSObjectProtocol, NSPoint, NSRect, NSSize, NSString, NSTimer,
};
use std::cell::RefCell;
use std::collections::HashSet;
use std::ffi::c_void;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::ptr;
use std::time::SystemTime;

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

const KEYCODE_ESCAPE: i64 = 53;
const KEYCODE_RETURN: i64 = 36;
const KEYCODE_KP_ENTER: i64 = 76;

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
    fn CFRunLoopGetCurrent() -> CFRunLoopRef;
    fn CFRunLoopAddSource(rl: CFRunLoopRef, source: CFRunLoopSourceRef, mode: CFStringRef);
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
    match crate::config::load_config().theme.as_str() {
        "dark" => return true,
        "light" => return false,
        _ => {}
    }
    let app = NSApplication::sharedApplication(mtm);
    let eff = app.effectiveAppearance();
    let names = unsafe { NSArray::from_slice(&[NSAppearanceNameDarkAqua]) };
    eff.bestMatchFromAppearancesWithNames(&names).is_some()
}

struct OverlayUI {
    panel: Retained<NSPanel>,
    container: Retained<NSBox>,
    label: Retained<NSTextField>,
    badge_box: Retained<NSBox>,
    badge_label: Retained<NSTextField>,
    visible: bool,
    last_text: String,
    last_rect: Option<Rect>,
    last_accept_key: AcceptKey,
    dark_mode: bool,
}

impl OverlayUI {
    fn new(mtm: MainThreadMarker) -> Self {
        let initial_rect = NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(500.0, 32.0));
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
            NSRect::new(NSPoint::new(430.0, 5.0), NSSize::new(52.0, 20.0)),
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
            last_rect: None,
            last_accept_key: AcceptKey::Tab,
            dark_mode: !dark, // force apply_theme on init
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

    fn show(&mut self, mtm: MainThreadMarker, rect: Rect, text: &str, accept_key: AcceptKey) {
        self.apply_theme(detect_dark_mode(mtm));

        let screen_h = Self::primary_screen_height(mtm);
        // Cover the full AXTextArea rect (40px with Tailwind p-2 + leading-6) cleanly so placeholder never peeks
        let overlay_h = rect.h.clamp(30.0, 40.0);
        let overlay_w = rect.w.max(120.0);
        let overlay_x = rect.x;
        let overlay_y = screen_h - (rect.y + overlay_h);

        let key_changed = self.last_accept_key != accept_key;
        let needs_layout = key_changed
            || self
                .last_rect
                .map(|r| {
                    (r.x - rect.x).abs() > 0.5
                        || (r.y - rect.y).abs() > 0.5
                        || (r.w - rect.w).abs() > 0.5
                        || (r.h - rect.h).abs() > 0.5
                })
                .unwrap_or(true);

        if key_changed {
            self.badge_label
                .setStringValue(&NSString::from_str(accept_key.badge_text()));
            self.last_accept_key = accept_key;
        }

        if needs_layout {
            let frame = NSRect::new(
                NSPoint::new(overlay_x, overlay_y),
                NSSize::new(overlay_w, overlay_h),
            );
            self.panel.setFrame_display(frame, true);
            let bounds = NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(overlay_w, overlay_h));
            self.container.setFrame(bounds);

            let badge_w = accept_key.badge_width();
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
                "overlay shown at ({:.0},{:.0},{:.0}x{:.0}): {:?}",
                overlay_x, overlay_y, overlay_w, overlay_h, text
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
    text: String,
    key: (u64, String),
}

struct DaemonState {
    ui: OverlayUI,
    ghost_state: GhostState,
    state_mtime: Option<SystemTime>,
    user_config: UserConfig,
    config_mtime: Option<SystemTime>,
    enabled_pid: Option<i32>,
    last_window_title: String,
    dismissed: HashSet<(u64, String)>,
    active: Option<ActiveSuggestion>,
    tap_port: CFMachPortRef,
    suppress_until_empty_check: u8,
}

thread_local! {
    static STATE: RefCell<Option<DaemonState>> = const { RefCell::new(None) };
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
    let has_mods = (flags
        & (K_CG_EVENT_FLAG_MASK_COMMAND
            | K_CG_EVENT_FLAG_MASK_CONTROL
            | K_CG_EVENT_FLAG_MASK_ALTERNATE
            | K_CG_EVENT_FLAG_MASK_SHIFT))
        != 0;

    let mut swallow = false;
    let mut to_insert: Option<(i32, String)> = None;

    STATE.with(|cell| {
        let mut borrow = cell.borrow_mut();
        let Some(ref mut st) = *borrow else {
            return;
        };
        if !st.ui.visible {
            // Even if overlay was hidden while typing, pressing Enter to submit immediately dismisses
            // any previous turn's cached suggestion for this chat (0ms, no AX IPC inside event tap).
            if (keycode == KEYCODE_RETURN || keycode == KEYCODE_KP_ENTER)
                && !has_mods
                && !st.last_window_title.is_empty()
            {
                if let Some(entry) = pick_suggestion(&st.ghost_state, &st.last_window_title) {
                    st.dismissed.insert((entry.updated_at, entry.text.clone()));
                }
            }
            return;
        }
        let Some(active) = st.active.as_ref() else {
            return;
        };

        if st.user_config.parsed_accept_key().matches_keycode(keycode) && !has_mods {
            let pid = active.pid;
            let text = active.text.clone();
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
            st.suppress_until_empty_check = 2;
        }
    });

    if let Some((pid, text)) = to_insert {
        if let Some(composer) = ax::inspect_composer(pid) {
            let ok = ax::insert_into_composer(&composer, &text);
            daemon_log(&format!("Tab accepted (inserted={}): {:?}", ok, text));
        } else {
            daemon_log("Tab accepted but composer not found");
        }
    }

    if swallow {
        ptr::null_mut()
    } else {
        event
    }
}

fn poll_tick(mtm: MainThreadMarker) {
    STATE.with(|cell| {
        let mut borrow = cell.borrow_mut();
        let Some(ref mut st) = *borrow else {
            return;
        };

        if st.suppress_until_empty_check > 0 {
            st.suppress_until_empty_check -= 1;
            return;
        }

        let sp = state_path();
        if let Ok(meta) = fs::metadata(&sp) {
            if let Ok(mtime) = meta.modified() {
                if st.state_mtime != Some(mtime) {
                    st.ghost_state = load_state();
                    st.state_mtime = Some(mtime);
                }
            }
        }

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

        if !ax::is_topmost_on_screen_window(pid) {
            st.ui.hide();
            st.active = None;
            return;
        }

        if st.enabled_pid != Some(pid) {
            ax::enable_manual_accessibility(pid);
            st.enabled_pid = Some(pid);
        }

        let Some(composer) = ax::inspect_composer(pid) else {
            st.ui.hide();
            st.active = None;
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

        // Never show a suggestion while the agent is actively running (except explicit set-test)
        if composer.is_agent_running && entry.conversation_id != "test" {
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

        let text = entry.text.clone();
        let accept_key = st.user_config.parsed_accept_key();
        st.ui.show(mtm, composer.rect, &text, accept_key);
        st.active = Some(ActiveSuggestion { pid, text, key });
    });
}

define_class!(
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "AgyGhostPollTarget"]
    struct PollTarget;

    unsafe impl NSObjectProtocol for PollTarget {}

    impl PollTarget {
        #[unsafe(method(tick:))]
        fn tick(&self, _timer: &NSTimer) {
            let mtm = MainThreadMarker::from(self);
            poll_tick(mtm);
        }
    }
);

impl PollTarget {
    fn new(mtm: MainThreadMarker) -> Retained<Self> {
        unsafe { msg_send![mtm.alloc::<Self>(), init] }
    }
}

pub fn run_daemon() {
    if !ax::prompt_accessibility_if_untrusted() {
        daemon_log("Waiting for macOS Accessibility permission (AXIsProcessTrusted=false, prompted user)...");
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

    unsafe {
        let src = CFMachPortCreateRunLoopSource(ptr::null(), tap, 0);
        CFRunLoopAddSource(CFRunLoopGetCurrent(), src, kCFRunLoopCommonModes);
        CGEventTapEnable(tap, true);
        CFRelease(src);
    }

    let initial_state = load_state();
    let initial_mtime = fs::metadata(state_path()).ok().and_then(|m| m.modified().ok());
    let initial_cfg = load_config();
    let initial_cfg_mtime = fs::metadata(config_path()).ok().and_then(|m| m.modified().ok());

    STATE.with(|cell| {
        *cell.borrow_mut() = Some(DaemonState {
            ui,
            ghost_state: initial_state,
            state_mtime: initial_mtime,
            user_config: initial_cfg,
            config_mtime: initial_cfg_mtime,
            enabled_pid: None,
            last_window_title: String::new(),
            dismissed: HashSet::new(),
            active: None,
            tap_port: tap,
            suppress_until_empty_check: 0,
        });
    });

    let target = PollTarget::new(mtm);
    let _timer = unsafe {
        NSTimer::scheduledTimerWithTimeInterval_target_selector_userInfo_repeats(
            0.12,
            &target,
            objc2::sel!(tick:),
            None,
            true,
        )
    };

    daemon_log(&format!(
        "daemon started (pid={}, dark_mode={})",
        std::process::id(),
        STATE.with(|c| c.borrow().as_ref().map(|s| s.ui.dark_mode).unwrap_or(false))
    ));

    crate::worker::start_worker_thread();

    app.run();
}
