// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

#![allow(
    unsafe_code,
    reason = "AppKit is Objective-C: the window, its frame view and the glass are reached by message and \
              the runtime; the FFI is confined here"
)]

use std::sync::LazyLock;

use objc2::rc::Retained;
use objc2::runtime::{AnyClass, AnyObject};
use objc2::{MainThreadMarker, msg_send};
use objc2_foundation::{NSInteger, NSRect, NSUInteger};
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use winit::window::Window;

use crate::gui::blur::{Compositor, Material, Protocol, UNSUPPORTED_MACOS};

/// `NSGlassEffectViewStyleClear`: the most translucent glass.
const CLEAR: NSInteger = 1;
/// `NSViewWidthSizable | NSViewHeightSizable`.
const SIZABLE: NSUInteger = 2 | 16;
/// `NSWindowBelow`.
const BELOW: NSInteger = -1;

pub(in crate::gui) fn class() -> Option<&'static AnyClass> {
    AnyClass::get(c"NSGlassEffectView")
}

// CoreGraphics is already loaded by AppKit. Resolve both entry points together so older or
// future systems can use the public visual effect material.
type Connection = unsafe extern "C" fn() -> *mut libc::c_void;
type SetRadius = unsafe extern "C" fn(*mut libc::c_void, NSInteger, i32) -> i32;

static RADIUS: LazyLock<Option<(Connection, SetRadius)>> = LazyLock::new(|| {
    // SAFETY: the symbols have the CoreGraphics C ABI and remain loaded for the process lifetime.
    unsafe {
        let connection = libc::dlsym(libc::RTLD_DEFAULT, c"CGSDefaultConnectionForThread".as_ptr());
        let radius = libc::dlsym(libc::RTLD_DEFAULT, c"CGSSetWindowBackgroundBlurRadius".as_ptr());
        if connection.is_null() || radius.is_null() {
            None
        } else {
            Some((
                std::mem::transmute::<*mut libc::c_void, Connection>(connection),
                std::mem::transmute::<*mut libc::c_void, SetRadius>(radius),
            ))
        }
    }
});

pub(in crate::gui) struct Materials {
    view: Retained<AnyObject>,
    effect_view: Option<Retained<AnyObject>>,
}

pub(in crate::gui) fn of(window: &Window) -> Option<Materials> {
    MainThreadMarker::new()?;
    let handle = window.window_handle().ok()?;
    let RawWindowHandle::AppKit(appkit) = handle.as_raw() else {
        return None;
    };
    // SAFETY: the handle's view is winit's live `NSView`; retaining it keeps it valid for the glass's life.
    let view = unsafe { Retained::retain(appkit.ns_view.as_ptr().cast::<AnyObject>()) }?;
    Some(Materials {
        view,
        effect_view: None,
    })
}

pub(in crate::gui) fn shown(window: &Window) -> Option<bool> {
    let glass = of(window)?;
    let Some(class) = class() else {
        return Some(false);
    };
    // SAFETY: on the main thread (`of`); `window`, `contentView`, `superview`, `subviews`, `count`,
    // `objectAtIndex:` below the count and `isKindOfClass:` are AppKit's and Foundation's documented
    // methods, called on live objects.
    unsafe {
        let window: Option<Retained<AnyObject>> = msg_send![&*glass.view, window];
        let content: Option<Retained<AnyObject>> = msg_send![&*window?, contentView];
        let frame_view: Option<Retained<AnyObject>> = msg_send![&*content?, superview];
        let subviews: Retained<AnyObject> = msg_send![&*frame_view?, subviews];
        let count: NSUInteger = msg_send![&*subviews, count];
        Some((0..count).any(|i| {
            let view: Retained<AnyObject> = msg_send![&*subviews, objectAtIndex: i];
            let kind: bool = msg_send![&*view, isKindOfClass: class];
            kind
        }))
    }
}

impl Materials {
    fn set_radius(&self, pixels: u16) -> Result<(), String> {
        let (connection, set) = (*RADIUS).ok_or("window server radius unavailable")?;
        // SAFETY: of() retains the main-thread view. Its window number identifies this NSWindow.
        unsafe {
            let window: Option<Retained<AnyObject>> = msg_send![&*self.view, window];
            let window = window.ok_or("the view has no window")?;
            let number: NSInteger = msg_send![&*window, windowNumber];
            let status = set(connection(), number, i32::from(pixels));
            if status != 0 {
                return Err(format!("CGSSetWindowBackgroundBlurRadius returned {status}"));
            }
        }
        Ok(())
    }
}

impl Compositor for Materials {
    fn offers(&self, protocol: Protocol) -> bool {
        match protocol {
            Protocol::Glass => class().is_some(),
            Protocol::WindowRadius => RADIUS.is_some(),
            Protocol::VisualEffect => true,
            _ => false,
        }
    }

    fn create(&mut self, protocol: Protocol, material: Material) -> Result<(), String> {
        let class = match protocol {
            Protocol::WindowRadius => return self.set_radius(material.radius.round().max(1.0) as u16),
            Protocol::Glass => class(),
            Protocol::VisualEffect => AnyClass::get(c"NSVisualEffectView"),
            _ => None,
        }
        .ok_or_else(|| format!("{} is not offered", protocol.name()))?;
        // SAFETY: on the main thread (`of`); `window`, `contentView`, `superview`, `bounds`, the glass's
        // `style` and `cornerRadius`, `setAutoresizingMask:` and `addSubview:positioned:relativeTo:` are
        // AppKit's documented methods, called on live objects.
        unsafe {
            let window: Option<Retained<AnyObject>> = msg_send![&*self.view, window];
            let window = window.ok_or("the view has no window")?;
            let content: Option<Retained<AnyObject>> = msg_send![&*window, contentView];
            let content = content.ok_or("the window has no content view")?;
            let frame_view: Option<Retained<AnyObject>> = msg_send![&*content, superview];
            let frame_view = frame_view.ok_or("the window has no frame view")?;
            let bounds: NSRect = msg_send![&*frame_view, bounds];
            let glass: Retained<AnyObject> = msg_send![class, new];
            let _: () = msg_send![&*glass, setFrame: bounds];
            let _: () = msg_send![&*glass, setAutoresizingMask: SIZABLE];
            if protocol == Protocol::Glass {
                let _: () = msg_send![&*glass, setStyle: CLEAR];
                let _: () = msg_send![&*glass, setCornerRadius: 0.0_f64];
            } else {
                // NSVisualEffectBlendingModeBehindWindow, NSVisualEffectStateActive.
                let _: () = msg_send![&*glass, setBlendingMode: 0 as NSInteger];
                let _: () = msg_send![&*glass, setState: 1 as NSInteger];
            }
            // The title bar lies beside the content view. Both need their tint above the material.
            let lowest: Option<&AnyObject> = None;
            let _: () = msg_send![&*frame_view, addSubview: &*glass, positioned: BELOW, relativeTo: lowest];
            self.effect_view = Some(glass);
        }
        Ok(())
    }

    fn destroy(&mut self, protocol: Protocol) {
        if protocol == Protocol::WindowRadius
            && let Err(error) = self.set_radius(0)
        {
            tracing::debug!(%error, "withdrawing window server blur");
        }
        if let Some(glass) = self.effect_view.take() {
            // SAFETY: on the main thread; `removeFromSuperview` of the glass this compositor added.
            unsafe {
                let _: () = msg_send![&*glass, removeFromSuperview];
            }
        }
    }

    fn unsupported(&self) -> &'static str {
        UNSUPPORTED_MACOS
    }

    fn shows(&self, protocol: Protocol) -> bool {
        if protocol == Protocol::WindowRadius {
            return true;
        }
        let Some(glass) = &self.effect_view else {
            return false;
        };
        // SAFETY: on the main thread (`of`); `superview` of winit's view and of the glass, both live.
        unsafe {
            let frame_view: Option<Retained<AnyObject>> = msg_send![&*self.view, superview];
            let holder: Option<Retained<AnyObject>> = msg_send![&**glass, superview];
            frame_view.is_some_and(|f| holder.is_some_and(|h| std::ptr::eq(&*f, &*h)))
        }
    }
}
