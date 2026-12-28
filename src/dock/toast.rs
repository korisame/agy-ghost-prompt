use super::model::ToastKind;
use super::{apply_appearance, configure_layer_rounded};
use objc2::rc::Retained;
use objc2::runtime::AnyObject;
use objc2::{define_class, msg_send, MainThreadMarker, MainThreadOnly};
use objc2_app_kit::{
    NSAnimationContext, NSBackingStoreType, NSBox, NSBoxType, NSColor, NSFloatingWindowLevel,
    NSFont, NSLineBreakMode, NSPanel, NSScreen, NSTextField, NSVisualEffectBlendingMode,
    NSVisualEffectMaterial, NSVisualEffectState, NSVisualEffectView, NSWindowCollectionBehavior,
    NSWindowStyleMask,
};
use objc2_foundation::{NSObject, NSObjectProtocol, NSPoint, NSRect, NSSize, NSString, NSTimer};

const TOAST_DURATION_SECS: f64 = 2.2;

define_class!(
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "AgyGhostToastTimerTarget"]
    struct ToastTimerTarget;

    unsafe impl NSObjectProtocol for ToastTimerTarget {}

    impl ToastTimerTarget {
        #[unsafe(method(onToastHide:))]
        fn on_toast_hide(&self, _timer: &NSTimer) {
            crate::overlay::request_toast_hide();
        }
    }
);

impl ToastTimerTarget {
    pub fn new(mtm: MainThreadMarker) -> Retained<Self> {
        unsafe { msg_send![mtm.alloc::<Self>(), init] }
    }
}

/// Sleek non-activating floating confirmation pill (`✓ Sent to ...`, `Draft kept`, etc.).
pub struct ToastUI {
    panel: Retained<NSPanel>,
    effect_view: Retained<NSVisualEffectView>,
    box_view: Retained<NSBox>,
    dot: Retained<NSBox>,
    label: Retained<NSTextField>,
    timer_target: Retained<ToastTimerTarget>,
    hide_timer: Option<Retained<NSTimer>>,
    visible: bool,
}

impl ToastUI {
    pub fn new(mtm: MainThreadMarker, dark: bool) -> Self {
        let init_rect = NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(280.0, 34.0));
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
        panel.setIgnoresMouseEvents(true);
        panel.setLevel(NSFloatingWindowLevel + 4);
        panel.setCollectionBehavior(
            NSWindowCollectionBehavior::CanJoinAllSpaces
                | NSWindowCollectionBehavior::Transient
                | NSWindowCollectionBehavior::IgnoresCycle,
        );
        apply_appearance(&panel, dark);

        let effect_view =
            NSVisualEffectView::initWithFrame(mtm.alloc::<NSVisualEffectView>(), init_rect);
        effect_view.setBlendingMode(NSVisualEffectBlendingMode::BehindWindow);
        effect_view.setState(NSVisualEffectState::Active);
        effect_view.setMaterial(if dark {
            NSVisualEffectMaterial::HUDWindow
        } else {
            NSVisualEffectMaterial::Popover
        });
        configure_layer_rounded(&effect_view, 17.0, 0.0);

        let box_view = NSBox::initWithFrame(mtm.alloc::<NSBox>(), init_rect);
        box_view.setBoxType(NSBoxType::Custom);
        box_view.setCornerRadius(17.0);
        box_view.setBorderWidth(1.0);
        box_view.setContentViewMargins(NSSize::new(0.0, 0.0));

        let dot = NSBox::initWithFrame(
            mtm.alloc::<NSBox>(),
            NSRect::new(NSPoint::new(13.0, 13.0), NSSize::new(8.0, 8.0)),
        );
        dot.setBoxType(NSBoxType::Custom);
        dot.setCornerRadius(4.0);
        dot.setBorderWidth(0.0);
        dot.setContentViewMargins(NSSize::new(0.0, 0.0));

        let label = NSTextField::labelWithString(&NSString::from_str(""), mtm);
        label.setFont(Some(&NSFont::systemFontOfSize_weight(12.2, 0.25)));
        label.setLineBreakMode(NSLineBreakMode::ByTruncatingTail);
        label.setMaximumNumberOfLines(1);

        box_view.addSubview(&dot);
        box_view.addSubview(&label);
        effect_view.addSubview(&box_view);
        panel.setContentView(Some(&effect_view));

        Self {
            panel,
            effect_view,
            box_view,
            dot,
            label,
            timer_target: ToastTimerTarget::new(mtm),
            hide_timer: None,
            visible: false,
        }
    }

    pub fn show(&mut self, mtm: MainThreadMarker, text: &str, kind: ToastKind, dark: bool) {
        if let Some(old) = self.hide_timer.take() {
            old.invalidate();
        }
        apply_appearance(&self.panel, dark);
        self.effect_view.setMaterial(if dark {
            NSVisualEffectMaterial::HUDWindow
        } else {
            NSVisualEffectMaterial::Popover
        });

        let approx_w = (text.chars().count() as f64 * 6.9 + 46.0).clamp(180.0, 460.0);
        let h = 34.0;
        let scr = NSScreen::mainScreen(mtm)
            .or_else(|| NSScreen::screens(mtm).firstObject())
            .map(|s| s.visibleFrame())
            .unwrap_or_else(|| NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(1440.0, 900.0)));
        let x = scr.origin.x + (scr.size.width - approx_w) * 0.5;
        let y = scr.origin.y + scr.size.height - h - 22.0;

        self.panel.setFrame_display(
            NSRect::new(NSPoint::new(x, y), NSSize::new(approx_w, h)),
            true,
        );
        let r = NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(approx_w, h));
        self.effect_view.setFrame(r);
        self.box_view.setFrame(r);
        self.label.setFrame(NSRect::new(
            NSPoint::new(28.0, 8.0),
            NSSize::new(approx_w - 40.0, 18.0),
        ));
        self.label.setStringValue(&NSString::from_str(text));

        let accent = match kind {
            ToastKind::Success => NSColor::colorWithSRGBRed_green_blue_alpha(0.20, 0.83, 0.60, 1.0),
            ToastKind::Info => NSColor::colorWithSRGBRed_green_blue_alpha(0.49, 0.83, 0.99, 1.0),
            ToastKind::Warning => NSColor::colorWithSRGBRed_green_blue_alpha(0.96, 0.62, 0.04, 1.0),
        };
        let bd = match kind {
            ToastKind::Success => NSColor::colorWithSRGBRed_green_blue_alpha(0.20, 0.83, 0.60, 0.55),
            ToastKind::Info => NSColor::colorWithSRGBRed_green_blue_alpha(0.49, 0.83, 0.99, 0.50),
            ToastKind::Warning => NSColor::colorWithSRGBRed_green_blue_alpha(0.96, 0.62, 0.04, 0.58),
        };
        self.dot.setFillColor(&accent);
        self.box_view.setBorderColor(&bd);
        let t_bg = if dark {
            NSColor::colorWithSRGBRed_green_blue_alpha(0.06, 0.09, 0.14, 0.78)
        } else {
            NSColor::colorWithSRGBRed_green_blue_alpha(0.98, 0.99, 1.0, 0.86)
        };
        let t_fg = if dark {
            NSColor::colorWithSRGBRed_green_blue_alpha(0.95, 0.97, 1.0, 1.0)
        } else {
            NSColor::colorWithSRGBRed_green_blue_alpha(0.08, 0.10, 0.15, 1.0)
        };
        self.box_view.setFillColor(&t_bg);
        self.label.setTextColor(Some(&t_fg));

        self.panel.setAlphaValue(0.0);
        self.panel.orderFrontRegardless();
        NSAnimationContext::beginGrouping();
        NSAnimationContext::currentContext().setDuration(0.10);
        unsafe {
            let anim: Retained<AnyObject> = msg_send![&self.panel, animator];
            let _: () = msg_send![&anim, setAlphaValue: 1.0f64];
        }
        NSAnimationContext::endGrouping();
        self.visible = true;

        let timer = unsafe {
            NSTimer::scheduledTimerWithTimeInterval_target_selector_userInfo_repeats(
                TOAST_DURATION_SECS,
                &self.timer_target,
                objc2::sel!(onToastHide:),
                None,
                false,
            )
        };
        self.hide_timer = Some(timer);
    }

    pub fn hide(&mut self) {
        if let Some(old) = self.hide_timer.take() {
            old.invalidate();
        }
        if self.visible {
            self.panel.orderOut(None);
            self.visible = false;
        }
    }
}
