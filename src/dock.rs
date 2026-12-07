use crate::ax;
use crate::hook;
use crate::learning;
use crate::state::{
    active_entries_sorted, append_rotated_log, is_generic_window_title, log_path, normalize_title,
    now_secs, titles_match_window, ActionChip, GhostState,
};
use crate::stats;
use objc2::rc::Retained;
use objc2::runtime::AnyObject;
use objc2::{define_class, msg_send, MainThreadMarker, MainThreadOnly};
use objc2_app_kit::{
    NSBackingStoreType, NSBox, NSBoxType, NSButton, NSColor, NSFloatingWindowLevel, NSFont,
    NSLineBreakMode, NSPanel, NSScreen, NSTextAlignment, NSTextField, NSWindowCollectionBehavior,
    NSWindowStyleMask,
};
use objc2_foundation::{NSObject, NSObjectProtocol, NSPoint, NSRect, NSSize, NSString};
use std::cell::RefCell;
use std::path::Path;
use std::process::Command;
use std::time::{Duration, Instant};

const MAX_DOCK_ROWS: usize = 9;
const DOCK_WIDTH: f64 = 580.0;
const HEADER_HEIGHT: f64 = 48.0;
const FOOTER_HEIGHT: f64 = 30.0;
const ROW_HEIGHT: f64 = 52.0;
const ROW_GAP: f64 = 4.0;
const PAD_X: f64 = 12.0;

#[derive(Debug, Clone)]
pub struct DockItem {
    pub conversation_id: String,
    pub display_title: String,
    pub saved_title: Option<String>,
    pub project_key: Option<String>,
    pub suggestions: Vec<String>,
    pub selected_sug_idx: usize,
    pub action: Option<ActionChip>,
    pub updated_at: u64,
}

impl DockItem {
    pub fn current_suggestion(&self) -> Option<&str> {
        self.suggestions
            .get(self.selected_sug_idx)
            .or_else(|| self.suggestions.first())
            .map(String::as_str)
    }
}

pub fn format_relative_age(updated_at: u64, now: u64) -> String {
    let diff = now.saturating_sub(updated_at);
    if diff < 60 {
        "now".to_string()
    } else if diff < 3600 {
        format!("{}m", diff / 60)
    } else if diff < 86_400 {
        format!("{}h", diff / 3600)
    } else {
        format!("{}d", diff / 86_400)
    }
}

struct RowWidgets {
    box_view: Retained<NSBox>,
    num_badge: Retained<NSBox>,
    num_label: Retained<NSTextField>,
    title_label: Retained<NSTextField>,
    meta_label: Retained<NSTextField>,
    suggestion_label: Retained<NSTextField>,
    hit_button: Retained<NSButton>,
}

thread_local! {
    static PENDING_CLICK_ROW: RefCell<Option<usize>> = const { RefCell::new(None) };
}

pub fn take_pending_click_row() -> Option<usize> {
    PENDING_CLICK_ROW.with(|c| c.borrow_mut().take())
}

define_class!(
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "AgyGhostDockClickTarget"]
    struct DockClickTarget;

    unsafe impl NSObjectProtocol for DockClickTarget {}

    impl DockClickTarget {
        #[unsafe(method(onRowClick:))]
        fn on_row_click(&self, sender: &NSButton) {
            let tag = sender.tag();
            if tag >= 0 {
                PENDING_CLICK_ROW.with(|c| *c.borrow_mut() = Some(tag as usize));
                crate::overlay::request_dock_click_dispatch();
            }
        }
    }
);

impl DockClickTarget {
    fn new(mtm: MainThreadMarker) -> Retained<Self> {
        unsafe { msg_send![mtm.alloc::<Self>(), init] }
    }
}

pub struct DockUI {
    panel: Retained<NSPanel>,
    container: Retained<NSBox>,
    header_title: Retained<NSTextField>,
    header_count: Retained<NSTextField>,
    empty_label: Retained<NSTextField>,
    footer_label: Retained<NSTextField>,
    rows: Vec<RowWidgets>,
    _click_target: Retained<DockClickTarget>,
    pub items: Vec<DockItem>,
    pub selected_row: usize,
    pub visible: bool,
    dark_mode: bool,
}

impl DockUI {
    pub fn new(mtm: MainThreadMarker, dark: bool) -> Self {
        let init_rect = NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(DOCK_WIDTH, 220.0));
        let style = NSWindowStyleMask::Borderless | NSWindowStyleMask::NonactivatingPanel;
        let panel = NSPanel::initWithContentRect_styleMask_backing_defer(
            mtm.alloc::<NSPanel>(),
            init_rect,
            style,
            NSBackingStoreType::Buffered,
            false,
        );
        panel.setOpaque(false);
        panel.setBackgroundColor(Some(&NSColor::clearColor()));
        panel.setHasShadow(true);
        panel.setIgnoresMouseEvents(false);
        panel.setLevel(NSFloatingWindowLevel + 2);
        panel.setCollectionBehavior(
            NSWindowCollectionBehavior::CanJoinAllSpaces
                | NSWindowCollectionBehavior::Transient
                | NSWindowCollectionBehavior::IgnoresCycle,
        );

        let container = NSBox::initWithFrame(mtm.alloc::<NSBox>(), init_rect);
        container.setBoxType(NSBoxType::Custom);
        container.setCornerRadius(12.0);
        container.setBorderWidth(1.0);
        container.setContentViewMargins(NSSize::new(0.0, 0.0));

        let header_title = NSTextField::labelWithString(&NSString::from_str("Ghost Dock"), mtm);
        header_title.setFont(Some(&NSFont::boldSystemFontOfSize(14.0)));
        header_title.setEditable(false);
        header_title.setSelectable(false);

        let header_count = NSTextField::labelWithString(&NSString::from_str(""), mtm);
        header_count.setFont(Some(&NSFont::systemFontOfSize(11.5)));
        header_count.setAlignment(NSTextAlignment::Right);
        header_count.setEditable(false);
        header_count.setSelectable(false);

        let empty_label = NSTextField::labelWithString(
            &NSString::from_str("No pending ghost prompts yet. Finish a turn in Antigravity and press ⌥⇧G."),
            mtm,
        );
        empty_label.setFont(Some(&NSFont::systemFontOfSize(13.0)));
        empty_label.setAlignment(NSTextAlignment::Center);
        empty_label.setEditable(false);
        empty_label.setSelectable(false);

        let footer_label = NSTextField::labelWithString(
            &NSString::from_str("↑↓ Select · ←→ Cycle · ↵ Jump & Paste · ⌥↵ Send · Tab Jump · ⌥O Open · ⌥P Prefs · Esc"),
            mtm,
        );
        footer_label.setFont(Some(&NSFont::systemFontOfSize(10.5)));
        footer_label.setAlignment(NSTextAlignment::Center);
        footer_label.setEditable(false);
        footer_label.setSelectable(false);

        container.addSubview(&header_title);
        container.addSubview(&header_count);
        container.addSubview(&empty_label);
        container.addSubview(&footer_label);

        let click_target = DockClickTarget::new(mtm);
        let mut rows = Vec::with_capacity(MAX_DOCK_ROWS);
        for i in 0..MAX_DOCK_ROWS {
            let r_rect = NSRect::new(
                NSPoint::new(PAD_X, 0.0),
                NSSize::new(DOCK_WIDTH - PAD_X * 2.0, ROW_HEIGHT),
            );
            let box_view = NSBox::initWithFrame(mtm.alloc::<NSBox>(), r_rect);
            box_view.setBoxType(NSBoxType::Custom);
            box_view.setCornerRadius(8.0);
            box_view.setBorderWidth(1.0);
            box_view.setContentViewMargins(NSSize::new(0.0, 0.0));

            let num_badge = NSBox::initWithFrame(
                mtm.alloc::<NSBox>(),
                NSRect::new(NSPoint::new(10.0, 15.0), NSSize::new(22.0, 22.0)),
            );
            num_badge.setBoxType(NSBoxType::Custom);
            num_badge.setCornerRadius(5.0);
            num_badge.setBorderWidth(0.0);
            num_badge.setContentViewMargins(NSSize::new(0.0, 0.0));

            let num_label =
                NSTextField::labelWithString(&NSString::from_str(&format!("{}", i + 1)), mtm);
            num_label.setFont(Some(&NSFont::boldSystemFontOfSize(11.0)));
            num_label.setAlignment(NSTextAlignment::Center);
            num_label.setFrame(NSRect::new(NSPoint::new(0.0, 3.0), NSSize::new(22.0, 16.0)));
            num_badge.addSubview(&num_label);

            let title_label = NSTextField::labelWithString(&NSString::from_str(""), mtm);
            title_label.setFont(Some(&NSFont::boldSystemFontOfSize(12.5)));
            title_label.setMaximumNumberOfLines(1);
            title_label.setLineBreakMode(NSLineBreakMode::ByTruncatingTail);
            title_label.setFrame(NSRect::new(
                NSPoint::new(40.0, 27.0),
                NSSize::new(DOCK_WIDTH - PAD_X * 2.0 - 210.0, 18.0),
            ));

            let meta_label = NSTextField::labelWithString(&NSString::from_str(""), mtm);
            meta_label.setFont(Some(&NSFont::systemFontOfSize(10.5)));
            meta_label.setAlignment(NSTextAlignment::Right);
            meta_label.setMaximumNumberOfLines(1);
            meta_label.setLineBreakMode(NSLineBreakMode::ByTruncatingTail);
            meta_label.setFrame(NSRect::new(
                NSPoint::new(DOCK_WIDTH - PAD_X * 2.0 - 168.0, 28.0),
                NSSize::new(158.0, 16.0),
            ));

            let suggestion_label = NSTextField::labelWithString(&NSString::from_str(""), mtm);
            suggestion_label.setFont(Some(&NSFont::systemFontOfSize(12.5)));
            suggestion_label.setMaximumNumberOfLines(1);
            suggestion_label.setLineBreakMode(NSLineBreakMode::ByTruncatingTail);
            suggestion_label.setFrame(NSRect::new(
                NSPoint::new(40.0, 7.0),
                NSSize::new(DOCK_WIDTH - PAD_X * 2.0 - 52.0, 18.0),
            ));

            let hit_button = NSButton::initWithFrame(
                mtm.alloc::<NSButton>(),
                NSRect::new(
                    NSPoint::new(0.0, 0.0),
                    NSSize::new(DOCK_WIDTH - PAD_X * 2.0, ROW_HEIGHT),
                ),
            );
            hit_button.setBordered(false);
            hit_button.setTransparent(true);
            hit_button.setTitle(&NSString::from_str(""));
            hit_button.setTag(i as isize);
            let obj: &AnyObject = &click_target;
            unsafe {
                hit_button.setTarget(Some(obj));
                hit_button.setAction(Some(objc2::sel!(onRowClick:)));
            }

            box_view.addSubview(&num_badge);
            box_view.addSubview(&title_label);
            box_view.addSubview(&meta_label);
            box_view.addSubview(&suggestion_label);
            box_view.addSubview(&hit_button);
            box_view.setHidden(true);
            container.addSubview(&box_view);

            rows.push(RowWidgets {
                box_view,
                num_badge,
                num_label,
                title_label,
                meta_label,
                suggestion_label,
                hit_button,
            });
        }

        panel.setContentView(Some(&container));
        Self {
            panel,
            container,
            header_title,
            header_count,
            empty_label,
            footer_label,
            rows,
            _click_target: click_target,
            items: Vec::new(),
            selected_row: 0,
            visible: false,
            dark_mode: dark,
        }
    }

    pub fn open(
        &mut self,
        mtm: MainThreadMarker,
        ghost_state: &GhostState,
        max_age: u64,
        dark: bool,
    ) {
        let now = now_secs();
        let entries = active_entries_sorted(ghost_state, now, max_age);
        self.items = entries
            .into_iter()
            .take(MAX_DOCK_ROWS)
            .map(|e| {
                let live_title = hook::live_title_for_conversation_fast(&e.conversation_id)
                    .or_else(|| e.window_title.clone())
                    .filter(|t| !is_generic_window_title(t))
                    .unwrap_or_else(|| "Untitled conversation".to_string());
                let action = e.primary_existing_action().cloned();
                DockItem {
                    conversation_id: e.conversation_id.clone(),
                    display_title: live_title,
                    saved_title: e.window_title.clone(),
                    project_key: e.project_key.clone(),
                    suggestions: e.ranked_list(),
                    selected_sug_idx: 0,
                    action,
                    updated_at: e.updated_at,
                }
            })
            .collect();
        self.selected_row = 0;
        self.dark_mode = dark;
        self.layout_and_paint(mtm, now);
        self.panel.orderFrontRegardless();
        self.visible = true;
    }

    pub fn hide(&mut self) {
        if self.visible {
            self.panel.orderOut(None);
            self.visible = false;
        }
    }

    pub fn move_selection(&mut self, mtm: MainThreadMarker, delta: isize) {
        if self.items.is_empty() {
            return;
        }
        let n = self.items.len();
        self.selected_row = if delta > 0 {
            (self.selected_row + 1) % n
        } else {
            (self.selected_row + n - 1) % n
        };
        self.paint_colors_and_text(now_secs());
        let _ = mtm;
    }

    pub fn cycle_selected_suggestion(&mut self, delta: isize) {
        if let Some(item) = self.items.get_mut(self.selected_row) {
            if item.suggestions.len() > 1 {
                let n = item.suggestions.len();
                item.selected_sug_idx = if delta > 0 {
                    (item.selected_sug_idx + 1) % n
                } else {
                    (item.selected_sug_idx + n - 1) % n
                };
                self.paint_colors_and_text(now_secs());
            }
        }
    }

    pub fn selected_item(&self) -> Option<DockItem> {
        self.items.get(self.selected_row).cloned()
    }

    pub fn item_at(&self, idx: usize) -> Option<DockItem> {
        self.items.get(idx).cloned()
    }

    fn layout_and_paint(&mut self, mtm: MainThreadMarker, now: u64) {
        let count = self.items.len();
        let body_h = if count == 0 {
            72.0
        } else {
            (count as f64) * ROW_HEIGHT + ((count - 1) as f64) * ROW_GAP + 8.0
        };
        let total_h = HEADER_HEIGHT + body_h + FOOTER_HEIGHT;

        let scr_frame = NSScreen::mainScreen(mtm)
            .or_else(|| NSScreen::screens(mtm).firstObject())
            .map(|s| s.visibleFrame())
            .unwrap_or_else(|| {
                NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(1440.0, 900.0))
            });
        let x = scr_frame.origin.x + (scr_frame.size.width - DOCK_WIDTH) * 0.5;
        let y = scr_frame.origin.y + (scr_frame.size.height - total_h) * 0.64;

        self.panel.setFrame_display(
            NSRect::new(NSPoint::new(x, y), NSSize::new(DOCK_WIDTH, total_h)),
            true,
        );
        self.container.setFrame(NSRect::new(
            NSPoint::new(0.0, 0.0),
            NSSize::new(DOCK_WIDTH, total_h),
        ));

        self.header_title.setFrame(NSRect::new(
            NSPoint::new(16.0, total_h - 33.0),
            NSSize::new(220.0, 20.0),
        ));
        self.header_count.setFrame(NSRect::new(
            NSPoint::new(DOCK_WIDTH - 220.0, total_h - 32.0),
            NSSize::new(204.0, 18.0),
        ));
        self.footer_label.setFrame(NSRect::new(
            NSPoint::new(10.0, 7.0),
            NSSize::new(DOCK_WIDTH - 20.0, 16.0),
        ));

        if count == 0 {
            self.empty_label.setHidden(false);
            self.empty_label.setFrame(NSRect::new(
                NSPoint::new(20.0, FOOTER_HEIGHT + 24.0),
                NSSize::new(DOCK_WIDTH - 40.0, 22.0),
            ));
        } else {
            self.empty_label.setHidden(true);
        }

        let top_y = total_h - HEADER_HEIGHT - 2.0;
        for (i, rw) in self.rows.iter().enumerate() {
            if i < count {
                let row_y = top_y - ((i + 1) as f64) * ROW_HEIGHT - (i as f64) * ROW_GAP;
                rw.box_view.setFrame(NSRect::new(
                    NSPoint::new(PAD_X, row_y),
                    NSSize::new(DOCK_WIDTH - PAD_X * 2.0, ROW_HEIGHT),
                ));
                rw.hit_button.setFrame(NSRect::new(
                    NSPoint::new(0.0, 0.0),
                    NSSize::new(DOCK_WIDTH - PAD_X * 2.0, ROW_HEIGHT),
                ));
                rw.box_view.setHidden(false);
            } else {
                rw.box_view.setHidden(true);
            }
        }

        self.paint_colors_and_text(now);
    }

    fn paint_colors_and_text(&self, now: u64) {
        let dark = self.dark_mode;
        let bg = if dark {
            NSColor::colorWithSRGBRed_green_blue_alpha(0.095, 0.098, 0.122, 0.97)
        } else {
            NSColor::colorWithSRGBRed_green_blue_alpha(0.98, 0.985, 0.995, 0.98)
        };
        let border = if dark {
            NSColor::colorWithSRGBRed_green_blue_alpha(0.24, 0.25, 0.31, 0.95)
        } else {
            NSColor::colorWithSRGBRed_green_blue_alpha(0.80, 0.82, 0.86, 0.95)
        };
        let fg_primary = if dark {
            NSColor::colorWithSRGBRed_green_blue_alpha(0.94, 0.95, 0.98, 1.0)
        } else {
            NSColor::colorWithSRGBRed_green_blue_alpha(0.10, 0.12, 0.16, 1.0)
        };
        let fg_muted = if dark {
            NSColor::colorWithSRGBRed_green_blue_alpha(0.60, 0.63, 0.70, 1.0)
        } else {
            NSColor::colorWithSRGBRed_green_blue_alpha(0.40, 0.44, 0.52, 1.0)
        };
        let fg_sub = if dark {
            NSColor::colorWithSRGBRed_green_blue_alpha(0.76, 0.79, 0.86, 1.0)
        } else {
            NSColor::colorWithSRGBRed_green_blue_alpha(0.26, 0.30, 0.38, 1.0)
        };

        self.container.setFillColor(&bg);
        self.container.setBorderColor(&border);
        self.header_title.setTextColor(Some(&fg_primary));
        self.header_count.setTextColor(Some(&fg_muted));
        self.empty_label.setTextColor(Some(&fg_muted));
        self.footer_label.setTextColor(Some(&fg_muted));

        let count_text = match self.items.len() {
            0 => "0 ready chats".to_string(),
            1 => "1 ready chat".to_string(),
            n => format!("{} ready chats", n),
        };
        self.header_count
            .setStringValue(&NSString::from_str(&count_text));

        for (i, item) in self.items.iter().enumerate() {
            let Some(rw) = self.rows.get(i) else { break };
            let sel = i == self.selected_row;
            if sel {
                if dark {
                    rw.box_view
                        .setFillColor(&NSColor::colorWithSRGBRed_green_blue_alpha(
                            0.18, 0.24, 0.36, 0.95,
                        ));
                    rw.box_view
                        .setBorderColor(&NSColor::colorWithSRGBRed_green_blue_alpha(
                            0.36, 0.56, 0.92, 0.90,
                        ));
                    rw.num_badge
                        .setFillColor(&NSColor::colorWithSRGBRed_green_blue_alpha(
                            0.31, 0.52, 0.94, 1.0,
                        ));
                    rw.num_label.setTextColor(Some(&NSColor::whiteColor()));
                } else {
                    rw.box_view
                        .setFillColor(&NSColor::colorWithSRGBRed_green_blue_alpha(
                            0.89, 0.93, 0.99, 1.0,
                        ));
                    rw.box_view
                        .setBorderColor(&NSColor::colorWithSRGBRed_green_blue_alpha(
                            0.25, 0.50, 0.90, 0.85,
                        ));
                    rw.num_badge
                        .setFillColor(&NSColor::colorWithSRGBRed_green_blue_alpha(
                            0.18, 0.45, 0.90, 1.0,
                        ));
                    rw.num_label.setTextColor(Some(&NSColor::whiteColor()));
                }
            } else {
                if dark {
                    rw.box_view
                        .setFillColor(&NSColor::colorWithSRGBRed_green_blue_alpha(
                            0.13, 0.135, 0.165, 0.72,
                        ));
                    rw.box_view
                        .setBorderColor(&NSColor::colorWithSRGBRed_green_blue_alpha(
                            0.20, 0.21, 0.25, 0.55,
                        ));
                    rw.num_badge
                        .setFillColor(&NSColor::colorWithSRGBRed_green_blue_alpha(
                            0.20, 0.21, 0.26, 0.95,
                        ));
                } else {
                    rw.box_view
                        .setFillColor(&NSColor::colorWithSRGBRed_green_blue_alpha(
                            0.94, 0.95, 0.97, 0.90,
                        ));
                    rw.box_view
                        .setBorderColor(&NSColor::colorWithSRGBRed_green_blue_alpha(
                            0.85, 0.87, 0.91, 0.80,
                        ));
                    rw.num_badge
                        .setFillColor(&NSColor::colorWithSRGBRed_green_blue_alpha(
                            0.84, 0.86, 0.91, 1.0,
                        ));
                }
                rw.num_label.setTextColor(Some(&fg_muted));
            }

            rw.title_label
                .setStringValue(&NSString::from_str(&item.display_title));
            rw.title_label.setTextColor(Some(&fg_primary));

            let age = format_relative_age(item.updated_at, now);
            let mut meta_parts = Vec::new();
            if item.suggestions.len() > 1 {
                meta_parts.push(format!(
                    "{}/{}",
                    item.selected_sug_idx + 1,
                    item.suggestions.len()
                ));
            }
            if let Some(ref act) = item.action {
                meta_parts.push(format!("⌥O {}", act.label.trim_start_matches("Open ")));
            }
            meta_parts.push(age);
            rw.meta_label
                .setStringValue(&NSString::from_str(&meta_parts.join(" · ")));
            rw.meta_label.setTextColor(Some(&fg_muted));

            let preview = item
                .current_suggestion()
                .map(String::from)
                .or_else(|| item.action.as_ref().map(|a| format!("Direct action: {}", a.label)))
                .unwrap_or_default();
            rw.suggestion_label
                .setStringValue(&NSString::from_str(&preview));
            rw.suggestion_label.setTextColor(Some(&fg_sub));
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DockExecuteMode {
    FocusOnly,
    Insert,
    InsertAndSend,
}

fn window_matches_item(raw_window_title: &str, item: &DockItem) -> bool {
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
    std::thread::spawn(move || {
        let Some(pid) = ax::any_antigravity_pid() else {
            dock_log(&format!(
                "Dock exec [{:?}] aborted: Antigravity not running (target={:?})",
                mode, item.display_title
            ));
            return;
        };
        let _ = ax::activate_antigravity(pid);
        std::thread::sleep(Duration::from_millis(85));

        let active_title = ax::get_active_window_title();
        let already_on_chat = active_title
            .as_deref()
            .map(|t| window_matches_item(t, &item))
            .unwrap_or(false);

        let mut auto_expanded_pid: Option<i32> = None;
        let mut fallback_link_rect: Option<ax::Rect> = None;
        let switch_started_at = Instant::now();
        if !already_on_chat {
            let mut res = ax::switch_to_chat_by_title_detailed(pid, &item.display_title);
            if !res.switched {
                if let Some(saved) = item.saved_title.as_deref() {
                    if normalize_title(saved) != normalize_title(&item.display_title) {
                        res = ax::switch_to_chat_by_title_detailed(pid, saved);
                    }
                }
            }
            if !res.switched {
                dock_log(&format!(
                    "Dock exec [{:?}] switch failed for {:?} (active={:?}): {}",
                    mode, item.display_title, active_title, res.detail
                ));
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
            // Confirm navigation landed; if AXPress was ignored by a pointerdown handler, click once.
            if let Some(rect) = fallback_link_rect {
                std::thread::sleep(Duration::from_millis(320));
                let landed = ax::get_active_window_title()
                    .map(|t| window_matches_item(&t, &item))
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
            return;
        }
        let Some(text) = item.current_suggestion().map(String::from) else {
            dock_log(&format!(
                "Dock exec [{:?}] skipped: no suggestion for {:?}",
                mode, item.display_title
            ));
            return;
        };

        // Wait up to 2.2s for Antigravity's target chat & empty idle composer to mount and verify match
        let deadline = Instant::now() + Duration::from_millis(2200);
        let mut last_state = String::from("composer=none");
        let mut matched_non_empty_since: Option<Instant> = None;
        loop {
            if let Some(composer) = ax::inspect_composer(pid) {
                let title_ok = window_matches_item(&composer.window_title, &item);
                last_state = format!(
                    "title={:?} match={} empty={} running={} focused={}",
                    composer.window_title,
                    title_ok,
                    composer.is_empty,
                    composer.is_agent_running,
                    composer.is_focused
                );
                if title_ok && composer.is_empty && !composer.is_agent_running {
                    let send = mode == DockExecuteMode::InsertAndSend;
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
                        return;
                    }
                } else {
                    matched_non_empty_since = None;
                }
            }
            if switch_started_at.elapsed() >= Duration::from_millis(420) {
                if let Some(rect) = fallback_link_rect.as_ref().copied() {
                    let landed = ax::get_active_window_title()
                        .map(|t| window_matches_item(&t, &item))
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
                return;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    });
}

pub fn open_action_path(path: &str) -> bool {
    if path.trim().is_empty() || !Path::new(path).exists() {
        return false;
    }
    let ok = Command::new("/usr/bin/open").arg(path).spawn().is_ok();
    if ok {
        std::thread::spawn(stats::record_action_opened);
    }
    ok
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_relative_ages_compactly() {
        assert_eq!(format_relative_age(1000, 1020), "now");
        assert_eq!(format_relative_age(1000, 1180), "3m");
        assert_eq!(format_relative_age(1000, 1000 + 7200), "2h");
        assert_eq!(format_relative_age(1000, 1000 + 172_800), "2d");
    }
}
