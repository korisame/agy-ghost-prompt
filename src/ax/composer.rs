use super::matchers::{
    extract_conversation_id_from_url, has_hidden_dom_class, is_cancel_generation_button_match,
    is_composer_description, is_composer_dom_classes, is_new_conversation_url,
    is_placeholder_sibling_match, is_text_blank, rect_overlaps_composer,
};
use super::sidebar::{find_antigravity_web_area, window_best_title};
use super::{
    cfstr, create_app_element, get_attr, get_bool_attr, get_rect, get_str_attr,
    get_str_list_attr, get_url_attr, kCFBooleanTrue, AXUIElementCopyParameterizedAttributeValue,
    AXUIElementPerformAction, AXUIElementRef, AXUIElementSetAttributeValue, AXValueCreate,
    AXValueGetValue, CFArrayGetCount, CFArrayGetValueAtIndex, CFRelease, CFRetain, CFRange,
    CGRect, CGEventCreate, CGEventCreateKeyboardEvent, CGEventCreateMouseEvent,
    CGEventGetLocation, CGEventKeyboardSetUnicodeString, CGEventPost, CGEventSetFlags,
    CGEventSetIntegerValueField, CGEventSourceCreate, CGEventSourceFlagsState, CGPoint,
    CFTypeRef, CGWarpMouseCursorPosition, OwnedAX, Rect, AGY_SYNTHETIC_EVENT_TAG,
    AX_WALK_BUDGET, K_AX_VALUE_CFRANGE_TYPE, K_AX_VALUE_CGRECT_TYPE, K_CG_EVENT_LEFT_MOUSE_DOWN,
    K_CG_EVENT_LEFT_MOUSE_UP, K_CG_EVENT_SOURCE_STATE_HID_SYSTEM_STATE,
    K_CG_EVENT_SOURCE_STATE_PRIVATE, K_CG_EVENT_SOURCE_USER_DATA, K_CG_HID_EVENT_TAP,
    K_CG_MOD_MASK_ANY, K_CG_MOUSE_BUTTON_LEFT,
};
use std::ffi::c_void;
use std::ptr;
use std::time::{Duration, Instant};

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


fn is_composer_textarea(el: AXUIElementRef, desc: &str) -> bool {
    is_composer_description(desc) || is_composer_dom_classes(&get_str_list_attr(el, "AXDOMClassList"))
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

pub(super) fn collect_static_text(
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

pub(super) fn click_point_and_restore_cursor(target: CGPoint) {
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

