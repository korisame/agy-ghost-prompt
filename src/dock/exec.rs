use super::model::{push_ui_event, DockItem, DockUiEvent, ExecInFlightGuard, ToastKind, DOCK_EXEC_IN_FLIGHT};
use crate::ax;
use crate::hook;
use crate::learning;
use crate::state::{
    append_rotated_log, clear_suggestion, log_path, normalize_title, titles_match_window,
};
use crate::stats;
use std::process::Command;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DockExecuteMode {
    FocusOnly,
    Insert,
    InsertAndSend,
    /// Sends the suggestion to the target chat, removes it from the queue, and keeps Ghost Dock open.
    InsertAndStay,
}

fn short_title(title: &str) -> String {
    let t = title.trim();
    if t.chars().count() <= 30 {
        t.to_string()
    } else {
        let mut s: String = t.chars().take(29).collect();
        s.push('…');
        s
    }
}

fn window_matches_item(
    raw_window_title: &str,
    active_conv_id: Option<&str>,
    item: &DockItem,
) -> bool {
    if !item.conversation_id.is_empty() {
        if let Some(cid) = active_conv_id.filter(|c| !c.is_empty()) {
            return cid == item.conversation_id;
        }
    }
    let disp_norm = normalize_title(&item.display_title);
    if !disp_norm.is_empty() && titles_match_window(&disp_norm, raw_window_title) {
        return true;
    }
    if let Some(ref saved) = item.saved_title {
        let saved_norm = normalize_title(saved);
        if !saved_norm.is_empty() && titles_match_window(&saved_norm, raw_window_title) {
            return true;
        }
    }
    if !item.conversation_id.is_empty() {
        if let Ok(Some(cid)) = hook::resolve_conversation_id_for_window_title(raw_window_title) {
            return cid == item.conversation_id;
        }
    }
    false
}

fn dock_log(msg: &str) {
    append_rotated_log(&log_path(), msg);
}

/// Switches Antigravity to `item`'s conversation and, ONLY after verifying the active window
/// matches that exact conversation (preventing cross-session paste leaks), inserts/sends the suggestion.
pub fn execute_dock_action(item: DockItem, mode: DockExecuteMode) {
    if DOCK_EXEC_IN_FLIGHT
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        dock_log(&format!(
            "Dock exec [{:?}] ignored: another action already in flight",
            mode
        ));
        return;
    }
    std::thread::spawn(move || {
        let _guard = ExecInFlightGuard;
        let stay_open = mode == DockExecuteMode::InsertAndStay;
        let send = matches!(
            mode,
            DockExecuteMode::InsertAndSend | DockExecuteMode::InsertAndStay
        );
        let label = short_title(&item.display_title);

        let notify_fail = |msg: String| {
            if stay_open {
                push_ui_event(DockUiEvent::RefocusDockAfterStay {
                    toast: msg,
                    kind: ToastKind::Warning,
                });
            } else {
                push_ui_event(DockUiEvent::ShowToast {
                    text: msg,
                    kind: ToastKind::Warning,
                });
            }
        };

        let Some(pid) = ax::any_antigravity_pid() else {
            dock_log(&format!(
                "Dock exec [{:?}] aborted: Antigravity not running (target={:?})",
                mode, item.display_title
            ));
            notify_fail("Antigravity is not running".to_string());
            return;
        };
        let _ = ax::activate_antigravity(pid);
        std::thread::sleep(Duration::from_millis(85));

        let active_info = ax::get_active_window_info();
        let active_title = active_info.as_ref().map(|i| i.title.clone());
        let already_on_chat = active_info
            .as_ref()
            .map(|i| window_matches_item(&i.title, i.conversation_id.as_deref(), &item))
            .unwrap_or(false);

        let target_cid = (!item.conversation_id.is_empty()).then_some(item.conversation_id.as_str());
        let mut auto_expanded_pid: Option<i32> = None;
        let mut fallback_link_rect: Option<ax::Rect> = None;
        let switch_started_at = Instant::now();
        if !already_on_chat {
            let mut res = ax::switch_to_chat_detailed(pid, target_cid, &item.display_title);
            if !res.switched {
                if let Some(saved) = item.saved_title.as_deref() {
                    if normalize_title(saved) != normalize_title(&item.display_title) {
                        res = ax::switch_to_chat_detailed(pid, target_cid, saved);
                    }
                }
            }
            if !res.switched {
                dock_log(&format!(
                    "Dock exec [{:?}] switch failed for {:?} (active={:?}): {}",
                    mode, item.display_title, active_title, res.detail
                ));
                notify_fail(format!("Chat not found in sidebar: {}", label));
                return;
            }
            auto_expanded_pid = res.expanded_sidebar_pid;
            fallback_link_rect = res.link_rect;
            dock_log(&format!(
                "Dock switch [{:?}] -> {:?}: {}",
                res.method, item.display_title, res.detail
            ));
        }

        if mode == DockExecuteMode::FocusOnly {
            if let Some(rect) = fallback_link_rect {
                std::thread::sleep(Duration::from_millis(320));
                let landed = ax::get_active_window_info()
                    .map(|i| window_matches_item(&i.title, i.conversation_id.as_deref(), &item))
                    .unwrap_or(false);
                if !landed {
                    ax::click_rect_center_and_restore(rect);
                    dock_log(&format!(
                        "Dock focus click fallback triggered for {:?}",
                        item.display_title
                    ));
                }
            }
            if let Some(spid) = auto_expanded_pid {
                std::thread::sleep(Duration::from_millis(120));
                let _ = ax::toggle_sidebar(spid);
            }
            dock_log(&format!("Dock focused {:?}", item.display_title));
            push_ui_event(DockUiEvent::ShowToast {
                text: format!("Focused {}", label),
                kind: ToastKind::Info,
            });
            return;
        }
        let Some(text) = item.current_suggestion().map(String::from) else {
            dock_log(&format!(
                "Dock exec [{:?}] skipped: no suggestion for {:?}",
                mode, item.display_title
            ));
            notify_fail(format!("No suggestion ready for {}", label));
            return;
        };

        let deadline = Instant::now() + Duration::from_millis(2200);
        let mut last_state = String::from("composer=none");
        let mut matched_non_empty_since: Option<Instant> = None;
        loop {
            if let Some(composer) = ax::inspect_composer(pid) {
                let title_ok = window_matches_item(
                    &composer.window_title,
                    composer.conversation_id.as_deref(),
                    &item,
                );
                last_state = format!(
                    "title={:?} conv={:?} match={} empty={} running={} focused={}",
                    composer.window_title,
                    composer.conversation_id,
                    title_ok,
                    composer.is_empty,
                    composer.is_agent_running,
                    composer.is_focused
                );
                if title_ok && composer.is_empty && !composer.is_agent_running {
                    let ok = if send {
                        ax::insert_and_submit_verified(&composer, &text)
                    } else {
                        ax::insert_into_composer_verified(&composer, &text)
                    };
                    if let Some(spid) = auto_expanded_pid {
                        let _ = ax::toggle_sidebar(spid);
                    }
                    dock_log(&format!(
                        "Dock exec [{:?}] -> {:?} (inserted={}, sent={}): {:?}",
                        mode, item.display_title, ok, ok && send, text
                    ));
                    if ok {
                        stats::record_accepted(&text, send);
                        learning::record_accepted_offer(
                            &item.conversation_id,
                            &text,
                            item.project_key.as_deref(),
                        );
                        if send {
                            let _ =
                                clear_suggestion(&item.conversation_id, Some(&item.display_title));
                            push_ui_event(DockUiEvent::RemoveSent {
                                conversation_id: item.conversation_id.clone(),
                                title: item.display_title.clone(),
                                toast: format!("Sent to {}", label),
                                stay_open,
                            });
                        } else {
                            push_ui_event(DockUiEvent::ShowToast {
                                text: format!("Pasted into {}", label),
                                kind: ToastKind::Success,
                            });
                        }
                    } else {
                        notify_fail(format!("Could not focus composer in {}", label));
                    }
                    return;
                }
                if title_ok && !composer.is_empty && !composer.is_agent_running {
                    let since = *matched_non_empty_since.get_or_insert_with(Instant::now);
                    if since.elapsed() >= Duration::from_millis(350) {
                        if let Some(spid) = auto_expanded_pid {
                            let _ = ax::toggle_sidebar(spid);
                        }
                        dock_log(&format!(
                            "Dock exec [{:?}] focused {:?} without overwriting existing draft",
                            mode, item.display_title
                        ));
                        notify_fail(format!("Draft kept in {} (not overwritten)", label));
                        return;
                    }
                } else {
                    matched_non_empty_since = None;
                }
            }
            if switch_started_at.elapsed() >= Duration::from_millis(420) {
                if let Some(rect) = fallback_link_rect.as_ref().copied() {
                    let landed = ax::get_active_window_info()
                        .map(|i| window_matches_item(&i.title, i.conversation_id.as_deref(), &item))
                        .unwrap_or(false);
                    fallback_link_rect = None;
                    if !landed {
                        ax::wait_for_modifiers_release(Duration::from_millis(250));
                        ax::click_rect_center_and_restore(rect);
                        dock_log(&format!(
                            "Dock switch click fallback triggered for {:?}",
                            item.display_title
                        ));
                    }
                }
            }
            if Instant::now() >= deadline {
                if let Some(spid) = auto_expanded_pid {
                    let _ = ax::toggle_sidebar(spid);
                }
                dock_log(&format!(
                    "Dock exec [{:?}] timed out verifying {:?} ({})",
                    mode, item.display_title, last_state
                ));
                let msg = if last_state.contains("running=true") {
                    format!("{} is still running", label)
                } else {
                    format!("Timed out verifying {}", label)
                };
                notify_fail(msg);
                return;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    });
}

pub fn open_action_path(path: &str) -> bool {
    let trimmed = path.trim();
    if trimmed.is_empty() {
        return false;
    }
    let Ok(canon) = std::fs::canonicalize(trimmed) else {
        return false;
    };
    if !canon.to_string_lossy().starts_with('/') {
        return false;
    }
    let ok = Command::new("/usr/bin/open").arg(&canon).spawn().is_ok();
    if ok {
        stats::record_action_opened_async();
    }
    ok
}

