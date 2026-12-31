// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! The user's Run key starts the server in their session. A service would run in
//! session 0, where it cannot show windows.

use std::io;
use std::path::Path;

use super::FG_DAEMON;

pub const RUN_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";

pub const VALUE_NAME: &str = "ned";

/// A Windows path can contain spaces but never a double quote, so one pair of quotes suffices.
pub fn run_value(exe: &Path) -> String {
    format!("\"{}\" {FG_DAEMON}", exe.display())
}

#[cfg(windows)]
pub(super) fn install(gui: &Path) -> io::Result<()> {
    let wanted = run_value(gui);
    if registry::get()?.as_deref() == Some(wanted.as_str()) {
        return Ok(());
    }
    registry::set(&wanted)
}

#[cfg(windows)]
pub(super) fn remove() -> io::Result<()> {
    registry::delete()
}

#[cfg(windows)]
pub(super) fn enabled() -> io::Result<bool> {
    Ok(registry::get()?.is_some())
}

#[cfg(windows)]
#[allow(
    unsafe_code,
    reason = "the registry has no safe wrapper; the calls are confined here"
)]
mod registry {
    use std::ffi::{OsStr, OsString};
    use std::io;
    use std::os::windows::ffi::OsStringExt;

    use windows_sys::Win32::Foundation::ERROR_FILE_NOT_FOUND;
    use windows_sys::Win32::System::Registry::{
        HKEY_CURRENT_USER, REG_SZ, RRF_RT_REG_SZ, RegDeleteKeyValueW, RegGetValueW, RegSetKeyValueW,
    };

    use super::{RUN_KEY, VALUE_NAME};
    use crate::ipc::windows::wide;

    fn status(code: u32) -> io::Result<()> {
        match code {
            0 => Ok(()),
            code => Err(io::Error::from_raw_os_error(code.cast_signed())),
        }
    }

    pub(super) fn get() -> io::Result<Option<String>> {
        let (key, name) = (wide(OsStr::new(RUN_KEY)), wide(OsStr::new(VALUE_NAME)));
        let mut buffer = vec![0u16; 260];
        loop {
            let mut bytes = u32::try_from(buffer.len() * 2).unwrap_or(u32::MAX);
            // SAFETY: the names are NUL-terminated; `buffer` holds `bytes` bytes.
            let code = unsafe {
                RegGetValueW(
                    HKEY_CURRENT_USER,
                    key.as_ptr(),
                    name.as_ptr(),
                    RRF_RT_REG_SZ,
                    std::ptr::null_mut(),
                    buffer.as_mut_ptr().cast(),
                    &raw mut bytes,
                )
            };
            match code {
                0 => {
                    let units = (bytes as usize / 2).saturating_sub(1).min(buffer.len());
                    let text = OsString::from_wide(&buffer[..units]);
                    return Ok(Some(text.to_string_lossy().into_owned()));
                }
                ERROR_FILE_NOT_FOUND => return Ok(None),
                windows_sys::Win32::Foundation::ERROR_MORE_DATA => buffer.resize(bytes as usize / 2 + 1, 0),
                code => return status(code).map(|()| None),
            }
        }
    }

    pub(super) fn set(text: &str) -> io::Result<()> {
        let (key, name, data) = (
            wide(OsStr::new(RUN_KEY)),
            wide(OsStr::new(VALUE_NAME)),
            wide(OsStr::new(text)),
        );
        let bytes = u32::try_from(data.len() * 2).map_err(|_| io::Error::other("the value is too long"))?;
        // SAFETY: the names and the data are NUL-terminated; `bytes` is the data's size with its NUL.
        status(unsafe {
            RegSetKeyValueW(
                HKEY_CURRENT_USER,
                key.as_ptr(),
                name.as_ptr(),
                REG_SZ,
                data.as_ptr().cast(),
                bytes,
            )
        })
    }

    pub(super) fn delete() -> io::Result<()> {
        let (key, name) = (wide(OsStr::new(RUN_KEY)), wide(OsStr::new(VALUE_NAME)));
        // SAFETY: the names are NUL-terminated.
        match unsafe { RegDeleteKeyValueW(HKEY_CURRENT_USER, key.as_ptr(), name.as_ptr()) } {
            ERROR_FILE_NOT_FOUND => Ok(()),
            code => status(code),
        }
    }
}

#[cfg(not(windows))]
fn unsupported() -> io::Error {
    io::Error::new(io::ErrorKind::Unsupported, "the Run registry value is Windows's")
}

#[cfg(not(windows))]
pub(super) fn install(_gui: &Path) -> io::Result<()> {
    Err(unsupported())
}

#[cfg(not(windows))]
pub(super) fn remove() -> io::Result<()> {
    Err(unsupported())
}

#[cfg(not(windows))]
pub(super) fn enabled() -> io::Result<bool> {
    Err(unsupported())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_run_value_quotes_the_program_and_runs_the_server_in_the_foreground() {
        assert_eq!(
            run_value(Path::new(r"C:\Users\Me\Apps\ned 0.1\ned-editor.exe")),
            r#""C:\Users\Me\Apps\ned 0.1\ned-editor.exe" --fg-daemon"#
        );
        assert_eq!(RUN_KEY, r"Software\Microsoft\Windows\CurrentVersion\Run");
    }
}
