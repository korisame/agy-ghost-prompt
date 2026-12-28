use crate::state::{normalize_title, titles_match, titles_match_window};
use objc2_app_kit::{NSApplicationActivationOptions, NSRunningApplication, NSWorkspace};
use std::ffi::{c_char, c_void, CStr, CString};
use std::ptr;
use std::time::{Duration, Instant};

pub const ANTIGRAVITY_BUNDLE_ID: &str = "com.google.antigravity";

type CFTypeRef = *const c_void;
type CFStringRef = *const c_void;
type CFArrayRef = *const c_void;
type CFIndex = isize;
pub type AXUIElementRef = *const c_void;
pub type AXObserverRef = *mut c_void;
pub type AXObserverCallback =
    extern "C" fn(AXObserverRef, AXUIElementRef, CFStringRef, *mut c_void);
type AXError = i32;
type CFRunLoopRef = *mut c_void;
type CFRunLoopSourceRef = *mut c_void;
type CGEventRef = *const c_void;
type CGEventSourceRef = *const c_void;

const K_CF_STRING_ENCODING_UTF8: u32 = 0x0800_0100;
const K_AX_VALUE_CGPOINT_TYPE: u32 = 1;
const K_AX_VALUE_CGSIZE_TYPE: u32 = 2;
const K_AX_VALUE_CGRECT_TYPE: u32 = 3;
const K_AX_VALUE_CFRANGE_TYPE: u32 = 4;
const K_CG_HID_EVENT_TAP: u32 = 0;
const K_CG_EVENT_SOURCE_STATE_PRIVATE: i32 = -1;
const K_CG_EVENT_SOURCE_STATE_HID_SYSTEM_STATE: i32 = 1;
const K_CG_EVENT_LEFT_MOUSE_DOWN: u32 = 1;
const K_CG_EVENT_LEFT_MOUSE_UP: u32 = 2;
const K_CG_MOUSE_BUTTON_LEFT: u32 = 0;
const K_CG_MOD_MASK_ANY: u64 = (1 << 17) | (1 << 18) | (1 << 19) | (1 << 20); // Shift|Ctrl|Opt|Cmd
const K_AX_ERROR_SUCCESS: AXError = 0;
const K_AX_ERROR_NOTIFICATION_ALREADY_REGISTERED: AXError = -25209;
const AX_MESSAGING_TIMEOUT_SECS: f32 = 0.5;
const AX_WALK_BUDGET: Duration = Duration::from_millis(900);
const AX_SWITCH_BUDGET: Duration = Duration::from_millis(1800);
const K_CG_EVENT_SOURCE_USER_DATA: u32 = 42;
/// Magic tag placed in `kCGEventSourceUserData` on synthetic keystrokes so our CGEventTap
/// ignores its own injected Unicode/Return events without stalling or triggering refreshes.
pub const AGY_SYNTHETIC_EVENT_TAG: i64 = 0x4147_5947_4853_5401;

static GLOBAL_AX_TIMEOUT_INIT: std::sync::Once = std::sync::Once::new();

#[repr(C)]
#[derive(Debug, Default, Copy, Clone)]
struct CGPoint {
    x: f64,
    y: f64,
}

#[repr(C)]
#[derive(Debug, Default, Copy, Clone)]
struct CGSize {
    width: f64,
    height: f64,
}

#[repr(C)]
#[derive(Debug, Default, Copy, Clone)]
struct CGRect {
    origin: CGPoint,
    size: CGSize,
}

#[repr(C)]
#[derive(Debug, Default, Copy, Clone)]
struct CFRange {
    location: isize,
    length: isize,
}

#[link(name = "CoreFoundation", kind = "framework")]
extern "C" {
    static kCFBooleanTrue: CFTypeRef;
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
    fn CFArrayGetCount(the_array: CFArrayRef) -> CFIndex;
    fn CFArrayGetValueAtIndex(the_array: CFArrayRef, idx: CFIndex) -> CFTypeRef;
    fn CFURLGetTypeID() -> usize;
    fn CFURLGetString(an_url: CFTypeRef) -> CFStringRef;
    fn CFRelease(cf: CFTypeRef);
    fn CFRetain(cf: CFTypeRef) -> CFTypeRef;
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
    fn AXUIElementSetAttributeValue(
        element: AXUIElementRef,
        attribute: CFStringRef,
        value: CFTypeRef,
    ) -> AXError;
    fn AXUIElementCopyAttributeValue(
        element: AXUIElementRef,
        attribute: CFStringRef,
        value: *mut CFTypeRef,
    ) -> AXError;
    fn AXUIElementCopyParameterizedAttributeValue(
        element: AXUIElementRef,
        attribute: CFStringRef,
        parameter: CFTypeRef,
        result: *mut CFTypeRef,
    ) -> AXError;
    fn AXUIElementPerformAction(element: AXUIElementRef, action: CFStringRef) -> AXError;
    fn AXValueCreate(the_type: u32, value_ptr: *const c_void) -> CFTypeRef;
    fn AXValueGetValue(value: CFTypeRef, the_type: u32, value_ptr: *mut c_void) -> bool;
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
    fn CGEventSourceCreate(state_id: i32) -> CGEventSourceRef;
    fn CGEventSourceFlagsState(state_id: i32) -> u64;
    fn CGEventCreate(source: CGEventSourceRef) -> CGEventRef;
    fn CGEventGetLocation(event: CGEventRef) -> CGPoint;
    fn CGEventCreateMouseEvent(
        source: CGEventSourceRef,
        mouse_type: u32,
        mouse_cursor_position: CGPoint,
        mouse_button: u32,
    ) -> CGEventRef;
    fn CGWarpMouseCursorPosition(new_cursor_position: CGPoint) -> i32;
    fn CGEventCreateKeyboardEvent(
        source: CGEventSourceRef,
        virtual_key: u16,
        key_down: bool,
    ) -> CGEventRef;
    fn CGEventKeyboardSetUnicodeString(
        event: CGEventRef,
        string_length: usize,
        unicode_string: *const u16,
    );
    fn CGEventSetFlags(event: CGEventRef, flags: u64);
    fn CGEventSetIntegerValueField(event: CGEventRef, field: u32, value: i64);
    fn CGEventPost(tap: u32, event: CGEventRef);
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

fn create_app_element(pid: i32) -> AXUIElementRef {
    ensure_global_ax_timeout();
    let app = unsafe { AXUIElementCreateApplication(pid) };
    if !app.is_null() {
        unsafe {
            let _ = AXUIElementSetMessagingTimeout(app, AX_MESSAGING_TIMEOUT_SECS);
        }
    }
    app
}

pub struct OwnedAX(AXUIElementRef);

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

pub struct ComposerInfo {
    pub window_title: String,
    pub conversation_id: Option<String>,
    pub is_new_conversation: bool,
    pub rect: Rect,
    pub live_text: String,
    pub is_empty: bool,
    pub caret_at_end: bool,
    /// Exact screen X pixel where typed single-line text ends (for inline Fish-shell completion).
    pub text_end_x: Option<f64>,
    pub is_focused: bool,
    /// True if another text field / menu inside Antigravity currently holds keyboard focus
    pub other_input_focused: bool,
    /// True if the active chat's toolbar currently shows a Cancel button (agent is running)
    pub is_agent_running: bool,
    pub element: OwnedAX,
}

fn cfstr(s: &str) -> CFStringRef {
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

fn get_attr(el: AXUIElementRef, name: &str) -> Option<CFTypeRef> {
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

fn get_str_attr(el: AXUIElementRef, name: &str) -> Option<String> {
    let v = get_attr(el, name)?;
    let s = cf_to_string(v);
    unsafe { CFRelease(v) };
    s
}

fn get_url_attr(el: AXUIElementRef) -> Option<String> {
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

fn get_str_list_attr(el: AXUIElementRef, name: &str) -> Vec<String> {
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

fn get_bool_attr(el: AXUIElementRef, name: &str) -> Option<bool> {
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

fn get_rect(el: AXUIElementRef) -> Option<Rect> {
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SwitchMethod {
    RaisedWindow,
    Sidebar,
    SidebarExpanded,
}

#[derive(Debug, Clone)]
pub struct SwitchResult {
    pub switched: bool,
    pub method: Option<SwitchMethod>,
    pub detail: String,
    pub expanded_sidebar_pid: Option<i32>,
    pub link_rect: Option<Rect>,
}

fn is_antigravity_shell_url(url: &str) -> bool {
    let u = url.trim();
    if u.len() < "http://localhost:".len() {
        return false;
    }
    let lower = u.to_ascii_lowercase();
    lower.starts_with("http://127.0.0.1:") || lower.starts_with("http://localhost:")
}

fn url_path(url: &str) -> Option<&str> {
    let u = url.trim();
    let without_query = u.split(['?', '#']).next().unwrap_or(u);
    let after_scheme = without_query.split("://").nth(1)?;
    match after_scheme.find('/') {
        Some(idx) => Some(&after_scheme[idx..]),
        None => Some("/"),
    }
}

fn extract_conversation_id_from_url(url: &str) -> Option<String> {
    if !is_antigravity_shell_url(url) {
        return None;
    }
    let path = url_path(url)?;
    let rest = path.strip_prefix("/c/")?;
    let id = rest.trim_end_matches('/');
    if id.len() >= 8
        && !id.contains('/')
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    {
        Some(id.to_string())
    } else {
        None
    }
}

fn is_new_conversation_url(url: &str) -> bool {
    if !is_antigravity_shell_url(url) {
        return false;
    }
    matches!(url_path(url), Some("") | Some("/"))
}

fn is_antigravity_web_area(url: Option<&str>, title: &str) -> bool {
    if let Some(u) = url {
        let trimmed = u.trim();
        if !trimmed.is_empty() {
            return is_antigravity_shell_url(trimmed);
        }
    }
    is_antigravity_web_area_title(title)
}

fn is_antigravity_web_area_title(title: &str) -> bool {
    let t = title.trim();
    if t.is_empty() {
        return false;
    }
    t.eq_ignore_ascii_case("antigravity")
        || t.to_ascii_lowercase().ends_with(" - antigravity")
}

fn is_composer_description(desc: &str) -> bool {
    let d = desc.trim().to_lowercase();
    matches!(
        d.as_str(),
        "message input"
            | "input del messaggio"
            | "campo messaggio"
            | "saisie de message"
            | "nachrichteneingabe"
            | "entrada de mensaje"
            | "entrada de mensagem"
            | "メッセージ入力"
            | "消息输入"
            | "메시지 입력"
            | "chat input"
            | "prompt input"
    )
}

fn is_composer_dom_classes(classes: &[String]) -> bool {
    let has_cursor_text = classes.iter().any(|c| c.trim() == "cursor-text");
    let has_lexical_marker = classes.iter().any(|c| {
        let t = c.trim();
        t.contains("unicode-bidi:plaintext") || t.contains("max-h-[300px]")
    });
    has_cursor_text && has_lexical_marker
}

fn is_composer_textarea(el: AXUIElementRef, desc: &str) -> bool {
    is_composer_description(desc) || is_composer_dom_classes(&get_str_list_attr(el, "AXDOMClassList"))
}

fn is_sidebar_landmark(desc: &str) -> bool {
    let d = desc.trim().to_lowercase();
    matches!(
        d.as_str(),
        "sidebar"
            | "barra laterale"
            | "barre latérale"
            | "seitenleiste"
            | "barra lateral"
            | "サイドバー"
            | "侧边栏"
            | "사이드바"
    )
}

fn is_toggle_sidebar_button(desc: &str) -> bool {
    let d = desc.trim().to_lowercase();
    matches!(
        d.as_str(),
        "toggle sidebar"
            | "show sidebar"
            | "open sidebar"
            | "attiva/disattiva barra laterale"
            | "mostra barra laterale"
            | "apri barra laterale"
            | "afficher/masquer la barre latérale"
            | "seitenleiste umschalten"
            | "alternar barra lateral"
    )
}

fn is_cancel_generation_button_match(dom_classes: &[String], desc: &str) -> bool {
    if dom_classes.iter().any(|c| c.trim() == "agy-stop-button") {
        return true;
    }
    is_cancel_generation_button(desc)
}

fn is_cancel_generation_button(desc: &str) -> bool {
    let trimmed = desc.trim();
    if trimmed.is_empty() {
        return false;
    }
    let low = trimmed.to_lowercase();
    if low.contains("fino a questo punto") || low.contains("undo") || low.contains("revert") {
        return false;
    }
    trimmed.contains("(⌃C)")
        || trimmed.contains("(^C)")
        || low == "cancel"
        || low.starts_with("cancel (")
        || low == "annulla"
        || low.starts_with("annulla (")
        || low == "annuler"
        || low.starts_with("annuler (")
        || low == "abbrechen"
        || low.starts_with("abbrechen (")
        || low == "cancelar"
        || low.starts_with("cancelar (")
        || low == "stop generating"
        || low == "interrompi"
        || low.starts_with("interrompi (")
        || low.starts_with("キャンセル")
        || low.starts_with("取消")
        || low.starts_with("취소")
}

fn is_ignored_sidebar_button(label: &str) -> bool {
    let l = label.trim().to_lowercase();
    l.is_empty()
        || l == "archive conversation"
        || l.starts_with("archive ")
        || l.starts_with("delete ")
        || l.starts_with("unpin ")
        || l.starts_with("pin ")
        || l == "new conversation"
        || l == "toggle sidebar"
        || l == "archivia conversazione"
        || l.starts_with("archivia ")
        || l.starts_with("elimina ")
        || l.starts_with("rimuovi ")
        || l.starts_with("fissa ")
        || l.starts_with("stacca ")
        || l == "nuova conversazione"
        || l == "attiva/disattiva barra laterale"
        || l == "comprimi plugin"
        || l == "automazioni"
        || l == "fissati"
        || l == "inattivo"
        || l == "impostazioni"
        || l == "plugin"
}

fn is_non_sidebar_landmark(desc: &str) -> bool {
    let d = desc.trim().to_lowercase();
    matches!(
        d.as_str(),
        "breadcrumb"
            | "conversation turns"
            | "turni della conversazione"
            | "tours de conversation"
            | "gesprächsrunden"
            | "turnos de la conversación"
            | "turnos da conversa"
    )
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SidebarNavMatch {
    Preferred,
    Fallback,
    Ignore,
}

fn classify_sidebar_nav(dom_classes: &[String], desc: &str, rect: Option<Rect>) -> SidebarNavMatch {
    if dom_classes.iter().any(|c| c.trim() == "bg-sidebar") {
        return SidebarNavMatch::Preferred;
    }
    if dom_classes.iter().any(|c| {
        let t = c.trim();
        t == "group/rail" || t == "pointer-events-none"
    }) {
        return SidebarNavMatch::Ignore;
    }
    if is_sidebar_landmark(desc) {
        return SidebarNavMatch::Preferred;
    }
    if is_non_sidebar_landmark(desc) {
        return SidebarNavMatch::Ignore;
    }
    if rect.is_some_and(|r| r.w < 120.0 || r.h < 120.0) {
        return SidebarNavMatch::Ignore;
    }
    SidebarNavMatch::Fallback
}

fn is_top_left_sidebar_toggle_candidate(
    dom_classes: &[String],
    btn_rect: Rect,
    win_rect: Rect,
) -> bool {
    let has_icon_lg = dom_classes.iter().any(|c| c.trim() == "agy-button-icon-lg");
    if !has_icon_lg {
        return false;
    }
    btn_rect.w >= 16.0
        && btn_rect.w <= 44.0
        && btn_rect.h >= 16.0
        && btn_rect.h <= 44.0
        && btn_rect.y >= win_rect.y
        && btn_rect.y <= win_rect.y + 64.0
        && btn_rect.x >= win_rect.x + 60.0
        && btn_rect.x <= win_rect.x + 150.0
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SidebarLinkMatch {
    ExactConversationId,
    TitleMatch,
    Skip,
}

fn classify_sidebar_candidate(
    role: &str,
    url: Option<&str>,
    dom_classes: &[String],
    candidate_label: &str,
    target_conv_id: Option<&str>,
    target_norm: &str,
) -> SidebarLinkMatch {
    if role != "AXLink" && role != "AXButton" {
        return SidebarLinkMatch::Skip;
    }
    if role == "AXLink" {
        if let Some(u) = url {
            if let Some(cid) = extract_conversation_id_from_url(u) {
                if target_conv_id.is_some_and(|t| !t.is_empty() && t == cid) {
                    return SidebarLinkMatch::ExactConversationId;
                }
            } else if is_antigravity_shell_url(u) {
                return SidebarLinkMatch::Skip;
            }
        }
    }
    if role == "AXButton"
        && dom_classes.iter().any(|c| {
            matches!(
                c.trim(),
                "agy-button-icon" | "agy-button-icon-sm" | "agy-button-icon-lg"
            )
        })
    {
        return SidebarLinkMatch::Skip;
    }
    if !target_norm.is_empty()
        && !is_ignored_sidebar_button(candidate_label)
        && sidebar_title_matches(candidate_label, target_norm)
    {
        return SidebarLinkMatch::TitleMatch;
    }
    SidebarLinkMatch::Skip
}

/// Locates Antigravity's main shell `AXWebArea` inside `win`, skipping embedded third-party
/// browser preview `AXWebArea`s (whose DOM trees otherwise shadow Antigravity's sidebar and inputs).
fn find_antigravity_web_area(
    el: AXUIElementRef,
    depth: usize,
    visited: &mut usize,
    deadline: Instant,
) -> Option<OwnedAX> {
    if depth > 20 || *visited > 600 || Instant::now() >= deadline {
        return None;
    }
    *visited += 1;
    let role = get_str_attr(el, "AXRole").unwrap_or_default();
    if role == "AXWebArea" {
        let url = get_url_attr(el);
        let title = get_str_attr(el, "AXTitle").unwrap_or_default();
        if is_antigravity_web_area(url.as_deref(), &title) {
            return Some(OwnedAX::retain(el));
        }
        // Never descend into foreign browser preview webviews or data: preload frames
        return None;
    }
    if let Some(ch) = get_attr(el, "AXChildren") {
        let n = unsafe { CFArrayGetCount(ch) }.min(50);
        for i in (0..n).rev() {
            if Instant::now() >= deadline {
                break;
            }
            let c = unsafe { CFArrayGetValueAtIndex(ch, i) };
            if !c.is_null() {
                unsafe { CFRetain(c) };
                let found = find_antigravity_web_area(c, depth + 1, visited, deadline);
                unsafe { CFRelease(c) };
                if found.is_some() {
                    unsafe { CFRelease(ch) };
                    return found;
                }
            }
        }
        unsafe { CFRelease(ch) };
    }
    None
}

/// Returns the best available title for an Antigravity window, preferring the main shell
/// `AXWebArea`'s untruncated title over the truncated macOS titlebar `AXTitle`.
fn window_best_title(win: AXUIElementRef, main_web: Option<&OwnedAX>) -> Option<String> {
    if let Some(mw) = main_web {
        if let Some(t) = get_str_attr(mw.as_ptr(), "AXTitle") {
            if is_antigravity_web_area_title(&t) {
                return Some(t);
            }
        }
    }
    get_str_attr(win, "AXTitle")
}

fn collect_app_windows(app: AXUIElementRef) -> Vec<OwnedAX> {
    let mut out = Vec::new();
    if let Some(focused) = get_attr(app, "AXFocusedWindow") {
        out.push(OwnedAX(focused));
    }
    if let Some(wins) = get_attr(app, "AXWindows") {
        let n = unsafe { CFArrayGetCount(wins) };
        for i in 0..n {
            let w = unsafe { CFArrayGetValueAtIndex(wins, i) };
            if w.is_null() {
                continue;
            }
            if !out.iter().any(|e| e.as_ptr() == w) {
                out.push(OwnedAX::retain(w));
            }
        }
        unsafe { CFRelease(wins) };
    }
    out
}

fn collect_sidebar_navs(
    el: AXUIElementRef,
    is_root: bool,
    depth: usize,
    visited: &mut usize,
    deadline: Instant,
    preferred: &mut Vec<OwnedAX>,
    fallback: &mut Vec<OwnedAX>,
) {
    if depth > 36 || *visited > 6000 || Instant::now() >= deadline {
        return;
    }
    *visited += 1;
    let role = get_str_attr(el, "AXRole").unwrap_or_default();
    if !is_root && role == "AXWebArea" {
        let url = get_url_attr(el);
        let title = get_str_attr(el, "AXTitle").unwrap_or_default();
        if (url.is_some() || !title.is_empty()) && !is_antigravity_web_area(url.as_deref(), &title)
        {
            return;
        }
    }
    if let Some(sub) = get_str_attr(el, "AXSubrole") {
        if sub == "AXLandmarkNavigation" {
            let dom_classes = get_str_list_attr(el, "AXDOMClassList");
            let desc = get_str_attr(el, "AXDescription").unwrap_or_default();
            let rect = get_rect(el);
            match classify_sidebar_nav(&dom_classes, &desc, rect) {
                SidebarNavMatch::Preferred => preferred.push(OwnedAX::retain(el)),
                SidebarNavMatch::Fallback => fallback.push(OwnedAX::retain(el)),
                SidebarNavMatch::Ignore => {}
            }
            return;
        }
    }
    if let Some(ch) = get_attr(el, "AXChildren") {
        let n = unsafe { CFArrayGetCount(ch) }.min(120);
        for i in 0..n {
            if Instant::now() >= deadline {
                break;
            }
            let c = unsafe { CFArrayGetValueAtIndex(ch, i) };
            if !c.is_null() {
                unsafe { CFRetain(c) };
                collect_sidebar_navs(c, false, depth + 1, visited, deadline, preferred, fallback);
                unsafe { CFRelease(c) };
                if !preferred.is_empty() {
                    unsafe { CFRelease(ch) };
                    return;
                }
            }
        }
        unsafe { CFRelease(ch) };
    }
}

fn find_toggle_sidebar_button_walk(
    el: AXUIElementRef,
    is_root: bool,
    win_rect: Option<Rect>,
    depth: usize,
    visited: &mut usize,
    deadline: Instant,
    fallback: &mut Option<(f64, OwnedAX)>,
) -> Option<OwnedAX> {
    if depth > 28 || *visited > 2000 || Instant::now() >= deadline {
        return None;
    }
    *visited += 1;
    let role = get_str_attr(el, "AXRole").unwrap_or_default();
    if !is_root && role == "AXWebArea" {
        let url = get_url_attr(el);
        let title = get_str_attr(el, "AXTitle").unwrap_or_default();
        if (url.is_some() || !title.is_empty()) && !is_antigravity_web_area(url.as_deref(), &title)
        {
            return None;
        }
    }
    if role == "AXButton" {
        let desc = get_str_attr(el, "AXDescription").unwrap_or_default();
        if is_toggle_sidebar_button(&desc) {
            return Some(OwnedAX::retain(el));
        }
        if let Some(wr) = win_rect {
            let dom_classes = get_str_list_attr(el, "AXDOMClassList");
            if dom_classes.iter().any(|c| c.trim() == "agy-button-icon-lg") {
                if let Some(br) = get_rect(el) {
                    if is_top_left_sidebar_toggle_candidate(&dom_classes, br, wr) {
                        let replace = fallback
                            .as_ref()
                            .map(|(best_x, _)| br.x < *best_x)
                            .unwrap_or(true);
                        if replace {
                            *fallback = Some((br.x, OwnedAX::retain(el)));
                        }
                    }
                }
            }
        }
    }
    if let Some(ch) = get_attr(el, "AXChildren") {
        let n = unsafe { CFArrayGetCount(ch) }.min(80);
        for i in 0..n {
            if Instant::now() >= deadline {
                break;
            }
            let c = unsafe { CFArrayGetValueAtIndex(ch, i) };
            if !c.is_null() {
                unsafe { CFRetain(c) };
                let found = find_toggle_sidebar_button_walk(
                    c,
                    false,
                    win_rect,
                    depth + 1,
                    visited,
                    deadline,
                    fallback,
                );
                unsafe { CFRelease(c) };
                if found.is_some() {
                    unsafe { CFRelease(ch) };
                    return found;
                }
            }
        }
        unsafe { CFRelease(ch) };
    }
    None
}

fn find_toggle_sidebar_button(
    el: AXUIElementRef,
    win_rect: Option<Rect>,
    visited: &mut usize,
    deadline: Instant,
) -> Option<OwnedAX> {
    let mut fallback: Option<(f64, OwnedAX)> = None;
    let exact =
        find_toggle_sidebar_button_walk(el, true, win_rect, 0, visited, deadline, &mut fallback);
    exact.or_else(|| fallback.map(|(_, el)| el))
}

fn sidebar_title_matches(candidate_raw: &str, target_norm: &str) -> bool {
    let cand_norm = normalize_title(candidate_raw);
    if cand_norm.is_empty() || target_norm.is_empty() {
        return false;
    }
    titles_match(&cand_norm, target_norm) || titles_match_window(target_norm, candidate_raw)
}

fn find_sidebar_chat_link_walk(
    el: AXUIElementRef,
    target_conv_id: Option<&str>,
    target_norm: &str,
    depth: usize,
    visited: &mut usize,
    deadline: Instant,
    title_fallback: &mut Option<OwnedAX>,
) -> Option<OwnedAX> {
    if depth > 20 || *visited > 4000 || Instant::now() >= deadline {
        return None;
    }
    *visited += 1;
    let role = get_str_attr(el, "AXRole").unwrap_or_default();
    if role == "AXLink" || role == "AXButton" {
        let url = if role == "AXLink" {
            get_url_attr(el)
        } else {
            None
        };
        let dom_classes = if role == "AXButton" {
            get_str_list_attr(el, "AXDOMClassList")
        } else {
            Vec::new()
        };
        let url_cid = url.as_deref().and_then(extract_conversation_id_from_url);
        let is_exact_url = target_conv_id.is_some_and(|t| !t.is_empty() && url_cid.as_deref() == Some(t));
        if is_exact_url {
            return Some(OwnedAX::retain(el));
        }
        let non_chat_link = role == "AXLink"
            && url
                .as_deref()
                .is_some_and(|u| is_antigravity_shell_url(u) && url_cid.is_none());
        let icon_button = role == "AXButton"
            && dom_classes.iter().any(|c| {
                matches!(
                    c.trim(),
                    "agy-button-icon" | "agy-button-icon-sm" | "agy-button-icon-lg"
                )
            });
        if !non_chat_link && !icon_button && title_fallback.is_none() && !target_norm.is_empty() {
            let desc = get_str_attr(el, "AXDescription").unwrap_or_default();
            let title = get_str_attr(el, "AXTitle").unwrap_or_default();
            let mut cand = if !desc.trim().is_empty() { desc } else { title };
            if cand.trim().is_empty() && role == "AXLink" {
                let mut tv = 0usize;
                collect_static_text(el, 0, &mut tv, deadline, &mut cand);
            }
            match classify_sidebar_candidate(
                &role,
                url.as_deref(),
                &dom_classes,
                &cand,
                target_conv_id,
                target_norm,
            ) {
                SidebarLinkMatch::ExactConversationId => return Some(OwnedAX::retain(el)),
                SidebarLinkMatch::TitleMatch => {
                    *title_fallback = Some(OwnedAX::retain(el));
                }
                SidebarLinkMatch::Skip => {}
            }
        }
    }
    if let Some(ch) = get_attr(el, "AXChildren") {
        let n = unsafe { CFArrayGetCount(ch) }.min(300);
        for i in 0..n {
            if Instant::now() >= deadline {
                break;
            }
            let c = unsafe { CFArrayGetValueAtIndex(ch, i) };
            if !c.is_null() {
                unsafe { CFRetain(c) };
                let found = find_sidebar_chat_link_walk(
                    c,
                    target_conv_id,
                    target_norm,
                    depth + 1,
                    visited,
                    deadline,
                    title_fallback,
                );
                unsafe { CFRelease(c) };
                if found.is_some() {
                    unsafe { CFRelease(ch) };
                    return found;
                }
            }
        }
        unsafe { CFRelease(ch) };
    }
    None
}

fn find_sidebar_chat_link(
    el: AXUIElementRef,
    target_conv_id: Option<&str>,
    target_norm: &str,
    visited: &mut usize,
    deadline: Instant,
) -> Option<OwnedAX> {
    let mut title_fallback: Option<OwnedAX> = None;
    let exact = find_sidebar_chat_link_walk(
        el,
        target_conv_id,
        target_norm,
        0,
        visited,
        deadline,
        &mut title_fallback,
    );
    exact.or(title_fallback)
}

fn press_sidebar_link(link: AXUIElementRef) -> (AXError, Option<Rect>) {
    let k_scroll = cfstr("AXScrollToVisible");
    unsafe {
        let _ = AXUIElementPerformAction(link, k_scroll);
        CFRelease(k_scroll);
    }
    std::thread::sleep(Duration::from_millis(18));
    let rect = get_rect(link).filter(|r| r.w > 12.0 && r.h > 8.0);
    let k_press = cfstr("AXPress");
    let rc = unsafe {
        let e = AXUIElementPerformAction(link, k_press);
        CFRelease(k_press);
        e
    };
    (rc, rect)
}

fn try_press_in_window_sidebar(
    root: AXUIElementRef,
    target_conv_id: Option<&str>,
    target_norm: &str,
    deadline: Instant,
) -> (Option<AXError>, Option<Rect>, usize, usize) {
    let mut visited = 0usize;
    let mut preferred = Vec::new();
    let mut fallback = Vec::new();
    collect_sidebar_navs(
        root,
        true,
        0,
        &mut visited,
        deadline,
        &mut preferred,
        &mut fallback,
    );
    let nav_count = preferred.len() + fallback.len();
    for nav_el in preferred.iter().chain(fallback.iter()) {
        if Instant::now() >= deadline {
            break;
        }
        let mut link_visited = 0usize;
        if let Some(link) = find_sidebar_chat_link(
            nav_el.as_ptr(),
            target_conv_id,
            target_norm,
            &mut link_visited,
            deadline,
        ) {
            let (rc, rect) = press_sidebar_link(link.as_ptr());
            return (Some(rc), rect, nav_count, link_visited);
        }
    }
    (None, None, nav_count, visited)
}

pub fn toggle_sidebar(pid: i32) -> bool {
    let app = create_app_element(pid);
    if app.is_null() {
        return false;
    }
    let wins = collect_app_windows(app);
    let mut ok = false;
    let deadline = Instant::now() + AX_WALK_BUDGET;
    for w in &wins {
        if Instant::now() >= deadline {
            break;
        }
        let mut wv = 0usize;
        let main_web = find_antigravity_web_area(w.as_ptr(), 0, &mut wv, deadline);
        let win_rect = get_rect(w.as_ptr());
        let root = main_web.as_ref().map(|m| m.as_ptr()).unwrap_or(w.as_ptr());
        let mut bv = 0usize;
        if let Some(btn) = find_toggle_sidebar_button(root, win_rect, &mut bv, deadline) {
            let k_press = cfstr("AXPress");
            let rc = unsafe {
                let e = AXUIElementPerformAction(btn.as_ptr(), k_press);
                CFRelease(k_press);
                e
            };
            ok = rc == K_AX_ERROR_SUCCESS;
            break;
        }
    }
    unsafe { CFRelease(app) };
    ok
}

/// Switches Antigravity to the conversation matching `conversation_id` (preferred, locale-proof
/// via `AXURL` `/c/<conversation_id>`) or `target_title` (fallback):
/// 1. Raises any existing Antigravity window already showing that conversation.
/// 2. Searches Antigravity's main shell `AXWebArea` for the sidebar landmark, skipping embedded
///    third-party browser preview webviews.
/// 3. If the sidebar is collapsed, temporarily expands it via the sidebar toggle button and retries.
pub fn switch_to_chat_detailed(
    pid: i32,
    conversation_id: Option<&str>,
    target_title: &str,
) -> SwitchResult {
    let target_conv_id = conversation_id.filter(|id| !id.is_empty());
    let target_norm = normalize_title(target_title);
    if target_conv_id.is_none() && target_norm.is_empty() {
        return SwitchResult {
            switched: false,
            method: None,
            detail: "empty target title and conversation_id".to_string(),
            expanded_sidebar_pid: None,
            link_rect: None,
        };
    }
    let _ = enable_manual_accessibility(pid);
    let app = create_app_element(pid);
    if app.is_null() {
        return SwitchResult {
            switched: false,
            method: None,
            detail: "AXUIElementCreateApplication returned null".to_string(),
            expanded_sidebar_pid: None,
            link_rect: None,
        };
    }

    let wins = collect_app_windows(app);
    if wins.is_empty() {
        unsafe { CFRelease(app) };
        return SwitchResult {
            switched: false,
            method: None,
            detail: "no Antigravity AXWindows".to_string(),
            expanded_sidebar_pid: None,
            link_rect: None,
        };
    }

    let deadline = Instant::now() + AX_SWITCH_BUDGET;

    // 1. Check if any Antigravity window already has this conversation open
    for w in &wins {
        if Instant::now() >= deadline {
            break;
        }
        let mut wv = 0usize;
        let main_web = find_antigravity_web_area(w.as_ptr(), 0, &mut wv, deadline);
        let web_cid = main_web
            .as_ref()
            .and_then(|mw| get_url_attr(mw.as_ptr()))
            .and_then(|u| extract_conversation_id_from_url(&u));
        let raw_title = window_best_title(w.as_ptr(), main_web.as_ref());
        let cid_match = target_conv_id.is_some() && web_cid.as_deref() == target_conv_id;
        let title_match = raw_title
            .as_deref()
            .is_some_and(|t| !target_norm.is_empty() && titles_match_window(&target_norm, t));
        if cid_match || title_match {
            let k_main = cfstr("AXMain");
            let k_raise = cfstr("AXRaise");
            unsafe {
                let _ = AXUIElementSetAttributeValue(w.as_ptr(), k_main, kCFBooleanTrue);
                let _ = AXUIElementPerformAction(w.as_ptr(), k_raise);
                CFRelease(k_main);
                CFRelease(k_raise);
                CFRelease(app);
            }
            return SwitchResult {
                switched: true,
                method: Some(SwitchMethod::RaisedWindow),
                detail: format!(
                    "raised window {:?} (cid_match={})",
                    raw_title.unwrap_or_default(),
                    cid_match
                ),
                expanded_sidebar_pid: None,
                link_rect: None,
            };
        }
    }

    // 2. Search Antigravity's main AXWebArea Sidebar inside each window
    let mut total_navs = 0usize;
    let mut last_err: Option<AXError> = None;
    let mut saw_main_web = false;
    for w in &wins {
        if Instant::now() >= deadline {
            break;
        }
        let mut wv = 0usize;
        let main_web = find_antigravity_web_area(w.as_ptr(), 0, &mut wv, deadline);
        if main_web.is_some() {
            saw_main_web = true;
        }
        let win_rect = get_rect(w.as_ptr());
        let root = main_web.as_ref().map(|m| m.as_ptr()).unwrap_or(w.as_ptr());
        let (rc_opt, link_rect, nav_count, visited) =
            try_press_in_window_sidebar(root, target_conv_id, &target_norm, deadline);
        total_navs += nav_count;
        let safe_rect = link_rect.filter(|r| match win_rect {
            Some(wr) => {
                r.x >= wr.x
                    && r.y >= wr.y
                    && r.x + r.w <= wr.x + wr.w + 4.0
                    && r.y + r.h <= wr.y + wr.h + 4.0
            }
            None => true,
        });
        if let Some(rc) = rc_opt {
            if rc == K_AX_ERROR_SUCCESS {
                unsafe { CFRelease(app) };
                return SwitchResult {
                    switched: true,
                    method: Some(SwitchMethod::Sidebar),
                    detail: format!("AXPress ok (navs={}, visited={})", nav_count, visited),
                    expanded_sidebar_pid: None,
                    link_rect: safe_rect,
                };
            }
            if let Some(rect) = safe_rect {
                click_point_and_restore_cursor(CGPoint {
                    x: rect.x + rect.w * 0.5,
                    y: rect.y + rect.h * 0.5,
                });
                unsafe { CFRelease(app) };
                return SwitchResult {
                    switched: true,
                    method: Some(SwitchMethod::Sidebar),
                    detail: format!("click fallback after AXPress err={}", rc),
                    expanded_sidebar_pid: None,
                    link_rect: None,
                };
            }
            last_err = Some(rc);
        }
    }

    // 3. If no Sidebar landmark was present at all, try expanding a collapsed sidebar once
    if total_navs == 0 && Instant::now() < deadline {
        for w in &wins {
            if Instant::now() >= deadline {
                break;
            }
            let mut wv = 0usize;
            let main_web = find_antigravity_web_area(w.as_ptr(), 0, &mut wv, deadline);
            let win_rect = get_rect(w.as_ptr());
            let root = main_web.as_ref().map(|m| m.as_ptr()).unwrap_or(w.as_ptr());
            let mut bv = 0usize;
            if let Some(btn) = find_toggle_sidebar_button(root, win_rect, &mut bv, deadline) {
                let k_press = cfstr("AXPress");
                let toggled = unsafe {
                    let e = AXUIElementPerformAction(btn.as_ptr(), k_press);
                    CFRelease(k_press);
                    e == K_AX_ERROR_SUCCESS
                };
                if toggled {
                    std::thread::sleep(Duration::from_millis(180));
                    let retry_deadline = deadline.max(Instant::now() + Duration::from_millis(600));
                    let (rc_opt, link_rect, nav_count, visited) = try_press_in_window_sidebar(
                        root,
                        target_conv_id,
                        &target_norm,
                        retry_deadline,
                    );
                    let safe_rect = link_rect.filter(|r| match win_rect {
                        Some(wr) => {
                            r.x >= wr.x
                                && r.y >= wr.y
                                && r.x + r.w <= wr.x + wr.w + 4.0
                                && r.y + r.h <= wr.y + wr.h + 4.0
                        }
                        None => true,
                    });
                    if rc_opt == Some(K_AX_ERROR_SUCCESS) {
                        unsafe { CFRelease(app) };
                        return SwitchResult {
                            switched: true,
                            method: Some(SwitchMethod::SidebarExpanded),
                            detail: format!(
                                "expanded sidebar + AXPress ok (navs={}, visited={})",
                                nav_count, visited
                            ),
                            expanded_sidebar_pid: Some(pid),
                            link_rect: safe_rect,
                        };
                    }
                    let k_press2 = cfstr("AXPress");
                    unsafe {
                        let _ = AXUIElementPerformAction(btn.as_ptr(), k_press2);
                        CFRelease(k_press2);
                    }
                    total_navs += nav_count;
                    if let Some(rc) = rc_opt {
                        last_err = Some(rc);
                    }
                }
                break;
            }
        }
    }

    unsafe { CFRelease(app) };
    SwitchResult {
        switched: false,
        method: None,
        detail: format!(
            "not found (wins={}, main_web={}, navs={}, last_ax_err={:?})",
            wins.len(),
            saw_main_web,
            total_navs,
            last_err
        ),
        expanded_sidebar_pid: None,
        link_rect: None,
    }
}

/// Switches Antigravity to the conversation matching `target_title`.
#[allow(dead_code)]
pub fn switch_to_chat_by_title_detailed(pid: i32, target_title: &str) -> SwitchResult {
    switch_to_chat_detailed(pid, None, target_title)
}

/// Switches Antigravity to the conversation matching `target_title`.
#[allow(dead_code)]
pub fn switch_to_chat_by_title(pid: i32, target_title: &str) -> bool {
    switch_to_chat_by_title_detailed(pid, target_title).switched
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

fn find_message_input(
    el: AXUIElementRef,
    depth: usize,
    visited: &mut usize,
    deadline: Instant,
) -> Option<OwnedAX> {
    if depth > 50 || *visited > 2500 || Instant::now() >= deadline {
        return None;
    }
    *visited += 1;

    let role = get_str_attr(el, "AXRole").unwrap_or_default();
    if role == "AXTextArea" {
        let desc = get_str_attr(el, "AXDescription").unwrap_or_default();
        if is_composer_textarea(el, &desc) {
            return Some(OwnedAX::retain(el));
        }
    }

    // Skip sidebar navigation subtree to stay fast
    if role == "AXGroup" {
        if let Some(sub) = get_str_attr(el, "AXSubrole") {
            if sub == "AXLandmarkNavigation" {
                return None;
            }
        }
    }

    if let Some(ch) = get_attr(el, "AXChildren") {
        let n = unsafe { CFArrayGetCount(ch) };
        for i in (0..n).rev() {
            if Instant::now() >= deadline {
                break;
            }
            let c = unsafe { CFArrayGetValueAtIndex(ch, i) };
            if !c.is_null() {
                unsafe { CFRetain(c) };
                let found = find_message_input(c, depth + 1, visited, deadline);
                unsafe { CFRelease(c) };
                if found.is_some() {
                    unsafe { CFRelease(ch) };
                    return found;
                }
            }
        }
        unsafe { CFRelease(ch) };
    }
    None
}

fn collect_static_text(
    el: AXUIElementRef,
    depth: usize,
    visited: &mut usize,
    deadline: Instant,
    out: &mut String,
) {
    if depth > 6 || *visited > 200 || Instant::now() >= deadline {
        return;
    }
    *visited += 1;
    if get_str_attr(el, "AXRole").as_deref() == Some("AXStaticText") {
        if let Some(v) = get_str_attr(el, "AXValue") {
            out.push_str(&v);
        }
        return;
    }
    if let Some(ch) = get_attr(el, "AXChildren") {
        let n = unsafe { CFArrayGetCount(ch) }.min(80);
        for i in 0..n {
            if Instant::now() >= deadline {
                break;
            }
            let c = unsafe { CFArrayGetValueAtIndex(ch, i) };
            if !c.is_null() {
                unsafe { CFRetain(c) };
                collect_static_text(c, depth + 1, visited, deadline, out);
                unsafe { CFRelease(c) };
            }
        }
        unsafe { CFRelease(ch) };
    }
}

fn has_hidden_dom_class(dom_classes: &[String]) -> bool {
    dom_classes.iter().any(|c| {
        let low = c.trim().to_ascii_lowercase();
        matches!(low.as_str(), "sr-only" | "visually-hidden" | "hidden")
    })
}

fn rect_overlaps_composer(sibling: Rect, composer: Rect) -> bool {
    if sibling.w < 20.0 || sibling.h < 12.0 {
        return false;
    }
    let left = sibling.x.max(composer.x);
    let top = sibling.y.max(composer.y);
    let right = (sibling.x + sibling.w).min(composer.x + composer.w);
    let bottom = (sibling.y + sibling.h).min(composer.y + composer.h);
    let overlap_w = (right - left).max(0.0);
    let overlap_h = (bottom - top).max(0.0);
    let overlap_area = overlap_w * overlap_h;
    overlap_area >= 0.5 * sibling.w * sibling.h
}

fn is_placeholder_sibling_match(
    dom_classes: &[String],
    sibling_rect: Option<Rect>,
    composer_rect: Option<Rect>,
    text: &str,
) -> bool {
    let trimmed = text.trim();
    if trimmed.is_empty() || has_hidden_dom_class(dom_classes) {
        return false;
    }
    let lower = trimmed.to_lowercase();
    if lower.starts_with("conversation:")
        || lower.starts_with("conversazione:")
        || lower.starts_with("unterhaltung:")
        || lower.starts_with("conversación:")
        || lower.starts_with("conversa:")
    {
        return false;
    }
    let Some(sib_r) = sibling_rect else {
        return false;
    };
    if sib_r.w < 20.0 || sib_r.h < 12.0 {
        return false;
    }
    if let Some(comp_r) = composer_rect {
        if !rect_overlaps_composer(sib_r, comp_r) {
            return false;
        }
    }
    let known_placeholder_text = lower.contains("ask anything")
        || lower.contains("@ to mention")
        || lower.contains("/ for actions")
        || lower.contains("send a message")
        || lower.contains("type a message")
        || lower.contains("follow up")
        || lower.contains("chiedi qualsiasi cosa")
        || lower.contains("@ per menzionare")
        || lower.contains("/ per le azioni")
        || lower.contains("invia un messaggio")
        || lower.contains("scrivi un messaggio");
    let has_pointer_events_none = dom_classes
        .iter()
        .any(|c| c.trim().eq_ignore_ascii_case("pointer-events-none"));
    let has_absolute = dom_classes
        .iter()
        .any(|c| c.trim().eq_ignore_ascii_case("absolute"));
    known_placeholder_text || (has_pointer_events_none && has_absolute)
}

fn has_placeholder_sibling(
    composer_el: AXUIElementRef,
    composer_rect: Option<Rect>,
    deadline: Instant,
) -> bool {
    if Instant::now() >= deadline {
        return false;
    }
    let Some(parent) = get_attr(composer_el, "AXParent") else {
        return false;
    };
    let mut found = false;
    if let Some(ch) = get_attr(parent, "AXChildren") {
        let n = unsafe { CFArrayGetCount(ch) }.min(40);
        for i in 0..n {
            if Instant::now() >= deadline {
                break;
            }
            let c = unsafe { CFArrayGetValueAtIndex(ch, i) };
            if c.is_null() {
                continue;
            }
            if get_str_attr(c, "AXRole").as_deref() == Some("AXGroup") {
                let dom_classes = get_str_list_attr(c, "AXDOMClassList");
                if has_hidden_dom_class(&dom_classes) {
                    continue;
                }
                let sib_rect = get_rect(c);
                let Some(sr) = sib_rect else {
                    continue;
                };
                if let Some(cr) = composer_rect {
                    if !rect_overlaps_composer(sr, cr) {
                        continue;
                    }
                }
                let mut txt = String::new();
                let mut visited = 0usize;
                collect_static_text(c, 0, &mut visited, deadline, &mut txt);
                if is_placeholder_sibling_match(&dom_classes, sib_rect, composer_rect, &txt) {
                    found = true;
                    break;
                }
            }
        }
        unsafe { CFRelease(ch) };
    }
    unsafe { CFRelease(parent) };
    found
}

fn subtree_has_cancel_button(
    el: AXUIElementRef,
    depth: usize,
    visited: &mut usize,
    deadline: Instant,
) -> bool {
    if depth > 10 || *visited > 160 || Instant::now() >= deadline {
        return false;
    }
    *visited += 1;
    if get_str_attr(el, "AXRole").as_deref() == Some("AXButton") {
        let dom_classes = get_str_list_attr(el, "AXDOMClassList");
        let desc = get_str_attr(el, "AXDescription").unwrap_or_default();
        if is_cancel_generation_button_match(&dom_classes, &desc) {
            return true;
        }
    }
    if let Some(ch) = get_attr(el, "AXChildren") {
        let n = unsafe { CFArrayGetCount(ch) }.min(80);
        for i in 0..n {
            if Instant::now() >= deadline {
                break;
            }
            let c = unsafe { CFArrayGetValueAtIndex(ch, i) };
            if !c.is_null() {
                unsafe { CFRetain(c) };
                let hit = subtree_has_cancel_button(c, depth + 1, visited, deadline);
                unsafe { CFRelease(c) };
                if hit {
                    unsafe { CFRelease(ch) };
                    return true;
                }
            }
        }
        unsafe { CFRelease(ch) };
    }
    false
}

fn detect_agent_running(composer_el: AXUIElementRef, deadline: Instant) -> bool {
    if Instant::now() >= deadline {
        return false;
    }
    // Walk up 5 levels from Message input to reach the composer card container (which holds the toolbar)
    let mut cur = composer_el;
    unsafe { CFRetain(cur) };
    for _ in 0..5 {
        if Instant::now() >= deadline {
            break;
        }
        if let Some(parent) = get_attr(cur, "AXParent") {
            unsafe { CFRelease(cur) };
            cur = parent;
        } else {
            break;
        }
    }
    let mut visited = 0;
    let running = subtree_has_cancel_button(cur, 0, &mut visited, deadline);
    unsafe { CFRelease(cur) };
    running
}

fn is_text_blank(s: &str) -> bool {
    s.chars().all(|c| {
        c.is_whitespace()
            || matches!(c, '\u{200B}' | '\u{200C}' | '\u{200D}' | '\u{2060}' | '\u{FEFF}')
    })
}

struct TextBoundsAcc {
    min_y: f64,
    max_y: f64,
    max_right: f64,
    found: bool,
}

fn collect_static_text_bounds(
    el: AXUIElementRef,
    depth: usize,
    visited: &mut usize,
    deadline: Instant,
    acc: &mut TextBoundsAcc,
) {
    if depth > 6 || *visited > 200 || Instant::now() >= deadline {
        return;
    }
    *visited += 1;
    if get_str_attr(el, "AXRole").as_deref() == Some("AXStaticText") {
        if let Some(r) = get_rect(el) {
            acc.min_y = acc.min_y.min(r.y);
            acc.max_y = acc.max_y.max(r.y + r.h);
            acc.max_right = acc.max_right.max(r.x + r.w);
            acc.found = true;
        }
        return;
    }
    if let Some(ch) = get_attr(el, "AXChildren") {
        let n = unsafe { CFArrayGetCount(ch) }.min(80);
        for i in 0..n {
            if Instant::now() >= deadline {
                break;
            }
            let c = unsafe { CFArrayGetValueAtIndex(ch, i) };
            if !c.is_null() {
                unsafe { CFRetain(c) };
                collect_static_text_bounds(c, depth + 1, visited, deadline, acc);
                unsafe { CFRelease(c) };
            }
        }
        unsafe { CFRelease(ch) };
    }
}

fn get_param_rect(el: AXUIElementRef, attr: &str, param: CFTypeRef) -> Option<CGRect> {
    let k = cfstr(attr);
    let mut out: CFTypeRef = ptr::null();
    let err = unsafe { AXUIElementCopyParameterizedAttributeValue(el, k, param, &mut out) };
    unsafe { CFRelease(k) };
    if err != 0 || out.is_null() {
        return None;
    }
    let mut br = CGRect::default();
    let ok = unsafe {
        AXValueGetValue(
            out,
            K_AX_VALUE_CGRECT_TYPE,
            &mut br as *mut _ as *mut c_void,
        )
    };
    unsafe { CFRelease(out) };
    if ok {
        Some(br)
    } else {
        None
    }
}

/// Checks whether the composer caret sits cleanly at the end of single-line text (no selection)
/// and resolves the exact screen X coordinate right after the last typed character.
fn inspect_caret_and_text_end(
    composer_el: AXUIElementRef,
    rect: Rect,
    live_text: &str,
    deadline: Instant,
) -> (bool, Option<f64>) {
    if live_text.is_empty() {
        return (true, None);
    }
    if live_text.contains('\n') || rect.h > 48.0 || Instant::now() >= deadline {
        return (false, None);
    }

    let utf16_len = live_text.encode_utf16().count() as isize;
    if let Some(rng_val) = get_attr(composer_el, "AXSelectedTextRange") {
        let mut r = CFRange::default();
        let ok = unsafe {
            AXValueGetValue(
                rng_val,
                K_AX_VALUE_CFRANGE_TYPE,
                &mut r as *mut _ as *mut c_void,
            )
        };
        unsafe { CFRelease(rng_val) };
        if ok && (r.length != 0 || r.location != utf16_len) {
            return (false, None);
        }
    }

    // Tier 1a: Exact Chromium/Electron caret marker bounds
    if let Some(marker_range) = get_attr(composer_el, "AXSelectedTextMarkerRange") {
        let br = get_param_rect(composer_el, "AXBoundsForTextMarkerRange", marker_range);
        unsafe { CFRelease(marker_range) };
        if let Some(br) = br {
            let right = br.origin.x + br.size.width;
            if right > rect.x + 1.0
                && right < rect.x + rect.w
                && br.size.height > 4.0
                && br.size.height <= 30.0
            {
                return (true, Some(right));
            }
        }
    }

    // Tier 1b: Full typed-range bounds (also catches soft-wrap if height > 30px)
    let full_range = CFRange {
        location: 0,
        length: utf16_len,
    };
    let range_val = unsafe {
        AXValueCreate(
            K_AX_VALUE_CFRANGE_TYPE,
            &full_range as *const _ as *const c_void,
        )
    };
    if !range_val.is_null() {
        let br = get_param_rect(composer_el, "AXBoundsForRange", range_val);
        unsafe { CFRelease(range_val) };
        if let Some(br) = br {
            if br.size.height > 30.0 {
                // Soft-wrapped onto multiple lines -> skip inline suffix completion
                return (false, None);
            }
            let right = br.origin.x + br.size.width;
            if br.size.width > 1.0
                && br.size.height > 4.0
                && br.origin.x >= rect.x - 2.0
                && right < rect.x + rect.w
            {
                return (true, Some(right));
            }
        }
    }

    // Tier 2: Child AXStaticText bounding rect
    let mut acc = TextBoundsAcc {
        min_y: f64::INFINITY,
        max_y: f64::NEG_INFINITY,
        max_right: f64::NEG_INFINITY,
        found: false,
    };
    let mut visited = 0usize;
    collect_static_text_bounds(composer_el, 0, &mut visited, deadline, &mut acc);
    if acc.found {
        if acc.max_y - acc.min_y > 30.0 {
            return (false, None);
        }
        if acc.max_right > rect.x + 2.0 && acc.max_right < rect.x + rect.w {
            return (true, Some(acc.max_right));
        }
    }

    // Tier 3: caller falls back to AppKit NSFont width measurement
    (true, None)
}

fn live_composer_text_until(
    composer_el: AXUIElementRef,
    composer_rect: Option<Rect>,
    deadline: Instant,
) -> String {
    // Chromium/Lexical caches stale AXValue on contenteditable after Backspace/delete.
    // The placeholder sibling & live child AXStaticText nodes always reflect the true DOM state.
    if has_placeholder_sibling(composer_el, composer_rect, deadline) {
        return String::new();
    }
    let mut live = String::new();
    let mut visited = 0usize;
    collect_static_text(composer_el, 0, &mut visited, deadline, &mut live);
    if !is_text_blank(&live) {
        return live;
    }
    // If no placeholder sibling AND no child static text, check AXChildren count:
    // empty Lexical paragraph has no AXStaticText children at all.
    String::new()
}

pub fn live_composer_text(composer_el: AXUIElementRef) -> String {
    let rect = get_rect(composer_el);
    live_composer_text_until(composer_el, rect, Instant::now() + AX_WALK_BUDGET)
}

pub fn inspect_composer(pid: i32) -> Option<ComposerInfo> {
    let app = create_app_element(pid);
    if app.is_null() {
        return None;
    }

    let win = get_attr(app, "AXFocusedWindow").or_else(|| {
        let wins = get_attr(app, "AXWindows")?;
        let first = if unsafe { CFArrayGetCount(wins) } > 0 {
            let w = unsafe { CFArrayGetValueAtIndex(wins, 0) };
            unsafe { CFRetain(w) };
            Some(w)
        } else {
            None
        };
        unsafe { CFRelease(wins) };
        first
    });

    let Some(win) = win else {
        unsafe { CFRelease(app) };
        return None;
    };

    let deadline = Instant::now() + AX_WALK_BUDGET;
    let mut wv = 0usize;
    let main_web = find_antigravity_web_area(win, 0, &mut wv, deadline);
    let web_url = main_web.as_ref().and_then(|mw| get_url_attr(mw.as_ptr()));
    let conversation_id = web_url.as_deref().and_then(extract_conversation_id_from_url);
    let is_new_conversation = web_url.as_deref().is_some_and(is_new_conversation_url);
    let window_title = window_best_title(win, main_web.as_ref()).unwrap_or_default();
    let win_rect = get_rect(win);

    // Check AXFocusedUIElement: fast path for composer + detect if another input/menu is focused
    let mut composer_el: Option<OwnedAX> = None;
    let mut other_input_focused = false;
    if let Some(focused) = get_attr(app, "AXFocusedUIElement") {
        let role = get_str_attr(focused, "AXRole").unwrap_or_default();
        let desc = get_str_attr(focused, "AXDescription").unwrap_or_default();
        if role == "AXTextArea" && is_composer_textarea(focused, &desc) {
            composer_el = Some(OwnedAX::retain(focused));
        } else if matches!(
            role.as_str(),
            "AXTextField" | "AXTextArea" | "AXComboBox" | "AXSearchField" | "AXMenu" | "AXMenuItem"
        ) {
            other_input_focused = true;
        }
        unsafe { CFRelease(focused) };
    }

    if composer_el.is_none() {
        if let Some(ref mw) = main_web {
            let mut visited = 0;
            composer_el = find_message_input(mw.as_ptr(), 0, &mut visited, deadline);
        }
        if composer_el.is_none() {
            let mut visited = 0;
            composer_el = find_message_input(win, 0, &mut visited, deadline);
        }
    }

    unsafe {
        CFRelease(win);
        CFRelease(app);
    }

    let element = composer_el?;
    let rect = get_rect(element.as_ptr())?;

    // Guard against collapsed or off-window composer geometry
    if rect.w < 80.0 || rect.h < 18.0 {
        return None;
    }
    if let Some(wr) = win_rect {
        if rect.y < wr.y || rect.y + rect.h > wr.y + wr.h + 8.0 {
            return None;
        }
    }

    if Instant::now() >= deadline {
        return None;
    }

    let live_text = live_composer_text_until(element.as_ptr(), Some(rect), deadline);
    let is_empty = is_text_blank(&live_text);
    let is_focused = get_bool_attr(element.as_ptr(), "AXFocused").unwrap_or(false);
    let is_agent_running = detect_agent_running(element.as_ptr(), deadline);
    let (caret_at_end, text_end_x) = if is_empty {
        (true, None)
    } else {
        inspect_caret_and_text_end(element.as_ptr(), rect, &live_text, deadline)
    };

    Some(ComposerInfo {
        window_title,
        conversation_id,
        is_new_conversation,
        rect,
        live_text,
        is_empty,
        caret_at_end,
        text_end_x,
        is_focused,
        other_input_focused,
        is_agent_running,
        element,
    })
}

/// Waits briefly for physically held modifier keys (e.g. Option from `⌥↵` or `⌥⇥`)
/// to be released so Chromium/Electron never treats synthetic keystrokes as modified shortcuts.
/// Returns immediately (0ms) when no modifiers are held.
pub fn wait_for_modifiers_release(max_wait: Duration) {
    let deadline = Instant::now() + max_wait;
    loop {
        let flags = unsafe { CGEventSourceFlagsState(K_CG_EVENT_SOURCE_STATE_HID_SYSTEM_STATE) };
        if (flags & K_CG_MOD_MASK_ANY) == 0 || Instant::now() >= deadline {
            break;
        }
        std::thread::sleep(Duration::from_millis(12));
    }
}

fn post_unicode_chunks(text: &str) -> bool {
    let utf16: Vec<u16> = text.encode_utf16().collect();
    if utf16.is_empty() {
        return false;
    }
    let src = unsafe { CGEventSourceCreate(K_CG_EVENT_SOURCE_STATE_PRIVATE) };
    // CGEventKeyboardSetUnicodeString supports up to 20 UTF-16 code units per event
    for chunk in utf16.chunks(16) {
        unsafe {
            let down = CGEventCreateKeyboardEvent(src, 0, true);
            if down.is_null() {
                if !src.is_null() {
                    CFRelease(src);
                }
                return false;
            }
            CGEventSetFlags(down, 0);
            CGEventSetIntegerValueField(down, K_CG_EVENT_SOURCE_USER_DATA, AGY_SYNTHETIC_EVENT_TAG);
            CGEventKeyboardSetUnicodeString(down, chunk.len(), chunk.as_ptr());
            CGEventPost(K_CG_HID_EVENT_TAP, down);
            CFRelease(down);

            let up = CGEventCreateKeyboardEvent(src, 0, false);
            if !up.is_null() {
                CGEventSetFlags(up, 0);
                CGEventSetIntegerValueField(up, K_CG_EVENT_SOURCE_USER_DATA, AGY_SYNTHETIC_EVENT_TAG);
                CGEventPost(K_CG_HID_EVENT_TAP, up);
                CFRelease(up);
            }
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    if !src.is_null() {
        unsafe { CFRelease(src) };
    }
    true
}

fn click_point_and_restore_cursor(target: CGPoint) {
    unsafe {
        let cur_ev = CGEventCreate(ptr::null());
        let saved = if !cur_ev.is_null() {
            let pt = CGEventGetLocation(cur_ev);
            CFRelease(cur_ev);
            Some(pt)
        } else {
            None
        };
        let src = CGEventSourceCreate(K_CG_EVENT_SOURCE_STATE_PRIVATE);
        let down = CGEventCreateMouseEvent(
            src,
            K_CG_EVENT_LEFT_MOUSE_DOWN,
            target,
            K_CG_MOUSE_BUTTON_LEFT,
        );
        if !down.is_null() {
            CGEventSetFlags(down, 0);
            CGEventPost(K_CG_HID_EVENT_TAP, down);
            CFRelease(down);
        }
        std::thread::sleep(Duration::from_millis(12));
        let up = CGEventCreateMouseEvent(
            src,
            K_CG_EVENT_LEFT_MOUSE_UP,
            target,
            K_CG_MOUSE_BUTTON_LEFT,
        );
        if !up.is_null() {
            CGEventSetFlags(up, 0);
            CGEventPost(K_CG_HID_EVENT_TAP, up);
            CFRelease(up);
        }
        if !src.is_null() {
            CFRelease(src);
        }
        if let Some(pt) = saved {
            std::thread::sleep(Duration::from_millis(12));
            let _ = CGWarpMouseCursorPosition(pt);
        }
    }
}

pub fn click_rect_center_and_restore(rect: Rect) {
    click_point_and_restore_cursor(CGPoint {
        x: rect.x + (rect.w * 0.4).clamp(16.0, 140.0),
        y: rect.y + rect.h * 0.5,
    });
}

fn click_composer_and_restore_cursor(rect: Rect) {
    click_point_and_restore_cursor(CGPoint {
        x: rect.x + (rect.w * 0.2).clamp(16.0, 96.0),
        y: rect.y + rect.h * 0.5,
    });
}

fn ensure_composer_focused(composer: &ComposerInfo) {
    if composer.is_focused
        && get_bool_attr(composer.element.as_ptr(), "AXFocused").unwrap_or(true)
    {
        return;
    }
    let k_foc = cfstr("AXFocused");
    unsafe {
        let _ = AXUIElementSetAttributeValue(composer.element.as_ptr(), k_foc, kCFBooleanTrue);
        CFRelease(k_foc);
    }
    std::thread::sleep(Duration::from_millis(40));
    if get_bool_attr(composer.element.as_ptr(), "AXFocused").unwrap_or(false) {
        return;
    }
    let k_press = cfstr("AXPress");
    unsafe {
        let _ = AXUIElementPerformAction(composer.element.as_ptr(), k_press);
        CFRelease(k_press);
    }
    std::thread::sleep(Duration::from_millis(45));
}

fn post_return_key() -> bool {
    const KEYCODE_RETURN: u16 = 36;
    let src = unsafe { CGEventSourceCreate(K_CG_EVENT_SOURCE_STATE_PRIVATE) };
    let ok = unsafe {
        let down = CGEventCreateKeyboardEvent(src, KEYCODE_RETURN, true);
        if down.is_null() {
            false
        } else {
            CGEventSetFlags(down, 0);
            CGEventSetIntegerValueField(down, K_CG_EVENT_SOURCE_USER_DATA, AGY_SYNTHETIC_EVENT_TAG);
            CGEventPost(K_CG_HID_EVENT_TAP, down);
            CFRelease(down);

            let up = CGEventCreateKeyboardEvent(src, KEYCODE_RETURN, false);
            if !up.is_null() {
                CGEventSetFlags(up, 0);
                CGEventSetIntegerValueField(up, K_CG_EVENT_SOURCE_USER_DATA, AGY_SYNTHETIC_EVENT_TAG);
                CGEventPost(K_CG_HID_EVENT_TAP, up);
                CFRelease(up);
            }
            true
        }
    };
    if !src.is_null() {
        unsafe { CFRelease(src) };
    }
    ok
}

/// Focuses the Antigravity composer and injects Unicode text directly via CGEvent
/// (triggers native DOM/React input events without touching the user's clipboard).
pub fn insert_into_composer(composer: &ComposerInfo, text: &str) -> bool {
    ensure_composer_focused(composer);
    post_unicode_chunks(text)
}

/// Background-thread insertion helper for Ghost Dock: waits for held hotkey modifiers (e.g. `⌥`)
/// to release, focuses the newly mounted Lexical composer, verifies text actually landed via AX,
/// and retries once after clicking inside the composer (restoring the cursor) if Chromium kept
/// DOM focus on the sidebar link.
pub fn insert_into_composer_verified(composer: &ComposerInfo, text: &str) -> bool {
    wait_for_modifiers_release(Duration::from_millis(450));
    let before = live_composer_text(composer.element.as_ptr());
    ensure_composer_focused(composer);
    if !post_unicode_chunks(text) {
        return false;
    }
    std::thread::sleep(Duration::from_millis(55));
    let after = live_composer_text(composer.element.as_ptr());
    if !is_text_blank(&after) && after != before {
        return true;
    }
    // Chromium/Lexical sometimes accepts AXFocused without moving contenteditable selection
    // immediately after a sidebar AXPress; click composer cleanly and restore pointer position.
    click_composer_and_restore_cursor(composer.rect);
    std::thread::sleep(Duration::from_millis(60));
    if !post_unicode_chunks(text) {
        return false;
    }
    std::thread::sleep(Duration::from_millis(65));
    let retry_after = live_composer_text(composer.element.as_ptr());
    !is_text_blank(&retry_after) && retry_after != before
}

/// Inserts text into the Antigravity composer and immediately sends it via a Return keypress.
pub fn insert_and_submit(composer: &ComposerInfo, text: &str) -> bool {
    wait_for_modifiers_release(Duration::from_millis(450));
    if !insert_into_composer(composer, text) {
        return false;
    }
    // Brief settle so Lexical/React commits the inserted Unicode chunks before Return
    std::thread::sleep(Duration::from_millis(45));
    post_return_key()
}

/// Verified background-thread insert + submit for Ghost Dock (`⌥↵`).
pub fn insert_and_submit_verified(composer: &ComposerInfo, text: &str) -> bool {
    if !insert_into_composer_verified(composer, text) {
        return false;
    }
    wait_for_modifiers_release(Duration::from_millis(250));
    std::thread::sleep(Duration::from_millis(45));
    post_return_key()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn treats_whitespace_and_zero_width_chars_as_blank() {
        assert!(is_text_blank(""));
        assert!(is_text_blank("  \n\t\u{00A0}\u{200B}\u{200C}\u{200D}\u{2060}\u{FEFF}"));
        assert!(!is_text_blank("a"));
        assert!(!is_text_blank("\u{200B}x"));
    }

    #[test]
    fn identifies_antigravity_shell_web_area_and_skips_embedded_sites() {
        assert!(is_antigravity_web_area_title("Antigravity"));
        assert!(is_antigravity_web_area_title(
            "billing-api: Stripe webhook retry - Outside of Project - Antigravity"
        ));
        assert!(!is_antigravity_web_area_title(""));
        assert!(!is_antigravity_web_area_title("Example Docs | Getting Started"));
        assert!(!is_antigravity_web_area_title("Antigravity Guide - Chrome"));
    }

    #[test]
    fn ignores_sidebar_action_buttons_and_non_sidebar_landmarks() {
        assert!(is_ignored_sidebar_button("Archive conversation"));
        assert!(is_ignored_sidebar_button("New Conversation"));
        assert!(is_ignored_sidebar_button("Toggle Sidebar"));
        assert!(!is_ignored_sidebar_button("billing-api: Stripe webhook retry"));
        assert!(is_non_sidebar_landmark("Breadcrumb"));
        assert!(is_non_sidebar_landmark("Conversation turns"));
        assert!(!is_non_sidebar_landmark("Sidebar"));
    }

    #[test]
    fn matches_exact_and_truncated_sidebar_titles() {
        let target = normalize_title("docs-portal: Quickstart rewrite and sidebar refactor");
        assert!(sidebar_title_matches(
            "docs-portal: Quickstart rewrite and sidebar refactor",
            &target
        ));
        assert!(sidebar_title_matches("docs-portal: Quickstart...", &target));
        assert!(!sidebar_title_matches("Explore", &target));
    }

    #[test]
    fn rejects_sr_only_conversation_label_as_placeholder() {
        let comp = Rect {
            x: 646.0,
            y: 1010.0,
            w: 758.0,
            h: 40.0,
        };
        let sr_classes = vec!["sr-only".to_string(), "select-none".to_string()];
        let sr_rect = Some(Rect {
            x: 645.0,
            y: 1049.0,
            w: 1.0,
            h: 1.0,
        });
        assert!(!is_placeholder_sibling_match(
            &sr_classes,
            sr_rect,
            Some(comp),
            "Conversation: billing-api: Stripe webhook retry"
        ));
        assert!(!is_placeholder_sibling_match(
            &sr_classes,
            None,
            Some(comp),
            "Conversation: billing-api: Stripe webhook retry"
        ));
        let visible_overlap = Some(Rect {
            x: 654.0,
            y: 1018.0,
            w: 742.0,
            h: 24.0,
        });
        assert!(!is_placeholder_sibling_match(
            &[],
            visible_overlap,
            Some(comp),
            "Conversation: billing-api: Stripe webhook retry"
        ));
    }

    #[test]
    fn accepts_visible_composer_placeholders_and_rejects_unrelated_groups() {
        let comp = Rect {
            x: 646.0,
            y: 1010.0,
            w: 758.0,
            h: 40.0,
        };
        let ph_rect = Some(Rect {
            x: 654.0,
            y: 1018.0,
            w: 742.0,
            h: 24.0,
        });
        let overlay_classes = vec![
            "pointer-events-none".to_string(),
            "absolute".to_string(),
            "left-2".to_string(),
        ];
        assert!(is_placeholder_sibling_match(
            &overlay_classes,
            ph_rect,
            Some(comp),
            "Ask anything, @ to mention, / for actions"
        ));
        assert!(is_placeholder_sibling_match(
            &overlay_classes,
            ph_rect,
            Some(comp),
            "Chiedi qualsiasi cosa..."
        ));
        assert!(is_placeholder_sibling_match(
            &[],
            ph_rect,
            Some(comp),
            "Ask anything"
        ));
        let outside_rect = Some(Rect {
            x: 646.0,
            y: 960.0,
            w: 300.0,
            h: 28.0,
        });
        assert!(!is_placeholder_sibling_match(
            &overlay_classes,
            outside_rect,
            Some(comp),
            "Ask anything, @ to mention, / for actions"
        ));
        assert!(!is_placeholder_sibling_match(
            &["flex".to_string()],
            ph_rect,
            Some(comp),
            "1/3 ready"
        ));
    }

    #[test]
    fn matches_localized_italian_and_language_agnostic_ax_labels() {
        assert!(is_composer_description("Message input"));
        assert!(is_composer_description("Input del messaggio"));
        assert!(!is_composer_description("Search conversations"));

        let lexical_classes = vec![
            "max-h-[300px]".to_string(),
            "cursor-text".to_string(),
            "[&_p]:[unicode-bidi:plaintext]".to_string(),
        ];
        assert!(is_composer_dom_classes(&lexical_classes));
        assert!(!is_composer_dom_classes(&["cursor-text".to_string(), "p-2".to_string()]));

        assert!(is_cancel_generation_button("Cancel (⌃C)"));
        assert!(is_cancel_generation_button("Annulla (⌃C)"));
        assert!(is_cancel_generation_button("Stop (⌃C)"));
        assert!(!is_cancel_generation_button("Annulla fino a questo punto"));
        assert!(!is_cancel_generation_button("Undo change"));

        assert!(is_sidebar_landmark("Sidebar"));
        assert!(is_sidebar_landmark("Barra laterale"));
        assert!(is_non_sidebar_landmark("Turni della conversazione"));
        assert!(is_toggle_sidebar_button("Attiva/disattiva barra laterale"));
        assert!(is_ignored_sidebar_button("Archivia conversazione"));
        assert!(is_ignored_sidebar_button("Nuova conversazione"));

        let comp = Rect {
            x: 646.0,
            y: 1010.0,
            w: 758.0,
            h: 40.0,
        };
        let ph_rect = Some(Rect {
            x: 654.0,
            y: 1018.0,
            w: 742.0,
            h: 24.0,
        });
        assert!(!is_placeholder_sibling_match(
            &["sr-only".to_string()],
            ph_rect,
            Some(comp),
            "Conversazione: Sample Chat"
        ));
        assert!(!is_placeholder_sibling_match(
            &[],
            ph_rect,
            Some(comp),
            "Conversazione: Sample Chat"
        ));
        assert!(is_placeholder_sibling_match(
            &[],
            ph_rect,
            Some(comp),
            "Chiedi qualsiasi cosa, @ per menzionare, / per le azioni"
        ));
    }

    #[test]
    fn extracts_conversation_id_and_detects_new_chat_from_ax_url() {
        assert_eq!(
            extract_conversation_id_from_url(
                "http://127.0.0.1:55408/c/8bff2e5f-b3b0-4d9a-bbb7-c7aaf5bc9b71?project=outside-of-project"
            )
            .as_deref(),
            Some("8bff2e5f-b3b0-4d9a-bbb7-c7aaf5bc9b71")
        );
        assert_eq!(
            extract_conversation_id_from_url("http://localhost:41234/c/abcdef12-3456-7890/")
                .as_deref(),
            Some("abcdef12-3456-7890")
        );
        assert!(!is_new_conversation_url(
            "http://127.0.0.1:55408/c/8bff2e5f-b3b0-4d9a-bbb7-c7aaf5bc9b71?project=outside-of-project"
        ));

        assert_eq!(extract_conversation_id_from_url("http://127.0.0.1:55408/"), None);
        assert!(is_new_conversation_url("http://127.0.0.1:55408/"));
        assert!(is_new_conversation_url("http://127.0.0.1:55408/?project=foo"));
        assert!(is_new_conversation_url("http://localhost:55408/#top"));

        for url in [
            "http://127.0.0.1:55408/customizations",
            "http://127.0.0.1:55408/view/plugin-panel",
            "data:text/html,%3C!doctype%20html%3E",
            "https://example.com/c/8bff2e5f-b3b0-4d9a-bbb7-c7aaf5bc9b71",
            "http://127.0.0.1:55408/c/short",
        ] {
            assert_eq!(extract_conversation_id_from_url(url), None, "url={}", url);
            assert!(!is_new_conversation_url(url), "url={}", url);
        }
    }

    #[test]
    fn detects_antigravity_web_area_by_url_regardless_of_title() {
        assert!(is_antigravity_web_area(
            Some("http://127.0.0.1:55408/c/8bff2e5f-b3b0-4d9a-bbb7-c7aaf5bc9b71"),
            "日本語タイトル"
        ));
        assert!(!is_antigravity_web_area(
            Some("data:text/html,%3Chtml%3E"),
            "Antigravity"
        ));
        assert!(!is_antigravity_web_area(
            Some("https://example.com/docs"),
            "Docs - Antigravity"
        ));
        assert!(is_antigravity_web_area(None, "Sample Chat - Antigravity"));
        assert!(!is_antigravity_web_area(None, "Random Web Page"));
    }

    #[test]
    fn detects_stop_button_by_dom_class_in_any_language() {
        let stop_cls = vec!["agy-stop-button".to_string(), "flex".to_string()];
        assert!(is_cancel_generation_button_match(&stop_cls, "停止"));
        assert!(is_cancel_generation_button_match(&stop_cls, "Zatrzymaj"));
        assert!(is_cancel_generation_button_match(&stop_cls, "إيقاف"));
        assert!(is_cancel_generation_button_match(&stop_cls, ""));

        let undo_cls = vec!["text-muted-foreground".to_string(), "p-1".to_string()];
        assert!(!is_cancel_generation_button_match(&undo_cls, "元に戻す"));
        assert!(!is_cancel_generation_button_match(&undo_cls, "Cofnij do tego miejsca"));
        assert!(!is_cancel_generation_button_match(&undo_cls, "Revert changes"));
    }

    #[test]
    fn classifies_sidebar_nav_by_dom_class_and_geometry_in_any_language() {
        let sidebar_cls = vec!["h-full".to_string(), "flex".to_string(), "bg-sidebar".to_string()];
        let full_rect = Some(Rect { x: 0.0, y: 39.0, w: 256.0, h: 1072.0 });
        assert_eq!(
            classify_sidebar_nav(&sidebar_cls, "サイドバー", full_rect),
            SidebarNavMatch::Preferred
        );
        assert_eq!(
            classify_sidebar_nav(&sidebar_cls, "Pasek boczny", full_rect),
            SidebarNavMatch::Preferred
        );
        assert_eq!(
            classify_sidebar_nav(&sidebar_cls, "الشريط الجانبي", full_rect),
            SidebarNavMatch::Preferred
        );

        let rail_cls = vec!["group/rail".to_string(), "pointer-events-none".to_string()];
        assert_eq!(
            classify_sidebar_nav(&rail_cls, "会話ターン", full_rect),
            SidebarNavMatch::Ignore
        );

        let narrow_rect = Some(Rect { x: 257.0, y: 79.0, w: 28.0, h: 1024.0 });
        let short_rect = Some(Rect { x: 265.0, y: 45.0, w: 233.0, h: 28.0 });
        assert_eq!(
            classify_sidebar_nav(&[], "未知のナビ", narrow_rect),
            SidebarNavMatch::Ignore
        );
        assert_eq!(
            classify_sidebar_nav(&[], "Şerit", short_rect),
            SidebarNavMatch::Ignore
        );
        assert_eq!(
            classify_sidebar_nav(&[], "未知のナビ", full_rect),
            SidebarNavMatch::Fallback
        );
    }

    #[test]
    fn classifies_sidebar_links_by_url_and_icon_class_in_any_language() {
        let target_id = "8bff2e5f-b3b0-4d9a-bbb7-c7aaf5bc9b71";
        let target_norm = normalize_title("original title");
        assert_eq!(
            classify_sidebar_candidate(
                "AXLink",
                Some("http://127.0.0.1:55408/c/8bff2e5f-b3b0-4d9a-bbb7-c7aaf5bc9b71"),
                &[],
                "名前を変更したチャット",
                Some(target_id),
                &target_norm
            ),
            SidebarLinkMatch::ExactConversationId
        );
        assert_eq!(
            classify_sidebar_candidate(
                "AXLink",
                Some("http://127.0.0.1:55408/"),
                &[],
                "新しい会話",
                Some(target_id),
                &target_norm
            ),
            SidebarLinkMatch::Skip
        );
        assert_eq!(
            classify_sidebar_candidate(
                "AXLink",
                Some("http://127.0.0.1:55408/customizations"),
                &[],
                "プラグイン",
                Some(target_id),
                &target_norm
            ),
            SidebarLinkMatch::Skip
        );
        assert_eq!(
            classify_sidebar_candidate(
                "AXLink",
                Some("http://127.0.0.1:55408/view/panel"),
                &[],
                "original title",
                Some(target_id),
                &target_norm
            ),
            SidebarLinkMatch::Skip
        );
        assert_eq!(
            classify_sidebar_candidate(
                "AXButton",
                None,
                &["agy-button".to_string(), "agy-button-icon".to_string()],
                "アーカイブ",
                Some(target_id),
                &target_norm
            ),
            SidebarLinkMatch::Skip
        );
        assert_eq!(
            classify_sidebar_candidate(
                "AXButton",
                None,
                &["agy-button-icon-sm".to_string()],
                "Archiwizuj",
                Some(target_id),
                &target_norm
            ),
            SidebarLinkMatch::Skip
        );
        assert_eq!(
            classify_sidebar_candidate(
                "AXLink",
                Some("http://127.0.0.1:55408/c/other-uuid-1234"),
                &[],
                "original title",
                Some(target_id),
                &target_norm
            ),
            SidebarLinkMatch::TitleMatch
        );
    }

    #[test]
    fn finds_top_left_toggle_sidebar_button_by_geometry_in_any_language() {
        let win = Rect { x: 0.0, y: 0.0, w: 1800.0, h: 1100.0 };
        let cls = vec!["agy-button".to_string(), "agy-button-icon-lg".to_string()];
        let toggle = Rect { x: 88.0, y: 45.0, w: 28.0, h: 28.0 };
        let back = Rect { x: 120.0, y: 45.0, w: 28.0, h: 28.0 };
        let forward = Rect { x: 152.0, y: 45.0, w: 28.0, h: 28.0 };
        let side_panel = Rect { x: 1764.0, y: 45.0, w: 28.0, h: 28.0 };
        let body_btn = Rect { x: 88.0, y: 200.0, w: 28.0, h: 28.0 };

        assert!(is_top_left_sidebar_toggle_candidate(&cls, toggle, win));
        assert!(is_top_left_sidebar_toggle_candidate(&cls, back, win));
        assert!(toggle.x < back.x);
        assert!(!is_top_left_sidebar_toggle_candidate(&cls, forward, win));
        assert!(!is_top_left_sidebar_toggle_candidate(&cls, side_panel, win));
        assert!(!is_top_left_sidebar_toggle_candidate(&cls, body_btn, win));
        assert!(!is_top_left_sidebar_toggle_candidate(&["agy-button-icon".to_string()], toggle, win));
    }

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
