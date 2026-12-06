use crate::config::{config_path, load_config, save_config};
use crate::learning;
use crate::state::cache_dir;
use crate::stats;
use objc2::rc::Retained;
use objc2::runtime::AnyObject;
use objc2::{define_class, msg_send, MainThreadMarker, MainThreadOnly};
use objc2_app_kit::{
    NSApplication, NSBackingStoreType, NSBezierPath, NSBox, NSBoxType, NSButton, NSColor,
    NSControlStateValueOff, NSControlStateValueOn, NSFont, NSLineBreakMode, NSPopUpButton,
    NSScreen, NSSegmentedControl, NSSegmentStyle, NSTextAlignment, NSTextField, NSView, NSWindow,
    NSWindowStyleMask,
};
use objc2_foundation::{NSArray, NSObject, NSObjectProtocol, NSPoint, NSRect, NSSize, NSString};
use std::cell::RefCell;
use std::fs;
use std::process::Command;

const WIN_W: f64 = 600.0;
const WIN_H: f64 = 550.0;
const KOFI_URL: &str = "https://ko-fi.com/shaungori";

const MODEL_PRESETS: &[&str] = &[
    "gemini-4-hydrogen-low",
    "gemini-4-carbon-low",
    "gpt-oss-120b-medium",
    "gemini-3-flash",
];

#[derive(Clone, Default)]
struct ChartData {
    samples_ms: Vec<u64>,
    dark: bool,
}

thread_local! {
    static CHART_DATA: RefCell<ChartData> = RefCell::new(ChartData::default());
    static PREFS_WIN: RefCell<Option<PrefsWindow>> = const { RefCell::new(None) };
}

define_class!(
    #[unsafe(super(NSView))]
    #[thread_kind = MainThreadOnly]
    #[name = "AgyGhostLatencyChartView"]
    struct LatencyChartView;

    unsafe impl NSObjectProtocol for LatencyChartView {}

    impl LatencyChartView {
        #[unsafe(method(drawRect:))]
        fn draw_rect(&self, _dirty: NSRect) {
            let bounds = self.bounds();
            let data = CHART_DATA.with(|c| c.borrow().clone());
            let w = bounds.size.width;
            let h = bounds.size.height;
            if w < 40.0 || h < 30.0 {
                return;
            }

            let pad_l = 10.0;
            let pad_r = 10.0;
            let pad_b = 12.0;
            let pad_t = 12.0;
            let plot_w = (w - pad_l - pad_r).max(10.0);
            let plot_h = (h - pad_t - pad_b).max(10.0);

            // Subtle horizontal gridlines (0%, 50%, 100%)
            let grid_color = if data.dark {
                NSColor::colorWithSRGBRed_green_blue_alpha(0.28, 0.30, 0.37, 0.45)
            } else {
                NSColor::colorWithSRGBRed_green_blue_alpha(0.75, 0.78, 0.84, 0.65)
            };
            grid_color.setStroke();
            for frac in [0.0_f64, 0.5_f64, 1.0_f64] {
                let y = pad_b + plot_h * frac;
                let line = NSBezierPath::bezierPath();
                line.setLineWidth(1.0);
                line.moveToPoint(NSPoint::new(pad_l, y));
                line.lineToPoint(NSPoint::new(pad_l + plot_w, y));
                line.stroke();
            }

            if data.samples_ms.is_empty() {
                return;
            }

            let max_ms = data
                .samples_ms
                .iter()
                .copied()
                .max()
                .unwrap_or(1000)
                .max(2000) as f64;
            let avg_ms = data.samples_ms.iter().sum::<u64>() as f64 / data.samples_ms.len() as f64;

            let n = data.samples_ms.len();
            let slot_w = plot_w / (n.max(12) as f64);
            let bar_w = (slot_w - 3.0).clamp(3.0, 22.0);
            let start_x = pad_l + (plot_w - slot_w * (n as f64)).max(0.0);

            for (i, &ms) in data.samples_ms.iter().enumerate() {
                let ratio = (ms as f64 / max_ms).clamp(0.04, 1.0);
                let bh = (plot_h * ratio).max(4.0);
                let bx = start_x + (i as f64) * slot_w + (slot_w - bar_w) * 0.5;
                let rect = NSRect::new(NSPoint::new(bx, pad_b), NSSize::new(bar_w, bh));
                let radius = (bar_w * 0.25).min(3.5);
                let bar = NSBezierPath::bezierPathWithRoundedRect_xRadius_yRadius(
                    rect, radius, radius,
                );
                let color = if ms <= 2500 {
                    // Fast (<2.5s): emerald
                    NSColor::colorWithSRGBRed_green_blue_alpha(0.20, 0.78, 0.54, 0.92)
                } else if ms <= 6000 {
                    // Normal (2.5s-6.0s): blue
                    NSColor::colorWithSRGBRed_green_blue_alpha(0.32, 0.58, 0.96, 0.92)
                } else {
                    // Slow (>6.0s): amber
                    NSColor::colorWithSRGBRed_green_blue_alpha(0.95, 0.64, 0.22, 0.92)
                };
                color.setFill();
                bar.fill();
            }

            // Average latency reference line
            let avg_y = pad_b + plot_h * (avg_ms / max_ms).clamp(0.02, 1.0);
            let avg_color = if data.dark {
                NSColor::colorWithSRGBRed_green_blue_alpha(0.96, 0.97, 1.0, 0.55)
            } else {
                NSColor::colorWithSRGBRed_green_blue_alpha(0.15, 0.18, 0.25, 0.45)
            };
            avg_color.setStroke();
            let avg_line = NSBezierPath::bezierPath();
            avg_line.setLineWidth(1.2);
            let pattern: [f64; 2] = [4.0, 3.0];
            unsafe {
                avg_line.setLineDash_count_phase(pattern.as_ptr(), 2, 0.0);
            }
            avg_line.moveToPoint(NSPoint::new(pad_l, avg_y));
            avg_line.lineToPoint(NSPoint::new(pad_l + plot_w, avg_y));
            avg_line.stroke();
        }
    }
);

impl LatencyChartView {
    fn new(mtm: MainThreadMarker, frame: NSRect) -> Retained<Self> {
        unsafe { msg_send![mtm.alloc::<Self>(), initWithFrame: frame] }
    }
}

define_class!(
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "AgyGhostPrefsTarget"]
    struct PrefsTarget;

    unsafe impl NSObjectProtocol for PrefsTarget {}

    impl PrefsTarget {
        #[unsafe(method(onSwitchTab:))]
        fn on_switch_tab(&self, sender: &NSSegmentedControl) {
            let tab = sender.selectedSegment();
            PREFS_WIN.with(|cell| {
                if let Some(ref mut w) = *cell.borrow_mut() {
                    w.set_tab(tab == 1);
                }
            });
        }

        #[unsafe(method(onToggleCheck:))]
        fn on_toggle_check(&self, sender: &NSButton) {
            let tag = sender.tag();
            let on = sender.state() == NSControlStateValueOn;
            let mut cfg = load_config();
            match tag {
                1 => cfg.paused = on,
                2 => cfg.show_menubar = on,
                3 => cfg.accept_and_send = on,
                4 => cfg.inline_completion = on,
                5 => cfg.stacked_picker = on,
                6 => cfg.direct_action_chip = on,
                7 => cfg.ghost_dock = on,
                8 => cfg.workspace_context = on,
                9 => cfg.personalize_style = on,
                10 => cfg.auto_check_updates = on,
                _ => return,
            }
            let _ = save_config(&cfg);
        }

        #[unsafe(method(onPopupChange:))]
        fn on_popup_change(&self, sender: &NSPopUpButton) {
            let tag = sender.tag();
            let Some(title) = sender.titleOfSelectedItem() else {
                return;
            };
            let val = title.to_string();
            let mut cfg = load_config();
            match tag {
                1 => cfg.model = val,
                2 => {
                    cfg.accept_key = match sender.indexOfSelectedItem() {
                        1 => "right".to_string(),
                        2 => "both".to_string(),
                        _ => "tab".to_string(),
                    };
                }
                3 => {
                    cfg.theme = match sender.indexOfSelectedItem() {
                        1 => "dark".to_string(),
                        2 => "light".to_string(),
                        _ => "auto".to_string(),
                    };
                }
                _ => return,
            }
            let _ = save_config(&cfg);
            let mtm = MainThreadMarker::from(self);
            refresh_if_open(mtm);
        }

        #[unsafe(method(onSaveFields:))]
        fn on_save_fields(&self, _sender: &NSButton) {
            PREFS_WIN.with(|cell| {
                if let Some(ref w) = *cell.borrow() {
                    let mut cfg = load_config();
                    let raw_chars = w.max_chars_field.stringValue().to_string();
                    if let Ok(n) = raw_chars.trim().parse::<usize>() {
                        cfg.max_chars = n.clamp(30, 300);
                    }
                    let raw_dis = w.disabled_field.stringValue().to_string();
                    cfg.disabled_projects = raw_dis
                        .split(',')
                        .map(|s| s.trim().to_string())
                        .filter(|s| !s.is_empty())
                        .collect();
                    let _ = save_config(&cfg);
                }
            });
            let mtm = MainThreadMarker::from(self);
            refresh_if_open(mtm);
        }

        #[unsafe(method(onRefreshStats:))]
        fn on_refresh_stats(&self, _sender: &NSButton) {
            let mtm = MainThreadMarker::from(self);
            refresh_if_open(mtm);
        }

        #[unsafe(method(onResetStats:))]
        fn on_reset_stats(&self, _sender: &NSButton) {
            let _ = stats::reset_stats();
            let mtm = MainThreadMarker::from(self);
            refresh_if_open(mtm);
        }

        #[unsafe(method(onResetLearning:))]
        fn on_reset_learning(&self, _sender: &NSButton) {
            let _ = learning::reset_learning();
            let mtm = MainThreadMarker::from(self);
            refresh_if_open(mtm);
        }

        #[unsafe(method(onOpenConfig:))]
        fn on_open_config(&self, _sender: &NSButton) {
            let path = config_path();
            if !path.exists() {
                let _ = save_config(&load_config());
            }
            let _ = Command::new("/usr/bin/open").arg(&path).spawn();
        }

        #[unsafe(method(onOpenLogs:))]
        fn on_open_logs(&self, _sender: &NSButton) {
            let dir = cache_dir();
            let _ = fs::create_dir_all(&dir);
            let _ = Command::new("/usr/bin/open").arg(&dir).spawn();
        }

        #[unsafe(method(onOpenDock:))]
        fn on_open_dock(&self, _sender: &NSButton) {
            crate::overlay::request_open_dock_from_ui();
        }

        #[unsafe(method(onCheckUpdates:))]
        fn on_check_updates(&self, _sender: &NSButton) {
            crate::overlay::request_manual_update_check();
        }

        #[unsafe(method(onOpenKofi:))]
        fn on_open_kofi(&self, _sender: &NSButton) {
            let _ = Command::new("/usr/bin/open").arg(KOFI_URL).spawn();
        }
    }
);

impl PrefsTarget {
    fn new(mtm: MainThreadMarker) -> Retained<Self> {
        unsafe { msg_send![mtm.alloc::<Self>(), init] }
    }
}

struct KpiCard {
    box_view: Retained<NSBox>,
    title: Retained<NSTextField>,
    value: Retained<NSTextField>,
    sub: Retained<NSTextField>,
}

struct PrefsWindow {
    window: Retained<NSWindow>,
    root: Retained<NSBox>,
    header_title: Retained<NSTextField>,
    header_ver: Retained<NSTextField>,
    tabs: Retained<NSSegmentedControl>,
    stats_container: Retained<NSView>,
    settings_container: Retained<NSView>,
    kpi_cards: Vec<KpiCard>,
    chart_box: Retained<NSBox>,
    chart_title: Retained<NSTextField>,
    chart_meta: Retained<NSTextField>,
    chart_empty: Retained<NSTextField>,
    chart_view: Retained<LatencyChartView>,
    learn_box: Retained<NSBox>,
    learn_title: Retained<NSTextField>,
    learn_body: Retained<NSTextField>,
    checks: Vec<(isize, Retained<NSButton>)>,
    model_popup: Retained<NSPopUpButton>,
    key_popup: Retained<NSPopUpButton>,
    theme_popup: Retained<NSPopUpButton>,
    max_chars_field: Retained<NSTextField>,
    disabled_field: Retained<NSTextField>,
    _target: Retained<PrefsTarget>,
}

fn format_duration_saved(secs: u64) -> String {
    if secs < 60 {
        format!("{}s", secs)
    } else if secs < 3600 {
        format!("{}m {}s", secs / 60, secs % 60)
    } else {
        format!("{}h {}m", secs / 3600, (secs % 3600) / 60)
    }
}

fn make_button(
    mtm: MainThreadMarker,
    title: &str,
    frame: NSRect,
    target: &PrefsTarget,
    action: objc2::runtime::Sel,
) -> Retained<NSButton> {
    let obj: &AnyObject = target;
    let btn = unsafe {
        NSButton::buttonWithTitle_target_action(&NSString::from_str(title), Some(obj), Some(action), mtm)
    };
    btn.setFrame(frame);
    btn
}

impl PrefsWindow {
    fn new(mtm: MainThreadMarker) -> Self {
        let style = NSWindowStyleMask::Titled
            | NSWindowStyleMask::Closable
            | NSWindowStyleMask::Miniaturizable;
        let scr_frame = NSScreen::mainScreen(mtm)
            .or_else(|| NSScreen::screens(mtm).firstObject())
            .map(|s| s.visibleFrame())
            .unwrap_or_else(|| NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(1440.0, 900.0)));
        let x = scr_frame.origin.x + (scr_frame.size.width - WIN_W) * 0.5;
        let y = scr_frame.origin.y + (scr_frame.size.height - WIN_H) * 0.56;
        let window = unsafe {
            NSWindow::initWithContentRect_styleMask_backing_defer(
                mtm.alloc::<NSWindow>(),
                NSRect::new(NSPoint::new(x, y), NSSize::new(WIN_W, WIN_H)),
                style,
                NSBackingStoreType::Buffered,
                false,
            )
        };
        window.setTitle(&NSString::from_str("agy-ghost-prompt Preferences & Stats"));
        unsafe {
            window.setReleasedWhenClosed(false);
        }

        let target = PrefsTarget::new(mtm);
        let root = NSBox::initWithFrame(
            mtm.alloc::<NSBox>(),
            NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(WIN_W, WIN_H)),
        );
        root.setBoxType(NSBoxType::Custom);
        root.setBorderWidth(0.0);
        root.setContentViewMargins(NSSize::new(0.0, 0.0));

        // Header
        let header_title =
            NSTextField::labelWithString(&NSString::from_str("agy-ghost-prompt"), mtm);
        header_title.setFont(Some(&NSFont::boldSystemFontOfSize(17.0)));
        header_title.setFrame(NSRect::new(
            NSPoint::new(20.0, WIN_H - 42.0),
            NSSize::new(200.0, 24.0),
        ));
        root.addSubview(&header_title);

        let ver_str = format!("v{} · 0.0% idle CPU", env!("CARGO_PKG_VERSION"));
        let header_ver = NSTextField::labelWithString(&NSString::from_str(&ver_str), mtm);
        header_ver.setFont(Some(&NSFont::systemFontOfSize(11.5)));
        header_ver.setFrame(NSRect::new(
            NSPoint::new(20.0, WIN_H - 60.0),
            NSSize::new(220.0, 16.0),
        ));
        root.addSubview(&header_ver);

        let seg_labels = NSArray::from_retained_slice(&[
            NSString::from_str("Stats & Latency"),
            NSString::from_str("Settings"),
        ]);
        let obj: &AnyObject = &target;
        let tabs = unsafe {
            NSSegmentedControl::segmentedControlWithLabels_trackingMode_target_action(
                &seg_labels,
                objc2_app_kit::NSSegmentSwitchTracking::SelectOne,
                Some(obj),
                Some(objc2::sel!(onSwitchTab:)),
                mtm,
            )
        };
        tabs.setSegmentStyle(NSSegmentStyle::Rounded);
        tabs.setSelectedSegment(0);
        tabs.setFrame(NSRect::new(
            NSPoint::new(WIN_W - 252.0, WIN_H - 48.0),
            NSSize::new(232.0, 28.0),
        ));
        root.addSubview(&tabs);

        let body_frame = NSRect::new(NSPoint::new(0.0, 48.0), NSSize::new(WIN_W, WIN_H - 120.0));
        let stats_container = NSView::initWithFrame(mtm.alloc::<NSView>(), body_frame);
        let settings_container = NSView::initWithFrame(mtm.alloc::<NSView>(), body_frame);
        settings_container.setHidden(true);

        // --- TAB 1: STATS & LATENCY ---
        let mut kpi_cards = Vec::new();
        let card_w = (WIN_W - 40.0 - 30.0) / 4.0;
        let card_h = 78.0;
        let card_y = body_frame.size.height - card_h - 6.0;
        for (i, label) in ["ACCEPTANCE", "AVG LATENCY", "TIME SAVED", "ACTIONS / REL"]
            .iter()
            .enumerate()
        {
            let cx = 20.0 + (i as f64) * (card_w + 10.0);
            let box_view = NSBox::initWithFrame(
                mtm.alloc::<NSBox>(),
                NSRect::new(NSPoint::new(cx, card_y), NSSize::new(card_w, card_h)),
            );
            box_view.setBoxType(NSBoxType::Custom);
            box_view.setCornerRadius(9.0);
            box_view.setBorderWidth(1.0);
            box_view.setContentViewMargins(NSSize::new(0.0, 0.0));

            let title = NSTextField::labelWithString(&NSString::from_str(label), mtm);
            title.setFont(Some(&NSFont::boldSystemFontOfSize(9.5)));
            title.setFrame(NSRect::new(
                NSPoint::new(10.0, card_h - 22.0),
                NSSize::new(card_w - 20.0, 14.0),
            ));

            let value = NSTextField::labelWithString(&NSString::from_str("0"), mtm);
            value.setFont(Some(&NSFont::boldSystemFontOfSize(20.0)));
            value.setMaximumNumberOfLines(1);
            value.setFrame(NSRect::new(
                NSPoint::new(10.0, 27.0),
                NSSize::new(card_w - 20.0, 26.0),
            ));

            let sub = NSTextField::labelWithString(&NSString::from_str(""), mtm);
            sub.setFont(Some(&NSFont::systemFontOfSize(10.0)));
            sub.setMaximumNumberOfLines(1);
            sub.setLineBreakMode(NSLineBreakMode::ByTruncatingTail);
            sub.setFrame(NSRect::new(
                NSPoint::new(10.0, 9.0),
                NSSize::new(card_w - 20.0, 14.0),
            ));

            box_view.addSubview(&title);
            box_view.addSubview(&value);
            box_view.addSubview(&sub);
            stats_container.addSubview(&box_view);
            kpi_cards.push(KpiCard {
                box_view,
                title,
                value,
                sub,
            });
        }

        // Latency Chart Box
        let chart_h = 188.0;
        let chart_y = card_y - chart_h - 14.0;
        let chart_box = NSBox::initWithFrame(
            mtm.alloc::<NSBox>(),
            NSRect::new(NSPoint::new(20.0, chart_y), NSSize::new(WIN_W - 40.0, chart_h)),
        );
        chart_box.setBoxType(NSBoxType::Custom);
        chart_box.setCornerRadius(10.0);
        chart_box.setBorderWidth(1.0);
        chart_box.setContentViewMargins(NSSize::new(0.0, 0.0));

        let chart_title =
            NSTextField::labelWithString(&NSString::from_str("Recent Generation Latency"), mtm);
        chart_title.setFont(Some(&NSFont::boldSystemFontOfSize(12.5)));
        chart_title.setFrame(NSRect::new(
            NSPoint::new(14.0, chart_h - 28.0),
            NSSize::new(220.0, 18.0),
        ));
        chart_box.addSubview(&chart_title);

        let chart_meta = NSTextField::labelWithString(&NSString::from_str(""), mtm);
        chart_meta.setFont(Some(&NSFont::systemFontOfSize(10.5)));
        chart_meta.setAlignment(NSTextAlignment::Right);
        chart_meta.setFrame(NSRect::new(
            NSPoint::new(220.0, chart_h - 27.0),
            NSSize::new(WIN_W - 274.0, 16.0),
        ));
        chart_box.addSubview(&chart_meta);

        let chart_view = LatencyChartView::new(
            mtm,
            NSRect::new(
                NSPoint::new(8.0, 10.0),
                NSSize::new(WIN_W - 56.0, chart_h - 42.0),
            ),
        );
        chart_box.addSubview(&chart_view);

        let chart_empty = NSTextField::labelWithString(
            &NSString::from_str("Per-turn latency bars will appear here after your next generated suggestion."),
            mtm,
        );
        chart_empty.setFont(Some(&NSFont::systemFontOfSize(11.5)));
        chart_empty.setAlignment(NSTextAlignment::Center);
        chart_empty.setFrame(NSRect::new(
            NSPoint::new(20.0, chart_h * 0.42),
            NSSize::new(WIN_W - 80.0, 18.0),
        ));
        chart_box.addSubview(&chart_empty);
        stats_container.addSubview(&chart_box);

        // Self-Learning Summary Box
        let learn_h = 98.0;
        let learn_y = chart_y - learn_h - 14.0;
        let learn_box = NSBox::initWithFrame(
            mtm.alloc::<NSBox>(),
            NSRect::new(NSPoint::new(20.0, learn_y), NSSize::new(WIN_W - 40.0, learn_h)),
        );
        learn_box.setBoxType(NSBoxType::Custom);
        learn_box.setCornerRadius(10.0);
        learn_box.setBorderWidth(1.0);
        learn_box.setContentViewMargins(NSSize::new(0.0, 0.0));

        let learn_title = NSTextField::labelWithString(
            &NSString::from_str("Self-Learning Local Memory (100% on-device)"),
            mtm,
        );
        learn_title.setFont(Some(&NSFont::boldSystemFontOfSize(12.0)));
        learn_title.setFrame(NSRect::new(
            NSPoint::new(14.0, learn_h - 26.0),
            NSSize::new(WIN_W - 68.0, 18.0),
        ));
        learn_box.addSubview(&learn_title);

        let learn_body = NSTextField::labelWithString(&NSString::from_str(""), mtm);
        learn_body.setFont(Some(&NSFont::systemFontOfSize(11.0)));
        learn_body.setMaximumNumberOfLines(4);
        learn_body.setLineBreakMode(NSLineBreakMode::ByTruncatingTail);
        learn_body.setFrame(NSRect::new(
            NSPoint::new(14.0, 8.0),
            NSSize::new(WIN_W - 68.0, learn_h - 36.0),
        ));
        learn_box.addSubview(&learn_body);
        stats_container.addSubview(&learn_box);

        // Stats buttons row
        let btn_y = (learn_y - 34.0).max(4.0);
        stats_container.addSubview(&make_button(
            mtm,
            "Refresh",
            NSRect::new(NSPoint::new(20.0, btn_y), NSSize::new(90.0, 26.0)),
            &target,
            objc2::sel!(onRefreshStats:),
        ));
        stats_container.addSubview(&make_button(
            mtm,
            "Reset Stats",
            NSRect::new(NSPoint::new(WIN_W - 246.0, btn_y), NSSize::new(102.0, 26.0)),
            &target,
            objc2::sel!(onResetStats:),
        ));
        stats_container.addSubview(&make_button(
            mtm,
            "Reset Learning",
            NSRect::new(NSPoint::new(WIN_W - 136.0, btn_y), NSSize::new(116.0, 26.0)),
            &target,
            objc2::sel!(onResetLearning:),
        ));

        // --- TAB 2: SETTINGS ---
        let toggles: &[(isize, &str)] = &[
            (1, "Pause ghost suggestions"),
            (2, "Show menu bar icon"),
            (3, "Option+Tab accept & send"),
            (4, "Smart inline completion"),
            (5, "Stacked 3-option popover"),
            (6, "Direct action chip (⌥O)"),
            (7, "Multi-chat Ghost Dock (⌥⇧G)"),
            (8, "Workspace & Git context"),
            (9, "Self-learning local style"),
            (10, "Check for updates daily"),
        ];
        let mut checks = Vec::new();
        let top_set = body_frame.size.height - 32.0;
        for (idx, &(tag, label)) in toggles.iter().enumerate() {
            let col = idx / 5;
            let row = idx % 5;
            let cx = 24.0 + (col as f64) * 282.0;
            let cy = top_set - (row as f64) * 30.0;
            let cb = unsafe {
                NSButton::checkboxWithTitle_target_action(
                    &NSString::from_str(label),
                    Some(obj),
                    Some(objc2::sel!(onToggleCheck:)),
                    mtm,
                )
            };
            cb.setTag(tag);
            cb.setFrame(NSRect::new(NSPoint::new(cx, cy), NSSize::new(264.0, 22.0)));
            settings_container.addSubview(&cb);
            checks.push((tag, cb));
        }

        let make_row_label = |text: &str, y: f64| -> Retained<NSTextField> {
            let lbl = NSTextField::labelWithString(&NSString::from_str(text), mtm);
            lbl.setFont(Some(&NSFont::boldSystemFontOfSize(12.0)));
            lbl.setFrame(NSRect::new(NSPoint::new(24.0, y + 3.0), NSSize::new(170.0, 18.0)));
            lbl
        };

        let row1_y = top_set - 185.0;
        settings_container.addSubview(&make_row_label("Model (`agy` CLI)", row1_y));
        let model_popup = NSPopUpButton::initWithFrame_pullsDown(
            mtm.alloc::<NSPopUpButton>(),
            NSRect::new(NSPoint::new(204.0, row1_y), NSSize::new(372.0, 26.0)),
            false,
        );
        model_popup.setTag(1);
        unsafe {
            model_popup.setTarget(Some(obj));
            model_popup.setAction(Some(objc2::sel!(onPopupChange:)));
        }
        settings_container.addSubview(&model_popup);

        let row2_y = row1_y - 40.0;
        settings_container.addSubview(&make_row_label("Accept Key", row2_y));
        let key_popup = NSPopUpButton::initWithFrame_pullsDown(
            mtm.alloc::<NSPopUpButton>(),
            NSRect::new(NSPoint::new(204.0, row2_y), NSSize::new(210.0, 26.0)),
            false,
        );
        key_popup.addItemWithTitle(&NSString::from_str("Tab (default)"));
        key_popup.addItemWithTitle(&NSString::from_str("Right Arrow (→)"));
        key_popup.addItemWithTitle(&NSString::from_str("Both (Tab or →)"));
        key_popup.setTag(2);
        unsafe {
            key_popup.setTarget(Some(obj));
            key_popup.setAction(Some(objc2::sel!(onPopupChange:)));
        }
        settings_container.addSubview(&key_popup);

        let row3_y = row2_y - 40.0;
        settings_container.addSubview(&make_row_label("Theme", row3_y));
        let theme_popup = NSPopUpButton::initWithFrame_pullsDown(
            mtm.alloc::<NSPopUpButton>(),
            NSRect::new(NSPoint::new(204.0, row3_y), NSSize::new(210.0, 26.0)),
            false,
        );
        theme_popup.addItemWithTitle(&NSString::from_str("Auto (macOS)"));
        theme_popup.addItemWithTitle(&NSString::from_str("Dark"));
        theme_popup.addItemWithTitle(&NSString::from_str("Light"));
        theme_popup.setTag(3);
        unsafe {
            theme_popup.setTarget(Some(obj));
            theme_popup.setAction(Some(objc2::sel!(onPopupChange:)));
        }
        settings_container.addSubview(&theme_popup);

        let row4_y = row3_y - 42.0;
        settings_container.addSubview(&make_row_label("Max Characters", row4_y));
        let max_chars_field = NSTextField::initWithFrame(
            mtm.alloc::<NSTextField>(),
            NSRect::new(NSPoint::new(204.0, row4_y), NSSize::new(96.0, 24.0)),
        );
        settings_container.addSubview(&max_chars_field);

        let hint = NSTextField::labelWithString(
            &NSString::from_str("30 to 300 chars (default 110) · ⌥→ accepts word by word"),
            mtm,
        );
        hint.setFont(Some(&NSFont::systemFontOfSize(10.5)));
        hint.setFrame(NSRect::new(
            NSPoint::new(310.0, row4_y + 4.0),
            NSSize::new(268.0, 16.0),
        ));
        settings_container.addSubview(&hint);

        let row5_y = row4_y - 42.0;
        settings_container.addSubview(&make_row_label("Disabled Projects", row5_y));
        let disabled_field = NSTextField::initWithFrame(
            mtm.alloc::<NSTextField>(),
            NSRect::new(NSPoint::new(204.0, row5_y), NSSize::new(268.0, 24.0)),
        );
        disabled_field.setPlaceholderString(Some(&NSString::from_str("comma-separated names/paths")));
        settings_container.addSubview(&disabled_field);

        settings_container.addSubview(&make_button(
            mtm,
            "Save Fields",
            NSRect::new(NSPoint::new(480.0, row5_y - 1.0), NSSize::new(96.0, 26.0)),
            &target,
            objc2::sel!(onSaveFields:),
        ));

        root.addSubview(&stats_container);
        root.addSubview(&settings_container);

        // Footer toolbar
        root.addSubview(&make_button(
            mtm,
            "Ghost Dock (⌥⇧G)",
            NSRect::new(NSPoint::new(20.0, 12.0), NSSize::new(134.0, 26.0)),
            &target,
            objc2::sel!(onOpenDock:),
        ));
        root.addSubview(&make_button(
            mtm,
            "Config JSON",
            NSRect::new(NSPoint::new(162.0, 12.0), NSSize::new(98.0, 26.0)),
            &target,
            objc2::sel!(onOpenConfig:),
        ));
        root.addSubview(&make_button(
            mtm,
            "Logs",
            NSRect::new(NSPoint::new(268.0, 12.0), NSSize::new(66.0, 26.0)),
            &target,
            objc2::sel!(onOpenLogs:),
        ));
        root.addSubview(&make_button(
            mtm,
            "Check Updates",
            NSRect::new(NSPoint::new(342.0, 12.0), NSSize::new(118.0, 26.0)),
            &target,
            objc2::sel!(onCheckUpdates:),
        ));
        root.addSubview(&make_button(
            mtm,
            "Ko-fi ♥",
            NSRect::new(NSPoint::new(WIN_W - 96.0, 12.0), NSSize::new(76.0, 26.0)),
            &target,
            objc2::sel!(onOpenKofi:),
        ));

        window.setContentView(Some(&root));
        Self {
            window,
            root,
            header_title,
            header_ver,
            tabs,
            stats_container,
            settings_container,
            kpi_cards,
            chart_box,
            chart_title,
            chart_meta,
            chart_empty,
            chart_view,
            learn_box,
            learn_title,
            learn_body,
            checks,
            model_popup,
            key_popup,
            theme_popup,
            max_chars_field,
            disabled_field,
            _target: target,
        }
    }

    fn set_tab(&mut self, settings: bool) {
        self.stats_container.setHidden(settings);
        self.settings_container.setHidden(!settings);
        self.tabs.setSelectedSegment(if settings { 1 } else { 0 });
    }

    fn reload(&mut self, dark: bool) {
        let cfg = load_config();
        let st = stats::load_stats();
        let learn = learning::summary_snapshot();

        let bg = if dark {
            NSColor::colorWithSRGBRed_green_blue_alpha(0.105, 0.11, 0.135, 1.0)
        } else {
            NSColor::colorWithSRGBRed_green_blue_alpha(0.955, 0.96, 0.975, 1.0)
        };
        let card_bg = if dark {
            NSColor::colorWithSRGBRed_green_blue_alpha(0.145, 0.15, 0.185, 1.0)
        } else {
            NSColor::colorWithSRGBRed_green_blue_alpha(1.0, 1.0, 1.0, 1.0)
        };
        let card_border = if dark {
            NSColor::colorWithSRGBRed_green_blue_alpha(0.24, 0.255, 0.31, 0.9)
        } else {
            NSColor::colorWithSRGBRed_green_blue_alpha(0.84, 0.86, 0.90, 0.95)
        };
        let fg = if dark {
            NSColor::colorWithSRGBRed_green_blue_alpha(0.94, 0.95, 0.98, 1.0)
        } else {
            NSColor::colorWithSRGBRed_green_blue_alpha(0.11, 0.13, 0.18, 1.0)
        };
        let muted = if dark {
            NSColor::colorWithSRGBRed_green_blue_alpha(0.62, 0.65, 0.72, 1.0)
        } else {
            NSColor::colorWithSRGBRed_green_blue_alpha(0.42, 0.46, 0.54, 1.0)
        };

        self.root.setFillColor(&bg);
        self.header_title.setTextColor(Some(&fg));
        self.header_ver.setTextColor(Some(&muted));

        // Update KPI cards
        let avg_val = st
            .avg_generation_ms()
            .map(|m| format!("{:.1}s", m as f64 / 1000.0))
            .unwrap_or_else(|| "n/a".to_string());
        let avg_sub = st
            .latency_percentiles_ms()
            .map(|(p50, p95)| format!("p50 {:.1}s · p95 {:.1}s", p50 as f64 / 1000.0, p95 as f64 / 1000.0))
            .unwrap_or_else(|| format!("{} runs", st.generation_count));

        let kpis = [
            (
                format!("{:.1}%", st.acceptance_rate_pct()),
                format!("{}/{} · {} cycled", st.accepted_count, st.shown_count, st.cycled_count),
            ),
            (avg_val, avg_sub),
            (
                format_duration_saved(st.estimated_secs_saved()),
                format!("{} word · {} sent", st.word_accepted_count, st.accepted_and_sent_count),
            ),
            (
                format!("{} opens", st.action_opened_count),
                format!("{} to · {} cancel", st.timeout_count, st.cancelled_count),
            ),
        ];

        for (card, (val, sub)) in self.kpi_cards.iter().zip(kpis.iter()) {
            card.box_view.setFillColor(&card_bg);
            card.box_view.setBorderColor(&card_border);
            card.title.setTextColor(Some(&muted));
            card.value.setTextColor(Some(&fg));
            card.sub.setTextColor(Some(&muted));
            card.value.setStringValue(&NSString::from_str(val));
            card.sub.setStringValue(&NSString::from_str(sub));
        }

        // Update Latency Chart
        self.chart_box.setFillColor(&card_bg);
        self.chart_box.setBorderColor(&card_border);
        self.chart_title.setTextColor(Some(&fg));
        self.chart_meta.setTextColor(Some(&muted));
        self.chart_empty.setTextColor(Some(&muted));

        if st.recent_latencies_ms.is_empty() {
            self.chart_empty.setHidden(false);
            self.chart_meta
                .setStringValue(&NSString::from_str("Green <=2.5s · Blue <=6s · Amber >6s"));
        } else {
            self.chart_empty.setHidden(true);
            let min_ms = st.recent_latencies_ms.iter().copied().min().unwrap_or(0);
            let max_ms = st.recent_latencies_ms.iter().copied().max().unwrap_or(0);
            let meta = format!(
                "Last {} runs · min {:.1}s · max {:.1}s",
                st.recent_latencies_ms.len(),
                min_ms as f64 / 1000.0,
                max_ms as f64 / 1000.0
            );
            self.chart_meta.setStringValue(&NSString::from_str(&meta));
        }

        CHART_DATA.with(|c| {
            *c.borrow_mut() = ChartData {
                samples_ms: st.recent_latencies_ms.clone(),
                dark,
            };
        });
        self.chart_view.setNeedsDisplay(true);

        // Update Learning card
        self.learn_box.setFillColor(&card_bg);
        self.learn_box.setBorderColor(&card_border);
        self.learn_title.setTextColor(Some(&fg));
        self.learn_body.setTextColor(Some(&muted));
        let mut lines = vec![format!(
            "Projects tracked: {} · Preferred anchors: {} · Edit lessons: {} · Avoided: {} (verbatim: {}, edited: {})",
            learn.project_count,
            learn.preferred_count,
            learn.edit_lesson_count,
            learn.avoided_count,
            learn.verbatim_count,
            learn.edited_count
        )];
        if learn.recent_edits.is_empty() {
            lines.push(
                "Edit a Tab-accepted prompt before pressing Enter to teach your exact phrasing automatically."
                    .to_string(),
            );
        } else {
            for e in learn.recent_edits.iter().take(2) {
                lines.push(format!("Learned edit: {:?} -> {:?}", e.suggested, e.actual));
            }
        }
        self.learn_body
            .setStringValue(&NSString::from_str(&lines.join("\n")));

        // Update Settings controls
        for (tag, cb) in &self.checks {
            let val = match *tag {
                1 => cfg.paused,
                2 => cfg.show_menubar,
                3 => cfg.accept_and_send,
                4 => cfg.inline_completion,
                5 => cfg.stacked_picker,
                6 => cfg.direct_action_chip,
                7 => cfg.ghost_dock,
                8 => cfg.workspace_context,
                9 => cfg.personalize_style,
                10 => cfg.auto_check_updates,
                _ => false,
            };
            cb.setState(if val {
                NSControlStateValueOn
            } else {
                NSControlStateValueOff
            });
        }

        self.model_popup.removeAllItems();
        let mut found_model = false;
        for preset in MODEL_PRESETS {
            self.model_popup
                .addItemWithTitle(&NSString::from_str(preset));
            if cfg.model == *preset {
                found_model = true;
            }
        }
        if !found_model && !cfg.model.is_empty() {
            self.model_popup
                .addItemWithTitle(&NSString::from_str(&cfg.model));
        }
        self.model_popup
            .selectItemWithTitle(&NSString::from_str(&cfg.model));

        let key_idx = match cfg.accept_key.to_lowercase().as_str() {
            "right" | "right_arrow" | "rightarrow" | "arrow_right" => 1,
            "both" => 2,
            _ => 0,
        };
        self.key_popup.selectItemAtIndex(key_idx);

        let theme_idx = match cfg.theme.to_lowercase().as_str() {
            "dark" => 1,
            "light" => 2,
            _ => 0,
        };
        self.theme_popup.selectItemAtIndex(theme_idx);

        self.max_chars_field
            .setStringValue(&NSString::from_str(&cfg.max_chars.to_string()));
        self.disabled_field
            .setStringValue(&NSString::from_str(&cfg.disabled_projects.join(", ")));
    }
}

#[allow(deprecated)]
pub fn show_preferences(mtm: MainThreadMarker, dark: bool) {
    PREFS_WIN.with(|cell| {
        let mut borrow = cell.borrow_mut();
        let w = borrow.get_or_insert_with(|| PrefsWindow::new(mtm));
        w.reload(dark);
        let app = NSApplication::sharedApplication(mtm);
        app.activateIgnoringOtherApps(true);
        w.window.makeKeyAndOrderFront(None);
    });
}

pub fn refresh_if_open(mtm: MainThreadMarker) {
    let dark = crate::overlay::is_dark_mode(mtm);
    PREFS_WIN.with(|cell| {
        if let Some(ref mut w) = *cell.borrow_mut() {
            if w.window.isVisible() {
                w.reload(dark);
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_time_saved_cleanly() {
        assert_eq!(format_duration_saved(45), "45s");
        assert_eq!(format_duration_saved(125), "2m 5s");
        assert_eq!(format_duration_saved(3720), "1h 2m");
    }
}
