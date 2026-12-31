// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Set the visible frame directly after decoration changes. AppKit's `zoom:`
//! animation runs a nested UI loop that can reenter redraws.
//! For an unconstrained window, AppKit recognizes the screen's visible frame as zoomed.

#![allow(
    unsafe_code,
    reason = "AppKit is Objective-C: the window and its screen are reached by message; the FFI is confined \\
              here"
)]

use objc2::rc::Retained;
use objc2::runtime::{AnyObject, Bool};
use objc2::{MainThreadMarker, msg_send};
use objc2_foundation::NSRect;
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use winit::window::Window;

pub(in crate::gui) fn zoom_now(window: &Window) -> bool {
    if MainThreadMarker::new().is_none() {
        return false;
    }
    let Ok(handle) = window.window_handle() else {
        return false;
    };
    let RawWindowHandle::AppKit(appkit) = handle.as_raw() else {
        return false;
    };
    // SAFETY: the handle's view is winit's live `NSView`, used on the main thread; `window`, `screen`,
    // `visibleFrame` and `setFrame:display:animate:` are AppKit's documented methods.
    unsafe {
        let view = &*appkit.ns_view.as_ptr().cast::<AnyObject>();
        let ns_window: Option<Retained<AnyObject>> = msg_send![view, window];
        let Some(ns_window) = ns_window else {
            return false;
        };
        let screen: Option<Retained<AnyObject>> = msg_send![&*ns_window, screen];
        let Some(screen) = screen else {
            return false;
        };
        let frame: NSRect = msg_send![&*screen, visibleFrame];
        let _: () = msg_send![&*ns_window, setFrame: frame, display: Bool::NO, animate: Bool::NO];
    }
    true
}
