// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Replacement must preserve metadata except times and inode number.
//! On Linux the extended attributes include the access ACL and security label.

#![allow(
    unsafe_code,
    reason = "fchown, the file flags and macOS's access lists have no safe wrapper"
)]

use std::fs::File;
use std::io;
use std::os::fd::AsRawFd as _;
use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};

use super::{Reason, Strategy};

#[cfg(any(target_os = "linux", target_os = "macos"))]
type Attribute = (std::ffi::CString, Option<Vec<u8>>);

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct Kept {
    pub(super) uid: u32,
    pub(super) gid: u32,
    pub(super) mode: u32,
    /// The extended attributes by name. `None` is a value that cannot be read.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub(super) attributes: Vec<Attribute>,
    #[cfg(target_os = "macos")]
    pub(super) acl: Option<std::ffi::CString>,
    pub(super) flags: u32,
}

impl Kept {
    pub(super) fn of(file: &File) -> io::Result<Self> {
        let meta = file.metadata()?;
        Ok(Self {
            uid: meta.uid(),
            gid: meta.gid(),
            mode: meta.mode() & 0o7777,
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            attributes: attributes(file)?,
            #[cfg(target_os = "macos")]
            acl: acl::text(file),
            flags: flags(file, &meta),
        })
    }
}

pub(super) fn strategy(links: u64, file: &Kept, stage: &Kept) -> Strategy {
    let kept = |same: bool, reason| if same { None } else { Some(reason) };
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    let attributes =
        file.attributes == stage.attributes && file.attributes.iter().all(|(_, value)| value.is_some());
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    let attributes = true;
    #[cfg(target_os = "macos")]
    let attributes = attributes && file.acl == stage.acl;
    let lost = kept(links <= 1, Reason::Names)
        .or_else(|| kept((file.uid, file.gid) == (stage.uid, stage.gid), Reason::Owner))
        .or_else(|| kept(file.mode == stage.mode, Reason::Mode))
        .or_else(|| kept(attributes, Reason::Attributes))
        .or_else(|| kept(file.flags == stage.flags, Reason::Flags));
    lost.map_or(Strategy::Replace, Strategy::InPlace)
}

/// Best effort. The caller checks for lost metadata before replacing the file.
pub(super) fn copy(kept: &Kept, stage: &File) {
    let Ok(meta) = stage.metadata() else {
        return;
    };
    if (meta.uid(), meta.gid()) != (kept.uid, kept.gid) {
        // Changing the group alone may still be permitted.
        // SAFETY: `stage` is open.
        if unsafe { libc::fchown(stage.as_raw_fd(), kept.uid, kept.gid) } != 0 && meta.gid() != kept.gid {
            // SAFETY: as above; the owner stays.
            let _ = unsafe { libc::fchown(stage.as_raw_fd(), libc::uid_t::MAX, kept.gid) };
        }
    }
    // Set attributes before chmod can block them. ACLs can also alter the mode.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    copy_attributes(kept, stage);
    #[cfg(target_os = "macos")]
    acl::copy(kept.acl.as_deref(), stage);
    // Changing ownership can clear set-id bits.
    let _ = stage.set_permissions(std::fs::Permissions::from_mode(kept.mode));
    set_flags(stage, kept.flags);
}

/// Attributes macOS itself puts on every new file. They say nothing about the old one.
#[cfg(target_os = "macos")]
const SYSTEMS_OWN: [&std::ffi::CStr; 2] = [c"com.apple.provenance", c"com.apple.lastuseddate#PS"];

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn attributes(file: &File) -> io::Result<Vec<Attribute>> {
    use super::super::xattr;
    let names = match xattr::names(file) {
        Err(err) if matches!(err.raw_os_error(), Some(libc::ENOTSUP | libc::ENOSYS)) => Vec::new(),
        names => names?,
    };
    let mut attributes: Vec<Attribute> = names
        .into_iter()
        .filter(|name| {
            #[cfg(target_os = "macos")]
            return !SYSTEMS_OWN.contains(&name.as_c_str());
            #[cfg(not(target_os = "macos"))]
            {
                let _ = name;
                true
            }
        })
        .map(|name| {
            let value = xattr::value(file, &name).ok().flatten();
            (name, value)
        })
        .collect();
    attributes.sort();
    Ok(attributes)
}

/// The attributes the new file already has can come from its directory: a default access list, a label.
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn copy_attributes(kept: &Kept, stage: &File) {
    use super::super::xattr;
    let has = attributes(stage).unwrap_or_default();
    for (name, _) in &has {
        if !kept.attributes.iter().any(|(kept, _)| kept == name) {
            let _ = xattr::remove(stage, name);
        }
    }
    for attribute in &kept.attributes {
        if let (name, Some(value)) = attribute
            && !has.contains(attribute)
        {
            let _ = xattr::set(stage, name, value);
        }
    }
}

/// Ignore storage flags that can differ even for identical contents.
#[cfg(target_os = "linux")]
fn settable(flags: u32) -> u32 {
    // `linux/fs.h`: DIRTY, COMPRBLK, ENCRYPT, INDEX, IMAGIC, HUGE_FILE, EXTENT, VERITY, EA_INODE,
    // EOFBLOCKS, INLINE_DATA, RESERVED.
    const STORAGE: u32 = 0x100
        | 0x200
        | 0x800
        | 0x1000
        | 0x2000
        | 0x4_0000
        | 0x8_0000
        | 0x10_0000
        | 0x20_0000
        | 0x40_0000
        | 0x1000_0000
        | 0x8000_0000;
    flags & !STORAGE
}

#[cfg(target_os = "linux")]
fn inode_flags(file: &File) -> Option<u32> {
    let mut flags: libc::c_int = 0;
    // SAFETY: `file` is open. The call writes an int, whatever size its number encodes.
    let result = unsafe { libc::ioctl(file.as_raw_fd(), libc::FS_IOC_GETFLAGS, &raw mut flags) };
    (result == 0).then_some(flags.cast_unsigned())
}

#[cfg(target_os = "linux")]
fn flags(file: &File, _meta: &std::fs::Metadata) -> u32 {
    inode_flags(file).map_or(0, settable)
}

#[cfg(target_os = "linux")]
fn set_flags(stage: &File, flags: u32) {
    let Some(now) = inode_flags(stage) else {
        return;
    };
    let wanted = now & !settable(now) | flags & !LOCKS;
    if wanted != now {
        let wanted = wanted.cast_signed();
        // SAFETY: `stage` is open. The call reads an int.
        let _ = unsafe { libc::ioctl(stage.as_raw_fd(), libc::FS_IOC_SETFLAGS, &raw const wanted) };
    }
}

/// The flags that lock a file. A temporary file with one could be neither renamed nor removed.
#[cfg(target_os = "linux")]
const LOCKS: u32 = 0x10 | 0x20;
#[cfg(not(target_os = "linux"))]
const LOCKS: u32 = (libc::UF_IMMUTABLE | libc::UF_APPEND | libc::SF_IMMUTABLE | libc::SF_APPEND) as u32;

#[cfg(not(target_os = "linux"))]
fn flags(_file: &File, meta: &std::fs::Metadata) -> u32 {
    #[cfg(target_os = "dragonfly")]
    use std::os::dragonfly::fs::MetadataExt as _;
    #[cfg(target_os = "freebsd")]
    use std::os::freebsd::fs::MetadataExt as _;
    #[cfg(target_os = "macos")]
    use std::os::macos::fs::MetadataExt as _;
    #[cfg(target_os = "netbsd")]
    use std::os::netbsd::fs::MetadataExt as _;
    #[cfg(target_os = "openbsd")]
    use std::os::openbsd::fs::MetadataExt as _;
    meta.st_flags()
}

#[cfg(not(target_os = "linux"))]
fn set_flags(stage: &File, wanted: u32) {
    let wanted = wanted & !LOCKS;
    if stage.metadata().is_ok_and(|meta| flags(stage, &meta) != wanted) {
        // SAFETY: `stage` is open.
        let _ = unsafe { libc::fchflags(stage.as_raw_fd(), wanted.into()) };
    }
}

#[cfg(target_os = "macos")]
mod acl {
    use std::ffi::{CStr, CString, c_char, c_int, c_void};
    use std::fs::File;
    use std::os::fd::AsRawFd as _;
    use std::ptr::NonNull;

    /// `sys/acl.h`: the only kind macOS has.
    const ACL_TYPE_EXTENDED: c_int = 0x100;

    unsafe extern "C" {
        fn acl_get_fd_np(fd: c_int, kind: c_int) -> *mut c_void;
        fn acl_set_fd_np(fd: c_int, acl: *mut c_void, kind: c_int) -> c_int;
        fn acl_to_text(acl: *mut c_void, len: *mut libc::ssize_t) -> *mut c_char;
        fn acl_from_text(text: *const c_char) -> *mut c_void;
        fn acl_init(entries: c_int) -> *mut c_void;
        fn acl_free(object: *mut c_void) -> c_int;
    }

    struct Object(NonNull<c_void>);

    impl Object {
        fn new(raw: *mut c_void) -> Option<Self> {
            NonNull::new(raw).map(Self)
        }
    }

    impl Drop for Object {
        fn drop(&mut self) {
            // SAFETY: the pointer came from an acl call that allocates, and is freed once.
            unsafe { acl_free(self.0.as_ptr()) };
        }
    }

    pub(super) fn text(file: &File) -> Option<CString> {
        // SAFETY: `file` is open. A null answer means no access list.
        let acl = Object::new(unsafe { acl_get_fd_np(file.as_raw_fd(), ACL_TYPE_EXTENDED) })?;
        // SAFETY: `acl` is a live access list. The length may be left out.
        let text = Object::new(unsafe { acl_to_text(acl.0.as_ptr(), std::ptr::null_mut()) }.cast())?;
        // SAFETY: acl_to_text answers a NUL-terminated string.
        let text = unsafe { CStr::from_ptr(text.0.as_ptr().cast()) };
        // The first line is the format's version.
        (text.to_bytes().iter().filter(|&&b| b == b'\n').count() > 1).then(|| text.to_owned())
    }

    pub(super) fn copy(wanted: Option<&CStr>, file: &File) {
        if text(file).as_deref() == wanted {
            return;
        }
        // SAFETY: the text is NUL-terminated.
        let acl = Object::new(unsafe {
            match wanted {
                Some(text) => acl_from_text(text.as_ptr()),
                None => acl_init(0),
            }
        });
        if let Some(acl) = acl {
            // SAFETY: `file` is open and `acl` is a live access list.
            unsafe { acl_set_fd_np(file.as_raw_fd(), acl.0.as_ptr(), ACL_TYPE_EXTENDED) };
        }
    }
}
