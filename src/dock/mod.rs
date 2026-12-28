mod exec;
mod model;
mod toast;

pub use exec::{execute_dock_action, open_action_path, DockExecuteMode};
pub use model::{
    drain_ui_events, is_exec_in_flight, take_pending_click_actions, DockClickAction, DockItem,
    DockUiEvent, ToastKind,
};
pub use toast::ToastUI;

use model::{
    attention_badge_text, build_context_footer, estimate_wrapped_lines, format_relative_age,
    fuzzy_matches_dock_item, push_click_action, AttentionBadgeStyle, DOCK_CAN_BECOME_KEY,
};
use crate::hook;
use crate::state::{
    active_entries_sorted, clear_suggestion, is_generic_window_title, normalize_title, now_secs,
    GhostState,
};
use crate::worker::{self, WorkerJob};
use objc2::rc::Retained;
use objc2::runtime::{AnyObject, ProtocolObject};
use objc2::{define_class, msg_send, DefinedClass, MainThreadMarker, MainThreadOnly};
use objc2_app_kit::{
    NSAnimationContext, NSAppearance, NSAppearanceCustomization, NSAppearanceNameAqua,
    NSAppearanceNameDarkAqua, NSApplication, NSBackingStoreType, NSBox, NSBoxType, NSButton,
    NSColor, NSControlTextEditingDelegate, NSEvent, NSFloatingWindowLevel, NSFont, NSImage,
    NSLineBreakMode, NSPanel, NSScreen, NSTextAlignment, NSTextField, NSTextFieldDelegate,
    NSTrackingArea, NSTrackingAreaOptions, NSVisualEffectBlendingMode, NSVisualEffectMaterial,
    NSVisualEffectState, NSVisualEffectView, NSWindowCollectionBehavior, NSWindowStyleMask,
};
use objc2_foundation::{
    NSNotification, NSObject, NSObjectProtocol, NSPoint, NSRect, NSSize, NSString,
};
use std::cell::Cell;
use std::collections::HashSet;
use std::path::Path;
use std::process::{Child, Command, Stdio};

const MAX_DOCK_ROWS: usize = 9;
const DOCK_WIDTH: f64 = 680.0;
const HEADER_HEIGHT: f64 = 48.0;
const SEARCH_BAR_HEIGHT: f64 = 34.0;
const FOOTER_HEIGHT: f64 = 30.0;
const COMPACT_ROW_HEIGHT: f64 = 50.0;
const ROW_GAP: f64 = 5.0;
const PAD_X: f64 = 12.0;
const DOCK_FADE_SECS: f64 = 0.11;
const EDIT_FIELD_TAG: isize = 9001;
const SEARCH_FIELD_TAG: isize = 9002;

fn set_sf_symbol(btn: &NSButton, symbol_name: &str, size: f64) -> bool {
    let name = NSString::from_str(symbol_name);
    let desc = NSString::from_str("");
    if let Some(img) = NSImage::imageWithSystemSymbolName_accessibilityDescription(&name, Some(&desc))
    {
        img.setSize(NSSize::new(size, size));
        img.setTemplate(true);
        btn.setImage(Some(&img));
        true
    } else {
        false
    }
}

define_class!(
    #[unsafe(super(NSPanel))]
    #[thread_kind = MainThreadOnly]
    #[name = "AgyGhostDockPanel"]
    struct DockPanel;

    unsafe impl NSObjectProtocol for DockPanel {}

    impl DockPanel {
        #[unsafe(method(canBecomeKeyWindow))]
        fn can_become_key_window(&self) -> bool {
            DOCK_CAN_BECOME_KEY.with(|c| c.get())
        }
    }
);

define_class!(
    #[unsafe(super(NSBox))]
    #[thread_kind = MainThreadOnly]
    #[name = "AgyGhostDockRowBox"]
    #[ivars = Cell<isize>]
    struct DockRowBox;

    unsafe impl NSObjectProtocol for DockRowBox {}

    impl DockRowBox {
        #[unsafe(method(mouseEntered:))]
        fn mouse_entered(&self, _event: &NSEvent) {
            let idx = self.ivars().get();
            if idx >= 0 {
                push_click_action(DockClickAction::HoverEnter(idx as usize));
            }
        }

        #[unsafe(method(mouseExited:))]
        fn mouse_exited(&self, _event: &NSEvent) {
            let idx = self.ivars().get();
            if idx >= 0 {
                push_click_action(DockClickAction::HoverExit(idx as usize));
            }
        }
    }
);

impl DockRowBox {
    fn new(mtm: MainThreadMarker, frame: NSRect, row_idx: usize) -> Retained<Self> {
        let this = mtm.alloc::<Self>().set_ivars(Cell::new(row_idx as isize));
        let view: Retained<Self> = unsafe { msg_send![super(this), initWithFrame: frame] };
        let opts = NSTrackingAreaOptions::MouseEnteredAndExited
            | NSTrackingAreaOptions::ActiveAlways
            | NSTrackingAreaOptions::InVisibleRect;
        let area = unsafe {
            NSTrackingArea::initWithRect_options_owner_userInfo(
                mtm.alloc::<NSTrackingArea>(),
                NSRect::new(NSPoint::new(0.0, 0.0), frame.size),
                opts,
                Some(&view),
                None,
            )
        };
        view.addTrackingArea(&area);
        view
    }
}

define_class!(
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "AgyGhostDockClickTarget"]
    struct DockClickTarget;

    unsafe impl NSObjectProtocol for DockClickTarget {}

    unsafe impl NSControlTextEditingDelegate for DockClickTarget {
        #[unsafe(method(controlTextDidChange:))]
        fn control_text_did_change(&self, note: &NSNotification) {
            let Some(obj) = note.object() else { return };
            let tag: isize = unsafe { msg_send![&obj, tag] };
            if tag == SEARCH_FIELD_TAG {
                let s: Retained<NSString> = unsafe { msg_send![&obj, stringValue] };
                push_click_action(DockClickAction::SearchChanged(s.to_string()));
            }
        }
    }

    unsafe impl NSTextFieldDelegate for DockClickTarget {}

    impl DockClickTarget {
        #[unsafe(method(onRowClick:))]
        fn on_row_click(&self, sender: &NSButton) {
            let tag = sender.tag();
            if tag >= 0 {
                push_click_action(DockClickAction::RowClick(tag as usize));
            }
        }

        #[unsafe(method(onSugPillClick:))]
        fn on_sug_pill_click(&self, sender: &NSButton) {
            let tag = sender.tag();
            if tag >= 0 {
                push_click_action(DockClickAction::SelectSuggestion(tag as usize));
            }
        }

        #[unsafe(method(onPasteClick:))]
        fn on_paste_click(&self, _sender: &NSButton) {
            push_click_action(DockClickAction::PasteSelected);
        }

        #[unsafe(method(onSendClick:))]
        fn on_send_click(&self, _sender: &NSButton) {
            push_click_action(DockClickAction::SendSelected);
        }

        #[unsafe(method(onSendStayClick:))]
        fn on_send_stay_click(&self, _sender: &NSButton) {
            push_click_action(DockClickAction::SendAndStaySelected);
        }

        #[unsafe(method(onEditClick:))]
        fn on_edit_click(&self, _sender: &NSButton) {
            push_click_action(DockClickAction::EditSelected);
        }

        #[unsafe(method(onOpenClick:))]
        fn on_open_click(&self, _sender: &NSButton) {
            push_click_action(DockClickAction::OpenActionSelected);
        }

        #[unsafe(method(onQuickLookClick:))]
        fn on_quick_look_click(&self, _sender: &NSButton) {
            push_click_action(DockClickAction::QuickLookSelected);
        }

        #[unsafe(method(onDismissClick:))]
        fn on_dismiss_click(&self, _sender: &NSButton) {
            push_click_action(DockClickAction::DismissSelected);
        }

        #[unsafe(method(onFilterToggle:))]
        fn on_filter_toggle(&self, _sender: &NSButton) {
            push_click_action(DockClickAction::ToggleRecentFilter);
        }
    }
);

impl DockClickTarget {
    fn new(mtm: MainThreadMarker) -> Retained<Self> {
        unsafe { msg_send![mtm.alloc::<Self>(), init] }
    }
}

pub(super) fn configure_layer_rounded(view: &AnyObject, radius: f64, border_w: f64) {
    unsafe {
        let _: () = msg_send![view, setWantsLayer: true];
        let layer: *mut AnyObject = msg_send![view, layer];
        if !layer.is_null() {
            let _: () = msg_send![layer, setCornerRadius: radius];
            let _: () = msg_send![layer, setMasksToBounds: true];
            let _: () = msg_send![layer, setBorderWidth: border_w];
        }
    }
}

pub(super) fn apply_appearance(panel: &NSPanel, dark: bool) {
    let name = unsafe {
        if dark {
            NSAppearanceNameDarkAqua
        } else {
            NSAppearanceNameAqua
        }
    };
    if let Some(app) = NSAppearance::appearanceNamed(name) {
        panel.setAppearance(Some(&app));
    }
}

fn make_action_button(
    mtm: MainThreadMarker,
    target: &DockClickTarget,
    sel: objc2::runtime::Sel,
    title: &str,
    symbol: Option<&str>,
    tag: isize,
) -> (Retained<NSBox>, Retained<NSButton>) {
    let box_v = NSBox::initWithFrame(
        mtm.alloc::<NSBox>(),
        NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(64.0, 23.0)),
    );
    box_v.setBoxType(NSBoxType::Custom);
    box_v.setCornerRadius(6.0);
    box_v.setBorderWidth(0.75);
    box_v.setContentViewMargins(NSSize::new(0.0, 0.0));

    let btn = NSButton::initWithFrame(
        mtm.alloc::<NSButton>(),
        NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(64.0, 23.0)),
    );
    btn.setBordered(false);
    btn.setFont(Some(&NSFont::systemFontOfSize_weight(11.0, 0.23)));
    btn.setTitle(&NSString::from_str(title));
    btn.setTag(tag);
    if let Some(sym) = symbol {
        let _ = set_sf_symbol(&btn, sym, 11.0);
        unsafe {
            // NSImageLeading = 7
            let _: () = msg_send![&btn, setImagePosition: if title.is_empty() { 1isize } else { 7isize }];
        }
    }
    let obj: &AnyObject = target;
    unsafe {
        btn.setTarget(Some(obj));
        btn.setAction(Some(sel));
    }
    box_v.addSubview(&btn);
    (box_v, btn)
}

struct RowWidgets {
    box_view: Retained<DockRowBox>,
    num_badge: Retained<NSBox>,
    num_label: Retained<NSTextField>,
    title_label: Retained<NSTextField>,
    att_badge: Retained<NSBox>,
    att_label: Retained<NSTextField>,
    meta_label: Retained<NSTextField>,
    snippet_box: Retained<NSBox>,
    snippet_label: Retained<NSTextField>,
    suggestion_label: Retained<NSTextField>,
    hit_button: Retained<NSButton>,
}

pub struct DockUI {
    panel: Retained<DockPanel>,
    effect_view: Retained<NSVisualEffectView>,
    border_box: Retained<NSBox>,
    header_title: Retained<NSTextField>,
    header_hotkey_badge: Retained<NSBox>,
    header_hotkey_label: Retained<NSTextField>,
    filter_box: Retained<NSBox>,
    filter_btn: Retained<NSButton>,
    header_count: Retained<NSTextField>,
    search_box: Retained<NSBox>,
    search_field: Retained<NSTextField>,
    empty_label: Retained<NSTextField>,
    footer_label: Retained<NSTextField>,
    rows: Vec<RowWidgets>,
    // Shared controls reparented / positioned cleanly inside the active expanded row
    edit_box: Retained<NSBox>,
    edit_field: Retained<NSTextField>,
    sug_pills: Vec<(Retained<NSBox>, Retained<NSButton>)>,
    btn_paste: (Retained<NSBox>, Retained<NSButton>),
    btn_send: (Retained<NSBox>, Retained<NSButton>),
    btn_send_stay: (Retained<NSBox>, Retained<NSButton>),
    btn_edit: (Retained<NSBox>, Retained<NSButton>),
    btn_ql: (Retained<NSBox>, Retained<NSButton>),
    btn_open: (Retained<NSBox>, Retained<NSButton>),
    btn_dismiss: (Retained<NSBox>, Retained<NSButton>),
    _click_target: Retained<DockClickTarget>,
    pub all_items: Vec<DockItem>,
    pub filtered_indices: Vec<usize>,
    pub selected_row: usize,
    pub hovered_row: Option<usize>,
    pub visible: bool,
    pub editing: bool,
    pub searching: bool,
    pub recent_only: bool,
    pub search_query: String,
    pub running_total: usize,
    regenerating_ids: HashSet<String>,
    ql_child: Option<(String, Child)>,
    dark_mode: bool,
}

impl DockUI {
    pub fn new(mtm: MainThreadMarker, dark: bool) -> Self {
        let init_rect = NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(DOCK_WIDTH, 260.0));
        let style = NSWindowStyleMask::Borderless | NSWindowStyleMask::NonactivatingPanel;
        let panel: Retained<DockPanel> = unsafe {
            msg_send![
                mtm.alloc::<DockPanel>(),
                initWithContentRect: init_rect,
                styleMask: style,
                backing: NSBackingStoreType::Buffered,
                defer: false
            ]
        };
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
        apply_appearance(&panel, dark);

        let effect_view = NSVisualEffectView::initWithFrame(mtm.alloc::<NSVisualEffectView>(), init_rect);
        effect_view.setBlendingMode(NSVisualEffectBlendingMode::BehindWindow);
        effect_view.setState(NSVisualEffectState::Active);
        effect_view.setMaterial(if dark {
            NSVisualEffectMaterial::HUDWindow
        } else {
            NSVisualEffectMaterial::Popover
        });
        configure_layer_rounded(&effect_view, 14.0, 0.0);

        let border_box = NSBox::initWithFrame(mtm.alloc::<NSBox>(), init_rect);
        border_box.setBoxType(NSBoxType::Custom);
        border_box.setCornerRadius(14.0);
        border_box.setBorderWidth(1.0);
        border_box.setContentViewMargins(NSSize::new(0.0, 0.0));

        let click_target = DockClickTarget::new(mtm);
        let delegate_proto = ProtocolObject::from_ref(&*click_target);

        let header_title = NSTextField::labelWithString(&NSString::from_str("Ghost Dock"), mtm);
        header_title.setFont(Some(&NSFont::boldSystemFontOfSize(14.5)));

        let header_hotkey_badge = NSBox::initWithFrame(
            mtm.alloc::<NSBox>(),
            NSRect::new(NSPoint::new(104.0, 0.0), NSSize::new(42.0, 18.0)),
        );
        header_hotkey_badge.setBoxType(NSBoxType::Custom);
        header_hotkey_badge.setCornerRadius(5.0);
        header_hotkey_badge.setBorderWidth(0.75);
        header_hotkey_badge.setContentViewMargins(NSSize::new(0.0, 0.0));
        let header_hotkey_label = NSTextField::labelWithString(&NSString::from_str("⌥⇧G"), mtm);
        header_hotkey_label.setFont(Some(&NSFont::monospacedSystemFontOfSize_weight(10.0, 0.2)));
        header_hotkey_label.setAlignment(NSTextAlignment::Center);
        header_hotkey_label.setFrame(NSRect::new(NSPoint::new(0.0, 2.0), NSSize::new(42.0, 14.0)));
        header_hotkey_badge.addSubview(&header_hotkey_label);

        let (filter_box, filter_btn) = make_action_button(
            mtm,
            &click_target,
            objc2::sel!(onFilterToggle:),
            "All",
            None,
            0,
        );

        let header_count = NSTextField::labelWithString(&NSString::from_str(""), mtm);
        header_count.setFont(Some(&NSFont::systemFontOfSize(11.5)));
        header_count.setAlignment(NSTextAlignment::Right);

        let search_box = NSBox::initWithFrame(
            mtm.alloc::<NSBox>(),
            NSRect::new(
                NSPoint::new(PAD_X, 0.0),
                NSSize::new(DOCK_WIDTH - PAD_X * 2.0, 28.0),
            ),
        );
        search_box.setBoxType(NSBoxType::Custom);
        search_box.setCornerRadius(8.0);
        search_box.setBorderWidth(1.0);
        search_box.setContentViewMargins(NSSize::new(0.0, 0.0));
        let search_field = NSTextField::initWithFrame(
            mtm.alloc::<NSTextField>(),
            NSRect::new(
                NSPoint::new(10.0, 4.0),
                NSSize::new(DOCK_WIDTH - PAD_X * 2.0 - 20.0, 20.0),
            ),
        );
        search_field.setBordered(false);
        search_field.setDrawsBackground(false);
        search_field.setFocusRingType(objc2_app_kit::NSFocusRingType::None);
        search_field.setFont(Some(&NSFont::systemFontOfSize(12.5)));
        search_field.setPlaceholderString(Some(&NSString::from_str(
            "Filter chats, projects, or suggested replies...",
        )));
        search_field.setTag(SEARCH_FIELD_TAG);
        unsafe { search_field.setDelegate(Some(delegate_proto)) };
        search_box.addSubview(&search_field);
        search_box.setHidden(true);

        let empty_label = NSTextField::labelWithString(
            &NSString::from_str(
                "No pending ghost prompts yet. Finish a turn in Antigravity and press ⌥⇧G.",
            ),
            mtm,
        );
        empty_label.setFont(Some(&NSFont::systemFontOfSize(13.0)));
        empty_label.setAlignment(NSTextAlignment::Center);

        let footer_label = NSTextField::labelWithString(&NSString::from_str(""), mtm);
        footer_label.setFont(Some(&NSFont::systemFontOfSize(10.5)));
        footer_label.setAlignment(NSTextAlignment::Center);
        footer_label.setLineBreakMode(NSLineBreakMode::ByTruncatingTail);

        border_box.addSubview(&header_title);
        border_box.addSubview(&header_hotkey_badge);
        border_box.addSubview(&filter_box);
        border_box.addSubview(&header_count);
        border_box.addSubview(&search_box);
        border_box.addSubview(&empty_label);
        border_box.addSubview(&footer_label);

        let mut rows = Vec::with_capacity(MAX_DOCK_ROWS);
        let row_w = DOCK_WIDTH - PAD_X * 2.0;
        for i in 0..MAX_DOCK_ROWS {
            let r_rect = NSRect::new(
                NSPoint::new(PAD_X, 0.0),
                NSSize::new(row_w, COMPACT_ROW_HEIGHT),
            );
            let box_view = DockRowBox::new(mtm, r_rect, i);
            box_view.setBoxType(NSBoxType::Custom);
            box_view.setCornerRadius(10.0);
            box_view.setBorderWidth(1.0);
            box_view.setContentViewMargins(NSSize::new(0.0, 0.0));

            let num_badge = NSBox::initWithFrame(
                mtm.alloc::<NSBox>(),
                NSRect::new(NSPoint::new(11.0, 14.0), NSSize::new(22.0, 22.0)),
            );
            num_badge.setBoxType(NSBoxType::Custom);
            num_badge.setCornerRadius(6.0);
            num_badge.setBorderWidth(0.0);
            num_badge.setContentViewMargins(NSSize::new(0.0, 0.0));

            let num_label =
                NSTextField::labelWithString(&NSString::from_str(&format!("{}", i + 1)), mtm);
            num_label.setFont(Some(&NSFont::boldSystemFontOfSize(11.0)));
            num_label.setAlignment(NSTextAlignment::Center);
            num_label.setFrame(NSRect::new(NSPoint::new(0.0, 3.0), NSSize::new(22.0, 16.0)));
            num_badge.addSubview(&num_label);

            let title_label = NSTextField::labelWithString(&NSString::from_str(""), mtm);
            title_label.setFont(Some(&NSFont::boldSystemFontOfSize(13.0)));
            title_label.setMaximumNumberOfLines(1);
            title_label.setLineBreakMode(NSLineBreakMode::ByTruncatingTail);

            let att_badge = NSBox::initWithFrame(
                mtm.alloc::<NSBox>(),
                NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(72.0, 17.0)),
            );
            att_badge.setBoxType(NSBoxType::Custom);
            att_badge.setCornerRadius(5.0);
            att_badge.setBorderWidth(0.75);
            att_badge.setContentViewMargins(NSSize::new(0.0, 0.0));
            let att_label = NSTextField::labelWithString(&NSString::from_str(""), mtm);
            att_label.setFont(Some(&NSFont::systemFontOfSize_weight(9.8, 0.3)));
            att_label.setAlignment(NSTextAlignment::Center);
            att_label.setFrame(NSRect::new(NSPoint::new(0.0, 1.5), NSSize::new(72.0, 14.0)));
            att_badge.addSubview(&att_label);
            att_badge.setHidden(true);

            let meta_label = NSTextField::labelWithString(&NSString::from_str(""), mtm);
            meta_label.setFont(Some(&NSFont::systemFontOfSize(10.5)));
            meta_label.setAlignment(NSTextAlignment::Right);
            meta_label.setMaximumNumberOfLines(1);
            meta_label.setLineBreakMode(NSLineBreakMode::ByTruncatingTail);

            let snippet_box = NSBox::initWithFrame(
                mtm.alloc::<NSBox>(),
                NSRect::new(NSPoint::new(42.0, 0.0), NSSize::new(row_w - 54.0, 30.0)),
            );
            snippet_box.setBoxType(NSBoxType::Custom);
            snippet_box.setCornerRadius(6.0);
            snippet_box.setBorderWidth(0.75);
            snippet_box.setContentViewMargins(NSSize::new(0.0, 0.0));
            let snippet_label = NSTextField::labelWithString(&NSString::from_str(""), mtm);
            snippet_label.setFont(Some(&NSFont::systemFontOfSize(11.0)));
            snippet_label.setUsesSingleLineMode(false);
            snippet_label.setMaximumNumberOfLines(2);
            snippet_label.setLineBreakMode(NSLineBreakMode::ByTruncatingTail);
            snippet_box.addSubview(&snippet_label);
            snippet_box.setHidden(true);

            let suggestion_label = NSTextField::labelWithString(&NSString::from_str(""), mtm);
            suggestion_label.setFont(Some(&NSFont::systemFontOfSize(12.8)));
            suggestion_label.setMaximumNumberOfLines(1);
            suggestion_label.setLineBreakMode(NSLineBreakMode::ByTruncatingTail);

            let hit_button = NSButton::initWithFrame(
                mtm.alloc::<NSButton>(),
                NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(row_w, COMPACT_ROW_HEIGHT)),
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
            box_view.addSubview(&att_badge);
            box_view.addSubview(&meta_label);
            box_view.addSubview(&snippet_box);
            box_view.addSubview(&suggestion_label);
            box_view.addSubview(&hit_button);
            box_view.setHidden(true);
            border_box.addSubview(&box_view);

            rows.push(RowWidgets {
                box_view,
                num_badge,
                num_label,
                title_label,
                att_badge,
                att_label,
                meta_label,
                snippet_box,
                snippet_label,
                suggestion_label,
                hit_button,
            });
        }

        // Inline quick-edit field (shown when pressing `E` on selected row)
        let edit_box = NSBox::initWithFrame(
            mtm.alloc::<NSBox>(),
            NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(row_w - 54.0, 32.0)),
        );
        edit_box.setBoxType(NSBoxType::Custom);
        edit_box.setCornerRadius(7.0);
        edit_box.setBorderWidth(1.5);
        edit_box.setContentViewMargins(NSSize::new(0.0, 0.0));
        let edit_field = NSTextField::initWithFrame(
            mtm.alloc::<NSTextField>(),
            NSRect::new(NSPoint::new(8.0, 5.0), NSSize::new(row_w - 70.0, 22.0)),
        );
        edit_field.setBordered(false);
        edit_field.setDrawsBackground(false);
        edit_field.setFocusRingType(objc2_app_kit::NSFocusRingType::None);
        edit_field.setFont(Some(&NSFont::systemFontOfSize(12.8)));
        edit_field.setTag(EDIT_FIELD_TAG);
        edit_field.setPlaceholderString(Some(&NSString::from_str(
            "Type or edit reply, then ↵ Paste or ⌥↵ Send...",
        )));
        edit_box.addSubview(&edit_field);
        edit_box.setHidden(true);
        border_box.addSubview(&edit_box);

        let mut sug_pills = Vec::with_capacity(3);
        for s_idx in 0..3 {
            let pair = make_action_button(
                mtm,
                &click_target,
                objc2::sel!(onSugPillClick:),
                &format!("Option {}", s_idx + 1),
                None,
                s_idx as isize,
            );
            pair.0.setHidden(true);
            border_box.addSubview(&pair.0);
            sug_pills.push(pair);
        }

        let btn_paste = make_action_button(
            mtm,
            &click_target,
            objc2::sel!(onPasteClick:),
            " Paste",
            Some("return"),
            0,
        );
        let btn_send = make_action_button(
            mtm,
            &click_target,
            objc2::sel!(onSendClick:),
            " Send",
            Some("paperplane.fill"),
            0,
        );
        let btn_send_stay = make_action_button(
            mtm,
            &click_target,
            objc2::sel!(onSendStayClick:),
            " Next",
            Some("arrow.right.circle.fill"),
            0,
        );
        let btn_edit = make_action_button(
            mtm,
            &click_target,
            objc2::sel!(onEditClick:),
            " Edit",
            Some("pencil"),
            0,
        );
        let btn_ql = make_action_button(
            mtm,
            &click_target,
            objc2::sel!(onQuickLookClick:),
            "",
            Some("eye"),
            0,
        );
        let btn_open = make_action_button(
            mtm,
            &click_target,
            objc2::sel!(onOpenClick:),
            " Open",
            Some("arrow.up.right.square"),
            0,
        );
        let btn_dismiss = make_action_button(
            mtm,
            &click_target,
            objc2::sel!(onDismissClick:),
            "",
            Some("xmark"),
            0,
        );
        for b in [
            &btn_paste.0,
            &btn_send.0,
            &btn_send_stay.0,
            &btn_edit.0,
            &btn_ql.0,
            &btn_open.0,
            &btn_dismiss.0,
        ] {
            b.setHidden(true);
            border_box.addSubview(b);
        }

        effect_view.addSubview(&border_box);
        panel.setContentView(Some(&effect_view));

        Self {
            panel,
            effect_view,
            border_box,
            header_title,
            header_hotkey_badge,
            header_hotkey_label,
            filter_box,
            filter_btn,
            header_count,
            search_box,
            search_field,
            empty_label,
            footer_label,
            rows,
            edit_box,
            edit_field,
            sug_pills,
            btn_paste,
            btn_send,
            btn_send_stay,
            btn_edit,
            btn_ql,
            btn_open,
            btn_dismiss,
            _click_target: click_target,
            all_items: Vec::new(),
            filtered_indices: Vec::new(),
            selected_row: 0,
            hovered_row: None,
            visible: false,
            editing: false,
            searching: false,
            recent_only: false,
            search_query: String::new(),
            running_total: 0,
            regenerating_ids: HashSet::new(),
            ql_child: None,
            dark_mode: dark,
        }
    }

    fn build_items_from_state(
        &self,
        ghost_state: &GhostState,
        max_age: u64,
        running_ids: &HashSet<String>,
        now: u64,
    ) -> Vec<DockItem> {
        let entries: Vec<_> = active_entries_sorted(ghost_state, now, max_age)
            .into_iter()
            .take(36)
            .collect();
        let ids: Vec<&str> = entries
            .iter()
            .map(|e| e.conversation_id.as_str())
            .filter(|id| !id.is_empty())
            .collect();
        let live_titles = hook::live_titles_for_conversations_fast(&ids);
        entries
            .into_iter()
            .map(|e| {
                let live_title = live_titles
                    .get(&e.conversation_id)
                    .cloned()
                    .or_else(|| e.window_title.clone())
                    .filter(|t| !is_generic_window_title(t))
                    .unwrap_or_else(|| "Untitled conversation".to_string());
                let actions = e.existing_actions();
                let transcript_path = e
                    .transcript_path
                    .clone()
                    .filter(|p| Path::new(p).exists())
                    .or_else(|| hook::default_transcript_path_for_conversation(&e.conversation_id));
                // Fast 64KB tail backfill for older state.json entries created prior to v0.6.0
                let (snippet, attention) = if e.last_assistant_snippet.is_some() {
                    (e.last_assistant_snippet.clone(), e.attention)
                } else if let Some(ref tp) = transcript_path {
                    if let Some(raw) = hook::read_last_assistant_tail_fast(tp) {
                        let snip = hook::clean_assistant_snippet(&raw, 190);
                        let att = e.attention.or_else(|| {
                            hook::detect_attention_kind(&raw, None, !actions.is_empty())
                        });
                        (snip, att)
                    } else {
                        (None, e.attention)
                    }
                } else {
                    (None, e.attention)
                };
                let prev = self
                    .all_items
                    .iter()
                    .find(|old| !e.conversation_id.is_empty() && old.conversation_id == e.conversation_id);
                let sugs = e.ranked_list();
                let sel_sug = prev
                    .map(|p| p.selected_sug_idx.min(sugs.len().saturating_sub(1)))
                    .unwrap_or(0);
                let sel_act = prev
                    .map(|p| p.selected_action_idx.min(actions.len().saturating_sub(1)))
                    .unwrap_or(0);
                let is_running = running_ids.contains(&e.conversation_id);
                let regen = self.regenerating_ids.contains(&e.conversation_id);
                DockItem {
                    conversation_id: e.conversation_id.clone(),
                    display_title: live_title,
                    saved_title: e.window_title.clone(),
                    project_key: e.project_key.clone(),
                    suggestions: sugs,
                    selected_sug_idx: sel_sug,
                    actions,
                    selected_action_idx: sel_act,
                    last_assistant_snippet: snippet,
                    attention,
                    transcript_path,
                    is_running,
                    regenerating: regen,
                    updated_at: e.updated_at,
                }
            })
            .collect()
    }

    fn recompute_filter(&mut self, now: u64, keep_conv_id: Option<&str>) {
        self.filtered_indices.clear();
        for (idx, item) in self.all_items.iter().enumerate() {
            if self.recent_only && !item.is_fresh(now) {
                continue;
            }
            if !fuzzy_matches_dock_item(item, &self.search_query) {
                continue;
            }
            self.filtered_indices.push(idx);
            if self.filtered_indices.len() >= MAX_DOCK_ROWS {
                break;
            }
        }
        if let Some(cid) = keep_conv_id {
            if !cid.is_empty() {
                if let Some(pos) = self
                    .filtered_indices
                    .iter()
                    .position(|&i| self.all_items[i].conversation_id == cid)
                {
                    self.selected_row = pos;
                    return;
                }
            }
        }
        if self.filtered_indices.is_empty() {
            self.selected_row = 0;
        } else if self.selected_row >= self.filtered_indices.len() {
            self.selected_row = self.filtered_indices.len() - 1;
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
        let running = hook::running_conversation_ids_fast();
        self.running_total = running.len();
        self.all_items = self.build_items_from_state(ghost_state, max_age, &running, now);
        self.editing = false;
        self.searching = false;
        self.search_query.clear();
        self.search_field.setStringValue(&NSString::from_str(""));
        self.hovered_row = None;
        self.selected_row = 0;
        self.dark_mode = dark;
        DOCK_CAN_BECOME_KEY.with(|c| c.set(false));
        self.recompute_filter(now, None);
        self.layout_and_paint(mtm, now);

        // Smooth 110ms native fade-in
        self.panel.setAlphaValue(0.0);
        self.panel.orderFrontRegardless();
        NSAnimationContext::beginGrouping();
        let ctx = NSAnimationContext::currentContext();
        ctx.setDuration(DOCK_FADE_SECS);
        unsafe {
            let animator: Retained<AnyObject> = msg_send![&self.panel, animator];
            let _: () = msg_send![&animator, setAlphaValue: 1.0f64];
        }
        NSAnimationContext::endGrouping();
        self.visible = true;
    }

    /// Live-refreshes an already-visible Ghost Dock when `state.json` updates via `kqueue`
    /// (for example right after an in-place `R` regeneration completes). Returns titles that finished regen.
    pub fn reload_preserving_selection(
        &mut self,
        mtm: MainThreadMarker,
        ghost_state: &GhostState,
        max_age: u64,
        dark: bool,
    ) -> Vec<String> {
        if !self.visible {
            return Vec::new();
        }
        let prev_selected_id = self.selected_item().map(|it| it.conversation_id);
        let prev_updated: Vec<(String, u64)> = self
            .all_items
            .iter()
            .filter(|it| self.regenerating_ids.contains(&it.conversation_id))
            .map(|it| (it.conversation_id.clone(), it.updated_at))
            .collect();

        let now = now_secs();
        let running = hook::running_conversation_ids_fast();
        self.running_total = running.len();
        let new_items = self.build_items_from_state(ghost_state, max_age, &running, now);

        let mut finished_titles = Vec::new();
        for (cid, old_ts) in prev_updated {
            if let Some(found) = new_items.iter().find(|it| it.conversation_id == cid) {
                if found.updated_at > old_ts && !found.suggestions.is_empty() {
                    self.regenerating_ids.remove(&cid);
                    finished_titles.push(found.display_title.clone());
                }
            }
        }

        self.all_items = new_items;
        for it in &mut self.all_items {
            it.regenerating = self.regenerating_ids.contains(&it.conversation_id);
        }
        self.dark_mode = dark;
        self.recompute_filter(now, prev_selected_id.as_deref());
        if !self.editing {
            self.layout_and_paint(mtm, now);
        }
        finished_titles
    }

    /// Temporarily orders the panel out during `InsertAndStay` synthetic click/type dispatch
    /// so it can never occlude Antigravity's sidebar link or composer, while keeping `visible = true`.
    pub fn suspend_for_dispatch(&self) {
        if self.visible {
            self.panel.orderOut(None);
        }
    }

    pub fn bring_to_front(&self) {
        if self.visible {
            self.panel.setAlphaValue(1.0);
            self.panel.orderFrontRegardless();
        }
    }

    pub fn hide(&mut self) {
        self.close_quicklook();
        self.editing = false;
        self.searching = false;
        self.hovered_row = None;
        DOCK_CAN_BECOME_KEY.with(|c| c.set(false));
        if self.visible {
            self.panel.orderOut(None);
            self.visible = false;
        }
    }

    pub fn close_quicklook(&mut self) {
        if let Some((_, mut child)) = self.ql_child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }

    /// Toggles native macOS QuickLook preview (`qlmanage -p`) for the selected item's deliverable.
    pub fn toggle_quicklook_selected(&mut self) -> Option<(bool, String)> {
        let act = self.selected_item()?.current_action()?.clone();
        if !Path::new(&act.path).exists() {
            return None;
        }
        // Reap finished previous preview
        if let Some((ref cur_path, ref mut child)) = self.ql_child {
            match child.try_wait() {
                Ok(None) if cur_path == &act.path => {
                    self.close_quicklook();
                    return Some((false, act.label));
                }
                _ => {
                    self.close_quicklook();
                }
            }
        }
        let child = Command::new("/usr/bin/qlmanage")
            .arg("-p")
            .arg(&act.path)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .ok()?;
        self.ql_child = Some((act.path, child));
        Some((true, act.label))
    }

    pub fn move_selection(&mut self, mtm: MainThreadMarker, delta: isize) {
        if self.filtered_indices.is_empty() {
            return;
        }
        self.exit_edit_mode(mtm, false);
        let n = self.filtered_indices.len();
        self.selected_row = if delta > 0 {
            (self.selected_row + 1) % n
        } else {
            (self.selected_row + n - 1) % n
        };
        self.layout_and_paint(mtm, now_secs());
    }

    pub fn select_row(&mut self, mtm: MainThreadMarker, row_idx: usize) {
        if row_idx < self.filtered_indices.len() {
            self.exit_edit_mode(mtm, false);
            self.selected_row = row_idx;
            self.layout_and_paint(mtm, now_secs());
        }
    }

    pub fn set_hovered_enter(&mut self, row: usize) {
        if !self.visible || row >= self.filtered_indices.len() || self.hovered_row == Some(row) {
            return;
        }
        self.hovered_row = Some(row);
        self.paint_colors_and_text(now_secs());
    }

    pub fn set_hovered_exit(&mut self, row: usize) {
        if !self.visible || self.hovered_row != Some(row) {
            return;
        }
        self.hovered_row = None;
        self.paint_colors_and_text(now_secs());
    }

    pub fn cycle_selected_suggestion(&mut self, mtm: MainThreadMarker, delta: isize) {
        if let Some(item) = self.selected_item_mut() {
            if item.suggestions.len() > 1 {
                let n = item.suggestions.len();
                item.selected_sug_idx = if delta > 0 {
                    (item.selected_sug_idx + 1) % n
                } else {
                    (item.selected_sug_idx + n - 1) % n
                };
                self.layout_and_paint(mtm, now_secs());
            }
        }
    }

    pub fn set_selected_suggestion(&mut self, mtm: MainThreadMarker, sug_idx: usize) {
        let updated = if let Some(item) = self.selected_item_mut() {
            if sug_idx < item.suggestions.len() {
                item.selected_sug_idx = sug_idx;
                Some(item.suggestions[sug_idx].clone())
            } else {
                None
            }
        } else {
            None
        };
        if let Some(s) = updated {
            if self.editing {
                self.edit_field.setStringValue(&NSString::from_str(&s));
            }
            self.layout_and_paint(mtm, now_secs());
        }
    }

    pub fn cycle_selected_action(&mut self, mtm: MainThreadMarker) -> Option<String> {
        let label = {
            let item = self.selected_item_mut()?;
            if !item.cycle_action() {
                return None;
            }
            item.current_action()?.label.clone()
        };
        self.layout_and_paint(mtm, now_secs());
        Some(label)
    }

    pub fn toggle_recent_filter(&mut self, mtm: MainThreadMarker) -> bool {
        let keep = self.selected_item().map(|i| i.conversation_id);
        self.recent_only = !self.recent_only;
        self.recompute_filter(now_secs(), keep.as_deref());
        self.layout_and_paint(mtm, now_secs());
        self.recent_only
    }

    #[allow(deprecated)]
    fn focus_panel_field(&self, mtm: MainThreadMarker, field: &NSTextField) {
        DOCK_CAN_BECOME_KEY.with(|c| c.set(true));
        let app = NSApplication::sharedApplication(mtm);
        app.activateIgnoringOtherApps(true);
        self.panel.makeKeyAndOrderFront(None);
        let _ = self.panel.makeFirstResponder(Some(field));
    }

    pub fn enter_edit_mode(&mut self, mtm: MainThreadMarker) -> bool {
        let Some(item) = self.selected_item() else {
            return false;
        };
        self.searching = false;
        self.editing = true;
        let initial = item.current_suggestion().unwrap_or("");
        self.edit_field.setStringValue(&NSString::from_str(initial));
        self.layout_and_paint(mtm, now_secs());
        self.focus_panel_field(mtm, &self.edit_field);
        true
    }

    pub fn exit_edit_mode(&mut self, mtm: MainThreadMarker, repaint: bool) {
        if !self.editing {
            return;
        }
        self.editing = false;
        self.edit_box.setHidden(true);
        if !self.searching {
            DOCK_CAN_BECOME_KEY.with(|c| c.set(false));
            let _ = self.panel.makeFirstResponder(None);
        }
        if repaint {
            self.layout_and_paint(mtm, now_secs());
        }
    }

    /// Commits current inline edit text into a cloned `DockItem` ready for insertion/sending.
    pub fn take_edited_item(&mut self, mtm: MainThreadMarker) -> Option<DockItem> {
        let mut item = self.selected_item()?;
        let edited = self.edit_field.stringValue().to_string();
        let trimmed = edited.trim().to_string();
        self.exit_edit_mode(mtm, false);
        if trimmed.is_empty() {
            return None;
        }
        if item.suggestions.is_empty() {
            item.suggestions.push(trimmed);
            item.selected_sug_idx = 0;
        } else {
            let idx = item.selected_sug_idx.min(item.suggestions.len() - 1);
            item.suggestions[idx] = trimmed;
        }
        Some(item)
    }

    pub fn enter_search_mode(&mut self, mtm: MainThreadMarker) {
        self.exit_edit_mode(mtm, false);
        self.searching = true;
        self.layout_and_paint(mtm, now_secs());
        self.focus_panel_field(mtm, &self.search_field);
    }

    pub fn clear_or_exit_search(&mut self, mtm: MainThreadMarker) -> bool {
        if !self.searching && self.search_query.is_empty() {
            return false;
        }
        self.searching = false;
        self.search_query.clear();
        self.search_field.setStringValue(&NSString::from_str(""));
        DOCK_CAN_BECOME_KEY.with(|c| c.set(false));
        let _ = self.panel.makeFirstResponder(None);
        self.recompute_filter(now_secs(), None);
        self.layout_and_paint(mtm, now_secs());
        true
    }

    pub fn update_search_query(&mut self, mtm: MainThreadMarker, query: String) {
        let keep = self.selected_item().map(|i| i.conversation_id);
        self.search_query = query;
        self.recompute_filter(now_secs(), keep.as_deref());
        self.layout_and_paint(mtm, now_secs());
    }

    /// Removes a conversation from the Dock immediately (used by `⌫` Dismiss and auto-remove after Send).
    /// Returns remaining item count.
    pub fn remove_conversation(
        &mut self,
        mtm: MainThreadMarker,
        conversation_id: &str,
        title: &str,
    ) -> usize {
        self.regenerating_ids.remove(conversation_id);
        let norm_t = normalize_title(title);
        self.all_items.retain(|it| {
            let same_id = !conversation_id.is_empty() && it.conversation_id == conversation_id;
            let same_title =
                conversation_id.is_empty() && normalize_title(&it.display_title) == norm_t;
            !(same_id || same_title)
        });
        self.recompute_filter(now_secs(), None);
        if self.visible {
            self.layout_and_paint(mtm, now_secs());
        }
        self.filtered_indices.len()
    }

    /// Dismisses the currently selected row from both the live Dock and `state.json`.
    pub fn dismiss_selected(&mut self, mtm: MainThreadMarker) -> Option<String> {
        let item = self.selected_item()?;
        let _ = clear_suggestion(&item.conversation_id, Some(&item.display_title));
        let title = item.display_title.clone();
        self.remove_conversation(mtm, &item.conversation_id, &item.display_title);
        Some(title)
    }

    /// Enqueues an asynchronous warm-worker regeneration for the selected row in place (`R`).
    pub fn regenerate_selected(&mut self, mtm: MainThreadMarker) -> Result<String, String> {
        let item = self
            .selected_item()
            .ok_or_else(|| "No chat selected".to_string())?;
        let tp = item
            .transcript_path
            .clone()
            .filter(|p| Path::new(p).exists())
            .ok_or_else(|| format!("Transcript missing for {}", item.display_title))?;
        let job = WorkerJob {
            conversation_id: item.conversation_id.clone(),
            transcript_path: tp,
            workspace_paths: Vec::new(),
            cwd: String::new(),
            ls_address: None,
            csrf_token: None,
        };
        let cid = item.conversation_id.clone();
        let title = item.display_title.clone();
        if !worker::try_enqueue(&job) {
            return Err("Warm worker offline".to_string());
        }
        self.regenerating_ids.insert(cid.clone());
        if let Some(it) = self.all_items.iter_mut().find(|x| x.conversation_id == cid) {
            it.regenerating = true;
        }
        self.paint_colors_and_text(now_secs());
        let _ = mtm;
        Ok(title)
    }

    pub fn selected_item(&self) -> Option<DockItem> {
        let &idx = self.filtered_indices.get(self.selected_row)?;
        self.all_items.get(idx).cloned()
    }

    fn selected_item_mut(&mut self) -> Option<&mut DockItem> {
        let &idx = self.filtered_indices.get(self.selected_row)?;
        self.all_items.get_mut(idx)
    }

    pub fn item_at(&self, visible_idx: usize) -> Option<DockItem> {
        let &idx = self.filtered_indices.get(visible_idx)?;
        self.all_items.get(idx).cloned()
    }

    pub fn visible_item_count(&self) -> usize {
        self.filtered_indices.len()
    }

    pub fn selected_has_action(&self) -> bool {
        self.selected_item()
            .and_then(|i| i.current_action().cloned())
            .is_some()
    }

    fn expanded_row_height(&self, item: &DockItem) -> f64 {
        let top_part = 32.0; // title + badge + top padding
        let snippet_part = if item.last_assistant_snippet.is_some() {
            37.0
        } else {
            0.0
        };
        let sug_part = if self.editing {
            38.0
        } else {
            let preview = item.current_suggestion().unwrap_or("");
            let lines = estimate_wrapped_lines(preview, 80, 3);
            (lines as f64) * 17.5 + 8.0
        };
        let bar_part = 34.0; // suggestion pills + compact action buttons
        top_part + snippet_part + sug_part + bar_part
    }

    fn layout_and_paint(&mut self, mtm: MainThreadMarker, now: u64) {
        let count = self.filtered_indices.len();
        let show_search = self.searching || !self.search_query.is_empty();
        let search_h = if show_search { SEARCH_BAR_HEIGHT } else { 0.0 };

        let mut row_heights = Vec::with_capacity(count);
        for (vi, &ai) in self.filtered_indices.iter().enumerate() {
            if vi == self.selected_row {
                row_heights.push(self.expanded_row_height(&self.all_items[ai]));
            } else {
                row_heights.push(COMPACT_ROW_HEIGHT);
            }
        }

        let body_h = if count == 0 {
            74.0
        } else {
            row_heights.iter().sum::<f64>() + ((count - 1) as f64) * ROW_GAP + 8.0
        };
        let total_h = HEADER_HEIGHT + search_h + body_h + FOOTER_HEIGHT;

        let scr_frame = NSScreen::mainScreen(mtm)
            .or_else(|| NSScreen::screens(mtm).firstObject())
            .map(|s| s.visibleFrame())
            .unwrap_or_else(|| {
                NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(1440.0, 900.0))
            });
        let x = scr_frame.origin.x + (scr_frame.size.width - DOCK_WIDTH) * 0.5;
        let y = (scr_frame.origin.y + (scr_frame.size.height - total_h) * 0.62)
            .max(scr_frame.origin.y + 24.0);

        self.panel.setFrame_display(
            NSRect::new(NSPoint::new(x, y), NSSize::new(DOCK_WIDTH, total_h)),
            true,
        );
        let full_rect = NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(DOCK_WIDTH, total_h));
        self.effect_view.setFrame(full_rect);
        self.border_box.setFrame(full_rect);

        self.header_title.setFrame(NSRect::new(
            NSPoint::new(16.0, total_h - 33.0),
            NSSize::new(92.0, 20.0),
        ));
        self.header_hotkey_badge.setFrame(NSRect::new(
            NSPoint::new(106.0, total_h - 31.0),
            NSSize::new(42.0, 18.0),
        ));
        let filter_w = if self.recent_only { 86.0 } else { 44.0 };
        self.filter_box.setFrame(NSRect::new(
            NSPoint::new(158.0, total_h - 33.0),
            NSSize::new(filter_w, 21.0),
        ));
        self.filter_btn.setFrame(NSRect::new(
            NSPoint::new(0.0, 0.0),
            NSSize::new(filter_w, 21.0),
        ));
        self.header_count.setFrame(NSRect::new(
            NSPoint::new(DOCK_WIDTH - 340.0, total_h - 32.0),
            NSSize::new(324.0, 18.0),
        ));

        if show_search {
            self.search_box.setHidden(false);
            self.search_box.setFrame(NSRect::new(
                NSPoint::new(PAD_X, total_h - HEADER_HEIGHT - 28.0),
                NSSize::new(DOCK_WIDTH - PAD_X * 2.0, 28.0),
            ));
        } else {
            self.search_box.setHidden(true);
        }

        self.footer_label.setFrame(NSRect::new(
            NSPoint::new(12.0, 7.0),
            NSSize::new(DOCK_WIDTH - 24.0, 16.0),
        ));

        if count == 0 {
            self.empty_label.setHidden(false);
            let msg = if !self.search_query.trim().is_empty() {
                format!("No chats match \"{}\". Press Esc to clear.", self.search_query.trim())
            } else if self.recent_only && !self.all_items.is_empty() {
                "No chats in the last 4 hours. Press F to show older chats.".to_string()
            } else {
                "All caught up. Finish a turn in Antigravity and press ⌥⇧G.".to_string()
            };
            self.empty_label.setStringValue(&NSString::from_str(&msg));
            self.empty_label.setFrame(NSRect::new(
                NSPoint::new(20.0, FOOTER_HEIGHT + 26.0),
                NSSize::new(DOCK_WIDTH - 40.0, 22.0),
            ));
        } else {
            self.empty_label.setHidden(true);
        }

        // Hide shared expanded-row controls first; re-show on the active row below
        self.edit_box.setHidden(true);
        for (p, _) in &self.sug_pills {
            p.setHidden(true);
        }
        for b in [
            &self.btn_paste.0,
            &self.btn_send.0,
            &self.btn_send_stay.0,
            &self.btn_edit.0,
            &self.btn_ql.0,
            &self.btn_open.0,
            &self.btn_dismiss.0,
        ] {
            b.setHidden(true);
        }

        let row_w = DOCK_WIDTH - PAD_X * 2.0;
        let mut cursor_y = total_h - HEADER_HEIGHT - search_h - 2.0;
        for (vi, rw) in self.rows.iter().enumerate() {
            if vi >= count {
                rw.box_view.setHidden(true);
                continue;
            }
            let rh = row_heights[vi];
            let row_y = cursor_y - rh;
            cursor_y = row_y - ROW_GAP;
            let item = &self.all_items[self.filtered_indices[vi]];
            let is_sel = vi == self.selected_row;
            let has_badge = attention_badge_text(item).is_some();

            rw.box_view.setFrame(NSRect::new(
                NSPoint::new(PAD_X, row_y),
                NSSize::new(row_w, rh),
            ));
            rw.box_view.setHidden(false);

            let meta_w = if is_sel { 86.0 } else { 150.0 };
            let badge_w = if has_badge { 70.0 } else { 0.0 };
            let title_w = (row_w - 42.0 - meta_w - badge_w - 20.0).max(140.0);

            if is_sel {
                rw.num_badge.setFrame(NSRect::new(
                    NSPoint::new(11.0, rh - 30.0),
                    NSSize::new(22.0, 22.0),
                ));
                rw.title_label.setFrame(NSRect::new(
                    NSPoint::new(42.0, rh - 29.0),
                    NSSize::new(title_w, 19.0),
                ));
                if has_badge {
                    rw.att_badge.setHidden(false);
                    rw.att_badge.setFrame(NSRect::new(
                        NSPoint::new(row_w - meta_w - badge_w - 10.0, rh - 27.5),
                        NSSize::new(badge_w, 17.0),
                    ));
                    rw.att_label.setFrame(NSRect::new(
                        NSPoint::new(0.0, 1.5),
                        NSSize::new(badge_w, 14.0),
                    ));
                } else {
                    rw.att_badge.setHidden(true);
                }
                rw.meta_label.setFrame(NSRect::new(
                    NSPoint::new(row_w - meta_w - 10.0, rh - 27.5),
                    NSSize::new(meta_w, 16.0),
                ));

                let mut inner_y = rh - 34.0;
                if item.last_assistant_snippet.is_some() {
                    let sb_h = 31.0;
                    inner_y -= sb_h;
                    rw.snippet_box.setHidden(false);
                    rw.snippet_box.setFrame(NSRect::new(
                        NSPoint::new(42.0, inner_y),
                        NSSize::new(row_w - 54.0, sb_h),
                    ));
                    rw.snippet_label.setFrame(NSRect::new(
                        NSPoint::new(8.0, 2.0),
                        NSSize::new(row_w - 70.0, sb_h - 4.0),
                    ));
                    inner_y -= 6.0;
                } else {
                    rw.snippet_box.setHidden(true);
                }

                let bar_h = 34.0;
                let sug_h = (inner_y - bar_h).max(20.0);
                if self.editing {
                    rw.suggestion_label.setHidden(true);
                    self.edit_box.setHidden(false);
                    self.edit_box.setFrame(NSRect::new(
                        NSPoint::new(PAD_X + 42.0, row_y + bar_h + 2.0),
                        NSSize::new(row_w - 54.0, 31.0),
                    ));
                    self.edit_field.setFrame(NSRect::new(
                        NSPoint::new(9.0, 5.0),
                        NSSize::new(row_w - 72.0, 21.0),
                    ));
                } else {
                    rw.suggestion_label.setHidden(false);
                    rw.suggestion_label.setUsesSingleLineMode(false);
                    rw.suggestion_label.setMaximumNumberOfLines(3);
                    rw.suggestion_label
                        .setLineBreakMode(NSLineBreakMode::ByWordWrapping);
                    rw.suggestion_label.setFrame(NSRect::new(
                        NSPoint::new(42.0, bar_h + 2.0),
                        NSSize::new(row_w - 54.0, sug_h),
                    ));
                }

                // Only cover header/body area (and only header while editing) so controls get clicks
                if self.editing {
                    rw.hit_button.setFrame(NSRect::new(
                        NSPoint::new(0.0, rh - 32.0),
                        NSSize::new(row_w, 32.0),
                    ));
                } else {
                    rw.hit_button.setFrame(NSRect::new(
                        NSPoint::new(0.0, bar_h),
                        NSSize::new(row_w, (rh - bar_h).max(24.0)),
                    ));
                }

                // Position suggestion pills on the left of the action bar
                let bar_y = row_y + 7.0;
                let mut px = PAD_X + 42.0;
                let n_sugs = item.suggestions.len().min(3);
                if n_sugs > 1 {
                    for (s_idx, (pbox, pbtn)) in self.sug_pills.iter().enumerate().take(n_sugs) {
                        let pw = 28.0;
                        pbox.setHidden(false);
                        pbox.setFrame(NSRect::new(
                            NSPoint::new(px, bar_y),
                            NSSize::new(pw, 22.0),
                        ));
                        pbtn.setFrame(NSRect::new(
                            NSPoint::new(0.0, 0.0),
                            NSSize::new(pw, 22.0),
                        ));
                        pbtn.setTitle(&NSString::from_str(&format!("{}", s_idx + 1)));
                        px += pw + 4.0;
                    }
                }

                // Position compact action buttons right-aligned inside the expanded row
                let mut rx = PAD_X + row_w - 11.0;
                let place_right = |pair: &(Retained<NSBox>, Retained<NSButton>), w: f64, rx: &mut f64| {
                    *rx -= w;
                    pair.0.setHidden(false);
                    pair.0.setFrame(NSRect::new(
                        NSPoint::new(*rx, bar_y),
                        NSSize::new(w, 22.0),
                    ));
                    pair.1.setFrame(NSRect::new(
                        NSPoint::new(0.0, 0.0),
                        NSSize::new(w, 22.0),
                    ));
                    *rx -= 5.0;
                };

                place_right(&self.btn_dismiss, 26.0, &mut rx);
                if !item.actions.is_empty() {
                    let open_title = if item.actions.len() > 1 {
                        format!(" Open (+{})", item.actions.len() - 1)
                    } else {
                        " Open".to_string()
                    };
                    self.btn_open.1.setTitle(&NSString::from_str(&open_title));
                    let open_w = if item.actions.len() > 1 { 82.0 } else { 60.0 };
                    place_right(&self.btn_open, open_w, &mut rx);
                    place_right(&self.btn_ql, 28.0, &mut rx);
                }
                place_right(&self.btn_edit, 52.0, &mut rx);
                place_right(&self.btn_send_stay, 58.0, &mut rx);
                place_right(&self.btn_send, 60.0, &mut rx);
                place_right(&self.btn_paste, 62.0, &mut rx);
            } else {
                rw.snippet_box.setHidden(true);
                rw.suggestion_label.setHidden(false);
                rw.suggestion_label.setUsesSingleLineMode(true);
                rw.suggestion_label.setMaximumNumberOfLines(1);
                rw.suggestion_label
                    .setLineBreakMode(NSLineBreakMode::ByTruncatingTail);
                rw.num_badge.setFrame(NSRect::new(
                    NSPoint::new(11.0, 14.0),
                    NSSize::new(22.0, 22.0),
                ));
                rw.title_label.setFrame(NSRect::new(
                    NSPoint::new(42.0, 26.0),
                    NSSize::new(title_w, 18.0),
                ));
                if has_badge {
                    rw.att_badge.setHidden(false);
                    rw.att_badge.setFrame(NSRect::new(
                        NSPoint::new(row_w - meta_w - badge_w - 10.0, 27.0),
                        NSSize::new(badge_w, 16.5),
                    ));
                    rw.att_label.setFrame(NSRect::new(
                        NSPoint::new(0.0, 1.0),
                        NSSize::new(badge_w, 14.0),
                    ));
                } else {
                    rw.att_badge.setHidden(true);
                }
                rw.meta_label.setFrame(NSRect::new(
                    NSPoint::new(row_w - meta_w - 10.0, 27.0),
                    NSSize::new(meta_w, 16.0),
                ));
                rw.suggestion_label.setFrame(NSRect::new(
                    NSPoint::new(42.0, 7.0),
                    NSSize::new(row_w - 54.0, 17.0),
                ));
                rw.hit_button.setFrame(NSRect::new(
                    NSPoint::new(0.0, 0.0),
                    NSSize::new(row_w, rh),
                ));
            }
        }

        self.paint_colors_and_text(now);
    }

    fn paint_colors_and_text(&self, now: u64) {
        let dark = self.dark_mode;
        apply_appearance(&self.panel, dark);
        self.effect_view.setMaterial(if dark {
            NSVisualEffectMaterial::HUDWindow
        } else {
            NSVisualEffectMaterial::Popover
        });

        // Translucent tint over NSVisualEffectView for crisp contrast without losing glass vibrancy
        let tint = if dark {
            NSColor::colorWithSRGBRed_green_blue_alpha(0.055, 0.068, 0.098, 0.62)
        } else {
            NSColor::colorWithSRGBRed_green_blue_alpha(0.97, 0.98, 0.995, 0.68)
        };
        let border = if dark {
            NSColor::colorWithSRGBRed_green_blue_alpha(0.55, 0.72, 0.95, 0.24)
        } else {
            NSColor::colorWithSRGBRed_green_blue_alpha(0.52, 0.58, 0.68, 0.32)
        };
        let fg_primary = if dark {
            NSColor::colorWithSRGBRed_green_blue_alpha(0.95, 0.97, 1.0, 1.0)
        } else {
            NSColor::colorWithSRGBRed_green_blue_alpha(0.08, 0.10, 0.15, 1.0)
        };
        let fg_muted = if dark {
            NSColor::colorWithSRGBRed_green_blue_alpha(0.62, 0.68, 0.78, 1.0)
        } else {
            NSColor::colorWithSRGBRed_green_blue_alpha(0.38, 0.43, 0.52, 1.0)
        };
        let fg_sub = if dark {
            NSColor::colorWithSRGBRed_green_blue_alpha(0.84, 0.89, 0.96, 1.0)
        } else {
            NSColor::colorWithSRGBRed_green_blue_alpha(0.18, 0.22, 0.30, 1.0)
        };
        let fg_dim = if dark {
            NSColor::colorWithSRGBRed_green_blue_alpha(0.54, 0.59, 0.68, 0.92)
        } else {
            NSColor::colorWithSRGBRed_green_blue_alpha(0.46, 0.50, 0.58, 0.92)
        };

        self.border_box.setFillColor(&tint);
        self.border_box.setBorderColor(&border);
        self.header_title.setTextColor(Some(&fg_primary));
        self.header_count.setTextColor(Some(&fg_muted));
        self.empty_label.setTextColor(Some(&fg_muted));
        self.footer_label.setTextColor(Some(&fg_muted));

        let hk_bg = if dark {
            NSColor::colorWithSRGBRed_green_blue_alpha(0.22, 0.74, 0.97, 0.14)
        } else {
            NSColor::colorWithSRGBRed_green_blue_alpha(0.18, 0.45, 0.90, 0.12)
        };
        self.header_hotkey_badge.setFillColor(&hk_bg);
        let hk_bd = if dark {
            NSColor::colorWithSRGBRed_green_blue_alpha(0.49, 0.83, 0.99, 0.34)
        } else {
            NSColor::colorWithSRGBRed_green_blue_alpha(0.18, 0.45, 0.90, 0.32)
        };
        self.header_hotkey_badge.setBorderColor(&hk_bd);
        let hk_fg = if dark {
            NSColor::colorWithSRGBRed_green_blue_alpha(0.49, 0.83, 0.99, 1.0)
        } else {
            NSColor::colorWithSRGBRed_green_blue_alpha(0.12, 0.38, 0.82, 1.0)
        };
        self.header_hotkey_label.setTextColor(Some(&hk_fg));

        self.filter_btn.setTitle(&NSString::from_str(if self.recent_only {
            "Recent <4h"
        } else {
            "All"
        }));
        let flt_bg = if self.recent_only {
            NSColor::colorWithSRGBRed_green_blue_alpha(0.20, 0.78, 0.58, 0.22)
        } else if dark {
            NSColor::colorWithSRGBRed_green_blue_alpha(1.0, 1.0, 1.0, 0.06)
        } else {
            NSColor::colorWithSRGBRed_green_blue_alpha(0.0, 0.0, 0.0, 0.05)
        };
        self.filter_box.setFillColor(&flt_bg);
        let flt_bd = if self.recent_only {
            NSColor::colorWithSRGBRed_green_blue_alpha(0.20, 0.83, 0.60, 0.55)
        } else {
            border.clone()
        };
        self.filter_box.setBorderColor(&flt_bd);

        let srch_bg = if dark {
            NSColor::colorWithSRGBRed_green_blue_alpha(0.08, 0.11, 0.17, 0.86)
        } else {
            NSColor::colorWithSRGBRed_green_blue_alpha(1.0, 1.0, 1.0, 0.88)
        };
        self.search_box.setFillColor(&srch_bg);
        let srch_bd = if self.searching {
            NSColor::colorWithSRGBRed_green_blue_alpha(0.49, 0.83, 0.99, 0.72)
        } else {
            border.clone()
        };
        self.search_box.setBorderColor(&srch_bd);
        self.search_field.setTextColor(Some(&fg_primary));

        let ed_bg = if dark {
            NSColor::colorWithSRGBRed_green_blue_alpha(0.06, 0.09, 0.15, 0.94)
        } else {
            NSColor::colorWithSRGBRed_green_blue_alpha(1.0, 1.0, 1.0, 0.96)
        };
        self.edit_box.setFillColor(&ed_bg);
        self.edit_box
            .setBorderColor(&NSColor::colorWithSRGBRed_green_blue_alpha(
                0.49, 0.83, 0.99, 0.88,
            ));
        self.edit_field.setTextColor(Some(&fg_primary));

        // Live header summary (fresh + older + active running agents)
        let fresh_n = self.all_items.iter().filter(|i| i.is_fresh(now)).count();
        let older_n = self.all_items.len().saturating_sub(fresh_n);
        let mut h_parts = Vec::new();
        if !self.search_query.trim().is_empty() {
            h_parts.push(format!("{} matched", self.filtered_indices.len()));
        } else if fresh_n > 0 && older_n > 0 {
            h_parts.push(format!("{} fresh · {} older", fresh_n, older_n));
        } else {
            let n = self.all_items.len();
            h_parts.push(format!("{} ready {}", n, if n == 1 { "chat" } else { "chats" }));
        }
        if self.running_total > 0 {
            h_parts.push(format!("{} running", self.running_total));
        }
        self.header_count
            .setStringValue(&NSString::from_str(&h_parts.join(" · ")));

        for (vi, &ai) in self.filtered_indices.iter().enumerate() {
            let Some(rw) = self.rows.get(vi) else { break };
            let item = &self.all_items[ai];
            let sel = vi == self.selected_row;
            let hov = self.hovered_row == Some(vi) && !sel;
            let fresh = item.is_fresh(now);

            if sel {
                if dark {
                    rw.box_view
                        .setFillColor(&NSColor::colorWithSRGBRed_green_blue_alpha(
                            0.14, 0.22, 0.36, 0.88,
                        ));
                    rw.box_view
                        .setBorderColor(&NSColor::colorWithSRGBRed_green_blue_alpha(
                            0.44, 0.72, 0.99, 0.78,
                        ));
                    rw.num_badge
                        .setFillColor(&NSColor::colorWithSRGBRed_green_blue_alpha(
                            0.28, 0.56, 0.96, 1.0,
                        ));
                } else {
                    rw.box_view
                        .setFillColor(&NSColor::colorWithSRGBRed_green_blue_alpha(
                            0.86, 0.92, 0.995, 0.95,
                        ));
                    rw.box_view
                        .setBorderColor(&NSColor::colorWithSRGBRed_green_blue_alpha(
                            0.20, 0.50, 0.94, 0.82,
                        ));
                    rw.num_badge
                        .setFillColor(&NSColor::colorWithSRGBRed_green_blue_alpha(
                            0.18, 0.45, 0.92, 1.0,
                        ));
                }
                rw.num_label.setTextColor(Some(&NSColor::whiteColor()));
            } else if hov {
                let h_bg = if dark {
                    NSColor::colorWithSRGBRed_green_blue_alpha(0.18, 0.21, 0.29, 0.72)
                } else {
                    NSColor::colorWithSRGBRed_green_blue_alpha(0.91, 0.94, 0.98, 0.90)
                };
                let h_bd = if dark {
                    NSColor::colorWithSRGBRed_green_blue_alpha(0.49, 0.83, 0.99, 0.36)
                } else {
                    NSColor::colorWithSRGBRed_green_blue_alpha(0.24, 0.52, 0.90, 0.40)
                };
                let h_nb = if dark {
                    NSColor::colorWithSRGBRed_green_blue_alpha(0.24, 0.28, 0.38, 0.92)
                } else {
                    NSColor::colorWithSRGBRed_green_blue_alpha(0.80, 0.85, 0.93, 1.0)
                };
                rw.box_view.setFillColor(&h_bg);
                rw.box_view.setBorderColor(&h_bd);
                rw.num_badge.setFillColor(&h_nb);
                rw.num_label.setTextColor(Some(&fg_primary));
            } else {
                let row_alpha = if fresh { 0.58 } else { 0.36 };
                let u_bg = if dark {
                    NSColor::colorWithSRGBRed_green_blue_alpha(0.11, 0.13, 0.17, row_alpha)
                } else {
                    NSColor::colorWithSRGBRed_green_blue_alpha(0.94, 0.95, 0.97, row_alpha + 0.25)
                };
                let u_bd = if dark {
                    NSColor::colorWithSRGBRed_green_blue_alpha(1.0, 1.0, 1.0, 0.065)
                } else {
                    NSColor::colorWithSRGBRed_green_blue_alpha(0.0, 0.0, 0.0, 0.07)
                };
                let u_nb = if dark {
                    NSColor::colorWithSRGBRed_green_blue_alpha(1.0, 1.0, 1.0, 0.08)
                } else {
                    NSColor::colorWithSRGBRed_green_blue_alpha(0.0, 0.0, 0.0, 0.07)
                };
                rw.box_view.setFillColor(&u_bg);
                rw.box_view.setBorderColor(&u_bd);
                rw.num_badge.setFillColor(&u_nb);
                rw.num_label.setTextColor(Some(&fg_muted));
            }

            rw.title_label
                .setStringValue(&NSString::from_str(&item.display_title));
            rw.title_label
                .setTextColor(Some(if sel || fresh { &fg_primary } else { &fg_dim }));

            if let Some((txt, style)) = attention_badge_text(item) {
                let (bg_c, bd_c, fg_c) = match style {
                    AttentionBadgeStyle::Error => (
                        NSColor::colorWithSRGBRed_green_blue_alpha(0.96, 0.35, 0.44, 0.18),
                        NSColor::colorWithSRGBRed_green_blue_alpha(0.98, 0.44, 0.52, 0.52),
                        NSColor::colorWithSRGBRed_green_blue_alpha(0.99, 0.64, 0.69, 1.0),
                    ),
                    AttentionBadgeStyle::Question => (
                        NSColor::colorWithSRGBRed_green_blue_alpha(0.22, 0.74, 0.97, 0.16),
                        NSColor::colorWithSRGBRed_green_blue_alpha(0.49, 0.83, 0.99, 0.50),
                        NSColor::colorWithSRGBRed_green_blue_alpha(0.65, 0.89, 0.99, 1.0),
                    ),
                    AttentionBadgeStyle::Deliverable => (
                        NSColor::colorWithSRGBRed_green_blue_alpha(0.20, 0.83, 0.60, 0.16),
                        NSColor::colorWithSRGBRed_green_blue_alpha(0.20, 0.83, 0.60, 0.48),
                        NSColor::colorWithSRGBRed_green_blue_alpha(0.43, 0.91, 0.72, 1.0),
                    ),
                    AttentionBadgeStyle::Running => (
                        NSColor::colorWithSRGBRed_green_blue_alpha(0.96, 0.62, 0.04, 0.18),
                        NSColor::colorWithSRGBRed_green_blue_alpha(0.96, 0.62, 0.04, 0.52),
                        NSColor::colorWithSRGBRed_green_blue_alpha(0.99, 0.79, 0.36, 1.0),
                    ),
                };
                rw.att_badge.setFillColor(&bg_c);
                rw.att_badge.setBorderColor(&bd_c);
                let att_fg = if dark { fg_c } else { fg_primary.clone() };
                rw.att_label.setTextColor(Some(&att_fg));
                rw.att_label.setStringValue(&NSString::from_str(txt));
            }

            let age = format_relative_age(item.updated_at, now);
            let mut meta_parts = Vec::new();
            if item.suggestions.len() > 1 {
                meta_parts.push(format!(
                    "{}/{}",
                    item.selected_sug_idx + 1,
                    item.suggestions.len()
                ));
            }
            if !sel {
                if let Some(act) = item.current_action() {
                    let short = act.label.trim_start_matches("Open ");
                    if item.actions.len() > 1 {
                        meta_parts.push(format!("{} +{}", short, item.actions.len() - 1));
                    } else {
                        meta_parts.push(short.to_string());
                    }
                }
            }
            meta_parts.push(age);
            rw.meta_label
                .setStringValue(&NSString::from_str(&meta_parts.join(" · ")));
            rw.meta_label.setTextColor(Some(&fg_muted));

            if sel {
                if let Some(ref snip) = item.last_assistant_snippet {
                    let s_bg = if dark {
                        NSColor::colorWithSRGBRed_green_blue_alpha(0.04, 0.06, 0.11, 0.52)
                    } else {
                        NSColor::colorWithSRGBRed_green_blue_alpha(0.0, 0.0, 0.0, 0.045)
                    };
                    let s_bd = if dark {
                        NSColor::colorWithSRGBRed_green_blue_alpha(0.55, 0.72, 0.95, 0.14)
                    } else {
                        NSColor::colorWithSRGBRed_green_blue_alpha(0.0, 0.0, 0.0, 0.08)
                    };
                    rw.snippet_box.setFillColor(&s_bg);
                    rw.snippet_box.setBorderColor(&s_bd);
                    rw.snippet_label
                        .setStringValue(&NSString::from_str(&format!("Agent: {}", snip)));
                    rw.snippet_label.setTextColor(Some(&fg_muted));
                }

                // Paint suggestion pills
                for (s_idx, (pbox, pbtn)) in self.sug_pills.iter().enumerate() {
                    let active_pill = s_idx == item.selected_sug_idx;
                    let p_bg = if active_pill {
                        NSColor::colorWithSRGBRed_green_blue_alpha(0.28, 0.56, 0.96, 0.88)
                    } else if dark {
                        NSColor::colorWithSRGBRed_green_blue_alpha(1.0, 1.0, 1.0, 0.08)
                    } else {
                        NSColor::colorWithSRGBRed_green_blue_alpha(0.0, 0.0, 0.0, 0.06)
                    };
                    let p_bd = if active_pill {
                        NSColor::colorWithSRGBRed_green_blue_alpha(0.65, 0.86, 1.0, 0.85)
                    } else {
                        NSColor::colorWithSRGBRed_green_blue_alpha(0.6, 0.7, 0.85, 0.22)
                    };
                    pbox.setFillColor(&p_bg);
                    pbox.setBorderColor(&p_bd);
                    let p_fg = if active_pill {
                        NSColor::whiteColor()
                    } else {
                        fg_muted.clone()
                    };
                    pbtn.setContentTintColor(Some(&p_fg));
                }

                // Paint compact action buttons
                let neutral_bg = if dark {
                    NSColor::colorWithSRGBRed_green_blue_alpha(1.0, 1.0, 1.0, 0.08)
                } else {
                    NSColor::colorWithSRGBRed_green_blue_alpha(0.0, 0.0, 0.0, 0.06)
                };
                let neutral_bd = if dark {
                    NSColor::colorWithSRGBRed_green_blue_alpha(0.7, 0.8, 0.95, 0.20)
                } else {
                    NSColor::colorWithSRGBRed_green_blue_alpha(0.0, 0.0, 0.0, 0.14)
                };
                for pair in [
                    &self.btn_paste,
                    &self.btn_edit,
                    &self.btn_ql,
                    &self.btn_open,
                    &self.btn_dismiss,
                ] {
                    pair.0.setFillColor(&neutral_bg);
                    pair.0.setBorderColor(&neutral_bd);
                    pair.1.setContentTintColor(Some(&fg_primary));
                }
                self.btn_dismiss.1.setContentTintColor(Some(&fg_muted));
                self.btn_send
                    .0
                    .setFillColor(&NSColor::colorWithSRGBRed_green_blue_alpha(
                        0.20, 0.76, 0.55, 0.30,
                    ));
                self.btn_send
                    .0
                    .setBorderColor(&NSColor::colorWithSRGBRed_green_blue_alpha(
                        0.20, 0.83, 0.60, 0.62,
                    ));
                let send_fg = if dark {
                    NSColor::colorWithSRGBRed_green_blue_alpha(0.45, 0.95, 0.75, 1.0)
                } else {
                    NSColor::colorWithSRGBRed_green_blue_alpha(0.04, 0.45, 0.29, 1.0)
                };
                self.btn_send.1.setContentTintColor(Some(&send_fg));
                self.btn_send_stay
                    .0
                    .setFillColor(&NSColor::colorWithSRGBRed_green_blue_alpha(
                        0.22, 0.66, 0.96, 0.26,
                    ));
                self.btn_send_stay
                    .0
                    .setBorderColor(&NSColor::colorWithSRGBRed_green_blue_alpha(
                        0.49, 0.83, 0.99, 0.58,
                    ));
                let stay_fg = if dark {
                    NSColor::colorWithSRGBRed_green_blue_alpha(0.65, 0.89, 1.0, 1.0)
                } else {
                    NSColor::colorWithSRGBRed_green_blue_alpha(0.08, 0.38, 0.72, 1.0)
                };
                self.btn_send_stay.1.setContentTintColor(Some(&stay_fg));
            }

            let preview = item
                .current_suggestion()
                .map(String::from)
                .or_else(|| {
                    item.current_action()
                        .map(|a| format!("Direct action: {}", a.label))
                })
                .unwrap_or_default();
            rw.suggestion_label
                .setStringValue(&NSString::from_str(&preview));
            rw.suggestion_label.setTextColor(Some(if sel {
                &fg_primary
            } else if fresh {
                &fg_sub
            } else {
                &fg_dim
            }));
        }

        let sel_item = self.selected_item();
        let footer = build_context_footer(
            self.editing,
            self.searching,
            sel_item.is_some(),
            sel_item
                .as_ref()
                .map(|i| i.suggestions.len() > 1)
                .unwrap_or(false),
            sel_item.as_ref().map(|i| i.actions.len()).unwrap_or(0),
            sel_item
                .as_ref()
                .and_then(|i| i.transcript_path.as_ref())
                .is_some(),
        );
        self.footer_label
            .setStringValue(&NSString::from_str(&footer));
    }
}

