//! Native AppKit floating overlay, stacked picker, and direct action chip views.

use super::daemon_log;
use crate::ax::Rect;
use crate::config::{load_config, AcceptKey};
use crate::state::ActionChip;
use objc2::rc::Retained;
use objc2::runtime::AnyObject;
use objc2::{msg_send, MainThreadMarker};
use objc2_app_kit::{
    NSAnimationContext, NSAppearanceNameDarkAqua, NSApplication, NSBackingStoreType, NSBox,
    NSBoxType, NSButton, NSColor, NSFloatingWindowLevel, NSFont, NSLineBreakMode, NSPanel,
    NSScreen, NSTextAlignment, NSTextField, NSWindowCollectionBehavior, NSWindowStyleMask,
};
use objc2_foundation::{NSArray, NSPoint, NSRect, NSSize, NSString};

const NARROW_COMPOSER_WIDTH: f64 = 400.0;
const FADE_IN_SECS: f64 = 0.12;

pub fn is_dark_mode(mtm: MainThreadMarker) -> bool {
    detect_dark_mode(mtm)
}

pub(super) fn detect_dark_mode(mtm: MainThreadMarker) -> bool {
    match load_config().theme.as_str() {
        "dark" => return true,
        "light" => return false,
        _ => {}
    }
    let app = NSApplication::sharedApplication(mtm);
    let eff = app.effectiveAppearance();
    let names = unsafe { NSArray::from_slice(&[NSAppearanceNameDarkAqua]) };
    eff.bestMatchFromAppearancesWithNames(&names).is_some()
}

/// Formats the right-hand shortcut pill. Uses a compact badge (`1/3 ⇥`) on narrow split panes
/// (< 400px) so the ghost suggestion gets ~40px more readable room.
pub(super) fn format_badge(accept_key: AcceptKey, idx: usize, total: usize, overlay_w: f64) -> (String, f64) {
    if overlay_w < NARROW_COMPOSER_WIDTH {
        let glyph = match accept_key {
            AcceptKey::Right => "→",
            AcceptKey::Tab | AcceptKey::Both => "⇥",
        };
        if total > 1 {
            (format!("{}/{} {}", idx + 1, total, glyph), 46.0)
        } else {
            (glyph.to_string(), 26.0)
        }
    } else if total > 1 {
        let label = format!("{}/{} · {}", idx + 1, total, accept_key.badge_text());
        let width = accept_key.badge_width() + 34.0;
        (label, width)
    } else {
        (
            accept_key.badge_text().to_string(),
            accept_key.badge_width(),
        )
    }
}

/// Converts a Quartz/AX global composer rect (origin top-left of primary screen, +Y down) into
/// an AppKit `NSWindow` frame (origin bottom-left of primary screen, +Y up), clamping horizontally
/// within the containing monitor across multi-monitor / HiDPI setups.
pub(super) fn ax_rect_to_appkit_frame(rect: Rect, primary_h: f64, screen_bounds: &[Rect]) -> Rect {
    let overlay_h = rect.h.clamp(30.0, 40.0);
    let mut overlay_w = rect.w.max(140.0);
    let mut overlay_x = rect.x;
    let overlay_y = primary_h - (rect.y + overlay_h);

    let cx = overlay_x + overlay_w * 0.5;
    let cy = overlay_y + overlay_h * 0.5;
    if let Some(scr) = screen_bounds
        .iter()
        .find(|s| cx >= s.x && cx <= s.x + s.w && cy >= s.y && cy <= s.y + s.h)
    {
        let min_x = scr.x;
        let max_right = scr.x + scr.w;
        if overlay_x < min_x {
            overlay_x = min_x;
        }
        if overlay_x + overlay_w > max_right {
            overlay_w = (max_right - overlay_x).max(120.0);
        }
    }

    Rect {
        x: overlay_x,
        y: overlay_y,
        w: overlay_w,
        h: overlay_h,
    }
}

pub(super) struct OverlayUI {
    pub(super) panel: Retained<NSPanel>,
    container: Retained<NSBox>,
    label: Retained<NSTextField>,
    measure_label: Retained<NSTextField>,
    badge_box: Retained<NSBox>,
    badge_label: Retained<NSTextField>,
    pub(super) visible: bool,
    last_text: String,
    last_badge: String,
    pub(super) last_rect: Option<Rect>,
    last_inline_mode: bool,
    pub(super) dark_mode: bool,
}

impl OverlayUI {
    pub(super) fn new(mtm: MainThreadMarker) -> Self {
        let initial_rect = NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(500.0, 40.0));
        let style = NSWindowStyleMask::Borderless | NSWindowStyleMask::NonactivatingPanel;
        let panel = NSPanel::initWithContentRect_styleMask_backing_defer(
            mtm.alloc::<NSPanel>(),
            initial_rect,
            style,
            NSBackingStoreType::Buffered,
            false,
        );
        panel.setOpaque(false);
        panel.setBackgroundColor(Some(&NSColor::clearColor()));
        panel.setHasShadow(false);
        panel.setIgnoresMouseEvents(true);
        panel.setLevel(NSFloatingWindowLevel);
        panel.setAlphaValue(0.0);
        panel.setCollectionBehavior(
            NSWindowCollectionBehavior::CanJoinAllSpaces
                | NSWindowCollectionBehavior::Transient
                | NSWindowCollectionBehavior::IgnoresCycle,
        );

        let container = NSBox::initWithFrame(mtm.alloc::<NSBox>(), initial_rect);
        container.setBoxType(NSBoxType::Custom);
        container.setBorderWidth(0.0);
        container.setCornerRadius(6.0);
        container.setContentViewMargins(NSSize::new(0.0, 0.0));

        let label = NSTextField::labelWithString(&NSString::from_str(""), mtm);
        label.setBezeled(false);
        label.setDrawsBackground(false);
        label.setEditable(false);
        label.setSelectable(false);
        label.setMaximumNumberOfLines(1);
        label.setLineBreakMode(NSLineBreakMode::ByTruncatingTail);
        label.setFont(Some(&NSFont::systemFontOfSize(15.0)));

        let measure_label = NSTextField::labelWithString(&NSString::from_str(""), mtm);
        measure_label.setBezeled(false);
        measure_label.setDrawsBackground(false);
        measure_label.setEditable(false);
        measure_label.setMaximumNumberOfLines(1);
        measure_label.setFont(Some(&NSFont::systemFontOfSize(15.0)));

        let badge_box = NSBox::initWithFrame(
            mtm.alloc::<NSBox>(),
            NSRect::new(NSPoint::new(430.0, 10.0), NSSize::new(52.0, 20.0)),
        );
        badge_box.setBoxType(NSBoxType::Custom);
        badge_box.setCornerRadius(4.0);
        badge_box.setBorderWidth(1.0);
        badge_box.setContentViewMargins(NSSize::new(0.0, 0.0));

        let badge_label = NSTextField::labelWithString(&NSString::from_str("⇥ Tab"), mtm);
        badge_label.setBezeled(false);
        badge_label.setDrawsBackground(false);
        badge_label.setEditable(false);
        badge_label.setSelectable(false);
        badge_label.setAlignment(NSTextAlignment::Center);
        badge_label.setFont(Some(&NSFont::systemFontOfSize(11.0)));
        badge_label.setFrame(NSRect::new(
            NSPoint::new(0.0, 2.0),
            NSSize::new(52.0, 16.0),
        ));
        badge_box.addSubview(&badge_label);

        container.addSubview(&label);
        container.addSubview(&badge_box);
        panel.setContentView(Some(&container));

        let dark = detect_dark_mode(mtm);
        let mut ui = Self {
            panel,
            container,
            label,
            measure_label,
            badge_box,
            badge_label,
            visible: false,
            last_text: String::new(),
            last_badge: "⇥ Tab".to_string(),
            last_rect: None,
            last_inline_mode: false,
            dark_mode: !dark,
        };
        ui.apply_theme(dark);
        ui
    }

    fn apply_container_fill(&self, inline_mode: bool) {
        if inline_mode {
            // Transparent container in inline mode so the user's typed text and caret are untouched
            self.container.setFillColor(&NSColor::clearColor());
        } else if self.dark_mode {
            // Exact sampled RGB(21,21,26) = #15151a match to Antigravity's dark composer fill
            self.container
                .setFillColor(&NSColor::colorWithSRGBRed_green_blue_alpha(
                    0.0824, 0.0824, 0.1020, 1.0,
                ));
        } else {
            self.container
                .setFillColor(&NSColor::colorWithSRGBRed_green_blue_alpha(
                    0.985, 0.985, 0.99, 1.0,
                ));
        }
    }

    pub(super) fn measure_text_width(&self, text: &str) -> f64 {
        self.measure_label
            .setStringValue(&NSString::from_str(text));
        // NSTextField::fittingSize includes ~4pt horizontal cell padding
        (self.measure_label.fittingSize().width - 4.0).max(0.0)
    }

    pub(super) fn apply_theme(&mut self, dark: bool) {
        if self.dark_mode == dark {
            return;
        }
        self.dark_mode = dark;
        self.apply_container_fill(self.last_inline_mode);
        if dark {
            self.label
                .setTextColor(Some(&NSColor::colorWithSRGBRed_green_blue_alpha(
                    0.55, 0.56, 0.60, 0.92,
                )));
            self.badge_box
                .setFillColor(&NSColor::colorWithSRGBRed_green_blue_alpha(
                    0.145, 0.145, 0.175, 0.95,
                ));
            self.badge_box
                .setBorderColor(&NSColor::colorWithSRGBRed_green_blue_alpha(
                    0.26, 0.27, 0.31, 0.85,
                ));
            self.badge_label
                .setTextColor(Some(&NSColor::colorWithSRGBRed_green_blue_alpha(
                    0.66, 0.68, 0.73, 0.92,
                )));
        } else {
            self.label
                .setTextColor(Some(&NSColor::colorWithSRGBRed_green_blue_alpha(
                    0.42, 0.45, 0.50, 0.90,
                )));
            self.badge_box
                .setFillColor(&NSColor::colorWithSRGBRed_green_blue_alpha(
                    0.92, 0.93, 0.95, 0.95,
                ));
            self.badge_box
                .setBorderColor(&NSColor::colorWithSRGBRed_green_blue_alpha(
                    0.78, 0.80, 0.84, 0.90,
                ));
            self.badge_label
                .setTextColor(Some(&NSColor::colorWithSRGBRed_green_blue_alpha(
                    0.38, 0.40, 0.45, 0.90,
                )));
        }
    }

    pub(super) fn screen_metrics(mtm: MainThreadMarker) -> (f64, Vec<Rect>) {
        let screens = NSScreen::screens(mtm);
        let mut bounds = Vec::with_capacity(screens.len());
        let mut primary_h: Option<f64> = None;

        for scr in screens.iter() {
            let f = scr.frame();
            if f.origin.x.abs() < 0.5 && f.origin.y.abs() < 0.5 {
                primary_h = Some(f.size.height);
            }
            bounds.push(Rect {
                x: f.origin.x,
                y: f.origin.y,
                w: f.size.width,
                h: f.size.height,
            });
        }

        let resolved_primary_h = primary_h
            .or_else(|| screens.firstObject().map(|s| s.frame().size.height))
            .unwrap_or(1080.0);
        (resolved_primary_h, bounds)
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn show(
        &mut self,
        mtm: MainThreadMarker,
        rect: Rect,
        text: &str,
        accept_key: AcceptKey,
        idx: usize,
        total: usize,
        inline_start_x: Option<f64>,
        animate: bool,
    ) -> bool {
        self.apply_theme(detect_dark_mode(mtm));

        let (primary_h, screen_bounds) = Self::screen_metrics(mtm);
        let appkit_frame = ax_rect_to_appkit_frame(rect, primary_h, &screen_bounds);
        let (badge_text, badge_w) = format_badge(accept_key, idx, total, appkit_frame.w);

        let inline_mode = inline_start_x.is_some();
        let (target_frame, label_x) = if let Some(caret_x) = inline_start_x {
            // Offset -2pt so NSTextField's built-in 2pt lineFragmentPadding sits flush with caret
            let panel_x = (caret_x - 2.0).max(appkit_frame.x);
            let panel_w = (appkit_frame.x + appkit_frame.w) - panel_x;
            if panel_w < badge_w + 28.0 {
                self.hide();
                return false;
            }
            (
                Rect {
                    x: panel_x,
                    y: appkit_frame.y,
                    w: panel_w,
                    h: appkit_frame.h,
                },
                0.0,
            )
        } else {
            (appkit_frame, 8.0)
        };

        let overlay_x = target_frame.x;
        let overlay_y = target_frame.y;
        let overlay_w = target_frame.w;
        let overlay_h = target_frame.h;

        let mode_changed = self.last_inline_mode != inline_mode;
        if mode_changed {
            self.last_inline_mode = inline_mode;
            self.apply_container_fill(inline_mode);
        }

        let badge_changed = self.last_badge != badge_text;
        let needs_layout = mode_changed
            || badge_changed
            || self
                .last_rect
                .map(|r| {
                    (r.x - target_frame.x).abs() > 0.5
                        || (r.y - target_frame.y).abs() > 0.5
                        || (r.w - target_frame.w).abs() > 0.5
                        || (r.h - target_frame.h).abs() > 0.5
                })
                .unwrap_or(true);

        if badge_changed {
            self.badge_label
                .setStringValue(&NSString::from_str(&badge_text));
            self.last_badge = badge_text;
        }

        if needs_layout {
            let frame = NSRect::new(
                NSPoint::new(overlay_x, overlay_y),
                NSSize::new(overlay_w, overlay_h),
            );
            self.panel.setFrame_display(frame, true);
            let bounds = NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(overlay_w, overlay_h));
            self.container.setFrame(bounds);

            let badge_h = 20.0;
            let badge_x = (overlay_w - badge_w - 6.0).max(20.0);
            let badge_y = (overlay_h - badge_h) / 2.0;
            self.badge_box.setFrame(NSRect::new(
                NSPoint::new(badge_x, badge_y),
                NSSize::new(badge_w, badge_h),
            ));
            self.badge_label.setFrame(NSRect::new(
                NSPoint::new(0.0, 2.0),
                NSSize::new(badge_w, 16.0),
            ));

            let label_w = (badge_x - label_x - 8.0).max(20.0);
            let label_h = 22.0;
            let label_y = (overlay_h - label_h) / 2.0 - 1.0;
            self.label.setFrame(NSRect::new(
                NSPoint::new(label_x, label_y),
                NSSize::new(label_w, label_h),
            ));
            self.last_rect = Some(target_frame);
        }

        if self.last_text != text {
            self.label.setStringValue(&NSString::from_str(text));
            self.last_text = text.to_string();
        }

        if !self.visible {
            if animate {
                // Synchronously reset animator target to 0.0 so rapid hide->show cycles can never
                // stall with an invisible alpha=0 panel while CoreAnimation thinks target is already 1.0.
                NSAnimationContext::beginGrouping();
                NSAnimationContext::currentContext().setDuration(0.0);
                unsafe {
                    let anim: *mut AnyObject = msg_send![&*self.panel, animator];
                    let _: () = msg_send![anim, setAlphaValue: 0.0_f64];
                }
                NSAnimationContext::endGrouping();
                self.panel.setAlphaValue(0.0);
                self.panel.orderFrontRegardless();
                NSAnimationContext::beginGrouping();
                NSAnimationContext::currentContext().setDuration(FADE_IN_SECS);
                unsafe {
                    let anim: *mut AnyObject = msg_send![&*self.panel, animator];
                    let _: () = msg_send![anim, setAlphaValue: 1.0_f64];
                }
                NSAnimationContext::endGrouping();
            } else {
                NSAnimationContext::beginGrouping();
                NSAnimationContext::currentContext().setDuration(0.0);
                unsafe {
                    let anim: *mut AnyObject = msg_send![&*self.panel, animator];
                    let _: () = msg_send![anim, setAlphaValue: 1.0_f64];
                }
                NSAnimationContext::endGrouping();
                self.panel.setAlphaValue(1.0);
                self.panel.orderFrontRegardless();
            }
            self.visible = true;
            daemon_log(&format!(
                "overlay shown{} [{}/{}] at ({:.0},{:.0},{:.0}x{:.0}): {:?}",
                if inline_mode { " [inline]" } else { "" },
                idx + 1,
                total,
                overlay_x,
                overlay_y,
                overlay_w,
                overlay_h,
                text
            ));
        }
        true
    }

    pub(super) fn hide(&mut self) {
        if self.visible {
            NSAnimationContext::beginGrouping();
            NSAnimationContext::currentContext().setDuration(0.0);
            unsafe {
                let anim: *mut AnyObject = msg_send![&*self.panel, animator];
                let _: () = msg_send![anim, setAlphaValue: 0.0_f64];
            }
            NSAnimationContext::endGrouping();
            self.panel.setAlphaValue(0.0);
            self.panel.orderOut(None);
            self.visible = false;
        }
    }
}

pub(super) struct PickerRowUI {
    pub(super) box_view: Retained<NSBox>,
    num_badge: Retained<NSBox>,
    num_label: Retained<NSTextField>,
    text_label: Retained<NSTextField>,
    hit_button: Retained<NSButton>,
}

/// Compact stacked 3-option floating popover anchored directly above the composer when the
/// user cycles suggestions (`Shift+Tab` / `↑` / `↓`), allowing instant `1`/`2`/`3` or click pick.
pub(super) struct PickerUI {
    pub(super) panel: Retained<NSPanel>,
    container: Retained<NSBox>,
    pub(super) rows: Vec<PickerRowUI>,
    footer_label: Retained<NSTextField>,
    pub(super) visible: bool,
    pub(super) current_height: f64,
}

impl PickerUI {
    pub(super) fn new(mtm: MainThreadMarker, target: &super::EventTarget) -> Self {
        let init_rect = NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(500.0, 114.0));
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
        panel.setLevel(NSFloatingWindowLevel + 1);
        panel.setCollectionBehavior(
            NSWindowCollectionBehavior::CanJoinAllSpaces
                | NSWindowCollectionBehavior::Transient
                | NSWindowCollectionBehavior::IgnoresCycle,
        );

        let container = NSBox::initWithFrame(mtm.alloc::<NSBox>(), init_rect);
        container.setBoxType(NSBoxType::Custom);
        container.setCornerRadius(9.0);
        container.setBorderWidth(1.0);
        container.setContentViewMargins(NSSize::new(0.0, 0.0));

        let obj: &AnyObject = target;
        let mut rows = Vec::with_capacity(3);
        for i in 0..3 {
            let box_view = NSBox::initWithFrame(
                mtm.alloc::<NSBox>(),
                NSRect::new(NSPoint::new(6.0, 0.0), NSSize::new(488.0, 28.0)),
            );
            box_view.setBoxType(NSBoxType::Custom);
            box_view.setCornerRadius(6.0);
            box_view.setBorderWidth(0.0);
            box_view.setContentViewMargins(NSSize::new(0.0, 0.0));

            let num_badge = NSBox::initWithFrame(
                mtm.alloc::<NSBox>(),
                NSRect::new(NSPoint::new(7.0, 5.0), NSSize::new(18.0, 18.0)),
            );
            num_badge.setBoxType(NSBoxType::Custom);
            num_badge.setCornerRadius(4.0);
            num_badge.setBorderWidth(0.0);
            num_badge.setContentViewMargins(NSSize::new(0.0, 0.0));

            let num_label =
                NSTextField::labelWithString(&NSString::from_str(&format!("{}", i + 1)), mtm);
            num_label.setFont(Some(&NSFont::boldSystemFontOfSize(10.5)));
            num_label.setAlignment(NSTextAlignment::Center);
            num_label.setFrame(NSRect::new(NSPoint::new(0.0, 2.0), NSSize::new(18.0, 14.0)));
            num_badge.addSubview(&num_label);

            let text_label = NSTextField::labelWithString(&NSString::from_str(""), mtm);
            text_label.setFont(Some(&NSFont::systemFontOfSize(12.5)));
            text_label.setMaximumNumberOfLines(1);
            text_label.setLineBreakMode(NSLineBreakMode::ByTruncatingTail);

            let hit_button = NSButton::initWithFrame(
                mtm.alloc::<NSButton>(),
                NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(488.0, 28.0)),
            );
            hit_button.setBordered(false);
            hit_button.setTransparent(true);
            hit_button.setTitle(&NSString::from_str(""));
            hit_button.setTag(i as isize);
            unsafe {
                hit_button.setTarget(Some(obj));
                hit_button.setAction(Some(objc2::sel!(onPickerRowClick:)));
            }

            box_view.addSubview(&num_badge);
            box_view.addSubview(&text_label);
            box_view.addSubview(&hit_button);
            box_view.setHidden(true);
            container.addSubview(&box_view);

            rows.push(PickerRowUI {
                box_view,
                num_badge,
                num_label,
                text_label,
                hit_button,
            });
        }

        let footer_label = NSTextField::labelWithString(&NSString::from_str(""), mtm);
        footer_label.setFont(Some(&NSFont::systemFontOfSize(10.0)));
        footer_label.setAlignment(NSTextAlignment::Right);
        container.addSubview(&footer_label);

        panel.setContentView(Some(&container));
        Self {
            panel,
            container,
            rows,
            footer_label,
            visible: false,
            current_height: 0.0,
        }
    }

    pub(super) fn show(
        &mut self,
        mtm: MainThreadMarker,
        composer_rect: Rect,
        suggestions: &[String],
        selected_idx: usize,
        inline_mode: bool,
        dark: bool,
    ) {
        let count = suggestions.len().min(3);
        if count <= 1 {
            self.hide();
            return;
        }
        let (primary_h, screen_bounds) = OverlayUI::screen_metrics(mtm);
        let base = ax_rect_to_appkit_frame(composer_rect, primary_h, &screen_bounds);
        let row_h = 28.0;
        let gap = 3.0;
        let footer_h = 18.0;
        let pad = 6.0;
        let total_h = pad * 2.0 + footer_h + (count as f64) * row_h + ((count - 1) as f64) * gap;
        let w = base.w.max(260.0);
        let x = base.x;
        let y = base.y + base.h + 8.0;

        self.panel.setFrame_display(
            NSRect::new(NSPoint::new(x, y), NSSize::new(w, total_h)),
            true,
        );
        self.container
            .setFrame(NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(w, total_h)));

        let bg = if dark {
            NSColor::colorWithSRGBRed_green_blue_alpha(0.095, 0.098, 0.125, 0.97)
        } else {
            NSColor::colorWithSRGBRed_green_blue_alpha(0.985, 0.988, 0.995, 0.98)
        };
        let border = if dark {
            NSColor::colorWithSRGBRed_green_blue_alpha(0.26, 0.275, 0.33, 0.92)
        } else {
            NSColor::colorWithSRGBRed_green_blue_alpha(0.80, 0.82, 0.87, 0.92)
        };
        let fg = if dark {
            NSColor::colorWithSRGBRed_green_blue_alpha(0.92, 0.94, 0.98, 1.0)
        } else {
            NSColor::colorWithSRGBRed_green_blue_alpha(0.12, 0.14, 0.19, 1.0)
        };
        let muted = if dark {
            NSColor::colorWithSRGBRed_green_blue_alpha(0.58, 0.61, 0.68, 1.0)
        } else {
            NSColor::colorWithSRGBRed_green_blue_alpha(0.42, 0.46, 0.53, 1.0)
        };
        self.container.setFillColor(&bg);
        self.container.setBorderColor(&border);

        let hint = if inline_mode {
            "↑↓ Cycle · ⇥ Complete · ⌥→ Word · ⌥⇥ Send · Esc"
        } else {
            "1-3 Pick · ↑↓ Cycle · ⇥ Insert · ⌥→ Word · ⌥⇥ Send · Esc"
        };
        self.footer_label.setStringValue(&NSString::from_str(hint));
        self.footer_label.setTextColor(Some(&muted));
        self.footer_label.setFrame(NSRect::new(
            NSPoint::new(10.0, 4.0),
            NSSize::new((w - 20.0).max(60.0), 14.0),
        ));

        let row_w = (w - pad * 2.0).max(120.0);
        let top_y = total_h - pad;
        for (i, row) in self.rows.iter().enumerate() {
            if i < count {
                let ry = top_y - ((i + 1) as f64) * row_h - (i as f64) * gap;
                row.box_view.setFrame(NSRect::new(
                    NSPoint::new(pad, ry),
                    NSSize::new(row_w, row_h),
                ));
                row.text_label.setFrame(NSRect::new(
                    NSPoint::new(32.0, 5.0),
                    NSSize::new((row_w - 40.0).max(40.0), 17.0),
                ));
                row.hit_button.setFrame(NSRect::new(
                    NSPoint::new(0.0, 0.0),
                    NSSize::new(row_w, row_h),
                ));
                row.text_label
                    .setStringValue(&NSString::from_str(&suggestions[i]));

                let sel = i == selected_idx;
                if sel {
                    if dark {
                        row.box_view
                            .setFillColor(&NSColor::colorWithSRGBRed_green_blue_alpha(
                                0.19, 0.26, 0.40, 0.95,
                            ));
                        row.num_badge
                            .setFillColor(&NSColor::colorWithSRGBRed_green_blue_alpha(
                                0.31, 0.52, 0.94, 1.0,
                            ));
                    } else {
                        row.box_view
                            .setFillColor(&NSColor::colorWithSRGBRed_green_blue_alpha(
                                0.88, 0.93, 0.99, 1.0,
                            ));
                        row.num_badge
                            .setFillColor(&NSColor::colorWithSRGBRed_green_blue_alpha(
                                0.18, 0.45, 0.90, 1.0,
                            ));
                    }
                    row.num_label.setTextColor(Some(&NSColor::whiteColor()));
                    row.text_label.setTextColor(Some(&fg));
                } else {
                    row.box_view.setFillColor(&NSColor::clearColor());
                    if dark {
                        row.num_badge
                            .setFillColor(&NSColor::colorWithSRGBRed_green_blue_alpha(
                                0.18, 0.19, 0.24, 0.95,
                            ));
                    } else {
                        row.num_badge
                            .setFillColor(&NSColor::colorWithSRGBRed_green_blue_alpha(
                                0.88, 0.90, 0.94, 1.0,
                            ));
                    }
                    row.num_label.setTextColor(Some(&muted));
                    row.text_label.setTextColor(Some(&muted));
                }
                row.box_view.setHidden(false);
            } else {
                row.box_view.setHidden(true);
            }
        }

        self.current_height = total_h;
        if !self.visible {
            self.panel.orderFrontRegardless();
            self.visible = true;
        }
    }

    pub(super) fn hide(&mut self) {
        if self.visible {
            self.panel.orderOut(None);
            self.visible = false;
            self.current_height = 0.0;
        }
    }
}

/// Sleek clickable floating pill (`⌥O · Open <deliverable>`) floating right above the composer's
/// top-right edge so verified generated files/folders open directly with zero AI turns.
pub(super) struct ActionChipUI {
    pub(super) panel: Retained<NSPanel>,
    container: Retained<NSBox>,
    label: Retained<NSTextField>,
    hit_button: Retained<NSButton>,
    pub(super) visible: bool,
    last_label: String,
    last_y: f64,
    last_x: f64,
}

impl ActionChipUI {
    pub(super) fn new(mtm: MainThreadMarker, target: &super::EventTarget) -> Self {
        let init_rect = NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(190.0, 24.0));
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
        panel.setHasShadow(false);
        panel.setIgnoresMouseEvents(false);
        panel.setLevel(NSFloatingWindowLevel + 1);
        panel.setCollectionBehavior(
            NSWindowCollectionBehavior::CanJoinAllSpaces
                | NSWindowCollectionBehavior::Transient
                | NSWindowCollectionBehavior::IgnoresCycle,
        );

        let container = NSBox::initWithFrame(mtm.alloc::<NSBox>(), init_rect);
        container.setBoxType(NSBoxType::Custom);
        container.setCornerRadius(11.0);
        container.setBorderWidth(1.0);
        container.setContentViewMargins(NSSize::new(0.0, 0.0));

        let label = NSTextField::labelWithString(&NSString::from_str(""), mtm);
        label.setFont(Some(&NSFont::systemFontOfSize(11.0)));
        label.setAlignment(NSTextAlignment::Center);
        label.setMaximumNumberOfLines(1);
        label.setLineBreakMode(NSLineBreakMode::ByTruncatingTail);

        let hit_button = NSButton::initWithFrame(mtm.alloc::<NSButton>(), init_rect);
        hit_button.setBordered(false);
        hit_button.setTransparent(true);
        hit_button.setTitle(&NSString::from_str(""));
        let obj: &AnyObject = target;
        unsafe {
            hit_button.setTarget(Some(obj));
            hit_button.setAction(Some(objc2::sel!(onActionChipClick:)));
        }

        container.addSubview(&label);
        container.addSubview(&hit_button);
        panel.setContentView(Some(&container));
        Self {
            panel,
            container,
            label,
            hit_button,
            visible: false,
            last_label: String::new(),
            last_y: -1.0,
            last_x: -1.0,
        }
    }

    pub(super) fn show(
        &mut self,
        mtm: MainThreadMarker,
        composer_rect: Rect,
        action: &ActionChip,
        picker_offset_h: f64,
        dark: bool,
    ) {
        let (primary_h, screen_bounds) = OverlayUI::screen_metrics(mtm);
        let base = ax_rect_to_appkit_frame(composer_rect, primary_h, &screen_bounds);
        let text = format!("↗ {} · ⌥O", action.label);
        if self.last_label != text {
            self.label.setStringValue(&NSString::from_str(&text));
            self.last_label = text;
        }
        let chip_h = 23.0;
        let fit_w = (self.label.fittingSize().width + 18.0).clamp(110.0, (base.w - 16.0).max(110.0));
        let x = (base.x + base.w - fit_w - 2.0).max(base.x);
        let extra = if picker_offset_h > 0.0 {
            picker_offset_h + 6.0
        } else {
            0.0
        };
        let y = base.y + base.h + 10.0 + extra;

        if dark {
            self.container
                .setFillColor(&NSColor::colorWithSRGBRed_green_blue_alpha(
                    0.125, 0.14, 0.185, 0.94,
                ));
            self.container
                .setBorderColor(&NSColor::colorWithSRGBRed_green_blue_alpha(
                    0.28, 0.42, 0.66, 0.78,
                ));
            self.label
                .setTextColor(Some(&NSColor::colorWithSRGBRed_green_blue_alpha(
                    0.76, 0.85, 0.98, 0.96,
                )));
        } else {
            self.container
                .setFillColor(&NSColor::colorWithSRGBRed_green_blue_alpha(
                    0.94, 0.96, 1.0, 0.96,
                ));
            self.container
                .setBorderColor(&NSColor::colorWithSRGBRed_green_blue_alpha(
                    0.64, 0.75, 0.92, 0.90,
                ));
            self.label
                .setTextColor(Some(&NSColor::colorWithSRGBRed_green_blue_alpha(
                    0.16, 0.34, 0.66, 0.96,
                )));
        }

        if (self.last_x - x).abs() > 0.5 || (self.last_y - y).abs() > 0.5 || !self.visible {
            self.panel.setFrame_display(
                NSRect::new(NSPoint::new(x, y), NSSize::new(fit_w, chip_h)),
                true,
            );
            self.container.setFrame(NSRect::new(
                NSPoint::new(0.0, 0.0),
                NSSize::new(fit_w, chip_h),
            ));
            self.label.setFrame(NSRect::new(
                NSPoint::new(6.0, 3.0),
                NSSize::new((fit_w - 12.0).max(40.0), 16.0),
            ));
            self.hit_button.setFrame(NSRect::new(
                NSPoint::new(0.0, 0.0),
                NSSize::new(fit_w, chip_h),
            ));
            self.last_x = x;
            self.last_y = y;
        }
        if !self.visible {
            self.panel.orderFrontRegardless();
            self.visible = true;
        }
    }

    pub(super) fn hide(&mut self) {
        if self.visible {
            self.panel.orderOut(None);
            self.visible = false;
        }
    }
}


#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compact_badge_triggers_on_narrow_composer() {
        let (narrow_multi, narrow_w) = format_badge(AcceptKey::Tab, 0, 3, 280.0);
        assert_eq!(narrow_multi, "1/3 ⇥");
        assert!(narrow_w < 50.0);

        let (narrow_single, narrow_sw) = format_badge(AcceptKey::Right, 0, 1, 300.0);
        assert_eq!(narrow_single, "→");
        assert!(narrow_sw < 30.0);

        let (wide_multi, wide_w) = format_badge(AcceptKey::Tab, 1, 3, 758.0);
        assert_eq!(wide_multi, "2/3 · ⇥ Tab");
        assert!(wide_w > 80.0);
    }

    #[test]
    fn converts_ax_rects_across_multi_monitor_layouts() {
        let primary = Rect {
            x: 0.0,
            y: 0.0,
            w: 1512.0,
            h: 982.0,
        };
        let ext_right = Rect {
            x: 1512.0,
            y: 0.0,
            w: 2560.0,
            h: 1440.0,
        };
        let ext_above = Rect {
            x: 0.0,
            y: 982.0,
            w: 2560.0,
            h: 1440.0,
        };
        let screens = [primary, ext_right, ext_above];

        // Primary display composer
        let f1 = ax_rect_to_appkit_frame(
            Rect {
                x: 300.0,
                y: 840.0,
                w: 700.0,
                h: 40.0,
            },
            982.0,
            &screens,
        );
        assert!((f1.x - 300.0).abs() < 0.1);
        assert!((f1.y - 102.0).abs() < 0.1);

        // External display stacked ABOVE primary (negative AX y -> AppKit y > primary_h)
        let f2 = ax_rect_to_appkit_frame(
            Rect {
                x: 400.0,
                y: -200.0,
                w: 700.0,
                h: 40.0,
            },
            982.0,
            &screens,
        );
        assert!((f2.y - 1142.0).abs() < 0.1);

        // External display to the RIGHT, clamped horizontally if overflowing right edge
        let f3 = ax_rect_to_appkit_frame(
            Rect {
                x: 3600.0,
                y: 500.0,
                w: 600.0,
                h: 40.0,
            },
            982.0,
            &screens,
        );
        assert!((f3.x + f3.w - (1512.0 + 2560.0)).abs() < 0.1);
    }

}
