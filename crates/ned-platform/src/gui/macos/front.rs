// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! winit cannot focus a minimized window or a hidden application. Since macOS 14
//! the system may decline activation even after the window is restored.

#![allow(
    unsafe_code,
    reason = "AppKit is Objective-C: the application and the window are reached by message; the FFI is \
              confined here"
)]

use objc2::rc::Retained;
use objc2::runtime::{AnyObject, Bool};
use objc2::{MainThreadMarker, msg_send};
use objc2_app_kit::NSApplication;
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use winit::window::Window;

/// `true` means the request was made. Focus may still be denied.
pub(in crate::gui) fn bring_to_front(window: &Window) -> bool {
    let Some(mtm) = MainThreadMarker::new() else {
        return false;
    };
    let Ok(handle) = window.window_handle() else {
        return false;
    };
    let RawWindowHandle::AppKit(appkit) = handle.as_raw() else {
        return false;
    };
    let app = NSApplication::sharedApplication(mtm);
    // SAFETY: the handle's view is winit's live `NSView`, used on the main thread; `window`,
    // `isMiniaturized`, `deminiaturize:`, `makeKeyAndOrderFront:` and `activateIgnoringOtherApps:` (which
    // takes a BOOL; `activate` needs macOS 14, ned runs on 13) are AppKit's documented methods.
    unsafe {
        let view = &*appkit.ns_view.as_ptr().cast::<AnyObject>();
        let ns_window: Option<Retained<AnyObject>> = msg_send![view, window];
        let Some(ns_window) = ns_window else {
            return false;
        };
        let minimized: Bool = msg_send![&*ns_window, isMiniaturized];
        if minimized.as_bool() {
            let _: () = msg_send![&*ns_window, deminiaturize: None::<&AnyObject>];
        }
        let _: () = msg_send![&*app, activateIgnoringOtherApps: Bool::YES];
        let _: () = msg_send![&*ns_window, makeKeyAndOrderFront: None::<&AnyObject>];
    }
    true
}
