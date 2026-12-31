// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Pass the virtual keyboard's keymap to the Wayland compositor via `SCM_RIGHTS`.

use std::io;
use std::os::fd::{AsRawFd, BorrowedFd};
use std::os::unix::net::UnixStream;

#[cfg(target_os = "linux")]
#[allow(unsafe_code, reason = "memfd_create(2)")]
pub fn memfd(name: &str, bytes: &[u8]) -> io::Result<std::os::fd::OwnedFd> {
    use std::ffi::CString;
    use std::io::Write;
    use std::os::fd::{FromRawFd, OwnedFd};

    let name =
        CString::new(name).map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "a NUL in the name"))?;
    // SAFETY: memfd_create(2) reads the NUL-terminated name and returns a new descriptor or -1.
    let fd = unsafe { libc::memfd_create(name.as_ptr(), libc::MFD_CLOEXEC) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: the descriptor was just created, and nothing else owns it.
    let fd = unsafe { OwnedFd::from_raw_fd(fd) };
    let mut file = std::fs::File::from(fd);
    file.write_all(bytes)?;
    Ok(OwnedFd::from(file))
}

/// The macOS build needs this even though it has no Wayland virtual keyboard.
#[cfg(not(target_os = "linux"))]
pub fn memfd(name: &str, bytes: &[u8]) -> io::Result<std::os::fd::OwnedFd> {
    use std::io::Write;
    use std::sync::atomic::{AtomicU64, Ordering};

    static NEXT: AtomicU64 = AtomicU64::new(0);
    let unique = format!(
        "{name}-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    );
    let path = std::env::temp_dir().join(unique);
    let mut file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .open(&path)?;
    std::fs::remove_file(&path)?;
    file.write_all(bytes)?;
    Ok(std::os::fd::OwnedFd::from(file))
}

/// The receiver gets its own descriptor for the same file. A partial send is an error.
#[allow(unsafe_code, reason = "sendmsg(2) with SCM_RIGHTS")]
pub fn send_with_fd(socket: &UnixStream, message: &[u8], fd: BorrowedFd<'_>) -> io::Result<()> {
    // A control buffer for one descriptor, aligned for `cmsghdr`.
    let mut control = [0_u64; 4];
    let mut iov = libc::iovec {
        iov_base: message.as_ptr().cast_mut().cast(),
        iov_len: message.len(),
    };
    let fd_len = u32::try_from(std::mem::size_of::<libc::c_int>()).map_err(io::Error::other)?;
    // SAFETY: the header points at `iov` and `control`, both alive until sendmsg(2) returns. `control` is
    // aligned for `cmsghdr` and larger than CMSG_SPACE of one descriptor, which CMSG_FIRSTHDR, CMSG_LEN
    // and CMSG_DATA lay out inside it; sendmsg(2) only reads the message.
    let sent = unsafe {
        let mut header: libc::msghdr = std::mem::zeroed();
        header.msg_iov = &raw mut iov;
        header.msg_iovlen = 1;
        header.msg_control = control.as_mut_ptr().cast();
        header.msg_controllen = std::mem::size_of_val(&control) as _;
        let cmsg = libc::CMSG_FIRSTHDR(&raw const header);
        if cmsg.is_null() {
            return Err(io::Error::other("no room for the descriptor"));
        }
        (*cmsg).cmsg_level = libc::SOL_SOCKET;
        (*cmsg).cmsg_type = libc::SCM_RIGHTS;
        (*cmsg).cmsg_len = libc::CMSG_LEN(fd_len) as _;
        std::ptr::write_unaligned(libc::CMSG_DATA(cmsg).cast::<libc::c_int>(), fd.as_raw_fd());
        header.msg_controllen = libc::CMSG_SPACE(fd_len) as _;
        libc::sendmsg(socket.as_raw_fd(), &raw const header, 0)
    };
    match usize::try_from(sent) {
        Ok(n) if n == message.len() => Ok(()),
        Ok(_) => Err(io::Error::new(io::ErrorKind::WriteZero, "the message was cut")),
        Err(_) => Err(io::Error::last_os_error()),
    }
}
