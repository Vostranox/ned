// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! AppKit needs the main thread. `harness = false` keeps libtest from running this on a worker.

#![allow(clippy::expect_used, reason = "a test stops at its first broken expectation")]

fn main() {
    #[cfg(target_os = "macos")]
    mac::run();
    #[cfg(not(target_os = "macos"))]
    println!("macos_app: nothing to check off macOS");
}

#[cfg(target_os = "macos")]
#[allow(unsafe_code, reason = "AppKit's objects are reached by message")]
mod mac {
    use std::cell::RefCell;
    use std::path::PathBuf;
    use std::rc::Rc;

    use ned_platform::gui::lifecycle::{self, LifecycleEvent, Producer, QuitSource};
    use ned_platform::gui::menu::{self, MenuAction, MenuSpec};
    use objc2::rc::Retained;
    use objc2::runtime::{AnyObject, Bool};
    use objc2::{MainThreadMarker, msg_send, sel};
    use objc2_app_kit::{NSApplication, NSApplicationActivationPolicy, NSEventModifierFlags, NSMenu};
    use objc2_foundation::{NSArray, NSString, NSURL};
    use winit::event_loop::EventLoop;

    type Heard<T> = Rc<RefCell<Vec<T>>>;

    pub fn run() {
        let mtm = MainThreadMarker::new().expect("main() runs on the main thread");
        let mut builder = EventLoop::<()>::with_user_event();
        lifecycle::configure(&mut builder, true);
        let mut event_loop = builder.build().expect("winit's event loop");
        let events: Heard<LifecycleEvent> = Rc::default();
        let heard = Rc::clone(&events);
        lifecycle::produce(Producer {
            sink: Box::new(move |event| heard.borrow_mut().push(event)),
            logout: Box::new(|_| true),
            wait_for_core: Box::new(|_| true),
        });
        let actions: Heard<MenuAction> = Rc::default();
        let chosen = Rc::clone(&actions);
        menu::install(
            &MenuSpec::application(),
            Box::new(move |action| chosen.borrow_mut().push(action)),
        );
        let app = NSApplication::sharedApplication(mtm);
        delegate(&app, &events);
        menu_bar(&app, &actions);
        policy(&app);
        hotkey();
        panel_first(&mut event_loop);
        println!(
            "macos_app: ok; the delegate's events, the menu bar, the activation policy, the quick terminal's \
             global key and its panel as a server's first window"
        );
    }

    fn delegate(app: &NSApplication, events: &Heard<LifecycleEvent>) {
        // SAFETY: winit's delegate, with the methods `produce` added.
        let delegate: Retained<AnyObject> = unsafe { msg_send![app, delegate] };
        let take = || std::mem::take(&mut *events.borrow_mut());
        // No Apple Event is being handled: the application asked itself, as its menu's Quit does.
        // SAFETY: `applicationShouldTerminate:` takes the application and returns an NSUInteger.
        let reply: usize = unsafe { msg_send![&*delegate, applicationShouldTerminate: app] };
        assert_eq!(reply, 0, "NSTerminateCancel: the editor asks first");
        assert_eq!(
            take(),
            [LifecycleEvent::QuitRequested {
                source: QuitSource::Menu
            }]
        );
        // SAFETY: `applicationShouldHandleReopen:hasVisibleWindows:` takes the application and a BOOL.
        let handled: Bool =
            unsafe { msg_send![&*delegate, applicationShouldHandleReopen: app, hasVisibleWindows: Bool::NO] };
        assert!(handled.as_bool());
        assert_eq!(take(), [LifecycleEvent::Reopen]);
        let file = PathBuf::from("/tmp/ned files/a b.txt");
        let urls = NSArray::from_retained_slice(&[
            NSURL::from_file_path(&file).expect("a file URL"),
            NSURL::URLWithString(&NSString::from_str("https://example.org/x")).expect("a URL"),
        ]);
        // SAFETY: `application:openURLs:` takes the application and an array of URLs.
        let _: () = unsafe { msg_send![&*delegate, application: app, openURLs: &*urls] };
        assert_eq!(take(), [LifecycleEvent::OpenFiles(vec![file])], "files only");
    }

    fn menu_bar(app: &NSApplication, actions: &Heard<MenuAction>) {
        let bar = app.mainMenu().expect("a main menu");
        let titles: Vec<String> = (0..bar.numberOfItems())
            .filter_map(|i| bar.itemAtIndex(i))
            .map(|item| item.title().to_string())
            .collect();
        assert_eq!(titles, [ned_platform::PRODUCT_NAME, "File", "Edit", "Window"]);
        let window = app.windowsMenu().expect("a Window menu");
        assert_eq!(window.title().to_string(), "Window");
        let quit = submenu(&bar, 0)
            .itemWithTitle(&NSString::from_str(&format!(
                "Quit {}",
                ned_platform::PRODUCT_NAME
            )))
            .expect("the Quit item");
        assert_eq!(quit.keyEquivalent().to_string(), "q");
        assert_eq!(quit.keyEquivalentModifierMask(), NSEventModifierFlags::Command);
        assert_eq!(quit.action(), Some(sel!(nedMenuItem:)));
        assert!(quit.target().is_some(), "ned's items have their target");
        let hide_others = submenu(&bar, 0)
            .itemWithTitle(&NSString::from_str("Hide Others"))
            .expect("Hide Others");
        assert_eq!(hide_others.action(), Some(sel!(hideOtherApplications:)));
        assert_eq!(
            hide_others.keyEquivalentModifierMask(),
            NSEventModifierFlags::Command | NSEventModifierFlags::Option
        );
        for (key, action) in [("n", MenuAction::Command("frame.new")), ("q", MenuAction::Quit)] {
            assert!(
                bar.performKeyEquivalent(&command_key(key)),
                "⌘{key} is the menu's"
            );
            assert_eq!(std::mem::take(&mut *actions.borrow_mut()), [action]);
        }
        // The Edit menu's items have no key equivalents, so the Copy shortcut stays with ned.
        assert!(!bar.performKeyEquivalent(&command_key("c")));
    }

    fn policy(app: &NSApplication) {
        app.setActivationPolicy(NSApplicationActivationPolicy::Accessory);
        lifecycle::window_opened();
        assert_eq!(app.activationPolicy(), NSApplicationActivationPolicy::Regular);
        app.setActivationPolicy(NSApplicationActivationPolicy::Prohibited);
    }

    fn submenu(bar: &NSMenu, at: isize) -> Retained<NSMenu> {
        bar.itemAtIndex(at)
            .and_then(|item| item.submenu())
            .expect("a menu")
    }

    fn command_key(key: &str) -> Retained<objc2_app_kit::NSEvent> {
        let chars = NSString::from_str(key);
        // SAFETY: `keyEventWithType:…` with a key-down type (10), no window and no graphics context.
        let event: Option<Retained<objc2_app_kit::NSEvent>> = unsafe {
            msg_send![
                objc2::class!(NSEvent),
                keyEventWithType: 10usize,
                location: objc2_foundation::NSPoint::new(0.0, 0.0),
                modifierFlags: NSEventModifierFlags::Command,
                timestamp: 0.0f64,
                windowNumber: 0isize,
                context: None::<&AnyObject>,
                characters: &*chars,
                charactersIgnoringModifiers: &*chars,
                isARepeat: Bool::NO,
                keyCode: 0u16
            ]
        };
        event.expect("a key event")
    }

    /// Send the Carbon event directly because simulating a keystroke needs Accessibility permission.
    fn hotkey() {
        use ned_platform::gui::quick;
        let pressed: Heard<&str> = Rc::default();
        let chord = |text: &str| ned_display::keys::parse_keys(text).expect("a key").keys()[0];
        let heard = Rc::clone(&pressed);
        quick::set_hotkey(
            Some(chord("C-M-S-s-<f19>")),
            Box::new(move || heard.borrow_mut().push("first")),
        )
        .expect("Carbon registers the key without a permission");
        assert!(quick::press_hotkey_for_test(), "the handler took the press");
        let heard = Rc::clone(&pressed);
        quick::set_hotkey(
            Some(chord("C-M-S-s-<f18>")),
            Box::new(move || heard.borrow_mut().push("second")),
        )
        .expect("another key");
        assert!(quick::press_hotkey_for_test());
        assert_eq!(*pressed.borrow(), ["first", "second"], "the new key's action");
        quick::set_hotkey(None, Box::new(|| {})).expect("withdrawn");
        quick::press_hotkey_for_test();
        assert_eq!(pressed.borrow().len(), 2, "nothing runs once withdrawn");
        let heard = Rc::clone(&pressed);
        let refused = quick::set_hotkey(
            Some(chord("C-<f30>")),
            Box::new(move || heard.borrow_mut().push("refused")),
        );
        quick::press_hotkey_for_test();
        assert_eq!(pressed.borrow().len(), 2);
        let heard = Rc::clone(&pressed);
        quick::set_hotkey(
            Some(chord("C-M-S-s-<f19>")),
            Box::new(move || {
                heard.borrow_mut().push("last");
                quick::set_hotkey(None, Box::new(|| {})).unwrap();
            }),
        )
        .unwrap();
        quick::press_hotkey_for_test();
        quick::press_hotkey_for_test();
        assert_eq!(pressed.borrow().len(), 3);
        assert!(
            refused.is_err_and(|why| why.contains("no key code")),
            "a key a Mac keyboard lacks"
        );
    }

    /// A daemon's first toggle can precede winit's window class registration.
    fn panel_first(event_loop: &mut EventLoop<()>) {
        use ned_platform::gui::quick;
        use winit::application::ApplicationHandler;
        use winit::event::WindowEvent;
        use winit::event_loop::ActiveEventLoop;
        use winit::platform::run_on_demand::EventLoopExtRunOnDemand;
        use winit::window::{Window, WindowId};

        struct Check(Option<(quick::PanelState, quick::PanelState)>);
        impl ApplicationHandler for Check {
            fn resumed(&mut self, event_loop: &ActiveEventLoop) {
                if self.0.is_some() {
                    return;
                }
                assert!(
                    objc2::runtime::AnyClass::get(c"WinitWindow").is_none(),
                    "no window was made before"
                );
                let hidden = || Window::default_attributes().with_visible(false);
                assert!(quick::prepare(event_loop), "a panel, as the first window");
                let window = event_loop.create_window(hidden()).expect("a window");
                assert!(quick::adopt(&window), "adopted as a panel");
                let first = quick::inspect(&window).expect("its state");
                assert!(quick::prepare(event_loop), "again");
                quick::cancel();
                let plain = event_loop
                    .create_window(hidden().with_decorations(false))
                    .expect("a borderless window");
                #[cfg(feature = "test-hooks")]
                assert_eq!(
                    ned_platform::gui::title_bar::content_fits(&plain),
                    None,
                    "a borderless window has no title bar to measure"
                );
                assert!(quick::adopt(&plain), "configured the fallback window");
                let after = quick::inspect(&plain).expect("its state");
                self.0 = Some((first, after));
                event_loop.exit();
            }
            fn window_event(&mut self, _: &ActiveEventLoop, _: WindowId, _: WindowEvent) {}
        }
        let mut check = Check(None);
        event_loop
            .run_app_on_demand(&mut check)
            .expect("the event loop ran");
        let (first, after) = check.0.expect("resumed");
        assert!(
            first.panel && first.nonactivating,
            "a non-activating panel: {first:?}"
        );
        assert!(!after.panel, "withdrawn, the next window is a window: {after:?}");
    }
}
