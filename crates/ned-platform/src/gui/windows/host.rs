// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! A message-only window would miss session-end queries. Keep a hidden top-level
//! window even when no editor window is open. Clone handlers before dispatch
//! because a modal tray menu can reenter the window procedure.
//! Wait for recovery only on confirmed session end. Another app can still veto the query.

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::sync::OnceLock;

use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::System::Shutdown::{ShutdownBlockReasonCreate, ShutdownBlockReasonDestroy};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, RegisterClassExW, RegisterWindowMessageW, WM_APP, WM_ENDSESSION,
    WM_HOTKEY, WM_QUERYENDSESSION, WNDCLASSEXW, WS_EX_TOOLWINDOW, WS_OVERLAPPED,
};

use crate::gui::lifecycle::{LifecycleEvent, Producer, SESSION_END_LIMIT};

pub(super) const TRAY_MESSAGE: u32 = WM_APP + 1;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum TrayEvent {
    /// The icon's message: `NOTIFYICON_VERSION_4`'s event in the low word of `lParam`, the anchor point
    /// (screen coordinates) in `wParam`.
    Icon { event: u32, x: i32, y: i32 },
    /// Explorer started again: the icon must be added again.
    Recreated,
}

#[derive(Default)]
struct Handlers {
    producer: Option<Rc<Producer>>,
    tray: Option<Rc<dyn Fn(TrayEvent)>>,
    hotkey: Option<Rc<dyn Fn()>>,
}

thread_local! {
    /// The window, once made (on this thread).
    static WINDOW: Cell<Option<HWND>> = const { Cell::new(None) };
    static HANDLERS: RefCell<Handlers> = RefCell::new(Handlers::default());
}

pub(super) fn wide(name: &str) -> Vec<u16> {
    name.encode_utf16().chain(std::iter::once(0)).collect()
}

fn taskbar_created() -> Option<u32> {
    static MESSAGE: OnceLock<Option<u32>> = OnceLock::new();
    *MESSAGE.get_or_init(|| {
        let name = wide("TaskbarCreated");
        // SAFETY: a NUL-terminated name; the message number is shared by every process that registers it.
        let id = unsafe { RegisterWindowMessageW(name.as_ptr()) };
        (id != 0).then_some(id)
    })
}

fn class() -> Option<&'static [u16]> {
    static CLASS: OnceLock<Option<Vec<u16>>> = OnceLock::new();
    CLASS
        .get_or_init(|| {
            let name = wide(crate::ipc::windows::HOST_CLASS);
            let class = WNDCLASSEXW {
                cbSize: u32::try_from(size_of::<WNDCLASSEXW>()).unwrap_or_default(),
                lpfnWndProc: Some(window_proc),
                // SAFETY: the module handle of the process's own executable.
                hInstance: unsafe { GetModuleHandleW(std::ptr::null()) },
                lpszClassName: name.as_ptr(),
                // SAFETY: the rest of the class is null handles, no extra bytes and no style.
                ..unsafe { std::mem::zeroed() }
            };
            // SAFETY: the structure is filled; its class name outlives the call (it is kept below).
            let atom = unsafe { RegisterClassExW(&raw const class) };
            if atom == 0 {
                tracing::warn!(target: "ned_platform", error = %std::io::Error::last_os_error(), "ned's window class was not registered");
                return None;
            }
            Some(name)
        })
        .as_deref()
}

pub(super) fn window() -> Option<HWND> {
    if let Some(hwnd) = WINDOW.get() {
        return Some(hwnd);
    }
    let class = class()?;
    let title = wide(crate::PRODUCT_NAME);
    // Explorer's message is registered before the window can hear it.
    let _ = taskbar_created();
    // SAFETY: a registered class; a hidden top-level window without parent or menu (top-level, so the
    // session's end reaches it; a tool window, so it never gets a taskbar button).
    let hwnd = unsafe {
        CreateWindowExW(
            WS_EX_TOOLWINDOW,
            class.as_ptr(),
            title.as_ptr(),
            WS_OVERLAPPED,
            0,
            0,
            0,
            0,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            GetModuleHandleW(std::ptr::null()),
            std::ptr::null(),
        )
    };
    if hwnd.is_null() {
        tracing::warn!(target: "ned_platform", error = %std::io::Error::last_os_error(), "ned's hidden window was not made");
        return None;
    }
    WINDOW.set(Some(hwnd));
    Some(hwnd)
}

pub(in crate::gui) fn produce(producer: Producer) {
    HANDLERS.with_borrow_mut(|handlers| handlers.producer = Some(Rc::new(producer)));
    let _ = window();
}

pub(super) fn on_tray(handler: Rc<dyn Fn(TrayEvent)>) {
    HANDLERS.with_borrow_mut(|handlers| handlers.tray = Some(handler));
}

pub(super) fn on_hotkey(handler: Option<Rc<dyn Fn()>>) {
    HANDLERS.with_borrow_mut(|handlers| handlers.hotkey = handler);
}

fn session_ends(hwnd: HWND) {
    let Some(producer) = HANDLERS.with_borrow(|handlers| handlers.producer.clone()) else {
        return;
    };
    let reason = wide(&format!(
        "{} is saving copies of modified files",
        crate::PRODUCT_NAME
    ));
    // SAFETY: the window is ned's own; the reason is NUL-terminated and copied by the call.
    let blocked = unsafe { ShutdownBlockReasonCreate(hwnd, reason.as_ptr()) } != 0;
    (producer.sink)(LifecycleEvent::SessionEnding);
    let ended = (producer.wait_for_core)(SESSION_END_LIMIT);
    tracing::info!(target: "ned_platform", ended, "the session ends");
    if blocked {
        // SAFETY: the reason created above, on the same window.
        unsafe { ShutdownBlockReasonDestroy(hwnd) };
    }
}

unsafe extern "system" fn window_proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    match msg {
        crate::ipc::windows::INTERRUPT => {
            if let Some(producer) = HANDLERS.with_borrow(|handlers| handlers.producer.clone()) {
                (producer.sink)(LifecycleEvent::QuitRequested {
                    source: crate::gui::lifecycle::QuitSource::Signal,
                });
            }
            0
        }
        TRAY_MESSAGE => {
            let event = u32::try_from(lparam & 0xFFFF).unwrap_or_default();
            // `GET_X_LPARAM`, `GET_Y_LPARAM` of `wParam`: signed screen coordinates.
            let x = i32::from((wparam & 0xFFFF) as u16 as i16);
            let y = i32::from(((wparam >> 16) & 0xFFFF) as u16 as i16);
            if let Some(tray) = HANDLERS.with_borrow(|handlers| handlers.tray.clone()) {
                tray(TrayEvent::Icon { event, x, y });
            }
            0
        }
        WM_HOTKEY => {
            if let Some(hotkey) = HANDLERS.with_borrow(|handlers| handlers.hotkey.clone()) {
                hotkey();
            }
            0
        }
        // Yes: nothing ned holds makes the session wait; the end writes the copies.
        WM_QUERYENDSESSION => 1,
        WM_ENDSESSION => {
            if wparam != 0 {
                session_ends(hwnd);
            }
            0
        }
        _ if Some(msg) == taskbar_created() => {
            if let Some(tray) = HANDLERS.with_borrow(|handlers| handlers.tray.clone()) {
                tray(TrayEvent::Recreated);
            }
            0
        }
        // SAFETY: the arguments Windows passed in.
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use windows_sys::Win32::UI::WindowsAndMessaging::SendMessageW;

    use super::*;

    #[test]
    fn the_session_end_has_the_core_write_its_copies_before_windows_ends_ned() {
        let heard = Rc::new(RefCell::new(Vec::new()));
        let waited = Rc::new(Cell::new(None));
        let (h, w) = (Rc::clone(&heard), Rc::clone(&waited));
        produce(Producer {
            sink: Box::new(move |event| h.borrow_mut().push(event)),
            logout: Box::new(|_| panic!("Windows has already confirmed the session end")),
            wait_for_core: Box::new(move |limit| {
                w.set(Some(limit));
                true
            }),
        });
        let hwnd = window().expect("ned's window");
        // SAFETY: ned's own window, on its thread: the procedure runs inside the call.
        let query = unsafe { SendMessageW(hwnd, WM_QUERYENDSESSION, 0, 0) };
        assert_eq!(query, 1, "the session may end");
        assert!(heard.borrow().is_empty(), "the query alone ends nothing");
        // SAFETY: as above; `wParam` 0 is a cancelled end.
        unsafe { SendMessageW(hwnd, WM_ENDSESSION, 0, 0) };
        assert!(heard.borrow().is_empty(), "a cancelled end ends nothing");
        // SAFETY: the waiting client's interrupt carries no pointers.
        unsafe { SendMessageW(hwnd, crate::ipc::windows::INTERRUPT, 0, 0) };
        assert_eq!(
            heard.borrow_mut().pop(),
            Some(LifecycleEvent::QuitRequested {
                source: crate::gui::lifecycle::QuitSource::Signal,
            })
        );
        assert_eq!(waited.get(), None, "an interrupt leaves the UI free");
        // SAFETY: as above.
        unsafe { SendMessageW(hwnd, WM_ENDSESSION, 1, 0) };
        assert_eq!(*heard.borrow(), [LifecycleEvent::SessionEnding]);
        assert_eq!(waited.get(), Some(SESSION_END_LIMIT));
        assert!(SESSION_END_LIMIT <= Duration::from_secs(10));
    }
}
