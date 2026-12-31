// SPDX-License-Identifier: Apache-2.0
// Copyright (c) the herdr contributors (https://github.com/herdrdev/herdr), commit dec3156a6f795450d1b1b634f0a0d5cefd056ee3.
// Modifications Copyright (C) 2026 Vostranox: herdr's effect trampolines and clipboard policy recording into ned's Effects, with title, notification, progress, size, colour-scheme and XTVERSION callbacks added.

//! libghostty callbacks must never re-enter the parser, run Lua or unwind.

#![expect(
    unsafe_code,
    reason = "libghostty-vt callbacks; every block states its SAFETY"
)]

use std::ffi::c_void;
use std::{mem, ptr};

use ned_vt_sys as ffi;

use super::{CLIPBOARD_LIMIT, Effects, Notification, Progress, ProgressState, TITLE_LIMIT, sanitize};
use crate::backend::{ColorScheme, TermSize, VtError};
use crate::ghostty::{borrowed, check, ghostty_scheme, set_option};

pub(crate) struct CallbackState {
    pub(crate) effects: Effects,
    pub(crate) size: TermSize,
    pub(crate) color_scheme: Option<ColorScheme>,
    /// The XTVERSION reply. libghostty reads these bytes after the callback returns.
    pub(crate) xtversion: Box<str>,
}

/// Leave device attributes to libghostty and clipboard reads disabled.
///
/// # Safety
///
/// `state` must stay valid, and be accessed only through these callbacks while libghostty runs, for
/// as long as `terminal` lives.
pub(crate) unsafe fn install(
    terminal: ffi::GhosttyTerminal,
    state: ptr::NonNull<CallbackState>,
) -> Result<(), VtError> {
    use ffi::{
        GhosttyTerminalOption_GHOSTTY_TERMINAL_OPT_BELL as BELL,
        GhosttyTerminalOption_GHOSTTY_TERMINAL_OPT_CLIPBOARD_WRITE as CLIPBOARD_WRITE,
        GhosttyTerminalOption_GHOSTTY_TERMINAL_OPT_COLOR_SCHEME as COLOR_SCHEME,
        GhosttyTerminalOption_GHOSTTY_TERMINAL_OPT_DESKTOP_NOTIFICATION as NOTIFICATION,
        GhosttyTerminalOption_GHOSTTY_TERMINAL_OPT_PROGRESS_REPORT as PROGRESS,
        GhosttyTerminalOption_GHOSTTY_TERMINAL_OPT_PWD_CHANGED as PWD_CHANGED,
        GhosttyTerminalOption_GHOSTTY_TERMINAL_OPT_SIZE as SIZE,
        GhosttyTerminalOption_GHOSTTY_TERMINAL_OPT_TITLE_CHANGED as TITLE_CHANGED,
        GhosttyTerminalOption_GHOSTTY_TERMINAL_OPT_USERDATA as USERDATA,
        GhosttyTerminalOption_GHOSTTY_TERMINAL_OPT_WRITE_PTY as WRITE_PTY,
        GhosttyTerminalOption_GHOSTTY_TERMINAL_OPT_XTVERSION as XTVERSION,
    };
    let callbacks: [(ffi::GhosttyTerminalOption, *const c_void); 10] = [
        (WRITE_PTY, write_pty as *const c_void),
        (BELL, bell as *const c_void),
        (TITLE_CHANGED, title_changed as *const c_void),
        (PWD_CHANGED, pwd_changed as *const c_void),
        (CLIPBOARD_WRITE, clipboard_write as *const c_void),
        (NOTIFICATION, desktop_notification as *const c_void),
        (PROGRESS, progress_report as *const c_void),
        (SIZE, size as *const c_void),
        (COLOR_SCHEME, color_scheme as *const c_void),
        (XTVERSION, xtversion as *const c_void),
    ];
    // SAFETY: the caller keeps `state` alive for the terminal's lifetime; libghostty stores the
    // pointer and hands it back to the callbacks.
    check(unsafe { ffi::ghostty_terminal_set(terminal, USERDATA, state.as_ptr().cast()) })?;
    for (option, callback) in callbacks {
        // SAFETY: each option takes a function pointer of the callback type defined below for it.
        unsafe { set_option(terminal, option, callback) }?;
    }
    Ok(())
}

/// # Safety
///
/// `userdata` is the pointer [`install`] registered, and no Rust reference to the state is live: the
/// callbacks run inside a libghostty call made by the terminal that owns the state, which reaches it
/// only between such calls.
unsafe fn state<'a>(userdata: *mut c_void) -> Option<&'a mut CallbackState> {
    // SAFETY: as documented above.
    unsafe { userdata.cast::<CallbackState>().as_mut() }
}

unsafe extern "C" fn write_pty(_: ffi::GhosttyTerminal, userdata: *mut c_void, data: *const u8, len: usize) {
    // SAFETY: called by libghostty with the userdata `install` registered.
    let Some(state) = (unsafe { state(userdata) }) else {
        return;
    };
    // SAFETY: libghostty passes `len` readable bytes that live for the call.
    if let Some(bytes) = unsafe { borrowed(data, len) } {
        state.effects.replies.extend_from_slice(bytes);
    }
}

unsafe extern "C" fn bell(_: ffi::GhosttyTerminal, userdata: *mut c_void) {
    // SAFETY: called by libghostty with the userdata `install` registered.
    if let Some(state) = unsafe { state(userdata) } {
        state.effects.bells = state.effects.bells.saturating_add(1);
    }
}

unsafe extern "C" fn title_changed(terminal: ffi::GhosttyTerminal, userdata: *mut c_void) {
    // SAFETY: called by libghostty with the userdata `install` registered.
    let Some(state) = (unsafe { state(userdata) }) else {
        return;
    };
    // SAFETY: the terminal is live for the callback; the title string is borrowed until it returns.
    let title = unsafe { terminal_string(terminal, ffi::GhosttyTerminalData_GHOSTTY_TERMINAL_DATA_TITLE) };
    if let Some(title) = title {
        state.effects.title = Some(sanitize(&String::from_utf8_lossy(title), TITLE_LIMIT));
    }
}

unsafe extern "C" fn pwd_changed(terminal: ffi::GhosttyTerminal, userdata: *mut c_void) {
    // SAFETY: called by libghostty with the userdata `install` registered.
    let Some(state) = (unsafe { state(userdata) }) else {
        return;
    };
    // SAFETY: the terminal is live for the callback; the pwd string is borrowed until it returns.
    let pwd = unsafe { terminal_string(terminal, ffi::GhosttyTerminalData_GHOSTTY_TERMINAL_DATA_PWD) };
    if let Some(pwd) = pwd {
        state.effects.cwds.push(String::from_utf8_lossy(pwd).into_owned());
    }
}

/// # Safety
///
/// `terminal` is live; the bytes are valid until the terminal changes.
unsafe fn terminal_string<'a>(
    terminal: ffi::GhosttyTerminal,
    data: ffi::GhosttyTerminalData,
) -> Option<&'a [u8]> {
    let mut value = ffi::GhosttyString::default();
    // SAFETY: `data` is a string datum, and `value` is the GhosttyString it writes.
    let code = unsafe { ffi::ghostty_terminal_get(terminal, data, (&raw mut value).cast()) };
    check(code).ok()?;
    // SAFETY: libghostty returned `len` bytes at `ptr`, borrowed from the live terminal.
    unsafe { borrowed(value.ptr, value.len) }
}

unsafe extern "C" fn clipboard_write(
    _: ffi::GhosttyTerminal,
    userdata: *mut c_void,
    request: *const ffi::GhosttyClipboardWrite,
) {
    // SAFETY: libghostty passes a request that lives for the call; `size` is its leading field.
    let Some(request) = (unsafe { request.as_ref() }).filter(|r| r.size >= mem::size_of_val(*r)) else {
        return;
    };
    let Some(reply) = request.reply else {
        return;
    };
    // SAFETY: called by libghostty with the userdata `install` registered.
    let result = match unsafe { state(userdata) } {
        // SAFETY: the request and its contents are borrowed for the call.
        Some(state) => unsafe { capture_clipboard(state, request) },
        None => ffi::GhosttyClipboardWriteResult_GHOSTTY_CLIPBOARD_WRITE_RESULT_INVALID_DATA,
    };
    let response = ffi::GhosttyClipboardWriteReply {
        size: mem::size_of::<ffi::GhosttyClipboardWriteReply>(),
        result,
        remember: false,
    };
    // SAFETY: the reply function belongs to this live request and takes it back with the response.
    unsafe { reply(request, &raw const response) };
}

/// # Safety
///
/// `request` and the strings it points to are borrowed from a live callback.
unsafe fn capture_clipboard(
    state: &mut CallbackState,
    request: &ffi::GhosttyClipboardWrite,
) -> ffi::GhosttyClipboardWriteResult {
    use ffi::{
        GhosttyClipboardWriteResult_GHOSTTY_CLIPBOARD_WRITE_RESULT_INVALID_DATA as INVALID,
        GhosttyClipboardWriteResult_GHOSTTY_CLIPBOARD_WRITE_RESULT_SUCCESS as SUCCESS,
        GhosttyClipboardWriteResult_GHOSTTY_CLIPBOARD_WRITE_RESULT_UNSUPPORTED as UNSUPPORTED,
    };
    if request.location != ffi::GhosttyClipboardLocation_GHOSTTY_CLIPBOARD_LOCATION_STANDARD
        || request.contents_len != 1
    {
        return UNSUPPORTED;
    }
    // SAFETY: `contents` points to `contents_len` (one) live content.
    let Some(content) = (unsafe { request.contents.as_ref() }) else {
        return INVALID;
    };
    // SAFETY: the MIME and data strings are borrowed for the call.
    let (mime, data) = unsafe {
        (
            borrowed(content.mime.ptr, content.mime.len),
            borrowed(content.data.ptr, content.data.len),
        )
    };
    let plain_text = mime
        .and_then(|m| std::str::from_utf8(m).ok())
        .and_then(|m| m.split(';').next())
        .is_some_and(|m| m.trim().eq_ignore_ascii_case("text/plain"));
    if !plain_text {
        return UNSUPPORTED;
    }
    match data.map(std::str::from_utf8) {
        Some(Ok(text)) if !text.is_empty() && text.len() <= CLIPBOARD_LIMIT => {
            state.effects.clipboard.push(text.to_owned());
            SUCCESS
        }
        _ => INVALID,
    }
}

unsafe extern "C" fn desktop_notification(
    _: ffi::GhosttyTerminal,
    userdata: *mut c_void,
    notification: *const ffi::GhosttyTerminalDesktopNotification,
) {
    // SAFETY: called by libghostty with the userdata `install` registered.
    let Some(state) = (unsafe { state(userdata) }) else {
        return;
    };
    // SAFETY: libghostty passes a notification that lives for the call.
    let Some(notification) = (unsafe { notification.as_ref() }).filter(|n| n.size >= mem::size_of_val(*n))
    else {
        return;
    };
    // SAFETY: the title and body strings are borrowed for the call.
    let (title, body) = unsafe {
        (
            borrowed(notification.title.ptr, notification.title.len),
            borrowed(notification.body.ptr, notification.body.len),
        )
    };
    let text =
        |bytes: Option<&[u8]>, limit| sanitize(&String::from_utf8_lossy(bytes.unwrap_or_default()), limit);
    state.effects.notifications.push(Notification {
        title: text(title, TITLE_LIMIT),
        body: text(body, super::BODY_LIMIT),
    });
}

unsafe extern "C" fn progress_report(
    _: ffi::GhosttyTerminal,
    userdata: *mut c_void,
    report: *const ffi::GhosttyTerminalProgressReport,
) {
    // SAFETY: called by libghostty with the userdata `install` registered.
    let Some(state) = (unsafe { state(userdata) }) else {
        return;
    };
    // SAFETY: libghostty passes a report that lives for the call.
    let Some(report) = (unsafe { report.as_ref() }).filter(|r| r.size >= mem::size_of_val(*r)) else {
        return;
    };
    let state_of = match report.state {
        ffi::GhosttyTerminalProgressState_GHOSTTY_TERMINAL_PROGRESS_STATE_REMOVE => ProgressState::Remove,
        ffi::GhosttyTerminalProgressState_GHOSTTY_TERMINAL_PROGRESS_STATE_SET => ProgressState::Set,
        ffi::GhosttyTerminalProgressState_GHOSTTY_TERMINAL_PROGRESS_STATE_ERROR => ProgressState::Error,
        ffi::GhosttyTerminalProgressState_GHOSTTY_TERMINAL_PROGRESS_STATE_PAUSE => ProgressState::Pause,
        _ => ProgressState::Indeterminate,
    };
    state.effects.progress = Some(Progress {
        state: state_of,
        percent: u8::try_from(report.progress).ok().map(|p| p.min(100)),
    });
}

unsafe extern "C" fn size(
    _: ffi::GhosttyTerminal,
    userdata: *mut c_void,
    out: *mut ffi::GhosttySizeReportSize,
) -> bool {
    // SAFETY: called by libghostty with the userdata `install` registered.
    let Some(state) = (unsafe { state(userdata) }) else {
        return false;
    };
    let size = state.size;
    let report = ffi::GhosttySizeReportSize {
        rows: size.rows,
        columns: size.cols,
        cell_width: size.cell_width,
        cell_height: size.cell_height,
    };
    // SAFETY: `out` is libghostty's storage for one size, valid for the call.
    unsafe { out.as_mut() }.map(|out| *out = report).is_some()
}

unsafe extern "C" fn color_scheme(
    _: ffi::GhosttyTerminal,
    userdata: *mut c_void,
    out: *mut ffi::GhosttyColorScheme,
) -> bool {
    // SAFETY: called by libghostty with the userdata `install` registered.
    let Some(scheme) = (unsafe { state(userdata) }).and_then(|s| s.color_scheme) else {
        return false;
    };
    // SAFETY: `out` is libghostty's storage for one scheme, valid for the call.
    unsafe { out.as_mut() }
        .map(|out| *out = ghostty_scheme(scheme))
        .is_some()
}

unsafe extern "C" fn xtversion(_: ffi::GhosttyTerminal, userdata: *mut c_void) -> ffi::GhosttyString {
    // SAFETY: called by libghostty with the userdata `install` registered.
    match unsafe { state(userdata) } {
        Some(state) => ffi::GhosttyString {
            ptr: state.xtversion.as_ptr(),
            len: state.xtversion.len(),
        },
        None => ffi::GhosttyString::default(),
    }
}
