use super::inline::next_word_chunk;
use super::tap::{
    digit_index_from_keycode, is_delete_or_undo_key, is_noop_on_empty_composer,
    publish_tap_snapshot, try_acquire_insert_guard,
    KEYCODE_BACKSPACE, KEYCODE_DOWN, KEYCODE_E, KEYCODE_ESCAPE, KEYCODE_F,
    KEYCODE_FORWARD_DELETE, KEYCODE_KP_ENTER, KEYCODE_LEFT, KEYCODE_O, KEYCODE_P,
    KEYCODE_R, KEYCODE_RETURN, KEYCODE_RIGHT, KEYCODE_SLASH, KEYCODE_SPACE, KEYCODE_TAB,
    KEYCODE_UP, KEYCODE_V, K_CG_EVENT_FLAG_MASK_ALTERNATE, K_CG_EVENT_FLAG_MASK_COMMAND,
    K_CG_EVENT_FLAG_MASK_CONTROL, K_CG_EVENT_FLAG_MASK_SHIFT,
};
use super::ui::detect_dark_mode;
use super::{
    daemon_log, pick_suggestion_with_fallback, schedule_refresh, wake_main_loop, DaemonState,
    DELETE_RECHECK_WINDOW_MS, STATE, TAB_INSERT_SUPPRESS_MS, TYPING_RECHECK_WINDOW_MS,
};
use crate::ax;
use crate::dock::{self, DockClickAction, DockExecuteMode, ToastKind};
use crate::learning;
use crate::prefs;
use crate::state::{load_state, normalize_title, state_path};
use crate::stats;
use objc2::MainThreadMarker;
use std::fs;
use std::time::{Duration, Instant};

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

pub(super) fn toggle_ghost_dock(mtm: MainThreadMarker, force_open: bool) {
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

pub(super) struct AcceptPayload {
    pid: i32,
    insert_text: String,
    full_text: String,
    and_send: bool,
    first_accept: bool,
    conv_id: String,
    project_key: Option<String>,
}

pub(super) fn accept_active_at_index(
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



pub(super) fn spawn_accept_insertion(p: AcceptPayload) {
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

pub(super) fn spawn_word_insertion(pid: i32, chunk: String) {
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

pub(super) fn process_key_event_on_main(mtm: MainThreadMarker, keycode: i64, flags: u64) {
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
