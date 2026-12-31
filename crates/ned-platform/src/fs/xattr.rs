// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

#![allow(
    unsafe_code,
    reason = "the attribute calls fill caller-sized buffers through raw pointers"
)]

use std::ffi::{CStr, CString};
use std::fs::File;
use std::io;
use std::os::fd::{AsRawFd as _, RawFd};

#[cfg(target_os = "linux")]
const MISSING: i32 = libc::ENODATA;
#[cfg(target_os = "macos")]
const MISSING: i32 = libc::ENOATTR;

#[cfg(target_os = "macos")]
pub(super) fn copied(name: &CStr) -> bool {
    /// `xattr_flags.h`: an attribute kept when a file is copied.
    const INTENT_COPY: u32 = 1;

    unsafe extern "C" {
        fn xattr_preserve_for_intent(name: *const libc::c_char, intent: u32) -> libc::c_int;
    }

    // SAFETY: `name` is NUL-terminated.
    unsafe { xattr_preserve_for_intent(name.as_ptr(), INTENT_COPY) != 0 }
}

/// Retry if the attribute grew between the size query and the read.
fn sized(fill: impl Fn(*mut u8, usize) -> isize) -> io::Result<Vec<u8>> {
    loop {
        let size = usize::try_from(fill(std::ptr::null_mut(), 0)).map_err(|_| io::Error::last_os_error())?;
        let mut buf = vec![0u8; size];
        if size == 0 {
            return Ok(buf);
        }
        match usize::try_from(fill(buf.as_mut_ptr(), buf.len())) {
            Ok(filled) => {
                buf.truncate(filled);
                return Ok(buf);
            }
            Err(_) if io::Error::last_os_error().raw_os_error() == Some(libc::ERANGE) => {}
            Err(_) => return Err(io::Error::last_os_error()),
        }
    }
}

fn list(fd: RawFd, buf: *mut u8, len: usize) -> isize {
    // SAFETY: `buf` is null with a length of 0, or writable for `len` bytes.
    #[cfg(target_os = "linux")]
    return unsafe { libc::flistxattr(fd, buf.cast(), len) };
    // SAFETY: as above.
    #[cfg(target_os = "macos")]
    return unsafe { libc::flistxattr(fd, buf.cast(), len, 0) };
}

fn get(fd: RawFd, name: &CStr, buf: *mut u8, len: usize) -> isize {
    // SAFETY: `name` is NUL-terminated; `buf` is null with a length of 0, or writable for `len` bytes.
    #[cfg(target_os = "linux")]
    return unsafe { libc::fgetxattr(fd, name.as_ptr(), buf.cast(), len) };
    // SAFETY: as above.
    #[cfg(target_os = "macos")]
    return unsafe { libc::fgetxattr(fd, name.as_ptr(), buf.cast(), len, 0, 0) };
}

pub(super) fn names(file: &File) -> io::Result<Vec<CString>> {
    let list = sized(|buf, len| list(file.as_raw_fd(), buf, len))?;
    Ok(list
        .split(|&b| b == 0)
        .filter(|name| !name.is_empty())
        .filter_map(|name| CString::new(name).ok())
        .collect())
}

pub(super) fn value(file: &File, name: &CStr) -> io::Result<Option<Vec<u8>>> {
    match sized(|buf, len| get(file.as_raw_fd(), name, buf, len)) {
        Ok(value) => Ok(Some(value)),
        Err(err) if err.raw_os_error() == Some(MISSING) => Ok(None),
        Err(err) => Err(err),
    }
}

pub(super) fn set(file: &File, name: &CStr, value: &[u8]) -> io::Result<()> {
    // SAFETY: `name` is NUL-terminated and `value` is readable for its whole length.
    #[cfg(target_os = "linux")]
    let result = unsafe {
        libc::fsetxattr(
            file.as_raw_fd(),
            name.as_ptr(),
            value.as_ptr().cast(),
            value.len(),
            0,
        )
    };
    // SAFETY: as above.
    #[cfg(target_os = "macos")]
    let result = unsafe {
        libc::fsetxattr(
            file.as_raw_fd(),
            name.as_ptr(),
            value.as_ptr().cast(),
            value.len(),
            0,
            0,
        )
    };
    if result != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

pub(super) fn remove(file: &File, name: &CStr) -> io::Result<()> {
    // SAFETY: `name` is NUL-terminated.
    #[cfg(target_os = "linux")]
    let result = unsafe { libc::fremovexattr(file.as_raw_fd(), name.as_ptr()) };
    // SAFETY: as above.
    #[cfg(target_os = "macos")]
    let result = unsafe { libc::fremovexattr(file.as_raw_fd(), name.as_ptr(), 0) };
    if result != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}
