// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Top-level windows on the calling thread's desktop.
#![allow(unsafe_code, reason = "EnumWindows and PostMessageW have no safe wrapper")]

use std::io;

use windows_sys::Win32::Foundation::{HWND, LPARAM};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GetWindowThreadProcessId, PostMessageW, WM_CLOSE,
};

pub(crate) fn for_process(pid: u32, mut visit: impl FnMut(HWND) -> io::Result<()>) -> io::Result<usize> {
    struct Search<'a> {
        pid: u32,
        visit: &'a mut dyn FnMut(HWND) -> io::Result<()>,
        count: usize,
        error: Option<io::Error>,
    }
    unsafe extern "system" fn each(window: HWND, search: LPARAM) -> i32 {
        // SAFETY: EnumWindows invokes this synchronously with the live Search passed below.
        let search = unsafe { &mut *(search as *mut Search<'_>) };
        let mut owner = 0;
        // SAFETY: the enumerated handle and writable process id are valid for this call.
        if unsafe { GetWindowThreadProcessId(window, &raw mut owner) } != 0 && owner == search.pid {
            search.count += 1;
            if let Err(err) = (search.visit)(window) {
                search.error = Some(err);
                return 0;
            }
        }
        1
    }
    let mut search = Search {
        pid,
        visit: &mut visit,
        count: 0,
        error: None,
    };
    // SAFETY: the callback uses search only during this enumeration.
    if unsafe { EnumWindows(Some(each), &raw mut search as LPARAM) } == 0 {
        return Err(search.error.unwrap_or_else(io::Error::last_os_error));
    }
    Ok(search.count)
}

pub(crate) fn post_close(window: HWND) -> io::Result<()> {
    // SAFETY: WM_CLOSE carries no pointers; a stale window handle fails.
    if unsafe { PostMessageW(window, WM_CLOSE, 0, 0) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}
