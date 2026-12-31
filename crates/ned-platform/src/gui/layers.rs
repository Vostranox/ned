// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Dropping a wgpu surface leaves its `CAMetalLayer` and last image in the view.
//! An old opaque frame would show through the next translucent one.

use winit::window::Window;

#[cfg(feature = "test-hooks")]
pub const READABLE: bool = cfg!(target_os = "macos");

/// Whether each sublayer of `window`'s view layer is opaque, back to front; `None` where [`READABLE`] is
/// false or the window has no AppKit view.
#[cfg(feature = "test-hooks")]
pub fn of(window: &Window) -> Option<Vec<bool>> {
    imp::of(window)
}

/// Call on the main thread only after dropping every surface for this window.
pub fn drop_surfaces(window: &Window) {
    imp::drop_surfaces(window);
}

#[cfg(target_os = "macos")]
mod imp {
    use std::ffi::{CStr, c_char, c_void};

    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
    use winit::window::Window;

    #[allow(unsafe_code, reason = "the Objective-C runtime, to read a view's layers")]
    #[link(name = "objc", kind = "dylib")]
    unsafe extern "C" {
        fn sel_registerName(name: *const c_char) -> *mut c_void;
        fn objc_getClass(name: *const c_char) -> *mut c_void;
        fn objc_msgSend();
    }

    #[allow(unsafe_code, reason = "objc_msgSend called at the selector's own signature")]
    fn send<R>(object: *mut c_void, selector: &CStr) -> R {
        // SAFETY: every selector sent here takes no argument and answers `R`, and `object` is a live
        // NSView, CALayer or NSArray.
        unsafe {
            let call: unsafe extern "C" fn(*mut c_void, *mut c_void) -> R =
                std::mem::transmute(objc_msgSend as unsafe extern "C" fn());
            call(object, sel_registerName(selector.as_ptr()))
        }
    }

    #[allow(unsafe_code, reason = "objc_msgSend called at the selector's own signature")]
    fn at(array: *mut c_void, index: usize) -> *mut c_void {
        // SAFETY: `objectAtIndex:` takes an NSUInteger and answers an object; `index` is below its count.
        unsafe {
            let call: unsafe extern "C" fn(*mut c_void, *mut c_void, usize) -> *mut c_void =
                std::mem::transmute(objc_msgSend as unsafe extern "C" fn());
            call(array, sel_registerName(c"objectAtIndex:".as_ptr()), index)
        }
    }

    #[allow(unsafe_code, reason = "objc_msgSend called at the selector's own signature")]
    fn ask(object: *mut c_void, selector: &CStr, argument: *mut c_void) -> bool {
        // SAFETY: the selector sent here (`isKindOfClass:`) takes one object and answers a BOOL, and
        // `object` is a live CALayer.
        unsafe {
            let call: unsafe extern "C" fn(*mut c_void, *mut c_void, *mut c_void) -> bool =
                std::mem::transmute(objc_msgSend as unsafe extern "C" fn());
            call(object, sel_registerName(selector.as_ptr()), argument)
        }
    }

    fn sublayers(window: &Window) -> Option<Vec<*mut c_void>> {
        let RawWindowHandle::AppKit(handle) = window.window_handle().ok()?.as_raw() else {
            return None;
        };
        let layer: *mut c_void = send(handle.ns_view.as_ptr(), c"layer");
        if layer.is_null() {
            return Some(Vec::new());
        }
        let sublayers: *mut c_void = send(layer, c"sublayers");
        if sublayers.is_null() {
            return Some(Vec::new());
        }
        let count: usize = send(sublayers, c"count");
        Some((0..count).map(|i| at(sublayers, i)).collect())
    }

    #[cfg(feature = "test-hooks")]
    pub fn of(window: &Window) -> Option<Vec<bool>> {
        Some(
            sublayers(window)?
                .into_iter()
                .map(|layer| send::<bool>(layer, c"isOpaque"))
                .collect(),
        )
    }

    #[allow(unsafe_code, reason = "objc_getClass of a class name")]
    pub fn drop_surfaces(window: &Window) {
        // SAFETY: a NUL-terminated class name; null when QuartzCore is not loaded (no surface was made).
        let metal = unsafe { objc_getClass(c"CAMetalLayer".as_ptr()) };
        let Some(layers) = sublayers(window).filter(|_| !metal.is_null()) else {
            return;
        };
        // Collected first: removing a layer changes the sublayers.
        let stale: Vec<*mut c_void> = layers
            .into_iter()
            .filter(|&layer| ask(layer, c"isKindOfClass:", metal))
            .collect();
        for layer in stale {
            send::<()>(layer, c"removeFromSuperlayer");
        }
    }
}

#[cfg(not(target_os = "macos"))]
mod imp {
    use winit::window::Window;

    #[cfg(feature = "test-hooks")]
    pub fn of(_: &Window) -> Option<Vec<bool>> {
        None
    }

    pub fn drop_surfaces(_: &Window) {}
}
