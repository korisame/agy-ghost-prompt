//! Native macOS Menu Bar status item and dropdown menu builder.

use crate::config::load_config;
use crate::stats;
use objc2::rc::Retained;
use objc2::runtime::{AnyObject, ProtocolObject};
use objc2::{msg_send, MainThreadMarker};
use objc2_app_kit::{
    NSControlStateValueOff, NSControlStateValueOn, NSImage, NSMenu, NSMenuDelegate, NSMenuItem,
    NSStatusBar, NSStatusItem, NSVariableStatusItemLength,
};
use objc2_foundation::NSString;
use std::sync::atomic::Ordering;

pub(super) const KOFI_URL: &str = "https://ko-fi.com/shaungori";
const MODEL_PRESETS: &[&str] = &[
    "gemini-4-hydrogen-low",
    "gemini-4-carbon-low",
    "gpt-oss-120b-medium",
    "gemini-3-flash",
];

pub(super) struct StatusBarUI {
    item: Retained<NSStatusItem>,
    _menu: Retained<NSMenu>,
}

impl StatusBarUI {
    pub(super) fn new(
        mtm: MainThreadMarker,
        target: &super::EventTarget,
        paused: bool,
        update_tag: Option<&str>,
    ) -> Self {
        let bar = NSStatusBar::systemStatusBar();
        let item = bar.statusItemWithLength(NSVariableStatusItemLength);
        let menu = NSMenu::initWithTitle(mtm.alloc::<NSMenu>(), &NSString::from_str("agy-ghost-prompt"));
        let delegate: &ProtocolObject<dyn NSMenuDelegate> = ProtocolObject::from_ref(target);
        menu.setDelegate(Some(delegate));
        item.setMenu(Some(&menu));
        let ui = Self { item, _menu: menu };
        ui.update_icon(mtm, paused, update_tag);
        ui
    }

    pub(super) fn update_icon(&self, mtm: MainThreadMarker, paused: bool, update_tag: Option<&str>) {
        if let Some(btn) = self.item.button(mtm) {
            let sym_name = NSString::from_str("arrow.right.to.line");
            let desc = NSString::from_str("agy-ghost-prompt");
            if let Some(img) =
                NSImage::imageWithSystemSymbolName_accessibilityDescription(&sym_name, Some(&desc))
            {
                img.setTemplate(true);
                btn.setImage(Some(&img));
                if let Some(tag) = update_tag {
                    btn.setTitle(&NSString::from_str("•"));
                    let tip = format!("agy-ghost-prompt: Update {} available", tag);
                    btn.setToolTip(Some(&NSString::from_str(&tip)));
                } else {
                    btn.setTitle(&NSString::from_str(""));
                    btn.setToolTip(Some(&NSString::from_str("agy-ghost-prompt")));
                }
            } else if let Some(tag) = update_tag {
                btn.setTitle(&NSString::from_str("⇥•"));
                let tip = format!("agy-ghost-prompt: Update {} available", tag);
                btn.setToolTip(Some(&NSString::from_str(&tip)));
            } else {
                btn.setTitle(&NSString::from_str("⇥"));
                btn.setToolTip(Some(&NSString::from_str("agy-ghost-prompt")));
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

pub(super) fn make_menu_item(
    mtm: MainThreadMarker,
    title: &str,
    action: Option<objc2::runtime::Sel>,
    target: Option<&super::EventTarget>,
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

pub(super) fn represented_string(item: &NSMenuItem) -> Option<String> {
    let obj = item.representedObject()?;
    let ns: Option<&NSString> = obj.downcast_ref::<NSString>();
    ns.map(|s| s.to_string())
}

pub(super) fn rebuild_status_menu(mtm: MainThreadMarker, menu: &NSMenu, target: &super::EventTarget) {
    menu.removeAllItems();
    let cfg = load_config();
    let st = stats::load_stats();

    let header = format!("agy-ghost-prompt v{}", env!("CARGO_PKG_VERSION"));
    menu.addItem(&make_menu_item(mtm, &header, None, None, false, None));

    if super::UPDATE_IN_PROGRESS.load(Ordering::SeqCst) {
        menu.addItem(&NSMenuItem::separatorItem(mtm));
        menu.addItem(&make_menu_item(
            mtm,
            "Installing update…",
            None,
            None,
            false,
            None,
        ));
    } else if let Some((tag, url)) = crate::update::cached_available_update() {
        menu.addItem(&NSMenuItem::separatorItem(mtm));
        let install_label = format!("Update Available ({}): Install Now", tag);
        menu.addItem(&make_menu_item(
            mtm,
            &install_label,
            Some(objc2::sel!(onInstallUpdate:)),
            Some(target),
            false,
            None,
        ));
        let notes_label = format!("View {} Release Notes…", tag);
        menu.addItem(&make_menu_item(
            mtm,
            &notes_label,
            Some(objc2::sel!(onOpenReleaseNotes:)),
            Some(target),
            false,
            Some(&url),
        ));
    }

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

    menu.addItem(&make_menu_item(
        mtm,
        "Open Ghost Dock… (⌥⇧G)",
        Some(objc2::sel!(onOpenGhostDock:)),
        Some(target),
        false,
        None,
    ));
    menu.addItem(&make_menu_item(
        mtm,
        "Preferences & Stats…",
        Some(objc2::sel!(onOpenPreferences:)),
        Some(target),
        false,
        None,
    ));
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
        "Smart Inline Completion",
        Some(objc2::sel!(onToggleInlineCompletion:)),
        Some(target),
        cfg.inline_completion,
        None,
    ));

    menu.addItem(&make_menu_item(
        mtm,
        "Stacked 3-Option Popover",
        Some(objc2::sel!(onToggleStackedPicker:)),
        Some(target),
        cfg.stacked_picker,
        None,
    ));

    menu.addItem(&make_menu_item(
        mtm,
        "Direct Action Chip (⌥O)",
        Some(objc2::sel!(onToggleDirectActionChip:)),
        Some(target),
        cfg.direct_action_chip,
        None,
    ));

    menu.addItem(&make_menu_item(
        mtm,
        "Multi-Chat Ghost Dock (⌥⇧G)",
        Some(objc2::sel!(onToggleGhostDock:)),
        Some(target),
        cfg.ghost_dock,
        None,
    ));

    menu.addItem(&make_menu_item(
        mtm,
        "Workspace & Git Context",
        Some(objc2::sel!(onToggleWorkspaceContext:)),
        Some(target),
        cfg.workspace_context,
        None,
    ));

    menu.addItem(&make_menu_item(
        mtm,
        "Self-Learning Style Memory",
        Some(objc2::sel!(onTogglePersonalize:)),
        Some(target),
        cfg.personalize_style,
        None,
    ));

    menu.addItem(&make_menu_item(
        mtm,
        "Check for Updates Daily",
        Some(objc2::sel!(onToggleAutoUpdate:)),
        Some(target),
        cfg.auto_check_updates,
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
    menu.addItem(&make_menu_item(
        mtm,
        "Buy Me a Coffee (Ko-fi)…",
        Some(objc2::sel!(onOpenKofi:)),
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

