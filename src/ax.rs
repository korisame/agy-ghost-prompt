use crate::state::{normalize_title, titles_match};
use objc2_app_kit::{NSApplicationActivationOptions, NSRunningApplication, NSWorkspace};
use std::ffi::{c_char, c_void, CStr, CString};
use std::ptr;
use std::time::Duration;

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
const K_AX_ERROR_SUCCESS: AXError = 0;
const K_AX_ERROR_NOTIFICATION_ALREADY_REGISTERED: AXError = -25209;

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
    fn CFArrayGetCount(the_array: CFArrayRef) -> CFIndex;
    fn CFArrayGetValueAtIndex(the_array: CFArrayRef, idx: CFIndex) -> CFTypeRef;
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
    fn AXUIElementCreateApplication(pid: i32) -> AXUIElementRef;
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
    fn CGEventPost(tap: u32, event: CGEventRef);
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

pub struct ComposerInfo {
    pub window_title: String,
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

fn cf_to_string(v: CFTypeRef) -> Option<String> {
    if v.is_null() {
        return None;
    }
    unsafe {
        if CFGetTypeID(v) != CFStringGetTypeID() {
            return None;
        }
        let mut buf = vec![0u8; 8192];
        if CFStringGetCString(
            v,
            buf.as_mut_ptr() as *mut c_char,
            buf.len() as CFIndex,
            K_CF_STRING_ENCODING_UTF8,
        ) {
            let cstr = CStr::from_ptr(buf.as_ptr() as *const c_char);
            return Some(cstr.to_string_lossy().into_owned());
        }
    }
    None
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

fn find_sidebar_nav(el: AXUIElementRef, depth: usize, visited: &mut usize) -> Option<OwnedAX> {
    if depth > 24 || *visited > 600 {
        return None;
    }
    *visited += 1;
    if let Some(sub) = get_str_attr(el, "AXSubrole") {
        if sub == "AXLandmarkNavigation" {
            return Some(OwnedAX::retain(el));
        }
    }
    if let Some(ch) = get_attr(el, "AXChildren") {
        let n = unsafe { CFArrayGetCount(ch) }.min(30);
        for i in 0..n {
            let c = unsafe { CFArrayGetValueAtIndex(ch, i) };
            if !c.is_null() {
                unsafe { CFRetain(c) };
                let found = find_sidebar_nav(c, depth + 1, visited);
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
    target_norm: &str,
    depth: usize,
    visited: &mut usize,
) -> Option<OwnedAX> {
    if depth > 14 || *visited > 1500 {
        return None;
    }
    *visited += 1;
    let role = get_str_attr(el, "AXRole").unwrap_or_default();
    if role == "AXLink" || role == "AXButton" {
        let desc = get_str_attr(el, "AXDescription").unwrap_or_default();
        let title = get_str_attr(el, "AXTitle").unwrap_or_default();
        let cand = if !desc.is_empty() { desc } else { title };
        let cand_norm = normalize_title(&cand);
        if !cand_norm.is_empty() && titles_match(&cand_norm, target_norm) {
            return Some(OwnedAX::retain(el));
        }
    }
    if let Some(ch) = get_attr(el, "AXChildren") {
        let n = unsafe { CFArrayGetCount(ch) }.min(120);
        for i in 0..n {
            let c = unsafe { CFArrayGetValueAtIndex(ch, i) };
            if !c.is_null() {
                unsafe { CFRetain(c) };
                let found = find_sidebar_chat_link(c, target_norm, depth + 1, visited);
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

/// Switches Antigravity to the conversation matching `target_title` by performing `AXPress`
/// on its sidebar `AXLink` row inside `AXLandmarkNavigation`.
pub fn switch_to_chat_by_title(pid: i32, target_title: &str) -> bool {
    let target_norm = normalize_title(target_title);
    if target_norm.is_empty() {
        return false;
    }
    let _ = enable_manual_accessibility(pid);
    let app = unsafe { AXUIElementCreateApplication(pid) };
    if app.is_null() {
        return false;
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
        return false;
    };

    let mut nav_visited = 0usize;
    let nav = find_sidebar_nav(win, 0, &mut nav_visited);
    let pressed = if let Some(nav_el) = nav {
        let mut link_visited = 0usize;
        if let Some(link) = find_sidebar_chat_link(nav_el.as_ptr(), &target_norm, 0, &mut link_visited)
        {
            let k_press = cfstr("AXPress");
            let rc = unsafe { AXUIElementPerformAction(link.as_ptr(), k_press) };
            unsafe { CFRelease(k_press) };
            rc == K_AX_ERROR_SUCCESS
        } else {
            false
        }
    } else {
        false
    };

    unsafe {
        CFRelease(win);
        CFRelease(app);
    }
    pressed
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

    let app_el = unsafe { AXUIElementCreateApplication(pid) };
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
    let app = unsafe { AXUIElementCreateApplication(pid) };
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

pub fn get_active_window_title() -> Option<String> {
    let pid = frontmost_antigravity_pid().or_else(any_antigravity_pid)?;
    let app = unsafe { AXUIElementCreateApplication(pid) };
    if app.is_null() {
        return None;
    }
    let k = cfstr("AXManualAccessibility");
    unsafe {
        AXUIElementSetAttributeValue(app, k, kCFBooleanTrue);
        CFRelease(k);
    }

    let title = if let Some(win) = get_attr(app, "AXFocusedWindow") {
        let t = get_str_attr(win, "AXTitle");
        unsafe { CFRelease(win) };
        t
    } else if let Some(wins) = get_attr(app, "AXWindows") {
        let t = if unsafe { CFArrayGetCount(wins) } > 0 {
            let w = unsafe { CFArrayGetValueAtIndex(wins, 0) };
            get_str_attr(w, "AXTitle")
        } else {
            None
        };
        unsafe { CFRelease(wins) };
        t
    } else {
        None
    };

    unsafe { CFRelease(app) };
    title
}

fn find_message_input(el: AXUIElementRef, depth: usize, visited: &mut usize) -> Option<OwnedAX> {
    if depth > 50 || *visited > 2500 {
        return None;
    }
    *visited += 1;

    let role = get_str_attr(el, "AXRole").unwrap_or_default();
    if role == "AXTextArea" {
        let desc = get_str_attr(el, "AXDescription").unwrap_or_default();
        if desc == "Message input" {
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
            let c = unsafe { CFArrayGetValueAtIndex(ch, i) };
            if !c.is_null() {
                unsafe { CFRetain(c) };
                let found = find_message_input(c, depth + 1, visited);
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

fn collect_static_text(el: AXUIElementRef, depth: usize, out: &mut String) {
    if depth > 6 {
        return;
    }
    if get_str_attr(el, "AXRole").as_deref() == Some("AXStaticText") {
        if let Some(v) = get_str_attr(el, "AXValue") {
            out.push_str(&v);
        }
        return;
    }
    if let Some(ch) = get_attr(el, "AXChildren") {
        let n = unsafe { CFArrayGetCount(ch) };
        for i in 0..n {
            let c = unsafe { CFArrayGetValueAtIndex(ch, i) };
            if !c.is_null() {
                unsafe { CFRetain(c) };
                collect_static_text(c, depth + 1, out);
                unsafe { CFRelease(c) };
            }
        }
        unsafe { CFRelease(ch) };
    }
}

fn has_placeholder_sibling(composer_el: AXUIElementRef) -> bool {
    let Some(parent) = get_attr(composer_el, "AXParent") else {
        return false;
    };
    let mut found = false;
    if let Some(ch) = get_attr(parent, "AXChildren") {
        let n = unsafe { CFArrayGetCount(ch) };
        for i in 0..n {
            let c = unsafe { CFArrayGetValueAtIndex(ch, i) };
            if c.is_null() {
                continue;
            }
            if get_str_attr(c, "AXRole").as_deref() == Some("AXGroup") {
                let mut txt = String::new();
                collect_static_text(c, 0, &mut txt);
                if txt.contains("Ask anything") || !txt.trim().is_empty() {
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

fn subtree_has_cancel_button(el: AXUIElementRef, depth: usize, visited: &mut usize) -> bool {
    if depth > 10 || *visited > 160 {
        return false;
    }
    *visited += 1;
    if get_str_attr(el, "AXRole").as_deref() == Some("AXButton") {
        if let Some(desc) = get_str_attr(el, "AXDescription") {
            if desc.starts_with("Cancel") {
                return true;
            }
        }
    }
    if let Some(ch) = get_attr(el, "AXChildren") {
        let n = unsafe { CFArrayGetCount(ch) };
        for i in 0..n {
            let c = unsafe { CFArrayGetValueAtIndex(ch, i) };
            if !c.is_null() {
                unsafe { CFRetain(c) };
                let hit = subtree_has_cancel_button(c, depth + 1, visited);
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

fn detect_agent_running(composer_el: AXUIElementRef) -> bool {
    // Walk up 5 levels from Message input to reach the composer card container (which holds the toolbar)
    let mut cur = composer_el;
    unsafe { CFRetain(cur) };
    for _ in 0..5 {
        if let Some(parent) = get_attr(cur, "AXParent") {
            unsafe { CFRelease(cur) };
            cur = parent;
        } else {
            break;
        }
    }
    let mut visited = 0;
    let running = subtree_has_cancel_button(cur, 0, &mut visited);
    unsafe { CFRelease(cur) };
    running
}

fn is_text_blank(s: &str) -> bool {
    s.chars().all(|c| {
        c.is_whitespace()
            || matches!(c, '\u{200B}' | '\u{200C}' | '\u{200D}' | '\u{2060}' | '\u{FEFF}')
    })
}

fn collect_static_text_bounds(
    el: AXUIElementRef,
    depth: usize,
    min_y: &mut f64,
    max_y: &mut f64,
    max_right: &mut f64,
    found: &mut bool,
) {
    if depth > 6 {
        return;
    }
    if get_str_attr(el, "AXRole").as_deref() == Some("AXStaticText") {
        if let Some(r) = get_rect(el) {
            *min_y = (*min_y).min(r.y);
            *max_y = (*max_y).max(r.y + r.h);
            *max_right = (*max_right).max(r.x + r.w);
            *found = true;
        }
        return;
    }
    if let Some(ch) = get_attr(el, "AXChildren") {
        let n = unsafe { CFArrayGetCount(ch) };
        for i in 0..n {
            let c = unsafe { CFArrayGetValueAtIndex(ch, i) };
            if !c.is_null() {
                unsafe { CFRetain(c) };
                collect_static_text_bounds(c, depth + 1, min_y, max_y, max_right, found);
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
) -> (bool, Option<f64>) {
    if live_text.is_empty() {
        return (true, None);
    }
    if live_text.contains('\n') || rect.h > 48.0 {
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
    let mut min_y = f64::INFINITY;
    let mut max_y = f64::NEG_INFINITY;
    let mut max_right = f64::NEG_INFINITY;
    let mut found = false;
    collect_static_text_bounds(
        composer_el,
        0,
        &mut min_y,
        &mut max_y,
        &mut max_right,
        &mut found,
    );
    if found {
        if max_y - min_y > 30.0 {
            return (false, None);
        }
        if max_right > rect.x + 2.0 && max_right < rect.x + rect.w {
            return (true, Some(max_right));
        }
    }

    // Tier 3: caller falls back to AppKit NSFont width measurement
    (true, None)
}

pub fn live_composer_text(composer_el: AXUIElementRef) -> String {
    // Chromium/Lexical caches stale AXValue on contenteditable after Backspace/delete.
    // The placeholder sibling & live child AXStaticText nodes always reflect the true DOM state.
    if has_placeholder_sibling(composer_el) {
        return String::new();
    }
    let mut live = String::new();
    collect_static_text(composer_el, 0, &mut live);
    if !is_text_blank(&live) {
        return live;
    }
    // If no placeholder sibling AND no child static text, check AXChildren count:
    // empty Lexical paragraph has no AXStaticText children at all.
    String::new()
}

pub fn inspect_composer(pid: i32) -> Option<ComposerInfo> {
    let app = unsafe { AXUIElementCreateApplication(pid) };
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

    let window_title = get_str_attr(win, "AXTitle").unwrap_or_default();
    let win_rect = get_rect(win);

    // Check AXFocusedUIElement: fast path for composer + detect if another input/menu is focused
    let mut composer_el: Option<OwnedAX> = None;
    let mut other_input_focused = false;
    if let Some(focused) = get_attr(app, "AXFocusedUIElement") {
        let role = get_str_attr(focused, "AXRole").unwrap_or_default();
        let desc = get_str_attr(focused, "AXDescription").unwrap_or_default();
        if role == "AXTextArea" && desc == "Message input" {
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
        let mut visited = 0;
        composer_el = find_message_input(win, 0, &mut visited);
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

    let live_text = live_composer_text(element.as_ptr());
    let is_empty = is_text_blank(&live_text);
    let is_focused = get_bool_attr(element.as_ptr(), "AXFocused").unwrap_or(false);
    let is_agent_running = detect_agent_running(element.as_ptr());
    let (caret_at_end, text_end_x) = if is_empty {
        (true, None)
    } else {
        inspect_caret_and_text_end(element.as_ptr(), rect, &live_text)
    };

    Some(ComposerInfo {
        window_title,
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

/// Focuses the Antigravity composer and injects Unicode text directly via CGEvent
/// (triggers native DOM/React input events without touching the user's clipboard).
pub fn insert_into_composer(composer: &ComposerInfo, text: &str) -> bool {
    if !composer.is_focused {
        let k_foc = cfstr("AXFocused");
        unsafe {
            AXUIElementSetAttributeValue(composer.element.as_ptr(), k_foc, kCFBooleanTrue);
            CFRelease(k_foc);
        }
        std::thread::sleep(Duration::from_millis(35));
    }

    let utf16: Vec<u16> = text.encode_utf16().collect();
    if utf16.is_empty() {
        return false;
    }

    // CGEventKeyboardSetUnicodeString supports up to 20 UTF-16 code units per event
    for chunk in utf16.chunks(16) {
        unsafe {
            let down = CGEventCreateKeyboardEvent(ptr::null(), 0, true);
            if down.is_null() {
                return false;
            }
            CGEventSetFlags(down, 0);
            CGEventKeyboardSetUnicodeString(down, chunk.len(), chunk.as_ptr());
            CGEventPost(K_CG_HID_EVENT_TAP, down);
            CFRelease(down);

            let up = CGEventCreateKeyboardEvent(ptr::null(), 0, false);
            if !up.is_null() {
                CGEventSetFlags(up, 0);
                CGEventPost(K_CG_HID_EVENT_TAP, up);
                CFRelease(up);
            }
        }
        std::thread::sleep(Duration::from_millis(2));
    }

    true
}

/// Inserts text into the Antigravity composer and immediately sends it via a Return keypress.
pub fn insert_and_submit(composer: &ComposerInfo, text: &str) -> bool {
    if !insert_into_composer(composer, text) {
        return false;
    }
    // Brief settle so Lexical/React commits the inserted Unicode chunks before Return
    std::thread::sleep(Duration::from_millis(35));
    const KEYCODE_RETURN: u16 = 36;
    unsafe {
        let down = CGEventCreateKeyboardEvent(ptr::null(), KEYCODE_RETURN, true);
        if down.is_null() {
            return false;
        }
        CGEventSetFlags(down, 0);
        CGEventPost(K_CG_HID_EVENT_TAP, down);
        CFRelease(down);

        let up = CGEventCreateKeyboardEvent(ptr::null(), KEYCODE_RETURN, false);
        if !up.is_null() {
            CGEventSetFlags(up, 0);
            CGEventPost(K_CG_HID_EVENT_TAP, up);
            CFRelease(up);
        }
    }
    true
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
}
