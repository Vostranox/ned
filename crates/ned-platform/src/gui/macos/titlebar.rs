// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Tint only the strip above the content, between the glass and winit's view.
//! A window background would double the tint under translucent content. AppKit's
//! own bar views can lose their tint over glass. Recreate the strip when the frame
//! view changes and hide it in full screen, where the bar overlaps the content.
//! An opaque window still needs a background for edges exposed during live resize.

#![allow(
    unsafe_code,
    reason = "AppKit is Objective-C: the window, its title bar's view and its colours are reached by \
              message; the FFI is confined here"
)]

use objc2::encode::{Encoding, RefEncode};
use objc2::rc::Retained;
use objc2::runtime::{AnyClass, AnyObject, Bool};
use objc2::{MainThreadMarker, msg_send};
use objc2_foundation::{NSInteger, NSPoint, NSRect, NSString, NSUInteger};
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use winit::window::Window;

use crate::gui::title_bar::TitleBar;

/// `NSWindowTitleHidden`.
const TITLE_HIDDEN: NSInteger = 1;
/// `NSWindowDocumentIconButton`: the proxy icon.
const DOCUMENT_ICON_BUTTON: NSUInteger = 4;
/// `NSWindowStyleMaskTitled`.
const TITLED: NSUInteger = 1;
/// `NSWindowStyleMaskFullScreen`: AppKit lays the content out over the whole screen then.
const FULL_SCREEN: NSUInteger = 1 << 14;
/// `NSWindowStyleMaskFullSizeContentView`.
const FULL_SIZE_CONTENT: NSUInteger = 1 << 15;
/// How far, in points, the view may lie from the content rectangle (rounding).
const SLACK: f64 = 0.5;
/// `NSWindowBelow`.
const BELOW: NSInteger = -1;
/// `NSViewWidthSizable`.
const WIDTH_SIZABLE: NSUInteger = 2;
/// `NSViewMinYMargin`: the strip keeps to the top as the frame view grows.
const MIN_Y_MARGIN: NSUInteger = 8;
thread_local! {
    /// The identifier of the tint's view, by which it is found again: one string for the thread (the main
    /// one), compared by address.
    static STRIP_ID: Retained<NSString> = NSString::from_str("ned.title-bar-tint");
}

#[repr(C)]
struct CGColor {
    _opaque: [u8; 0],
}

// SAFETY: an opaque struct named as Core Graphics names it, only handled by pointer.
unsafe impl RefEncode for CGColor {
    const ENCODING_REF: Encoding = Encoding::Pointer(&Encoding::Struct("CGColor", &[]));
}

fn views(window: &Window) -> Option<(Retained<AnyObject>, Retained<AnyObject>)> {
    MainThreadMarker::new()?;
    let handle = window.window_handle().ok()?;
    let RawWindowHandle::AppKit(appkit) = handle.as_raw() else {
        return None;
    };
    // SAFETY: the handle's view is winit's live `NSView`, retained while used; `window` is AppKit's.
    unsafe {
        let view = Retained::retain(appkit.ns_view.as_ptr().cast::<AnyObject>())?;
        let ns_window: Option<Retained<AnyObject>> = msg_send![&*view, window];
        Some((view, ns_window?))
    }
}

pub(in crate::gui) fn title_bar(window: &Window, bar: &TitleBar) {
    let Some((view, ns_window)) = views(window) else {
        return;
    };
    let Some(color_class) = AnyClass::get(c"NSColor") else {
        return;
    };
    let (r, g, b) = bar.background;
    let alpha = f64::from(bar.alpha.clamp(0.0, 1.0));
    let appearance = NSString::from_str(if bar.dark() {
        "NSAppearanceNameDarkAqua"
    } else {
        "NSAppearanceNameAqua"
    });
    // SAFETY: on the main thread (`views`); `setTitlebarAppearsTransparent:`, `setTitleVisibility:`,
    // `setRepresentedURL:`, `standardWindowButton:`, `setHidden:`, `layer`, `setBackgroundColor:` (the
    // layer's takes a `CGColorRef`, which it retains; the window's an `NSColor`), `+[NSAppearance
    // appearanceNamed:]`, `setAppearance:`, `+[NSColor colorWithSRGBRed:green:blue:alpha:]` and `CGColor`
    // are AppKit's and Core Animation's documented methods, called on live objects.
    unsafe {
        let _: () = msg_send![&*ns_window, setTitlebarAppearsTransparent: Bool::YES];
        let _: () = msg_send![&*ns_window, setTitleVisibility: TITLE_HIDDEN];
        let none: Option<&AnyObject> = None;
        let _: () = msg_send![&*ns_window, setRepresentedURL: none];
        let icon: Option<Retained<AnyObject>> =
            msg_send![&*ns_window, standardWindowButton: DOCUMENT_ICON_BUTTON];
        if let Some(icon) = icon {
            let _: () = msg_send![&*icon, setHidden: Bool::YES];
        }
        if let Some(class) = AnyClass::get(c"NSAppearance") {
            let named: Option<Retained<AnyObject>> = msg_send![class, appearanceNamed: &*appearance];
            if let Some(named) = named {
                let _: () = msg_send![&*ns_window, setAppearance: &*named];
            }
        }
        let color: Retained<AnyObject> = msg_send![
            color_class,
            colorWithSRGBRed: f64::from(r) / 255.0,
            green: f64::from(g) / 255.0,
            blue: f64::from(b) / 255.0,
            alpha: alpha
        ];
        let cg: *const CGColor = msg_send![&*color, CGColor];
        if let Some(strip) = strip(&view, &ns_window) {
            let layer: Option<Retained<AnyObject>> = msg_send![&*strip, layer];
            if let Some(layer) = layer {
                let _: () = msg_send![&*layer, setBackgroundColor: cg];
            }
        }
        if alpha >= 1.0 {
            let _: () = msg_send![&*ns_window, setBackgroundColor: &*color];
        }
    }
}

fn content_rect(ns_window: &AnyObject) -> Option<NSRect> {
    // SAFETY: on the main thread (the callers' `views`); `styleMask`, `frame` and
    // `contentRectForFrameRect:` are AppKit's documented methods, called on a live window.
    unsafe {
        let mask: NSUInteger = msg_send![ns_window, styleMask];
        if mask & TITLED == 0 || mask & (FULL_SCREEN | FULL_SIZE_CONTENT) != 0 {
            return None;
        }
        let frame: NSRect = msg_send![ns_window, frame];
        let content: NSRect = msg_send![ns_window, contentRectForFrameRect: frame];
        Some(NSRect::new(
            NSPoint::new(
                content.origin.x - frame.origin.x,
                content.origin.y - frame.origin.y,
            ),
            content.size,
        ))
    }
}

fn measured(view: &AnyObject, ns_window: &AnyObject) -> Option<(NSRect, bool)> {
    // SAFETY: on the main thread (the callers' `views`); `contentView` and `frame` are AppKit's
    // documented methods, called on live objects.
    unsafe {
        let content: Option<Retained<AnyObject>> = msg_send![ns_window, contentView];
        if !content.is_some_and(|c| std::ptr::eq(&*c, view)) {
            return None;
        }
        let wanted = content_rect(ns_window)?;
        let now: NSRect = msg_send![view, frame];
        let off = [
            now.origin.x - wanted.origin.x,
            now.origin.y - wanted.origin.y,
            now.size.width - wanted.size.width,
            now.size.height - wanted.size.height,
        ];
        Some((wanted, off.iter().all(|d| d.abs() <= SLACK)))
    }
}

fn strip(view: &AnyObject, ns_window: &AnyObject) -> Option<Retained<AnyObject>> {
    let id = STRIP_ID.with(Retained::clone);
    // SAFETY: on the main thread (the callers' `views`); `superview`, `subviews`, `count`,
    // `objectAtIndex:` below the count, `identifier`, `bounds`, `+[NSView new]`,
    // `setIdentifier:`, `setWantsLayer:`, `setAutoresizingMask:`, `addSubview:positioned:relativeTo:`,
    // `setFrame:` and `setHidden:` are AppKit's documented methods, called on live objects.
    unsafe {
        let frame_view: Option<Retained<AnyObject>> = msg_send![view, superview];
        let frame_view = frame_view?;
        let subviews: Retained<AnyObject> = msg_send![&*frame_view, subviews];
        let count: NSUInteger = msg_send![&*subviews, count];
        let found = (0..count).find_map(|i| {
            let sub: Retained<AnyObject> = msg_send![&*subviews, objectAtIndex: i];
            let named: Option<Retained<AnyObject>> = msg_send![&*sub, identifier];
            // AppKit retains the immutable identifier on copy. Compare addresses because objc2
            // rejects the `c` return encoding of `isEqualToString:` on some Swift strings.
            let ours = named.is_some_and(|n| std::ptr::eq(&*n, Retained::as_ptr(&id).cast()));
            ours.then_some(sub)
        });
        let Some(content) = content_rect(ns_window) else {
            if let Some(found) = found {
                let _: () = msg_send![&*found, setHidden: Bool::YES];
            }
            return None;
        };
        let bounds: NSRect = msg_send![&*frame_view, bounds];
        let top = content.origin.y + content.size.height;
        let room = NSRect::new(
            NSPoint::new(0.0, top),
            objc2_foundation::NSSize::new(bounds.size.width, (bounds.size.height - top).max(0.0)),
        );
        let strip = match found {
            Some(found) => found,
            None => {
                let class = AnyClass::get(c"NSView")?;
                let made: Retained<AnyObject> = msg_send![class, new];
                let _: () = msg_send![&*made, setIdentifier: &*id];
                let _: () = msg_send![&*made, setWantsLayer: Bool::YES];
                let _: () = msg_send![&*made, setAutoresizingMask: WIDTH_SIZABLE | MIN_Y_MARGIN];
                let _: () = msg_send![&*frame_view, addSubview: &*made, positioned: BELOW, relativeTo: view];
                made
            }
        };
        let _: () = msg_send![&*strip, setFrame: room];
        let _: () = msg_send![&*strip, setHidden: Bool::NO];
        Some(strip)
    }
}

/// Adding a title bar to a zoomed borderless window leaves winit's view covering
/// the full frame, hiding the first rows under the bar.
pub(in crate::gui) fn fit_content(window: &Window) {
    let Some((view, ns_window)) = views(window) else {
        return;
    };
    if let Some((wanted, false)) = measured(&view, &ns_window) {
        // SAFETY: on the main thread; `setFrame:` of winit's view, the window's content view.
        unsafe {
            let _: () = msg_send![&*view, setFrame: wanted];
        }
    }
    let _ = strip(&view, &ns_window);
}

#[cfg(feature = "test-hooks")]
pub(in crate::gui) fn content_fits(window: &Window) -> Option<bool> {
    let (view, ns_window) = views(window)?;
    measured(&view, &ns_window).map(|(_, fits)| fits)
}
