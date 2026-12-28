use super::composer::{click_point_and_restore_cursor, collect_static_text};
use super::matchers::{
    classify_sidebar_candidate, classify_sidebar_nav, extract_conversation_id_from_url,
    is_antigravity_shell_url, is_antigravity_web_area, is_antigravity_web_area_title,
    is_toggle_sidebar_button, is_top_left_sidebar_toggle_candidate, SidebarLinkMatch,
    SidebarNavMatch,
};
use super::{
    cfstr, create_app_element, enable_manual_accessibility, get_attr, get_rect, get_str_attr,
    get_str_list_attr, get_url_attr, kCFBooleanTrue, AXError, AXUIElementPerformAction,
    AXUIElementRef, AXUIElementSetAttributeValue, CFArrayGetCount, CFArrayGetValueAtIndex,
    CFRelease, CFRetain, CGPoint, OwnedAX, Rect, AX_SWITCH_BUDGET, AX_WALK_BUDGET,
    K_AX_ERROR_SUCCESS,
};
use crate::state::{normalize_title, titles_match_window};
use std::time::{Duration, Instant};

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

/// Locates Antigravity's main shell `AXWebArea` inside `win`, skipping embedded third-party
/// browser preview `AXWebArea`s (whose DOM trees otherwise shadow Antigravity's sidebar and inputs).
pub(super) fn find_antigravity_web_area(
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
pub(super) fn window_best_title(win: AXUIElementRef, main_web: Option<&OwnedAX>) -> Option<String> {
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

