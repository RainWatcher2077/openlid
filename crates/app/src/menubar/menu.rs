// Modified in the RainWatcher2077 fork for countdowns, localization and local builds.
//! NSMenu construction and the Obj-C `MenuHandler` target object.
//!
//! The handler stores a single `Arc<dyn MenuActions>` ivar; menu-item
//! selectors dispatch through that trait. This keeps the AppKit-facing
//! glue free of the `StateRuntime`'s many generic parameters.
//!
use super::countdown;
use crate::i18n::tr;
use chrono::Local;
use objc2::rc::Retained;
use objc2::runtime::{AnyObject, Sel};
use objc2::{define_class, msg_send, sel, DefinedClass, MainThreadOnly};
use objc2_app_kit::{NSMenu, NSMenuItem};
use objc2_foundation::{ns_string, MainThreadMarker, NSObject, NSObjectProtocol, NSString};
use openlid_core::ipc::control::Snapshot;
use openlid_core::mode::{LidState, PowerSource};
use std::cell::OnceCell;
use std::sync::Arc;

/// Operations the menu can invoke. Implemented over the (generic) StateRuntime
/// by the outer module so AppKit code only ever sees this trait.
pub trait MenuActions: Send + Sync {
    /// Single-click / "Turn On" / "Turn Off". Always indefinite — no timer.
    fn toggle(&self);
    /// Preset minutes, zero for indefinite, or a custom dialog tag.
    fn start_countdown(&self, tag: isize);
    /// Right-click or option-click on the status item button: show the menu.
    /// Implementation is expected to call `UIShared::show_menu`.
    fn show_menu(&self);
    /// "Preferences…" — opens the prefs window.
    fn open_preferences(&self);
    /// "Check for updates…" — runs the updater check and displays an
    /// NSAlert with the result; offers an Install button for manual
    /// installs when newer release is available.
    fn check_for_updates(&self);
    /// "Quit OpenLid".
    fn quit(&self);
}

#[derive(Default)]
pub struct MenuHandlerIvars {
    actions: OnceCell<Arc<dyn MenuActions>>,
}

define_class!(
    // SAFETY:
    // - The superclass NSObject does not have any subclassing requirements.
    // - `MenuHandler` does not implement `Drop`; ivars are dropped via the
    //   `define_class!` machinery.
    #[unsafe(super = NSObject)]
    #[thread_kind = MainThreadOnly]
    #[ivars = MenuHandlerIvars]
    pub struct MenuHandler;

    // SAFETY: `NSObjectProtocol` has no safety requirements.
    unsafe impl NSObjectProtocol for MenuHandler {}

    impl MenuHandler {
        // SAFETY: The signature `(self, sender) -> ()` matches what AppKit sends.
        #[unsafe(method(toggle:))]
        fn toggle(&self, _sender: Option<&AnyObject>) {
            if let Some(actions) = self.ivars().actions.get() {
                actions.toggle();
            }
        }

        #[unsafe(method(startCountdown:))]
        fn start_countdown(&self, sender: &NSMenuItem) {
            if let Some(actions) = self.ivars().actions.get() {
                actions.start_countdown(sender.tag());
            }
        }

        /// Button click on the status item. Inspect the current event to
        /// decide: left click → toggle; right-click or option-click → menu.
        ///
        /// SAFETY: The signature `(self, sender) -> ()` matches what AppKit sends.
        #[unsafe(method(statusItemClicked:))]
        fn status_item_clicked(&self, _sender: Option<&AnyObject>) {
            let Some(actions) = self.ivars().actions.get() else { return };
            let Some(mtm) = MainThreadMarker::new() else { return };
            // SAFETY: `NSApplication::sharedApplication` returns an autoreleased
            // singleton; reading `currentEvent` is documented as main-thread-safe.
            let app = objc2_app_kit::NSApplication::sharedApplication(mtm);
            let is_right_or_option = if let Some(event) = app.currentEvent() {
                let event_type = event.r#type();
                let is_right = event_type == objc2_app_kit::NSEventType::RightMouseUp;
                let modifiers = event.modifierFlags();
                let has_option = modifiers.contains(objc2_app_kit::NSEventModifierFlags::Option);
                is_right || has_option
            } else {
                false
            };
            if is_right_or_option {
                actions.show_menu();
            } else {
                actions.toggle();
            }
        }

        // SAFETY: The signature `(self, sender) -> ()` matches what AppKit sends.
        #[unsafe(method(openPreferences:))]
        fn open_preferences(&self, _sender: Option<&AnyObject>) {
            if let Some(actions) = self.ivars().actions.get() {
                actions.open_preferences();
            }
        }

        // SAFETY: The signature `(self, sender) -> ()` matches what AppKit sends.
        #[unsafe(method(checkForUpdates:))]
        fn check_for_updates(&self, _sender: Option<&AnyObject>) {
            if let Some(actions) = self.ivars().actions.get() {
                actions.check_for_updates();
            }
        }

        // SAFETY: The signature `(self, sender) -> ()` matches what AppKit sends.
        #[unsafe(method(quit:))]
        fn quit(&self, _sender: Option<&AnyObject>) {
            if let Some(actions) = self.ivars().actions.get() {
                actions.quit();
            }
        }
    }
);

impl MenuHandler {
    pub fn new(mtm: MainThreadMarker, actions: Arc<dyn MenuActions>) -> Retained<Self> {
        let ivars = MenuHandlerIvars::default();
        let _ = ivars.actions.set(actions);
        let this = Self::alloc(mtm).set_ivars(ivars);
        // SAFETY: NSObject's `init` is safe to call.
        unsafe { msg_send![super(this), init] }
    }
}

pub struct BuiltMenu {
    pub menu: Retained<NSMenu>,
    pub status_item: Retained<NSMenuItem>,
    pub toggle_item: Retained<NSMenuItem>,
    countdown_item: Retained<NSMenuItem>,
    labels: Vec<(Retained<NSMenuItem>, &'static str, &'static str)>,
}

pub fn build_menu(mtm: MainThreadMarker, handler: &MenuHandler) -> BuiltMenu {
    let menu = NSMenu::initWithTitle(NSMenu::alloc(mtm), ns_string!(""));
    menu.setAutoenablesItems(false);

    let handler_obj: &AnyObject = handler.as_ref();

    let mut labels = Vec::new();
    let mut localized = |en: &'static str, zh: &'static str, action: Option<Sel>| {
        let item = make_item(mtm, tr(en, zh), action, handler_obj);
        labels.push((item.clone(), en, zh));
        item
    };

    // 1. Status header (disabled).
    let status_item = make_item(mtm, "Status", None, handler_obj);
    status_item.setEnabled(false);
    menu.addItem(&status_item);
    let countdown_item = make_item(mtm, "", None, handler_obj);
    countdown_item.setEnabled(false);
    countdown_item.setHidden(true);
    menu.addItem(&countdown_item);

    menu.addItem(&NSMenuItem::separatorItem(mtm));

    // 2. Toggle.
    let toggle_item = make_item(mtm, "Turn On", Some(sel!(toggle:)), handler_obj);
    menu.addItem(&toggle_item);
    let timer = localized("Countdown", "倒计时", None);
    let submenu = NSMenu::initWithTitle(NSMenu::alloc(mtm), ns_string!(""));
    submenu.setAutoenablesItems(false);
    for &(tag, en, zh) in countdown::ENTRIES {
        if tag == countdown::CUSTOM || tag == 0 {
            submenu.addItem(&NSMenuItem::separatorItem(mtm));
        }
        let item = localized(en, zh, Some(sel!(startCountdown:)));
        item.setTag(tag);
        submenu.addItem(&item);
    }
    timer.setSubmenu(Some(&submenu));
    menu.addItem(&timer);

    menu.addItem(&NSMenuItem::separatorItem(mtm));

    // 3. Preferences.
    let prefs = localized("Preferences…", "偏好设置…", Some(sel!(openPreferences:)));
    prefs.setKeyEquivalent(ns_string!(","));
    menu.addItem(&prefs);

    // 4. Check for updates. User-initiated only -- no background polling,
    //    matching the README's "no automatic update checks" stance.
    let updates = localized(
        "Check for upstream updates…",
        "检查上游更新…",
        Some(sel!(checkForUpdates:)),
    );
    menu.addItem(&updates);

    menu.addItem(&NSMenuItem::separatorItem(mtm));

    // 5. Quit.
    let quit_item = localized("Quit OpenLid", "退出 OpenLid", Some(sel!(quit:)));
    quit_item.setKeyEquivalent(ns_string!("q"));
    menu.addItem(&quit_item);

    BuiltMenu {
        menu,
        status_item,
        toggle_item,
        countdown_item,
        labels,
    }
}

fn make_item(
    mtm: MainThreadMarker,
    title: &str,
    action: Option<Sel>,
    target: &AnyObject,
) -> Retained<NSMenuItem> {
    let title = NSString::from_str(title);
    // SAFETY: title is valid NSString; action selectors are declared above.
    let item = unsafe {
        NSMenuItem::initWithTitle_action_keyEquivalent(
            NSMenuItem::alloc(mtm),
            &title,
            action,
            ns_string!(""),
        )
    };
    if action.is_some() {
        // SAFETY: `target` is a MenuHandler NSObject.
        unsafe {
            item.setTarget(Some(target));
        }
    }
    item
}

/// Keep the actual schedule state visible even while a countdown is set.
pub fn format_status_header(snap: &Snapshot) -> String {
    if let openlid_core::ipc::control::HelperStatus::Error { message } = &snap.helper {
        return if message.contains("Authorization declined") {
            tr(
                "Off · Authorization canceled or failed",
                "已关闭 · 授权已取消或未通过",
            )
        } else if message.contains("already disabled externally") {
            tr(
                "Sleep already blocked by another app",
                "其他程序已阻止系统睡眠",
            )
        } else if message.contains("Power session ended") {
            tr(
                "Off · Sleep prevention ended early",
                "已关闭 · 防睡眠提前结束",
            )
        } else if cfg!(feature = "local-daemon") {
            tr(
                "Check the helper in Preferences",
                "请前往偏好设置检查辅助程序",
            )
        } else if snap.enabled {
            tr(
                "Not active · Check helper access",
                "未生效 · 请检查辅助程序权限",
            )
        } else if cfg!(feature = "local-session") {
            tr(
                "Check authorization and sleep settings",
                "请检查系统授权与睡眠设置",
            )
        } else {
            tr("Check sleep settings", "请检查睡眠设置")
        }
        .into();
    }
    let prevention = if snap.preventing_sleep_now {
        if snap.until.is_some() {
            tr("Active", "正在防止睡眠")
        } else {
            tr("Active (no timer)", "已开启（不限时）")
        }
    } else if snap.enabled {
        tr("Waiting for schedule or power", "等待计划时段或供电条件")
    } else {
        tr("Off", "已关闭")
    };
    let lid = match snap.lid {
        LidState::Open => tr("Lid open", "已开盖"),
        LidState::Closed => tr("Lid closed", "已合盖"),
    };
    let power = match snap.power {
        PowerSource::Ac => tr("AC", "电源适配器").to_string(),
        PowerSource::Battery { percent } => format!("{} {percent}%", tr("Battery", "电池")),
    };
    format!("{prevention} · {lid} · {power}")
}

pub fn refresh_menu(menu: &BuiltMenu, snap: &Snapshot) {
    for (item, en, zh) in &menu.labels {
        item.setTitle(&NSString::from_str(tr(en, zh)));
    }
    menu.status_item
        .setTitle(&NSString::from_str(&format_status_header(snap)));
    menu.countdown_item.setHidden(snap.until.is_none());
    if let Some(at) = snap.until {
        menu.countdown_item
            .setTitle(&NSString::from_str(&countdown::summary(at, Local::now())));
    }
    let toggle_title = match (snap.enabled, snap.until.is_some()) {
        (true, true) => tr("Stop countdown and turn off", "结束倒计时并关闭"),
        (true, false) => tr("Turn Off", "关闭防睡眠"),
        (false, _) => tr("Turn On", "开启防睡眠"),
    };
    menu.toggle_item.setTitle(&NSString::from_str(toggle_title));
}
