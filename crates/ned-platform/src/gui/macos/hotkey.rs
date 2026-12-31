// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Carbon global hotkeys work without Accessibility or Input Monitoring permission.

#![allow(
    unsafe_code,
    reason = "Carbon's hot keys are C functions of HIToolbox; the FFI is confined here"
)]

use std::cell::RefCell;
use std::ffi::c_void;
use std::ptr;

use ned_display::keys::Key;

use crate::gui::lifecycle::four;
use crate::gui::quick::carbon_code;

type OsStatus = i32;
type EventTargetRef = *mut c_void;
type EventHandlerRef = *mut c_void;
type EventHandlerCallRef = *mut c_void;
type EventRef = *mut c_void;
type EventHotKeyRef = *mut c_void;
type EventHandler = unsafe extern "C" fn(EventHandlerCallRef, EventRef, *mut c_void) -> OsStatus;

#[repr(C)]
struct EventTypeSpec {
    event_class: u32,
    event_kind: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct EventHotKeyId {
    signature: u32,
    id: u32,
}

#[link(name = "Carbon", kind = "framework")]
unsafe extern "C" {
    fn GetApplicationEventTarget() -> EventTargetRef;
    fn InstallEventHandler(
        target: EventTargetRef,
        handler: EventHandler,
        num_types: usize,
        list: *const EventTypeSpec,
        user_data: *mut c_void,
        out_ref: *mut EventHandlerRef,
    ) -> OsStatus;
    fn RegisterEventHotKey(
        code: u32,
        modifiers: u32,
        id: EventHotKeyId,
        target: EventTargetRef,
        options: u32,
        out_ref: *mut EventHotKeyRef,
    ) -> OsStatus;
    fn UnregisterEventHotKey(hot_key: EventHotKeyRef) -> OsStatus;
    fn GetEventParameter(
        event: EventRef,
        name: u32,
        desired_type: u32,
        actual_type: *mut u32,
        buffer_size: usize,
        actual_size: *mut usize,
        data: *mut c_void,
    ) -> OsStatus;
    fn CreateEvent(
        allocator: *const c_void,
        class: u32,
        kind: u32,
        when: f64,
        attributes: u32,
        out: *mut EventRef,
    ) -> OsStatus;
    fn SetEventParameter(event: EventRef, name: u32, kind: u32, size: usize, data: *const c_void)
    -> OsStatus;
    fn SendEventToEventTarget(event: EventRef, target: EventTargetRef) -> OsStatus;
    fn ReleaseEvent(event: EventRef);
}

/// `kEventClassKeyboard`, `kEventHotKeyPressed`.
const KEYBOARD: &[u8; 4] = b"keyb";
const HOT_KEY_PRESSED: u32 = 5;
/// `kEventParamDirectObject`, `typeEventHotKeyID`.
const DIRECT_OBJECT: &[u8; 4] = b"----";
const HOT_KEY_ID: &[u8; 4] = b"hkid";
const SIGNATURE: &[u8; 4] = b"nedq";
const ID: u32 = 1;
/// `eventHotKeyExistsErr`: another application registered the same key.
const EXISTS: OsStatus = -9878;

#[derive(Default)]
struct State {
    handler: bool,
    hot_key: Option<EventHotKeyRef>,
    on_press: Option<Box<dyn Fn()>>,
}

thread_local! {
    static STATE: RefCell<State> = RefCell::new(State::default());
}

pub(in crate::gui) fn set(key: Option<Key>, on_press: Box<dyn Fn()>) -> Result<(), String> {
    STATE.with_borrow_mut(|state| {
        if let Some(old) = state.hot_key.take() {
            // SAFETY: a reference `RegisterEventHotKey` gave, unregistered once.
            unsafe { UnregisterEventHotKey(old) };
        }
        state.on_press = None;
        let Some(key) = key else {
            return Ok(());
        };
        let Some((code, modifiers)) = carbon_code(&key) else {
            return Err(format!("quick_terminal.key: `{key}` has no key code on a Mac keyboard"));
        };
        if !state.handler {
            let kinds = [EventTypeSpec {
                event_class: four(KEYBOARD),
                event_kind: HOT_KEY_PRESSED,
            }];
            let mut handler = ptr::null_mut();
            // SAFETY: the application's target lives as long as the process; `pressed` has the handler's
            // C signature; the type list is read during the call.
            let status = unsafe {
                InstallEventHandler(
                    GetApplicationEventTarget(),
                    pressed,
                    kinds.len(),
                    kinds.as_ptr(),
                    ptr::null_mut(),
                    &raw mut handler,
                )
            };
            if status != 0 {
                return Err(format!("quick_terminal.key: Carbon's event handler failed ({status})"));
            }
            state.handler = true;
        }
        let id = EventHotKeyId {
            signature: four(SIGNATURE),
            id: ID,
        };
        let mut hot_key = ptr::null_mut();
        // SAFETY: plain values and an out pointer to a local.
        let status = unsafe {
            RegisterEventHotKey(code, modifiers, id, GetApplicationEventTarget(), 0, &raw mut hot_key)
        };
        match status {
            0 => {
                state.hot_key = Some(hot_key);
                state.on_press = Some(on_press);
                tracing::info!(target: "ned_platform", %key, code, modifiers, "the quick terminal's global key");
                Ok(())
            }
            EXISTS => Err(format!("quick_terminal.key: another application holds `{key}`")),
            status => Err(format!("quick_terminal.key: macOS refused `{key}` ({status})")),
        }
    })
}

unsafe extern "C" fn pressed(_: EventHandlerCallRef, event: EventRef, _: *mut c_void) -> OsStatus {
    let mut id = EventHotKeyId::default();
    // SAFETY: `event` is the event Carbon dispatches; the parameter is an `EventHotKeyID`, written into a
    // local of its size.
    let status = unsafe {
        GetEventParameter(
            event,
            four(DIRECT_OBJECT),
            four(HOT_KEY_ID),
            ptr::null_mut(),
            size_of::<EventHotKeyId>(),
            ptr::null_mut(),
            (&raw mut id).cast(),
        )
    };
    /// `eventNotHandledErr`: the event goes on to other handlers.
    const NOT_HANDLED: OsStatus = -9874;
    if status != 0 || id.signature != four(SIGNATURE) || id.id != ID {
        return NOT_HANDLED;
    }
    // The handler runs outside any borrow of the state (it may set another key).
    let on_press = STATE.with_borrow_mut(|state| state.on_press.take());
    if let Some(on_press) = on_press {
        // A Rust panic must not unwind into Carbon.
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(&on_press));
        STATE.with_borrow_mut(|state| {
            if state.hot_key.is_some() && state.on_press.is_none() {
                state.on_press = Some(on_press);
            }
        });
    }
    0
}

pub(in crate::gui) fn press_for_test() -> bool {
    let mut event = ptr::null_mut();
    // SAFETY: Carbon's documented event calls on an event this function owns and releases.
    unsafe {
        if CreateEvent(
            ptr::null(),
            four(KEYBOARD),
            HOT_KEY_PRESSED,
            0.0,
            0,
            &raw mut event,
        ) != 0
        {
            return false;
        }
        let id = EventHotKeyId {
            signature: four(SIGNATURE),
            id: ID,
        };
        let set = SetEventParameter(
            event,
            four(DIRECT_OBJECT),
            four(HOT_KEY_ID),
            size_of::<EventHotKeyId>(),
            (&raw const id).cast(),
        );
        let sent = set == 0 && SendEventToEventTarget(event, GetApplicationEventTarget()) == 0;
        ReleaseEvent(event);
        sent
    }
}
