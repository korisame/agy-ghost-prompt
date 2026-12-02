use crate::ax::{self, AXObserverRef, AXUIElementRef, OwnedAXObserver, Rect};
use crate::config::{config_path, load_config, save_config, AcceptKey, UserConfig};
use crate::state::{
    append_rotated_log, cache_dir, load_state, log_path, pick_suggestion, state_path, GhostState,
};
use crate::stats;
use objc2::rc::Retained;
use objc2::runtime::{AnyObject, ProtocolObject};
use objc2::{define_class, msg_send, MainThreadMarker, MainThreadOnly};
use objc2_app_kit::{
    NSAnimationContext, NSAppearanceNameDarkAqua, NSApplication, NSApplicationActivationPolicy,
    NSBackingStoreType, NSBox, NSBoxType, NSColor, NSControlStateValueOff, NSControlStateValueOn,
    NSFloatingWindowLevel, NSFont, NSImage, NSLineBreakMode, NSMenu, NSMenuDelegate, NSMenuItem,
    NSPanel, NSScreen, NSStatusBar, NSStatusItem, NSTextAlignment, NSTextField,
    NSVariableStatusItemLength, NSWindowCollectionBehavior, NSWindowStyleMask, NSWorkspace,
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
use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::process::Command;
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
const KEYCODE_LEFT: i64 = 123;
const KEYCODE_RIGHT: i64 = 124;
const KEYCODE_UP: i64 = 126;
const KEYCODE_DOWN: i64 = 125;
const KEYCODE_HOME: i64 = 115;
const KEYCODE_END: i64 = 119;
const KEYCODE_PAGE_UP: i64 = 116;
const KEYCODE_PAGE_DOWN: i64 = 121;
const KEYCODE_D: i64 = 2;
const KEYCODE_H: i64 = 4;
const KEYCODE_Z: i64 = 6;
const KEYCODE_X: i64 = 7;
const KEYCODE_V: i64 = 9;
const KEYCODE_W: i64 = 13;
const KEYCODE_U: i64 = 32;
const KEYCODE_K: i64 = 40;

const NARROW_COMPOSER_WIDTH: f64 = 400.0;
const FADE_IN_SECS: f64 = 0.12;
const DELETE_RECHECK_WINDOW_MS: u64 = 800;
const TAB_INSERT_SUPPRESS_MS: u64 = 350;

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
    fn CFRelease(cf: *const c_void);
}

fn daemon_log(msg: &str) {
    append_rotated_log(&log_path(), msg);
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

        let (primary_h, screen_bounds) = Self::screen_metrics(mtm);
        let appkit_frame = ax_rect_to_appkit_frame(rect, primary_h, &screen_bounds);
        let overlay_x = appkit_frame.x;
        let overlay_y = appkit_frame.y;
        let overlay_w = appkit_frame.w;
        let overlay_h = appkit_frame.h;

        let (badge_text, badge_w) = format_badge(accept_key, idx, total, overlay_w);

        let badge_changed = self.last_badge != badge_text;
        let needs_layout = badge_changed
            || self
                .last_rect
                .map(|r| {
                    (r.x - appkit_frame.x).abs() > 0.5
                        || (r.y - appkit_frame.y).abs() > 0.5
                        || (r.w - appkit_frame.w).abs() > 0.5
                        || (r.h - appkit_frame.h).abs() > 0.5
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
            self.last_rect = Some(appkit_frame);
        }

        if self.last_text != text {
            self.label.setStringValue(&NSString::from_str(text));
            self.last_text = text.to_string();
        }

        if !self.visible {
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

struct StatusBarUI {
    item: Retained<NSStatusItem>,
    _menu: Retained<NSMenu>,
}

impl StatusBarUI {
    fn new(mtm: MainThreadMarker, target: &EventTarget, paused: bool) -> Self {
        let bar = NSStatusBar::systemStatusBar();
        let item = bar.statusItemWithLength(NSVariableStatusItemLength);
        let menu = NSMenu::initWithTitle(mtm.alloc::<NSMenu>(), &NSString::from_str("agy-ghost-prompt"));
        let delegate: &ProtocolObject<dyn NSMenuDelegate> = ProtocolObject::from_ref(target);
        menu.setDelegate(Some(delegate));
        item.setMenu(Some(&menu));
        let ui = Self { item, _menu: menu };
        ui.update_icon(mtm, paused);
        ui
    }

    fn update_icon(&self, mtm: MainThreadMarker, paused: bool) {
        if let Some(btn) = self.item.button(mtm) {
            let sym_name = NSString::from_str("arrow.right.to.line");
            let desc = NSString::from_str("agy-ghost-prompt");
            if let Some(img) =
                NSImage::imageWithSystemSymbolName_accessibilityDescription(&sym_name, Some(&desc))
            {
                img.setTemplate(true);
                btn.setImage(Some(&img));
                btn.setTitle(&NSString::from_str(""));
            } else {
                btn.setTitle(&NSString::from_str("⇥"));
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
        "Match My Phrasing Style",
        Some(objc2::sel!(onTogglePersonalize:)),
        Some(target),
        cfg.personalize_style,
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
                st.active = None;
            }
        }
    });
    schedule_refresh(0.05);
}

fn send_macos_notification(title: &str, body: &str) {
    let esc_title = title.replace('\\', "\\\\").replace('"', "\\\"");
    let esc_body = body.replace('\\', "\\\\").replace('"', "\\\"");
    let script = format!(
        "display notification \"{}\" with title \"{}\"",
        esc_body, esc_title
    );
    let _ = Command::new("/usr/bin/osascript")
        .args(["-e", &script])
        .status();
}

struct ActiveSuggestion {
    pid: i32,
    rect: Rect,
    suggestions: Vec<String>,
    selected_idx: usize,
    key: (u64, String),
    is_test: bool,
}

struct DaemonState {
    ui: OverlayUI,
    status_bar: Option<StatusBarUI>,
    ghost_state: GhostState,
    state_mtime: Option<SystemTime>,
    user_config: UserConfig,
    config_mtime: Option<SystemTime>,
    ax_observer: Option<OwnedAXObserver>,
    last_ax_rearm_at: Option<Instant>,
    /// Bounded post-delete settle window so Electron/Lexical DOM updates are always caught
    /// when text is deleted back to empty (zero polling outside this 800ms window).
    delete_recheck_deadline: Option<Instant>,
    /// Short cooldown while plain Tab Unicode chunks are being injected into the composer.
    suppress_until: Option<Instant>,
    last_window_title: String,
    dismissed: HashSet<(u64, String)>,
    shown_batches: HashSet<(u64, String)>,
    accepted_batches: HashSet<(u64, String)>,
    active: Option<ActiveSuggestion>,
    tap_port: CFMachPortRef,
    event_target: Retained<EventTarget>,
    pending_timer: Option<Retained<NSTimer>>,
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
    if st.user_config.show_menubar {
        if let Some(ref sb) = st.status_bar {
            sb.update_icon(mtm, st.user_config.paused);
        } else {
            st.status_bar = Some(StatusBarUI::new(mtm, &st.event_target, st.user_config.paused));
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
    let option_only = (flags & K_CG_EVENT_FLAG_MASK_ALTERNATE) != 0
        && (flags
            & (K_CG_EVENT_FLAG_MASK_COMMAND
                | K_CG_EVENT_FLAG_MASK_CONTROL
                | K_CG_EVENT_FLAG_MASK_SHIFT))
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
    let mut to_insert: Option<(i32, String, bool, bool)> = None;
    let mut recheck_delay: Option<f64> = None;
    let mut stat_cycled = false;
    let mut stat_dismissed = false;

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
                    st.delete_recheck_deadline = None;
                } else if is_delete_or_undo_key(keycode, flags) {
                    // Chromium/Lexical often updates its AX placeholder asynchronously after
                    // Backspace/Delete/Cmd+X/Cmd+Z: arm an 800ms settle window (zero idle polling).
                    st.suppress_until = None;
                    st.delete_recheck_deadline =
                        Some(Instant::now() + Duration::from_millis(DELETE_RECHECK_WINDOW_MS));
                    recheck_delay = Some(0.06);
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
            stat_cycled = !active.is_test;
            swallow = true;
            return;
        }

        let accept_key = st.user_config.parsed_accept_key();

        // Option+Tab -> Accept & Send immediately (when enabled)
        if st.user_config.accept_and_send && keycode == KEYCODE_TAB && option_only {
            let pid = active.pid;
            let text = active.suggestions[active.selected_idx].clone();
            let key = active.key.clone();
            let record_stat = !active.is_test && st.accepted_batches.insert(key.clone());
            st.dismissed.insert(key);
            st.delete_recheck_deadline = None;
            st.active = None;
            st.ui.hide();
            swallow = true;
            to_insert = Some((pid, text, true, record_stat));
        } else if accept_key.matches_keycode(keycode) && !has_mods {
            // Plain Tab (insert-only): do NOT permanently dismiss, so deleting the inserted text
            // back to empty brings the ghost prompt right back (matching Codex behavior).
            let pid = active.pid;
            let text = active.suggestions[active.selected_idx].clone();
            let key = active.key.clone();
            let record_stat = !active.is_test && st.accepted_batches.insert(key);
            st.suppress_until =
                Some(Instant::now() + Duration::from_millis(TAB_INSERT_SUPPRESS_MS));
            st.delete_recheck_deadline = None;
            st.active = None;
            st.ui.hide();
            swallow = true;
            to_insert = Some((pid, text, false, record_stat));
        } else if keycode == KEYCODE_ESCAPE && !has_mods {
            let key = active.key.clone();
            let is_test = active.is_test;
            st.dismissed.insert(key);
            st.delete_recheck_deadline = None;
            st.active = None;
            st.ui.hide();
            stat_dismissed = !is_test;
        } else if cmd_only && keycode == KEYCODE_V {
            // Pasting into empty composer: hide immediately
            st.ui.hide();
            st.active = None;
        } else if is_noop_on_empty_composer(keycode, flags, accept_key) {
            // Keep ghost prompt visible if user taps Backspace/Left/Return on an already-empty box
        } else if (flags & (K_CG_EVENT_FLAG_MASK_COMMAND | K_CG_EVENT_FLAG_MASK_CONTROL)) == 0 {
            st.ui.hide();
            st.active = None;
        }
    });

    if stat_cycled {
        std::thread::spawn(stats::record_cycled);
    }
    if stat_dismissed {
        std::thread::spawn(stats::record_dismissed);
    }

    if let Some(delay) = recheck_delay {
        schedule_refresh(delay);
    }

    if let Some((pid, text, and_send, first_accept)) = to_insert {
        if let Some(composer) = ax::inspect_composer(pid) {
            let ok = if and_send {
                ax::insert_and_submit(&composer, &text)
            } else {
                ax::insert_into_composer(&composer, &text)
            };
            daemon_log(&format!(
                "Accepted (inserted={}, sent={}): {:?}",
                ok, and_send, text
            ));
            if ok && first_accept {
                let recorded = text.clone();
                std::thread::spawn(move || stats::record_accepted(&recorded, and_send));
            }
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
    let mut newly_shown = false;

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
            sync_menubar(mtm, st);
        }

        if st.user_config.paused {
            st.ui.hide();
            st.active = None;
            st.delete_recheck_deadline = None;
            return;
        }

        if let Some(until) = st.suppress_until {
            let now = Instant::now();
            if now < until {
                st.ui.hide();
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
            st.ui.hide();
            st.active = None;
            st.delete_recheck_deadline = None;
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
            if !composer.is_empty {
                if let Some(deadline) = st.delete_recheck_deadline {
                    if Instant::now() < deadline {
                        let timer = unsafe {
                            NSTimer::scheduledTimerWithTimeInterval_target_selector_userInfo_repeats(
                                0.12,
                                &st.event_target,
                                objc2::sel!(onRefreshTimer:),
                                None,
                                false,
                            )
                        };
                        st.pending_timer = Some(timer);
                    } else {
                        st.delete_recheck_deadline = None;
                    }
                }
            }
            return;
        }

        st.delete_recheck_deadline = None;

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

        if entry.conversation_id != "test" && st.shown_batches.insert(key.clone()) {
            if st.shown_batches.len() > 256 {
                st.shown_batches.clear();
                st.shown_batches.insert(key.clone());
            }
            newly_shown = true;
        }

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
            is_test: entry.conversation_id == "test",
        });
    });

    if newly_shown {
        std::thread::spawn(stats::record_shown);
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
            daemon_log("wake detected; re-enabled event tap, reset AXObserver, scheduling worker pre-warm");
            crate::worker::request_wake_recycle();
            schedule_refresh(0.45);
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

        #[unsafe(method(onTogglePersonalize:))]
        fn on_toggle_personalize(&self, _sender: &NSMenuItem) {
            let mtm = MainThreadMarker::from(self);
            update_config_live(mtm, |cfg| cfg.personalize_style = !cfg.personalize_style);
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
            std::thread::spawn(|| match crate::update::check_latest_release() {
                Ok(rel) => {
                    let current = env!("CARGO_PKG_VERSION");
                    if crate::update::is_newer_version(current, &rel.tag_name) {
                        send_macos_notification(
                            "agy-ghost-prompt",
                            &format!(
                                "Update {} available (run `agy-ghost-prompt update`)",
                                rel.tag_name
                            ),
                        );
                        let _ = Command::new("/usr/bin/open").arg(&rel.html_url).spawn();
                    } else {
                        send_macos_notification(
                            "agy-ghost-prompt",
                            &format!("You are up to date (v{}).", current),
                        );
                    }
                }
                Err(e) => {
                    daemon_log(&format!("update check failed: {}", e));
                    send_macos_notification("agy-ghost-prompt", "Update check failed (offline?)");
                }
            });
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
    let initial_status_bar = if initial_cfg.show_menubar {
        Some(StatusBarUI::new(mtm, &target, initial_cfg.paused))
    } else {
        None
    };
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
            status_bar: initial_status_bar,
            ghost_state: initial_state,
            state_mtime: initial_mtime,
            user_config: initial_cfg,
            config_mtime: initial_cfg_mtime,
            ax_observer: initial_observer,
            last_ax_rearm_at: None,
            delete_recheck_deadline: None,
            suppress_until: None,
            last_window_title: String::new(),
            dismissed: HashSet::new(),
            shown_batches: HashSet::new(),
            accepted_batches: HashSet::new(),
            active: None,
            tap_port: tap,
            event_target: target,
            pending_timer: None,
        });
    });

    start_kqueue_watcher(main_rl, wakeup_src);
    crate::worker::start_worker_thread();

    daemon_log(&format!(
        "daemon started v{} [event-driven AXObserver+kqueue] (pid={}, dark_mode={})",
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
}
