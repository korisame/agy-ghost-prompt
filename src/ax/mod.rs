mod composer;
mod matchers;
mod sidebar;

pub use composer::{
    click_rect_center_and_restore, insert_and_submit, insert_and_submit_verified,
    insert_into_composer, insert_into_composer_verified, inspect_composer,
    wait_for_modifiers_release,
};
pub use sidebar::{switch_to_chat_detailed, toggle_sidebar};

use matchers::{extract_conversation_id_from_url, is_new_conversation_url};
use sidebar::{find_antigravity_web_area, window_best_title};
use objc2_app_kit::{NSApplicationActivationOptions, NSRunningApplication, NSWorkspace};
use std::ffi::{c_char, c_void, CStr, CString};
use std::ptr;
use std::time::{Duration, Instant};

pub const ANTIGRAVITY_BUNDLE_ID: &str = "com.google.antigravity";

pub(super) type CFTypeRef = *const c_void;
type CFStringRef = *const c_void;
type CFArrayRef = *const c_void;
type CFIndex = isize;
pub type AXUIElementRef = *const c_void;
pub type AXObserverRef = *mut c_void;
pub type AXObserverCallback =
    extern "C" fn(AXObserverRef, AXUIElementRef, CFStringRef, *mut c_void);
pub(super) type AXError = i32;
type CFRunLoopRef = *mut c_void;
type CFRunLoopSourceRef = *mut c_void;
type CGEventRef = *const c_void;
type CGEventSourceRef = *const c_void;

const K_CF_STRING_ENCODING_UTF8: u32 = 0x0800_0100;
const K_AX_VALUE_CGPOINT_TYPE: u32 = 1;
const K_AX_VALUE_CGSIZE_TYPE: u32 = 2;
pub(super) const K_AX_VALUE_CGRECT_TYPE: u32 = 3;
pub(super) const K_AX_VALUE_CFRANGE_TYPE: u32 = 4;
pub(super) const K_CG_HID_EVENT_TAP: u32 = 0;
pub(super) const K_CG_EVENT_SOURCE_STATE_PRIVATE: i32 = -1;
pub(super) const K_CG_EVENT_SOURCE_STATE_HID_SYSTEM_STATE: i32 = 1;
pub(super) const K_CG_EVENT_LEFT_MOUSE_DOWN: u32 = 1;
pub(super) const K_CG_EVENT_LEFT_MOUSE_UP: u32 = 2;
pub(super) const K_CG_MOUSE_BUTTON_LEFT: u32 = 0;
pub(super) const K_CG_MOD_MASK_ANY: u64 = (1 << 17) | (1 << 18) | (1 << 19) | (1 << 20); // Shift|Ctrl|Opt|Cmd
pub(super) const K_AX_ERROR_SUCCESS: AXError = 0;
const K_AX_ERROR_NOTIFICATION_ALREADY_REGISTERED: AXError = -25209;
const AX_MESSAGING_TIMEOUT_SECS: f32 = 0.5;
pub(super) const AX_WALK_BUDGET: Duration = Duration::from_millis(900);
pub(super) const AX_SWITCH_BUDGET: Duration = Duration::from_millis(1800);
pub(super) const K_CG_EVENT_SOURCE_USER_DATA: u32 = 42;
/// Magic tag placed in `kCGEventSourceUserData` on synthetic keystrokes so our CGEventTap
/// ignores its own injected Unicode/Return events without stalling or triggering refreshes.
pub const AGY_SYNTHETIC_EVENT_TAG: i64 = 0x4147_5947_4853_5401;

static GLOBAL_AX_TIMEOUT_INIT: std::sync::Once = std::sync::Once::new();

#[repr(C)]
#[derive(Debug, Default, Copy, Clone)]
pub(super) struct CGPoint {
    pub(super) x: f64,
    pub(super) y: f64,
}

#[repr(C)]
#[derive(Debug, Default, Copy, Clone)]
pub(super) struct CGSize {
    pub(super) width: f64,
    pub(super) height: f64,
}

#[repr(C)]
#[derive(Debug, Default, Copy, Clone)]
pub(super) struct CGRect {
    pub(super) origin: CGPoint,
    pub(super) size: CGSize,
}

#[repr(C)]
#[derive(Debug, Default, Copy, Clone)]
pub(super) struct CFRange {
    pub(super) location: isize,
    pub(super) length: isize,
}

#[link(name = "CoreFoundation", kind = "framework")]
extern "C" {
    pub(super) static kCFBooleanTrue: CFTypeRef;
    static kCFTypeDictionaryKeyCallBacks: c_void;
    static kCFTypeDictionaryValueCallBacks: c_void;
    fn CFDictionaryCreate(
        allocator: CFTypeRef,
        keys: *const CFTypeRef,
        values: *const CFTypeRef,
        num_values: CFIndex,
        key_callbacks: *const c_void,
        value_callbacks: *const c_void,
    ) -> CFTypeRef;
    fn CFDictionaryGetValue(dict: CFTypeRef, key: CFTypeRef) -> CFTypeRef;
    fn CFNumberGetValue(number: CFTypeRef, the_type: CFIndex, value_ptr: *mut c_void) -> bool;
    fn CFStringCreateWithCString(
        alloc: CFTypeRef,
        c_str: *const c_char,
        encoding: u32,
    ) -> CFStringRef;
    fn CFStringGetLength(the_string: CFStringRef) -> CFIndex;
    fn CFStringGetMaximumSizeForEncoding(length: CFIndex, encoding: u32) -> CFIndex;
    fn CFStringGetBytes(
        the_string: CFStringRef,
        range: CFRange,
        encoding: u32,
        loss_byte: u8,
        is_external_representation: bool,
        buffer: *mut u8,
        max_buf_len: CFIndex,
        used_buf_len: *mut CFIndex,
    ) -> CFIndex;
    fn CFStringGetCString(
        the_string: CFStringRef,
        buffer: *mut c_char,
        buffer_size: CFIndex,
        encoding: u32,
    ) -> bool;
    fn CFStringGetTypeID() -> usize;
    fn CFBooleanGetTypeID() -> usize;
    fn CFBooleanGetValue(boolean: CFTypeRef) -> bool;
    fn CFGetTypeID(cf: CFTypeRef) -> usize;
    fn CFArrayGetTypeID() -> usize;
    pub(super) fn CFArrayGetCount(the_array: CFArrayRef) -> CFIndex;
    pub(super) fn CFArrayGetValueAtIndex(the_array: CFArrayRef, idx: CFIndex) -> CFTypeRef;
    fn CFURLGetTypeID() -> usize;
    fn CFURLGetString(an_url: CFTypeRef) -> CFStringRef;
    pub(super) fn CFRelease(cf: CFTypeRef);
    pub(super) fn CFRetain(cf: CFTypeRef) -> CFTypeRef;
    static kCFRunLoopCommonModes: CFStringRef;
    fn CFRunLoopGetCurrent() -> CFRunLoopRef;
    fn CFRunLoopAddSource(rl: CFRunLoopRef, source: CFRunLoopSourceRef, mode: CFStringRef);
    fn CFRunLoopRemoveSource(rl: CFRunLoopRef, source: CFRunLoopSourceRef, mode: CFStringRef);
}

#[link(name = "ApplicationServices", kind = "framework")]
extern "C" {
    pub fn AXIsProcessTrusted() -> bool;
    fn AXIsProcessTrustedWithOptions(options: CFTypeRef) -> bool;
    fn AXUIElementCreateSystemWide() -> AXUIElementRef;
    fn AXUIElementCreateApplication(pid: i32) -> AXUIElementRef;
    fn AXUIElementSetMessagingTimeout(element: AXUIElementRef, timeout_in_seconds: f32) -> AXError;
    pub(super) fn AXUIElementSetAttributeValue(
        element: AXUIElementRef,
        attribute: CFStringRef,
        value: CFTypeRef,
    ) -> AXError;
    fn AXUIElementCopyAttributeValue(
        element: AXUIElementRef,
        attribute: CFStringRef,
        value: *mut CFTypeRef,
    ) -> AXError;
    pub(super) fn AXUIElementCopyParameterizedAttributeValue(
        element: AXUIElementRef,
        attribute: CFStringRef,
        parameter: CFTypeRef,
        result: *mut CFTypeRef,
    ) -> AXError;
    pub(super) fn AXUIElementPerformAction(element: AXUIElementRef, action: CFStringRef) -> AXError;
    pub(super) fn AXValueCreate(the_type: u32, value_ptr: *const c_void) -> CFTypeRef;
    pub(super) fn AXValueGetValue(value: CFTypeRef, the_type: u32, value_ptr: *mut c_void) -> bool;
    fn AXObserverCreate(
        application: i32,
        callback: AXObserverCallback,
        out_observer: *mut AXObserverRef,
    ) -> AXError;
    fn AXObserverAddNotification(
        observer: AXObserverRef,
        element: AXUIElementRef,
        notification: CFStringRef,
        refcon: *mut c_void,
    ) -> AXError;
    fn AXObserverGetRunLoopSource(observer: AXObserverRef) -> CFRunLoopSourceRef;
}

const K_CG_WINDOW_LIST_OPTION_ON_SCREEN_ONLY: u32 = 1 << 0;
const K_CG_WINDOW_LIST_EXCLUDE_DESKTOP_ELEMENTS: u32 = 1 << 4;
const K_CF_NUMBER_SINT32_TYPE: CFIndex = 3;

#[link(name = "CoreGraphics", kind = "framework")]
extern "C" {
    fn CGWindowListCopyWindowInfo(option: u32, relative_to_window: u32) -> CFArrayRef;
    pub(super) fn CGEventSourceCreate(state_id: i32) -> CGEventSourceRef;
    pub(super) fn CGEventSourceFlagsState(state_id: i32) -> u64;
    pub(super) fn CGEventCreate(source: CGEventSourceRef) -> CGEventRef;
    pub(super) fn CGEventGetLocation(event: CGEventRef) -> CGPoint;
    pub(super) fn CGEventCreateMouseEvent(
        source: CGEventSourceRef,
        mouse_type: u32,
        mouse_cursor_position: CGPoint,
        mouse_button: u32,
    ) -> CGEventRef;
    pub(super) fn CGWarpMouseCursorPosition(new_cursor_position: CGPoint) -> i32;
    pub(super) fn CGEventCreateKeyboardEvent(
        source: CGEventSourceRef,
        virtual_key: u16,
        key_down: bool,
    ) -> CGEventRef;
    pub(super) fn CGEventKeyboardSetUnicodeString(
        event: CGEventRef,
        string_length: usize,
        unicode_string: *const u16,
    );
    pub(super) fn CGEventSetFlags(event: CGEventRef, flags: u64);
    pub(super) fn CGEventSetIntegerValueField(event: CGEventRef, field: u32, value: i64);
    pub(super) fn CGEventPost(tap: u32, event: CGEventRef);
}

/// Sets a bounded process-wide Accessibility IPC messaging timeout (default macOS timeout is 6s)
/// so an unresponsive Electron/Chromium renderer can never stall AX queries for seconds per call.
pub fn ensure_global_ax_timeout() {
    GLOBAL_AX_TIMEOUT_INIT.call_once(|| unsafe {
        let sys = AXUIElementCreateSystemWide();
        if !sys.is_null() {
            let _ = AXUIElementSetMessagingTimeout(sys, AX_MESSAGING_TIMEOUT_SECS);
            CFRelease(sys);
        }
    });
}

pub(super) fn create_app_element(pid: i32) -> AXUIElementRef {
    ensure_global_ax_timeout();
    let app = unsafe { AXUIElementCreateApplication(pid) };
    if !app.is_null() {
        unsafe {
            let _ = AXUIElementSetMessagingTimeout(app, AX_MESSAGING_TIMEOUT_SECS);
        }
    }
    app
}

pub struct OwnedAX(pub(super) AXUIElementRef);

impl OwnedAX {
    fn retain(ptr: AXUIElementRef) -> Self {
        unsafe { CFRetain(ptr) };
        Self(ptr)
    }
    pub fn as_ptr(&self) -> AXUIElementRef {
        self.0
    }
}

impl Drop for OwnedAX {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe { CFRelease(self.0) };
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub struct Rect {
    pub x: f64,
    pub y: f64,
    pub w: f64,
    pub h: f64,
}

#[derive(Debug, Clone)]
pub struct ActiveWindowInfo {
    pub title: String,
    pub conversation_id: Option<String>,
    pub is_new_conversation: bool,
}


pub(super) fn cfstr(s: &str) -> CFStringRef {
    let cs = CString::new(s).unwrap();
    unsafe { CFStringCreateWithCString(ptr::null(), cs.as_ptr(), K_CF_STRING_ENCODING_UTF8) }
}

const CF_STRING_FAST_BUF_BYTES: usize = 8192;
const CF_STRING_MAX_BYTES: usize = 512 * 1024;

fn cf_to_string(v: CFTypeRef) -> Option<String> {
    if v.is_null() {
        return None;
    }
    unsafe {
        if CFGetTypeID(v) != CFStringGetTypeID() {
            return None;
        }
        let mut fast = [0u8; CF_STRING_FAST_BUF_BYTES];
        if CFStringGetCString(
            v,
            fast.as_mut_ptr() as *mut c_char,
            fast.len() as CFIndex,
            K_CF_STRING_ENCODING_UTF8,
        ) {
            let cstr = CStr::from_ptr(fast.as_ptr() as *const c_char);
            return Some(cstr.to_string_lossy().into_owned());
        }

        let len = CFStringGetLength(v);
        if len <= 0 {
            return Some(String::new());
        }
        let max_size = CFStringGetMaximumSizeForEncoding(len, K_CF_STRING_ENCODING_UTF8);
        if max_size > 0 && (max_size as usize) < CF_STRING_MAX_BYTES {
            let mut dyn_buf = vec![0u8; max_size as usize + 1];
            if CFStringGetCString(
                v,
                dyn_buf.as_mut_ptr() as *mut c_char,
                dyn_buf.len() as CFIndex,
                K_CF_STRING_ENCODING_UTF8,
            ) {
                let cstr = CStr::from_ptr(dyn_buf.as_ptr() as *const c_char);
                return Some(cstr.to_string_lossy().into_owned());
            }
        }

        let mut trunc_buf = vec![0u8; CF_STRING_MAX_BYTES];
        let mut used: CFIndex = 0;
        CFStringGetBytes(
            v,
            CFRange {
                location: 0,
                length: len,
            },
            K_CF_STRING_ENCODING_UTF8,
            b'?',
            false,
            trunc_buf.as_mut_ptr(),
            trunc_buf.len() as CFIndex,
            &mut used,
        );
        let n = (used.max(0) as usize).min(trunc_buf.len());
        Some(String::from_utf8_lossy(&trunc_buf[..n]).into_owned())
    }
}

pub(super) fn get_attr(el: AXUIElementRef, name: &str) -> Option<CFTypeRef> {
    let k = cfstr(name);
    let mut out: CFTypeRef = ptr::null();
    let err = unsafe { AXUIElementCopyAttributeValue(el, k, &mut out) };
    unsafe { CFRelease(k) };
    if err == 0 && !out.is_null() {
        Some(out)
    } else {
        None
    }
}

pub(super) fn get_str_attr(el: AXUIElementRef, name: &str) -> Option<String> {
    let v = get_attr(el, name)?;
    let s = cf_to_string(v);
    unsafe { CFRelease(v) };
    s
}

pub(super) fn get_url_attr(el: AXUIElementRef) -> Option<String> {
    let v = get_attr(el, "AXURL")?;
    let s = unsafe {
        let tid = CFGetTypeID(v);
        if tid == CFURLGetTypeID() {
            // CFURLGetString follows the Get Rule: do not CFRelease the returned CFStringRef.
            cf_to_string(CFURLGetString(v))
        } else if tid == CFStringGetTypeID() {
            cf_to_string(v)
        } else {
            None
        }
    };
    unsafe { CFRelease(v) };
    s
}

pub(super) fn get_str_list_attr(el: AXUIElementRef, name: &str) -> Vec<String> {
    let Some(arr) = get_attr(el, name) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    unsafe {
        if CFGetTypeID(arr) == CFArrayGetTypeID() {
            let n = CFArrayGetCount(arr).min(64);
            for i in 0..n {
                let item = CFArrayGetValueAtIndex(arr, i);
                if let Some(s) = cf_to_string(item) {
                    out.push(s);
                }
            }
        }
        CFRelease(arr);
    }
    out
}

pub(super) fn get_bool_attr(el: AXUIElementRef, name: &str) -> Option<bool> {
    let v = get_attr(el, name)?;
    let b = unsafe {
        if CFGetTypeID(v) == CFBooleanGetTypeID() {
            Some(CFBooleanGetValue(v))
        } else {
            None
        }
    };
    unsafe { CFRelease(v) };
    b
}

pub(super) fn get_rect(el: AXUIElementRef) -> Option<Rect> {
    let p_ref = get_attr(el, "AXPosition")?;
    let s_ref = get_attr(el, "AXSize")?;
    let mut pt = CGPoint::default();
    let mut sz = CGSize::default();
    let ok1 = unsafe {
        AXValueGetValue(
            p_ref,
            K_AX_VALUE_CGPOINT_TYPE,
            &mut pt as *mut _ as *mut c_void,
        )
    };
    let ok2 = unsafe {
        AXValueGetValue(
            s_ref,
            K_AX_VALUE_CGSIZE_TYPE,
            &mut sz as *mut _ as *mut c_void,
        )
    };
    unsafe {
        CFRelease(p_ref);
        CFRelease(s_ref);
    }
    if ok1 && ok2 && sz.width > 10.0 && sz.height > 10.0 {
        Some(Rect {
            x: pt.x,
            y: pt.y,
            w: sz.width,
            h: sz.height,
        })
    } else {
        None
    }
}

pub fn is_trusted() -> bool {
    unsafe { AXIsProcessTrusted() }
}

pub fn prompt_accessibility_if_untrusted() -> bool {
    if unsafe { AXIsProcessTrusted() } {
        return true;
    }
    let key = cfstr("AXTrustedCheckOptionPrompt");
    let keys = [key as CFTypeRef];
    let vals = [unsafe { kCFBooleanTrue }];
    let dict = unsafe {
        CFDictionaryCreate(
            ptr::null(),
            keys.as_ptr(),
            vals.as_ptr(),
            1,
            &kCFTypeDictionaryKeyCallBacks,
            &kCFTypeDictionaryValueCallBacks,
        )
    };
    let trusted = unsafe { AXIsProcessTrustedWithOptions(dict) };
    unsafe {
        if !dict.is_null() {
            CFRelease(dict);
        }
        CFRelease(key);
    }
    trusted
}

/// Verifies that `pid` owns the topmost normal (layer 0) on-screen window on the active Space.
/// Prevents the overlay from ever floating over another Space or app during Space switches.
pub fn is_topmost_on_screen_window(pid: i32) -> bool {
    let list = unsafe {
        CGWindowListCopyWindowInfo(
            K_CG_WINDOW_LIST_OPTION_ON_SCREEN_ONLY | K_CG_WINDOW_LIST_EXCLUDE_DESKTOP_ELEMENTS,
            0,
        )
    };
    if list.is_null() {
        return false;
    }

    let k_layer = cfstr("kCGWindowLayer");
    let k_owner = cfstr("kCGWindowOwnerPID");
    let my_pid = std::process::id() as i32;
    let count = unsafe { CFArrayGetCount(list) };
    let mut matched = false;

    for i in 0..count {
        let dict = unsafe { CFArrayGetValueAtIndex(list, i) };
        if dict.is_null() {
            continue;
        }
        let layer_ref = unsafe { CFDictionaryGetValue(dict, k_layer) };
        let owner_ref = unsafe { CFDictionaryGetValue(dict, k_owner) };
        if layer_ref.is_null() || owner_ref.is_null() {
            continue;
        }
        let mut layer: i32 = -1;
        let mut owner: i32 = -1;
        unsafe {
            CFNumberGetValue(layer_ref, K_CF_NUMBER_SINT32_TYPE, &mut layer as *mut _ as *mut c_void);
            CFNumberGetValue(owner_ref, K_CF_NUMBER_SINT32_TYPE, &mut owner as *mut _ as *mut c_void);
        }
        if owner == my_pid || layer != 0 {
            continue;
        }
        matched = owner == pid;
        break;
    }

    unsafe {
        CFRelease(k_layer);
        CFRelease(k_owner);
        CFRelease(list);
    }
    matched
}

pub fn frontmost_antigravity_pid() -> Option<i32> {
    let ws = NSWorkspace::sharedWorkspace();
    let app = ws.frontmostApplication()?;
    let bid = app.bundleIdentifier()?;
    if bid.to_string() == ANTIGRAVITY_BUNDLE_ID {
        Some(app.processIdentifier())
    } else {
        None
    }
}

pub fn any_antigravity_pid() -> Option<i32> {
    let ws = NSWorkspace::sharedWorkspace();
    let apps = ws.runningApplications();
    for app in apps.iter() {
        if let Some(bid) = app.bundleIdentifier() {
            if bid.to_string() == ANTIGRAVITY_BUNDLE_ID {
                return Some(app.processIdentifier());
            }
        }
    }
    None
}

/// Brings Antigravity to the foreground cleanly using AppKit.
#[allow(deprecated)]
pub fn activate_antigravity(pid: i32) -> bool {
    let Some(app) = NSRunningApplication::runningApplicationWithProcessIdentifier(pid) else {
        return false;
    };
    app.activateWithOptions(NSApplicationActivationOptions::ActivateIgnoringOtherApps)
}

pub struct OwnedAXObserver {
    pub pid: i32,
    pub registered_count: usize,
    pub total_count: usize,
    observer: AXObserverRef,
    app_el: AXUIElementRef,
}

impl Drop for OwnedAXObserver {
    fn drop(&mut self) {
        unsafe {
            if !self.observer.is_null() {
                let src = AXObserverGetRunLoopSource(self.observer);
                if !src.is_null() {
                    CFRunLoopRemoveSource(CFRunLoopGetCurrent(), src, kCFRunLoopCommonModes);
                }
                CFRelease(self.observer as CFTypeRef);
            }
            if !self.app_el.is_null() {
                CFRelease(self.app_el);
            }
        }
    }
}

/// Attaches a native macOS AXObserver to Antigravity's application element on the current CFRunLoop.
/// Delivers zero-polling notifications on focus, title, value, selection, move, and resize changes.
/// Returns `None` if Antigravity's AX server is not ready yet (e.g. cold launch after reboot)
/// so callers never cache a dead observer with zero active subscriptions.
pub fn attach_ax_observer(pid: i32, callback: AXObserverCallback) -> Option<OwnedAXObserver> {
    let _ = enable_manual_accessibility(pid);
    let mut observer: AXObserverRef = ptr::null_mut();
    let err = unsafe { AXObserverCreate(pid, callback, &mut observer) };
    if err != K_AX_ERROR_SUCCESS || observer.is_null() {
        return None;
    }

    let app_el = create_app_element(pid);
    if app_el.is_null() {
        unsafe { CFRelease(observer as CFTypeRef) };
        return None;
    }

    const NOTIFICATIONS: &[&str] = &[
        "AXFocusedUIElementChanged",
        "AXFocusedWindowChanged",
        "AXMainWindowChanged",
        "AXTitleChanged",
        "AXWindowMoved",
        "AXWindowResized",
        "AXValueChanged",
        "AXSelectedTextChanged",
        "AXLayoutChanged",
        "AXUIElementDestroyed",
    ];

    let mut registered = 0usize;
    let mut focused_ok = false;
    let mut title_ok = false;

    for &notif in NOTIFICATIONS {
        let k = cfstr(notif);
        let add_err = unsafe {
            let e = AXObserverAddNotification(observer, app_el, k, ptr::null_mut());
            CFRelease(k);
            e
        };
        if add_err == K_AX_ERROR_SUCCESS || add_err == K_AX_ERROR_NOTIFICATION_ALREADY_REGISTERED {
            registered += 1;
            if notif == "AXFocusedUIElementChanged" {
                focused_ok = true;
            } else if notif == "AXTitleChanged" {
                title_ok = true;
            }
        }
    }

    if registered == 0 || !focused_ok || !title_ok {
        unsafe {
            CFRelease(app_el);
            CFRelease(observer as CFTypeRef);
        }
        return None;
    }

    unsafe {
        let src = AXObserverGetRunLoopSource(observer);
        if !src.is_null() {
            CFRunLoopAddSource(CFRunLoopGetCurrent(), src, kCFRunLoopCommonModes);
        }
    }

    Some(OwnedAXObserver {
        pid,
        registered_count: registered,
        total_count: NOTIFICATIONS.len(),
        observer,
        app_el,
    })
}

pub fn enable_manual_accessibility(pid: i32) -> bool {
    let app = create_app_element(pid);
    if app.is_null() {
        return false;
    }
    let k = cfstr("AXManualAccessibility");
    let err = unsafe {
        let e = AXUIElementSetAttributeValue(app, k, kCFBooleanTrue);
        CFRelease(k);
        CFRelease(app);
        e
    };
    err == K_AX_ERROR_SUCCESS
}

pub fn get_active_window_info() -> Option<ActiveWindowInfo> {
    let pid = frontmost_antigravity_pid().or_else(any_antigravity_pid)?;
    let app = create_app_element(pid);
    if app.is_null() {
        return None;
    }
    let k = cfstr("AXManualAccessibility");
    unsafe {
        AXUIElementSetAttributeValue(app, k, kCFBooleanTrue);
        CFRelease(k);
    }

    let deadline = Instant::now() + AX_WALK_BUDGET;
    let info = if let Some(win) = get_attr(app, "AXFocusedWindow") {
        let mut wv = 0usize;
        let main_web = find_antigravity_web_area(win, 0, &mut wv, deadline);
        let web_url = main_web.as_ref().and_then(|mw| get_url_attr(mw.as_ptr()));
        let title = window_best_title(win, main_web.as_ref()).unwrap_or_default();
        let conversation_id = web_url.as_deref().and_then(extract_conversation_id_from_url);
        let is_new_conversation = web_url.as_deref().is_some_and(is_new_conversation_url);
        unsafe { CFRelease(win) };
        Some(ActiveWindowInfo {
            title,
            conversation_id,
            is_new_conversation,
        })
    } else if let Some(wins) = get_attr(app, "AXWindows") {
        let info = if unsafe { CFArrayGetCount(wins) } > 0 {
            let w = unsafe { CFArrayGetValueAtIndex(wins, 0) };
            let mut wv = 0usize;
            let main_web = find_antigravity_web_area(w, 0, &mut wv, deadline);
            let web_url = main_web.as_ref().and_then(|mw| get_url_attr(mw.as_ptr()));
            let title = window_best_title(w, main_web.as_ref()).unwrap_or_default();
            let conversation_id = web_url.as_deref().and_then(extract_conversation_id_from_url);
            let is_new_conversation = web_url.as_deref().is_some_and(is_new_conversation_url);
            Some(ActiveWindowInfo {
                title,
                conversation_id,
                is_new_conversation,
            })
        } else {
            None
        };
        unsafe { CFRelease(wins) };
        info
    } else {
        None
    };

    unsafe { CFRelease(app) };
    info
}

pub fn get_active_window_title() -> Option<String> {
    get_active_window_info().and_then(|i| (!i.title.is_empty()).then_some(i.title))
}


#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cf_to_string_handles_strings_above_8kb_and_huge_strings() {
        let medium = "a".repeat(16_384);
        let cf_med = cfstr(&medium);
        assert!(!cf_med.is_null());
        let got_med = cf_to_string(cf_med);
        unsafe { CFRelease(cf_med) };
        assert_eq!(got_med.as_deref(), Some(medium.as_str()));

        let huge = "b".repeat(600_000);
        let cf_huge = cfstr(&huge);
        assert!(!cf_huge.is_null());
        let got_huge = cf_to_string(cf_huge).expect("huge CFString must not return None");
        unsafe { CFRelease(cf_huge) };
        assert!(got_huge.len() >= CF_STRING_MAX_BYTES - 4);
        assert!(got_huge.len() <= CF_STRING_MAX_BYTES);
        assert!(got_huge.bytes().all(|b| b == b'b'));
    }
}
