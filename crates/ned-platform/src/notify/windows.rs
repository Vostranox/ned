// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Windows only shows toasts under a registered ID. Check each time so `ned --register`
//! takes effect without restarting ned. Critical reminders stay until dismissed.

#![allow(
    unsafe_code,
    reason = "the registry read and the process's application id have no safe wrapper"
)]

use std::ffi::OsStr;
use std::io;

use windows_sys::Win32::System::Registry::{HKEY_CURRENT_USER, RRF_RT_REG_SZ, RegGetValueW};
use windows_sys::Win32::UI::Shell::SetCurrentProcessExplicitAppUserModelID;

use super::{Note, Urgency};
use crate::ipc::windows::wide;
use crate::register::APP_USER_MODEL_ID;

fn registration_key() -> String {
    format!(r"Software\Classes\AppUserModelId\{APP_USER_MODEL_ID}")
}

pub(crate) fn registered() -> bool {
    let (key, value) = (
        wide(OsStr::new(&registration_key())),
        wide(OsStr::new("DisplayName")),
    );
    // SAFETY: the names are NUL-terminated; no data is asked for, only whether the value is there.
    let code = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            key.as_ptr(),
            value.as_ptr(),
            RRF_RT_REG_SZ,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        )
    };
    code == 0
}

pub(super) fn show(note: &Note) -> io::Result<()> {
    if !registered() {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "Run `ned --register` to enable Windows desktop notifications",
        ));
    }
    let urgency = match note.urgency {
        Urgency::Low => notify_rust::Urgency::Low,
        Urgency::Normal => notify_rust::Urgency::Normal,
        Urgency::Critical => notify_rust::Urgency::Critical,
    };
    notify_rust::Notification::new()
        .app_id(APP_USER_MODEL_ID)
        .appname(crate::PRODUCT_NAME)
        .summary(&note.summary)
        .body(&note.body)
        .urgency(urgency)
        .show()
        .map(drop)
        .map_err(|err| io::Error::other(err.to_string()))
}

pub(super) fn adopt_app_id() {
    if !registered() {
        return;
    }
    let id = wide(OsStr::new(APP_USER_MODEL_ID));
    // SAFETY: `id` is NUL-terminated; the call copies it. A failure leaves Windows' own grouping.
    let _ = unsafe { SetCurrentProcessExplicitAppUserModelID(id.as_ptr()) };
}
