// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Key equivalents intercept keys before the window sees them, so disable the default
//! winit menu. Leave standard actions to AppKit's responder chain.

#![allow(
    unsafe_code,
    reason = "AppKit is Objective-C: menu items take their actions and targets by message; the FFI is \
              confined here"
)]

use std::cell::RefCell;

use objc2::rc::Retained;
use objc2::runtime::{AnyObject, Bool, NSObject, NSObjectProtocol, Sel};
use objc2::{MainThreadMarker, MainThreadOnly, define_class, msg_send, sel};
use objc2_app_kit::{NSApplication, NSEventModifierFlags, NSMenu, NSMenuItem};
use objc2_foundation::NSString;

use crate::gui::menu::{MenuAction, MenuItem, MenuSpec, Standard};

thread_local! {
    /// The installed bar's ned actions, by tag, what hears them and the target object (menu items hold
    /// their targets weakly).
    static INSTALLED: RefCell<Option<Installed>> = const { RefCell::new(None) };
}

struct Installed {
    actions: Vec<MenuAction>,
    chosen: Box<dyn Fn(MenuAction)>,
    _target: Retained<MenuTarget>,
}

define_class!(
    // SAFETY: NSObject has no subclassing requirements and `MenuTarget` implements no `Drop`.
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "NedMenuTarget"]
    struct MenuTarget;

    impl MenuTarget {
        /// One of ned's items was picked.
        #[unsafe(method(nedMenuItem:))]
        fn picked(&self, item: &NSMenuItem) {
            picked(item);
        }
    }

    unsafe impl NSObjectProtocol for MenuTarget {}
);

fn picked(item: &NSMenuItem) {
    let tag = item.tag();
    INSTALLED.with_borrow(|installed| {
        let Some(installed) = installed else {
            return;
        };
        let Some(action) = usize::try_from(tag).ok().and_then(|i| installed.actions.get(i)) else {
            return;
        };
        if !native_edit(*action, item) {
            (installed.chosen)(*action);
        }
    });
}

/// winit makes its content view first responder. A native field keeps the usual responder chain.
fn native_edit(action: MenuAction, item: &NSMenuItem) -> bool {
    let selector = match action {
        MenuAction::Command("undo.undo") => sel!(undo:),
        MenuAction::Command("undo.redo") => sel!(redo:),
        MenuAction::Command("edit.kill_region") => sel!(cut:),
        MenuAction::Command("clipboard.copy") => sel!(copy:),
        MenuAction::Command("clipboard.paste") => sel!(paste:),
        MenuAction::Command("select.buffer") => sel!(selectAll:),
        _ => return false,
    };
    let Some(mtm) = MainThreadMarker::new() else {
        return true;
    };
    let app = NSApplication::sharedApplication(mtm);
    // SAFETY: AppKit returns live objects on this thread. Each selector takes a single sender.
    unsafe {
        let window: Option<Retained<AnyObject>> = msg_send![&*app, keyWindow];
        let Some(window) = window else {
            return true;
        };
        let first: *mut AnyObject = msg_send![&*window, firstResponder];
        let content: *mut AnyObject = msg_send![&*window, contentView];
        if !first.is_null() && first == content {
            return false;
        }
        let _: Bool = msg_send![&*app, sendAction: selector, to: None::<&AnyObject>, from: item];
    }
    true
}

fn standard_action(standard: Standard) -> Sel {
    match standard {
        Standard::About => sel!(orderFrontStandardAboutPanel:),
        Standard::Hide => sel!(hide:),
        Standard::HideOthers => sel!(hideOtherApplications:),
        Standard::ShowAll => sel!(unhideAllApplications:),
        Standard::Minimize => sel!(performMiniaturize:),
        Standard::Zoom => sel!(performZoom:),
    }
}

fn build(
    spec: &MenuSpec,
    target: &MenuTarget,
    actions: &mut Vec<MenuAction>,
    mtm: MainThreadMarker,
) -> (Retained<NSMenu>, Option<Retained<NSMenu>>) {
    let bar = NSMenu::initWithTitle(NSMenu::alloc(mtm), &NSString::from_str(""));
    let mut window_menu = None;
    for menu in &spec.menus {
        let title = NSString::from_str(menu.title);
        let sub = NSMenu::initWithTitle(NSMenu::alloc(mtm), &title);
        for item in &menu.items {
            let ns = match item {
                MenuItem::Separator => NSMenuItem::separatorItem(mtm),
                MenuItem::Action { title, action, key } => {
                    let (selector, ned) = match action {
                        MenuAction::Standard(standard) => (standard_action(*standard), false),
                        MenuAction::Quit | MenuAction::Command(_) => (sel!(nedMenuItem:), true),
                    };
                    let equivalent = key.map_or_else(String::new, |key| {
                        if key.shift {
                            key.key.to_uppercase().collect()
                        } else {
                            key.key.to_string()
                        }
                    });
                    // SAFETY: the selector is an action method (one object argument) of its receiver.
                    let ns = unsafe {
                        NSMenuItem::initWithTitle_action_keyEquivalent(
                            NSMenuItem::alloc(mtm),
                            &NSString::from_str(title),
                            Some(selector),
                            &NSString::from_str(&equivalent),
                        )
                    };
                    if let Some(key) = key {
                        let mut mask = NSEventModifierFlags::Command;
                        if key.alt {
                            mask |= NSEventModifierFlags::Option;
                        }
                        if key.shift {
                            mask |= NSEventModifierFlags::Shift;
                        }
                        ns.setKeyEquivalentModifierMask(mask);
                    }
                    if ned {
                        ns.setTag(isize::try_from(actions.len()).unwrap_or(isize::MAX));
                        actions.push(*action);
                        // SAFETY: the target answers `nedMenuItem:`; `install` keeps it alive.
                        unsafe { ns.setTarget(Some(target)) };
                    }
                    if *action == MenuAction::Standard(Standard::Minimize) {
                        window_menu = Some(sub.clone());
                    }
                    ns
                }
            };
            sub.addItem(&ns);
        }
        let holder = NSMenuItem::new(mtm);
        holder.setTitle(&title);
        holder.setSubmenu(Some(&sub));
        bar.addItem(&holder);
    }
    (bar, window_menu)
}

pub(in crate::gui) fn install(spec: &MenuSpec, chosen: Box<dyn Fn(MenuAction)>) {
    let Some(mtm) = MainThreadMarker::new() else {
        tracing::warn!(target: "ned_platform", "the menu bar needs the main thread; none is installed");
        return;
    };
    // SAFETY: `init` of an NSObject subclass without instance variables.
    let target: Retained<MenuTarget> = unsafe { msg_send![MenuTarget::alloc(mtm), init] };
    let mut actions = Vec::new();
    let (bar, window_menu) = build(spec, &target, &mut actions, mtm);
    let app = NSApplication::sharedApplication(mtm);
    app.setMainMenu(Some(&bar));
    if let Some(window_menu) = window_menu {
        app.setWindowsMenu(Some(&window_menu));
    }
    INSTALLED.with_borrow_mut(|installed| {
        *installed = Some(Installed {
            actions,
            chosen,
            _target: target,
        });
    });
    tracing::debug!(target: "ned_platform", menus = spec.menus.len(), "the menu bar is installed");
}
