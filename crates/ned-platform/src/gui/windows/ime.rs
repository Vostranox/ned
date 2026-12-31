// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Windows sends `WM_INPUTLANGCHANGE` and `WM_IME_NOTIFY` directly to the window
//! procedure, bypassing winit's hook for queued messages.

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;

use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows_sys::Win32::UI::Input::Ime::{
    HIMC, IACE_DEFAULT, IMN_SETCONVERSIONMODE, IMN_SETOPENSTATUS, IMN_SETSENTENCEMODE, ImmAssociateContextEx,
    ImmGetContext, ImmGetConversionStatus, ImmGetOpenStatus, ImmReleaseContext, ImmSetConversionStatus,
    ImmSetOpenStatus,
};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{GetFocus, GetKeyboardLayout};
use windows_sys::Win32::UI::Shell::{DefSubclassProc, RemoveWindowSubclass, SetWindowSubclass};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    PostMessageW, WM_APP, WM_IME_NOTIFY, WM_IME_SELECT, WM_IME_SETCONTEXT, WM_INPUTLANGCHANGE,
    WM_INPUTLANGCHANGEREQUEST, WM_KILLFOCUS, WM_NCDESTROY, WM_SETFOCUS,
};
use winit::window::Window;

use crate::gui::ime::{Imm, Mode, Modes};

struct Input(HWND);

impl Input {
    fn with_context<T>(&self, f: impl FnOnce(HIMC) -> T) -> Option<T> {
        // SAFETY: on the window's thread. Release every context we acquire.
        unsafe {
            let context = ImmGetContext(self.0);
            if context.is_null() {
                return None;
            }
            let result = f(context);
            ImmReleaseContext(self.0, context);
            Some(result)
        }
    }

    fn with_focused_context<T>(&self, f: impl FnOnce(HIMC) -> T) -> Option<T> {
        // SAFETY: only the focused window may read or change the shared context's mode.
        if unsafe { GetFocus() } != self.0 {
            return None;
        }
        self.with_context(f)
    }
}

impl Imm for Input {
    fn associated(&self) -> bool {
        self.with_context(|_| ()).is_some()
    }

    fn set_associated(&self, associated: bool) {
        let flags = if associated { IACE_DEFAULT } else { 0 };
        // SAFETY: this thread owns the HWND. A null context detaches it or restores its default.
        if unsafe { ImmAssociateContextEx(self.0, std::ptr::null_mut(), flags) } == 0 {
            tracing::warn!(target: "ned_platform", associated, "could not change the window's IME association");
        }
    }

    fn read(&self) -> Option<(usize, Mode)> {
        self.with_focused_context(|context| {
            let (mut conversion, mut sentence) = (0, 0);
            // SAFETY: the current thread's layout, a held context and two writable output words.
            unsafe {
                let layout = GetKeyboardLayout(0) as usize;
                let open = ImmGetOpenStatus(context) != 0;
                let known = ImmGetConversionStatus(context, &mut conversion, &mut sentence) != 0;
                let conversion = known.then_some((conversion, sentence));
                (layout, Mode { open, conversion })
            }
        })
    }

    fn set_open(&self, open: bool) -> bool {
        // SAFETY: the context stays held through the call.
        self.with_focused_context(|context| unsafe { ImmSetOpenStatus(context, i32::from(open)) != 0 })
            .unwrap_or(false)
    }

    fn set_conversion(&self, conversion: u32, sentence: u32) -> bool {
        // SAFETY: a held context and flags read from this layout.
        self.with_focused_context(|context| unsafe {
            ImmSetConversionStatus(context, conversion, sentence) != 0
        })
        .unwrap_or(false)
    }
}

thread_local! {
    // Clone the reference before calling winit or IMM. Both can dispatch nested messages.
    static WINDOWS: RefCell<HashMap<HWND, Rc<Modes>>> = RefCell::default();
}

fn modes(hwnd: HWND) -> Option<Rc<Modes>> {
    WINDOWS.with_borrow(|windows| windows.get(&hwnd).cloned())
}

/// winit applies the association synchronously on the UI thread and still gates composition events.
pub(in crate::gui) fn set_allowed(window: &Window, allowed: bool) {
    let Some(hwnd) = super::veil::hwnd(window) else {
        return window.set_ime_allowed(allowed);
    };
    let modes = if let Some(modes) = modes(hwnd) {
        modes
    } else {
        let modes = Rc::new(Modes::default());
        // SAFETY: a live window on this thread. No data pointer. Removed on WM_NCDESTROY.
        if unsafe { SetWindowSubclass(hwnd, Some(window_proc), 0, 0) } == 0 {
            tracing::warn!(target: "ned_platform", "could not watch the window's IME mode");
        } else {
            WINDOWS.with_borrow_mut(|windows| windows.insert(hwnd, modes.clone()));
        }
        modes
    };
    modes.set_allowed(&Input(hwnd), allowed, || window.set_ime_allowed(allowed));
}

// The Japanese IME may reject ImmSetConversionStatus while processing a focus change. Let Windows
// finish selecting the input context before restoring it, including nested language notifications.
const RESUME: u32 = WM_APP + 2;

unsafe extern "system" fn window_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
    id: usize,
    _: usize,
) -> LRESULT {
    match msg {
        WM_INPUTLANGCHANGEREQUEST | WM_INPUTLANGCHANGE | WM_IME_SELECT | WM_IME_SETCONTEXT | WM_SETFOCUS => {
            if let Some(modes) = modes(hwnd) {
                if msg == WM_INPUTLANGCHANGEREQUEST {
                    modes.remember(&Input(hwnd));
                }
                modes.pause();
                // SAFETY: forward the original message, then post a window-local message without data.
                unsafe {
                    let result = DefSubclassProc(hwnd, msg, wparam, lparam);
                    if PostMessageW(hwnd, RESUME, 0, 0) == 0 {
                        modes.resume(&Input(hwnd));
                    }
                    return result;
                }
            }
        }
        WM_KILLFOCUS => {
            if let Some(modes) = modes(hwnd) {
                modes.pause();
            }
        }
        WM_IME_NOTIFY
            if matches!(
                wparam as u32,
                IMN_SETOPENSTATUS | IMN_SETCONVERSIONMODE | IMN_SETSENTENCEMODE
            ) =>
        {
            if let Some(modes) = modes(hwnd) {
                modes.remember(&Input(hwnd));
            }
        }
        RESUME => {
            if let Some(modes) = modes(hwnd) {
                modes.resume(&Input(hwnd));
            }
            return 0;
        }
        WM_NCDESTROY => {
            WINDOWS.with_borrow_mut(|windows| windows.remove(&hwnd));
            // SAFETY: remove this callback with the same window and ID used to install it.
            unsafe { RemoveWindowSubclass(hwnd, Some(window_proc), id) };
        }
        _ => {}
    }
    // SAFETY: continue the subclass chain with the arguments Windows supplied.
    unsafe { DefSubclassProc(hwnd, msg, wparam, lparam) }
}
