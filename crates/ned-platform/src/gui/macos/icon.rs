// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Outside `ned.app`, the embedded plist supplies the Dock name but the executable
//! must set its own icon.

#![allow(
    unsafe_code,
    reason = "`setApplicationIconImage:` is unsafe in objc2-app-kit; the FFI is confined here"
)]

use std::cell::{Cell, RefCell};

use objc2::rc::Retained;
use objc2::{AnyThread, MainThreadMarker};
use objc2_app_kit::{NSApplication, NSImage};
use objc2_foundation::{NSBundle, NSData, NSString};

static DOCK_PNG: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/dock-icon.png"));

thread_local! {
    /// The Dock icon AppKit read from [`DOCK_PNG`] (the main thread's), kept for the later calls.
    static IMAGE: RefCell<Option<Retained<NSImage>>> = const { RefCell::new(None) };
    /// Whether the icon was set again once the application finished launching ([`set_after_launch`]).
    static SET_AFTER_LAUNCH: Cell<bool> = const { Cell::new(false) };
}

pub(super) fn bundled() -> bool {
    NSBundle::mainBundle()
        .objectForInfoDictionaryKey(&NSString::from_str("CFBundleIconFile"))
        .is_some()
}

fn image() -> Option<Retained<NSImage>> {
    IMAGE.with_borrow_mut(|slot| {
        if slot.is_none() {
            let data = NSData::with_bytes(DOCK_PNG);
            *slot = NSImage::initWithData(NSImage::alloc(), &data);
        }
        slot.clone()
    })
}

/// Set the icon before launch and when a windowless server gains a Dock tile.
pub(in crate::gui) fn set_dock_icon(mtm: MainThreadMarker) {
    if bundled() {
        return;
    }
    let Some(image) = image() else {
        tracing::warn!(target: "ned_platform", "AppKit cannot read ned's icon; the Dock shows a generic one");
        return;
    };
    let app = NSApplication::sharedApplication(mtm);
    // SAFETY: an image AppKit read, retained by `IMAGE`; the application keeps its own reference.
    unsafe { app.setApplicationIconImage(Some(&image)) };
    let size = app.applicationIconImage().map(|icon| icon.size());
    tracing::debug!(
        target: "ned_platform",
        policy = ?app.activationPolicy(),
        "outside ned.app: the application's icon is ned's; NSApp.applicationIconImage's size: {size:?}"
    );
}

/// AppKit may reset the icon during launch. Reapply it at the first window.
pub(in crate::gui) fn set_after_launch(mtm: MainThreadMarker) {
    if !SET_AFTER_LAUNCH.replace(true) {
        set_dock_icon(mtm);
    }
}
