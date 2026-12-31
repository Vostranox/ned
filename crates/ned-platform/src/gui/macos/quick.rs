// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! A non-activating `NSPanel` can take the keyboard over another app's full-screen Space.
//! Allocate it as a panel from the start. Changing the class of a live window breaks
//! AppKit's key-value observation bookkeeping and can raise `NSRangeException`.

#![allow(
    unsafe_code,
    reason = "AppKit is Objective-C: the windows, the view, the screens and the running applications are \
              reached by message and the runtime; the FFI is confined here"
)]

use std::cell::RefCell;
use std::sync::OnceLock;

use objc2::rc::Retained;
use objc2::runtime::{AnyClass, AnyObject, Bool, ClassBuilder, Sel};
use objc2::{MainThreadMarker, class, msg_send, sel};
use objc2_foundation::{NSInteger, NSPoint, NSRect, NSSize, NSUInteger};
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use winit::event_loop::ActiveEventLoop;
use winit::window::Window;

use crate::gui::quick::PanelState;
use crate::quick::Rect;

/// `NSWindowStyleMaskNonactivatingPanel`.
const NONACTIVATING: NSUInteger = 1 << 7;
/// `NSWindowCollectionBehaviorCanJoinAllSpaces`, `…FullScreenAuxiliary`.
const ALL_SPACES: NSUInteger = 1 << 0;
const FULL_SCREEN_AUXILIARY: NSUInteger = 1 << 8;
/// `NSFloatingWindowLevel`.
const FLOATING: NSInteger = 3;
/// `NSWindowAnimationBehaviorNone`.
const NO_ANIMATION: NSInteger = 2;

thread_local! {
    /// Whether the next `WinitWindow` is allocated as the quick terminal's panel.
    static NEXT_IS_PANEL: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// The application that was frontmost when a panel showed.
    static PREVIOUS: RefCell<Option<Retained<AnyObject>>> = const { RefCell::new(None) };
}

fn ns_window(window: &Window) -> Option<Retained<AnyObject>> {
    MainThreadMarker::new()?;
    let handle = window.window_handle().ok()?;
    let RawWindowHandle::AppKit(appkit) = handle.as_raw() else {
        return None;
    };
    // SAFETY: the handle's view is winit's live `NSView`, used on the main thread.
    unsafe {
        let view = &*appkit.ns_view.as_ptr().cast::<AnyObject>();
        msg_send![view, window]
    }
}

/// `canBecomeKeyWindow` and `canBecomeMainWindow`, as winit's class answers them.
unsafe extern "C-unwind" fn yes(_: *mut AnyObject, _: Sel) -> Bool {
    Bool::YES
}

/// Allow sliding past the screen edge.
unsafe extern "C-unwind" fn unconstrained(
    _: *mut AnyObject,
    _: Sel,
    frame: NSRect,
    _: *mut AnyObject,
) -> NSRect {
    frame
}

/// `-[NSPanel initWithContentRect:styleMask:backing:defer:]`.
type Init =
    unsafe extern "C-unwind" fn(*mut AnyObject, Sel, NSRect, NSUInteger, NSUInteger, Bool) -> *mut AnyObject;

static PANEL_INIT: OnceLock<objc2::runtime::Imp> = OnceLock::new();

/// AppKit sets the window server's no-activation flag during initialization.
unsafe extern "C-unwind" fn init_nonactivating(
    this: *mut AnyObject,
    sel: Sel,
    rect: NSRect,
    mask: NSUInteger,
    backing: NSUInteger,
    defer: Bool,
) -> *mut AnyObject {
    let Some(&imp) = PANEL_INIT.get() else {
        return std::ptr::null_mut();
    };
    // SAFETY: `NSPanel`'s implementation of this selector, which has this signature.
    unsafe {
        let init = std::mem::transmute::<objc2::runtime::Imp, Init>(imp);
        init(this, sel, rect, mask | NONACTIVATING, backing, defer)
    }
}

fn panel_class() -> Option<&'static AnyClass> {
    static PANEL: OnceLock<Option<usize>> = OnceLock::new();
    let made = PANEL.get_or_init(|| {
        let panel = class!(NSPanel);
        if panel.instance_size() != class!(NSWindow).instance_size() {
            tracing::warn!(target: "ned_platform", "NSPanel's instances are not NSWindow's size; the quick terminal stays a window");
            return None;
        }
        let init = sel!(initWithContentRect:styleMask:backing:defer:);
        let imp = panel.instance_method(init)?.implementation();
        PANEL_INIT.get_or_init(|| imp);
        let class = match ClassBuilder::new(c"NedQuickPanel", panel) {
            Some(mut builder) => {
                type Answer = unsafe extern "C-unwind" fn(*mut AnyObject, Sel) -> Bool;
                type Constrain = unsafe extern "C-unwind" fn(*mut AnyObject, Sel, NSRect, *mut AnyObject) -> NSRect;
                // SAFETY: each function has its selector's signature.
                unsafe {
                    builder.add_method(sel!(canBecomeKeyWindow), yes as Answer);
                    builder.add_method(sel!(canBecomeMainWindow), yes as Answer);
                    builder.add_method(sel!(constrainFrameRect:toScreen:), unconstrained as Constrain);
                    builder.add_method(init, init_nonactivating as Init);
                }
                builder.register()
            }
            None => AnyClass::get(c"NedQuickPanel")?,
        };
        Some(std::ptr::from_ref(class) as usize)
    });
    // SAFETY: a registered class lives as long as the process.
    made.map(|class| unsafe { &*(class as *const AnyClass) })
}

fn allocated_class(class: *const AnyClass) -> *const AnyClass {
    let panel = NEXT_IS_PANEL.replace(false);
    match panel_class() {
        Some(panel_class) if panel => std::ptr::from_ref(panel_class),
        _ => class,
    }
}

unsafe extern "C-unwind" fn alloc(class: *const AnyClass, _: Sel) -> *mut AnyObject {
    // SAFETY: an instance of a registered class of `WinitWindow`'s layout, as `+[NSObject alloc]` makes.
    unsafe { objc2::ffi::class_createInstance(allocated_class(class), 0) }
}

unsafe extern "C-unwind" fn alloc_with_zone(
    class: *const AnyClass,
    _: Sel,
    _: *mut std::ffi::c_void,
) -> *mut AnyObject {
    // SAFETY: as `alloc`; zones are ignored by the runtime.
    unsafe { objc2::ffi::class_createInstance(allocated_class(class), 0) }
}

/// Require matching instance sizes. Substituting a smaller panel would let winit
/// write past the end of the allocation.
fn hook() -> bool {
    let (Some(winit), Some(_)) = (AnyClass::get(c"WinitWindow"), panel_class()) else {
        return false;
    };
    if winit.instance_size() != class!(NSWindow).instance_size() {
        tracing::warn!(target: "ned_platform", "WinitWindow's instances are not NSWindow's size; the quick terminal stays a window");
        return false;
    }
    let meta = winit.metaclass();
    type Alloc = unsafe extern "C-unwind" fn(*const AnyClass, Sel) -> *mut AnyObject;
    type AllocZone =
        unsafe extern "C-unwind" fn(*const AnyClass, Sel, *mut std::ffi::c_void) -> *mut AnyObject;
    // SAFETY: class methods with the signatures of `alloc` and `allocWithZone:`, put on the metaclass of
    // winit's window class, which inherits both from `NSObject`; replacing adds them the first time and
    // keeps them ned's on a retry.
    unsafe {
        let alloc_imp = std::mem::transmute::<Alloc, objc2::runtime::Imp>(alloc);
        let zone_imp = std::mem::transmute::<AllocZone, objc2::runtime::Imp>(alloc_with_zone);
        let meta = std::ptr::from_ref(meta).cast_mut();
        objc2::ffi::class_replaceMethod(meta, sel!(alloc), alloc_imp, c"@16@0:8".as_ptr());
        objc2::ffi::class_replaceMethod(meta, sel!(allocWithZone:), zone_imp, c"@24@0:8^v16".as_ptr());
    }
    true
}

/// A hidden window forces winit to register its class when the quick terminal
/// is the first window.
pub(in crate::gui) fn prepare(event_loop: &ActiveEventLoop) -> bool {
    thread_local! {
        static HOOKED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    }
    let hooked = HOOKED.get() || {
        if AnyClass::get(c"WinitWindow").is_none() {
            let attributes = Window::default_attributes()
                .with_visible(false)
                .with_inner_size(winit::dpi::LogicalSize::new(1.0, 1.0));
            drop(event_loop.create_window(attributes));
        }
        let done = hook();
        HOOKED.set(done);
        done
    };
    NEXT_IS_PANEL.set(hooked);
    hooked
}

pub(in crate::gui) fn cancel() {
    NEXT_IS_PANEL.set(false);
}

pub(in crate::gui) fn adopt(window: &Window) -> bool {
    NEXT_IS_PANEL.set(false);
    let Some(ns_window) = ns_window(window) else {
        return false;
    };
    // SAFETY: AppKit's documented methods on the live window, on the main thread.
    unsafe {
        let panel: bool = msg_send![&*ns_window, isKindOfClass: class!(NSPanel)];
        if panel {
            let mask: NSUInteger = msg_send![&*ns_window, styleMask];
            let _: () = msg_send![&*ns_window, setStyleMask: mask | NONACTIVATING];
            let _: () = msg_send![&*ns_window, setFloatingPanel: Bool::YES];
            let _: () = msg_send![&*ns_window, setBecomesKeyOnlyIfNeeded: Bool::NO];
        }
        let _: () = msg_send![&*ns_window, setHidesOnDeactivate: Bool::NO];
        let _: () = msg_send![&*ns_window, setCollectionBehavior: ALL_SPACES | FULL_SCREEN_AUXILIARY];
        let _: () = msg_send![&*ns_window, setLevel: FLOATING];
        let _: () = msg_send![&*ns_window, setAnimationBehavior: NO_ANIMATION];
        tracing::info!(target: "ned_platform", panel, "the quick terminal's window");
        true
    }
}

/// The primary screen's height: AppKit's `y` grows upward from its bottom.
fn primary_height() -> Option<f64> {
    // SAFETY: `NSScreen`'s documented class methods; the array may be empty.
    unsafe {
        let screens: Retained<AnyObject> = msg_send![class!(NSScreen), screens];
        let count: NSUInteger = msg_send![&*screens, count];
        if count == 0 {
            return None;
        }
        let primary: Retained<AnyObject> = msg_send![&*screens, objectAtIndex: 0 as NSUInteger];
        let frame: NSRect = msg_send![&*primary, frame];
        Some(frame.size.height)
    }
}

fn down(rect: NSRect, primary: f64) -> Rect {
    Rect {
        x: rect.origin.x,
        y: primary - rect.origin.y - rect.size.height,
        w: rect.size.width,
        h: rect.size.height,
    }
}

pub(in crate::gui) fn screen() -> Option<Rect> {
    MainThreadMarker::new()?;
    let primary = primary_height()?;
    // SAFETY: `NSEvent` and `NSScreen`'s documented methods.
    unsafe {
        let pointer: NSPoint = msg_send![class!(NSEvent), mouseLocation];
        let screens: Retained<AnyObject> = msg_send![class!(NSScreen), screens];
        let count: NSUInteger = msg_send![&*screens, count];
        let mut chosen = None;
        for i in 0..count {
            let screen: Retained<AnyObject> = msg_send![&*screens, objectAtIndex: i];
            let frame: NSRect = msg_send![&*screen, frame];
            let inside = pointer.x >= frame.origin.x
                && pointer.x < frame.origin.x + frame.size.width
                && pointer.y >= frame.origin.y
                && pointer.y < frame.origin.y + frame.size.height;
            if inside || chosen.is_none() {
                let visible: NSRect = msg_send![&*screen, visibleFrame];
                chosen = Some(visible);
                if inside {
                    break;
                }
            }
        }
        chosen.map(|visible| down(visible, primary))
    }
}

pub(in crate::gui) fn crosses_screen(shown: Rect, hidden: Rect) -> bool {
    let Some(_mtm) = MainThreadMarker::new() else {
        return true;
    };
    let Some(primary) = primary_height() else {
        return true;
    };
    // The two positions abut, so together they cover the entire slide.
    let overlaps =
        |a: Rect, b: Rect| a.x < b.x + b.w && b.x < a.x + a.w && a.y < b.y + b.h && b.y < a.y + a.h;
    // SAFETY: Read the full frames of the current NSScreens on the main thread.
    unsafe {
        let screens: Retained<AnyObject> = msg_send![class!(NSScreen), screens];
        let count: NSUInteger = msg_send![&*screens, count];
        (0..count).any(|i| {
            let screen: Retained<AnyObject> = msg_send![&*screens, objectAtIndex: i];
            let frame: NSRect = msg_send![&*screen, frame];
            let bounds = down(frame, primary);
            !overlaps(shown, bounds) && overlaps(hidden, bounds)
        })
    }
}

pub(in crate::gui) fn place(window: &Window, rect: Rect) {
    let (Some(panel), Some(primary)) = (ns_window(window), primary_height()) else {
        return;
    };
    let frame = NSRect::new(
        NSPoint::new(rect.x, primary - rect.y - rect.h),
        NSSize::new(rect.w, rect.h),
    );
    // SAFETY: AppKit's documented method on live windows, on the main thread.
    unsafe {
        let _: () = msg_send![&*panel, setFrame: frame, display: Bool::YES, animate: Bool::NO];
    }
}

fn frontmost_other() -> Option<Retained<AnyObject>> {
    // SAFETY: `NSWorkspace` and `NSRunningApplication`'s documented methods.
    unsafe {
        let workspace: Retained<AnyObject> = msg_send![class!(NSWorkspace), sharedWorkspace];
        let front: Option<Retained<AnyObject>> = msg_send![&*workspace, frontmostApplication];
        let front = front?;
        let me: Retained<AnyObject> = msg_send![class!(NSRunningApplication), currentApplication];
        let (a, b): (i32, i32) = (
            msg_send![&*front, processIdentifier],
            msg_send![&*me, processIdentifier],
        );
        (a != b).then_some(front)
    }
}

pub(in crate::gui) fn show(window: &Window) {
    let Some(panel) = ns_window(window) else {
        return;
    };
    if let Some(front) = frontmost_other() {
        PREVIOUS.with_borrow_mut(|previous| *previous = Some(front));
    }
    // SAFETY: AppKit's documented methods on the live window and the application, on the main thread.
    unsafe {
        let _: () = msg_send![&*panel, makeKeyAndOrderFront: None::<&AnyObject>];
        let key: bool = msg_send![&*panel, isKeyWindow];
        if !key {
            // An ordinary window needs an active application to take focus.
            let app: Retained<AnyObject> = msg_send![class!(NSApplication), sharedApplication];
            let _: () = msg_send![&*app, activateIgnoringOtherApps: Bool::YES];
            let _: () = msg_send![&*panel, makeKeyAndOrderFront: None::<&AnyObject>];
        }
    }
}

/// If focus has already moved, restoring the previous app would steal it back.
pub(in crate::gui) fn order_out(window: &Window, sliding: bool) {
    let Some(panel) = ns_window(window) else {
        return;
    };
    let previous = PREVIOUS.with_borrow_mut(Option::take);
    // SAFETY: AppKit's documented methods on the live panel and a running application.
    unsafe {
        let had_key: bool = msg_send![&*panel, isKeyWindow];
        if sliding && !had_key {
            return;
        }
        let _: () = msg_send![&*panel, orderOut: None::<&AnyObject>];
        if sliding {
            // AppKit releases the keyboard on orderOut. Bring back only the picture for the slide.
            let _: () = msg_send![&*panel, orderFrontRegardless];
        }
        if let Some(previous) = previous.filter(|_| had_key) {
            let gone: bool = msg_send![&*previous, isTerminated];
            if !gone {
                let _: bool = msg_send![&*previous, activateWithOptions: 0 as NSUInteger];
            }
        }
    }
}

pub(in crate::gui) fn reduce_motion() -> bool {
    // SAFETY: `NSWorkspace`'s documented accessibility property.
    unsafe {
        let workspace: Retained<AnyObject> = msg_send![class!(NSWorkspace), sharedWorkspace];
        msg_send![&*workspace, accessibilityDisplayShouldReduceMotion]
    }
}

pub(in crate::gui) fn inspect(window: &Window) -> Option<PanelState> {
    let panel = ns_window(window)?;
    let primary = primary_height()?;
    // SAFETY: AppKit's documented getters on the live panel and the application.
    unsafe {
        let mask: NSUInteger = msg_send![&*panel, styleMask];
        let behavior: NSUInteger = msg_send![&*panel, collectionBehavior];
        let frame: NSRect = msg_send![&*panel, frame];
        let app: Retained<AnyObject> = msg_send![class!(NSApplication), sharedApplication];
        Some(PanelState {
            panel: msg_send![&*panel, isKindOfClass: class!(NSPanel)],
            nonactivating: mask & NONACTIVATING != 0,
            all_spaces: behavior & ALL_SPACES != 0,
            full_screen: behavior & FULL_SCREEN_AUXILIARY != 0,
            level: msg_send![&*panel, level],
            visible: msg_send![&*panel, isVisible],
            key: msg_send![&*panel, isKeyWindow],
            app_active: msg_send![&*app, isActive],
            frame: down(frame, primary),
        })
    }
}
