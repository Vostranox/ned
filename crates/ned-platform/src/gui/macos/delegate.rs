// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! winit owns the application delegate. Add methods to its class before the event
//! loop runs so Open With events during launch reach the editor.

#![allow(
    unsafe_code,
    reason = "AppKit is Objective-C: the delegate's methods are added to winit's class through the runtime \
              and its Apple Events read by message; the FFI is confined here"
)]

use std::cell::RefCell;
use std::ffi::CString;
use std::path::PathBuf;
use std::rc::Rc;

use objc2::encode::{EncodeArgument, EncodeReturn};
use objc2::rc::Retained;
use objc2::runtime::{AnyClass, AnyObject, Bool, Imp, Sel};
use objc2::{MainThreadMarker, class, msg_send, sel};
use objc2_app_kit::{NSApplication, NSApplicationActivationPolicy, NSApplicationTerminateReply};
use objc2_foundation::{NSArray, NSDictionary, NSString, NSUInteger, NSURL, NSUserDefaults};
use winit::application::ApplicationHandler;
use winit::error::EventLoopError;
use winit::event::WindowEvent;
use winit::event_loop::{ActiveEventLoop, EventLoop, EventLoopBuilder};
use winit::platform::macos::{ActivationPolicy, EventLoopBuilderExtMacOS};
use winit::platform::run_on_demand::EventLoopExtRunOnDemand;
use winit::window::WindowId;

use crate::gui::lifecycle::{LifecycleEvent, Producer, QuitEvent, SESSION_END_LIMIT, four, termination};

thread_local! {
    /// Where the delegate's events go (the main thread's).
    static PRODUCER: RefCell<Option<Producer>> = const { RefCell::new(None) };
}

pub(in crate::gui) fn configure<T>(builder: &mut EventLoopBuilder<T>, windowless: bool) {
    builder.with_default_menu(false);
    if windowless {
        builder
            .with_activation_policy(ActivationPolicy::Accessory)
            .with_activate_ignoring_other_apps(false);
    } else {
        builder.with_activation_policy(ActivationPolicy::Regular);
    }
}

/// AppKit sends the initial document URLs before winit resumes the application.
pub(in crate::gui) fn launch_files() -> Result<Vec<PathBuf>, EventLoopError> {
    if !crate::env::login::Launch::current().by_init || !super::icon::bundled() {
        return Ok(Vec::new());
    }
    struct Launch;
    impl ApplicationHandler for Launch {
        fn resumed(&mut self, event_loop: &ActiveEventLoop) {
            event_loop.exit();
        }

        fn window_event(&mut self, _: &ActiveEventLoop, _: WindowId, _: WindowEvent) {}
    }

    let mut builder = EventLoop::<()>::with_user_event();
    configure(&mut builder, true);
    let mut event_loop = builder.build()?;
    let files = Rc::default();
    produce(launch_producer(Rc::clone(&files)));
    let result = event_loop.run_app_on_demand(&mut Launch);
    PRODUCER.with_borrow_mut(|slot| *slot = None);
    result?;
    Ok(files.take())
}

fn launch_producer(files: Rc<RefCell<Vec<PathBuf>>>) -> Producer {
    Producer {
        sink: Box::new(move |event| {
            if let LifecycleEvent::OpenFiles(paths) = event {
                files.borrow_mut().extend(paths);
            }
        }),
        logout: Box::new(|_| false),
        wait_for_core: Box::new(|_| false),
    }
}

pub(in crate::gui) fn produce(producer: Producer) {
    let Some(mtm) = MainThreadMarker::new() else {
        tracing::warn!(target: "ned_platform", "the application's events need the main thread; none are produced");
        return;
    };
    super::set_dock_icon(mtm);
    let app = NSApplication::sharedApplication(mtm);
    // `ned-editor FILE` visits FILE itself: AppKit must not take the command line's arguments for files to open
    // as well (a volatile default, nothing written to the user's defaults).
    let key = NSString::from_str("NSTreatUnknownArgumentsAsOpen");
    let no = NSString::from_str("NO");
    let no: &AnyObject = &no;
    let defaults = NSDictionary::<NSString, AnyObject>::from_slices(&[&*key], &[no]);
    // SAFETY: a dictionary of property-list values, as `registerDefaults:` takes.
    unsafe { NSUserDefaults::standardUserDefaults().registerDefaults(&defaults) };
    PRODUCER.with_borrow_mut(|slot| *slot = Some(producer));
    // SAFETY: `delegate` returns the application's delegate or nil.
    let delegate: Option<Retained<AnyObject>> = unsafe { msg_send![&*app, delegate] };
    let Some(delegate) = delegate else {
        tracing::warn!(target: "ned_platform", "NSApplication has no delegate; the Dock, Open With and Quit go unheard");
        return;
    };
    let class = delegate.class();
    // SAFETY: each function has the C signature its selector's types describe, with the receiver and the
    // selector first; the class is winit's, which implements none of these selectors.
    unsafe {
        type Terminate = unsafe extern "C-unwind" fn(*mut AnyObject, Sel, *mut AnyObject) -> NSUInteger;
        type Reopen = unsafe extern "C-unwind" fn(*mut AnyObject, Sel, *mut AnyObject, Bool) -> Bool;
        type Open = unsafe extern "C-unwind" fn(*mut AnyObject, Sel, *mut AnyObject, *mut NSArray<NSURL>);
        add(
            class,
            sel!(applicationShouldTerminate:),
            std::mem::transmute::<Terminate, Imp>(should_terminate),
            &types::<NSUInteger>(&[<*mut AnyObject>::ENCODING_ARGUMENT]),
        );
        add(
            class,
            sel!(applicationShouldHandleReopen:hasVisibleWindows:),
            std::mem::transmute::<Reopen, Imp>(should_handle_reopen),
            &types::<Bool>(&[<*mut AnyObject>::ENCODING_ARGUMENT, Bool::ENCODING_ARGUMENT]),
        );
        add(
            class,
            sel!(application:openURLs:),
            std::mem::transmute::<Open, Imp>(open_urls),
            &types::<()>(&[
                <*mut AnyObject>::ENCODING_ARGUMENT,
                <*mut AnyObject>::ENCODING_ARGUMENT,
            ]),
        );
        // AppKit notes which optional methods its delegate implements when it is set.
        let _: () = msg_send![&*app, setDelegate: None::<&AnyObject>];
        let _: () = msg_send![&*app, setDelegate: &*delegate];
    }
}

/// A windowless server gets its Dock tile and menu bar only when it opens a window.
pub(in crate::gui) fn window_opened() {
    let Some(mtm) = MainThreadMarker::new() else {
        return;
    };
    let app = NSApplication::sharedApplication(mtm);
    if app.activationPolicy() == NSApplicationActivationPolicy::Regular {
        super::icon::set_after_launch(mtm);
        return;
    }
    app.setActivationPolicy(NSApplicationActivationPolicy::Regular);
    super::set_dock_icon(mtm);
    // SAFETY: `activateIgnoringOtherApps:` takes a BOOL (`activate` needs macOS 14; ned runs on 13).
    let _: () = unsafe { msg_send![&*app, activateIgnoringOtherApps: Bool::YES] };
    tracing::debug!(target: "ned_platform", "a window opened: the application is a regular one now");
}

/// Objective-C encodes the implicit receiver and selector before explicit arguments.
fn types<R: EncodeReturn>(args: &[objc2::encode::Encoding]) -> CString {
    let mut types = format!(
        "{}{}{}",
        R::ENCODING_RETURN,
        <*mut AnyObject>::ENCODING_ARGUMENT,
        Sel::ENCODING_ARGUMENT
    );
    for arg in args {
        types.push_str(&arg.to_string());
    }
    CString::new(types).unwrap_or_default()
}

/// # Safety
///
/// `imp` has the signature `types` describes.
unsafe fn add(class: &AnyClass, sel: Sel, imp: Imp, types: &CString) {
    // SAFETY: the caller's; the runtime copies `types`.
    let added = unsafe {
        objc2::ffi::class_addMethod(std::ptr::from_ref(class).cast_mut(), sel, imp, types.as_ptr())
    };
    if !added.as_bool() {
        tracing::debug!(target: "ned_platform", %sel, "the application delegate already answers it");
    }
}

fn emit(event: LifecycleEvent) -> bool {
    PRODUCER.with_borrow(|producer| producer.as_ref().map(|producer| (producer.sink)(event)).is_some())
}

fn current_quit_event() -> Option<QuitEvent> {
    // SAFETY: `NSAppleEventManager`'s documented methods; `currentAppleEvent` may be nil, and so may the
    // attribute; the codes are `FourCharCode`s (`UInt32`).
    unsafe {
        let manager: Retained<AnyObject> = msg_send![class!(NSAppleEventManager), sharedAppleEventManager];
        let event: Option<Retained<AnyObject>> = msg_send![&*manager, currentAppleEvent];
        let event = event?;
        let class: u32 = msg_send![&*event, eventClass];
        let id: u32 = msg_send![&*event, eventID];
        let reason: Option<Retained<AnyObject>> =
            msg_send![&*event, attributeDescriptorForKeyword: four(b"why?")];
        let reason = reason.map(|reason| -> u32 { msg_send![&*reason, enumCodeValue] });
        Some(QuitEvent { class, id, reason })
    }
}

/// Cancel ordinary quits so the core can prompt. Logout waits for recovery copies.
unsafe extern "C-unwind" fn should_terminate(_: *mut AnyObject, _: Sel, _: *mut AnyObject) -> NSUInteger {
    let event = termination(current_quit_event());
    let ending = event == LifecycleEvent::SessionEnding;
    tracing::info!(target: "ned_platform", ?event, "terminate: asked");
    let reply = PRODUCER.with_borrow(|producer| {
        let Some(producer) = producer else {
            return NSApplicationTerminateReply::TerminateNow;
        };
        if !ending {
            (producer.sink)(event);
            return NSApplicationTerminateReply::TerminateCancel;
        }
        let start = std::time::Instant::now();
        if !(producer.logout)(SESSION_END_LIMIT) {
            tracing::warn!(target: "ned_platform", "cancelling logout because recovery did not finish");
            return NSApplicationTerminateReply::TerminateCancel;
        }
        if !(producer.wait_for_core)(SESSION_END_LIMIT.saturating_sub(start.elapsed())) {
            tracing::warn!(
                target: "ned_platform",
                "the core did not end within {} s of the session's end; the process ends without it",
                SESSION_END_LIMIT.as_secs()
            );
        }
        NSApplicationTerminateReply::TerminateNow
    });
    reply.0
}

/// `applicationShouldHandleReopen:hasVisibleWindows:` lets AppKit show a minimized window after `Reopen`.
unsafe extern "C-unwind" fn should_handle_reopen(
    _: *mut AnyObject,
    _: Sel,
    _: *mut AnyObject,
    _: Bool,
) -> Bool {
    emit(LifecycleEvent::Reopen);
    Bool::YES
}

unsafe extern "C-unwind" fn open_urls(
    _: *mut AnyObject,
    _: Sel,
    _: *mut AnyObject,
    urls: *mut NSArray<NSURL>,
) {
    // SAFETY: AppKit passes an array of URLs, alive for the call.
    let Some(urls) = (unsafe { urls.as_ref() }) else {
        return;
    };
    let paths: Vec<PathBuf> = (0..urls.count())
        .map(|i| urls.objectAtIndex(i))
        .filter(|url| url.isFileURL())
        .filter_map(|url| url.to_file_path())
        .collect();
    tracing::info!(target: "ned_platform", files = paths.len(), "open documents");
    if !paths.is_empty() {
        emit(LifecycleEvent::OpenFiles(paths));
    }
}

#[test]
fn a_handoff_keeps_all_the_documents_sent_during_launch() {
    let files = Rc::default();
    let producer = launch_producer(Rc::clone(&files));
    (producer.sink)(LifecycleEvent::OpenFiles(vec!["/a".into(), "/b".into()]));
    (producer.sink)(LifecycleEvent::Reopen);
    (producer.sink)(LifecycleEvent::OpenFiles(vec!["/c".into()]));
    assert_eq!(files.take(), ["/a", "/b", "/c"].map(PathBuf::from));
}
