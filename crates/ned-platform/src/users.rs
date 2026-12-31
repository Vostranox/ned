// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! User and group lookups may query a daemon. Run them on the I/O pool, never on the core.

use std::sync::OnceLock;

use crate::fs::Owner;

static EVERYONE: OnceLock<&'static str> = OnceLock::new();

/// Offscreen renders use the first name given for every account in the process.
pub fn name_everyone(name: &'static str) {
    let _ = EVERYONE.set(name);
}

fn everyone() -> Option<String> {
    EVERYONE.get().map(|name| (*name).to_owned())
}

pub fn user_name(uid: u32) -> Option<String> {
    everyone().or_else(|| imp::user_name(uid))
}

pub fn owner_name(owner: &Owner) -> Option<String> {
    match owner {
        Owner::Unix { uid, .. } => user_name(*uid),
        Owner::Sid { user, .. } => account_name(user),
        Owner::Unknown => None,
    }
}

/// Returns the Windows account name without its domain.
pub fn account_name(sid: &str) -> Option<String> {
    everyone().or_else(|| imp::account_name(sid))
}

/// Local accounts share the `None` group. Its name is localized, so hide it by RID 513
/// under the machine's SID. A real domain's 513 (`Domain Users`) must stay visible.
#[cfg(any(windows, test))]
pub(crate) fn shown_group(group: &str, machine: Option<&str>) -> bool {
    machine.is_none_or(|m| group.strip_prefix(m) != Some("-513"))
}

pub fn group_name(gid: u32) -> Option<String> {
    everyone().or_else(|| imp::group_name(gid))
}

pub fn user_names() -> Vec<String> {
    names_in(std::path::Path::new("/etc/passwd"))
}

pub fn group_names() -> Vec<String> {
    names_in(std::path::Path::new("/etc/group"))
}

fn names_in(file: &std::path::Path) -> Vec<String> {
    if let Some(name) = everyone() {
        return vec![name];
    }
    std::fs::read_to_string(file)
        .map(|text| names(&text))
        .unwrap_or_default()
}

fn names(text: &str) -> Vec<String> {
    text.lines()
        .filter(|line| !line.starts_with('#'))
        .filter_map(|line| line.split(':').next())
        .filter(|name| !name.is_empty())
        .map(str::to_owned)
        .collect()
}

#[cfg(unix)]
#[allow(unsafe_code, reason = "getpwuid_r(3) and getgrgid_r(3)")]
mod imp {
    use std::ffi::CStr;

    const MAX_BUFFER: usize = 1 << 20;

    fn lookup<E>(
        call: impl Fn(*mut E, *mut libc::c_char, usize, *mut *mut E) -> libc::c_int,
        read: impl Fn(&E) -> *const libc::c_char,
    ) -> Option<Vec<u8>> {
        let mut size = 1024;
        loop {
            let mut entry = std::mem::MaybeUninit::<E>::uninit();
            let mut found = std::ptr::null_mut();
            let mut buf = vec![0_u8; size];
            let status = call(
                entry.as_mut_ptr(),
                buf.as_mut_ptr().cast(),
                buf.len(),
                &raw mut found,
            );
            if status == libc::ERANGE && size < MAX_BUFFER {
                size *= 2;
                continue;
            }
            if status != 0 || found.is_null() {
                return None;
            }
            // SAFETY: the call returned 0 with `found` set, so it filled `entry` whole, its strings
            // pointing into `buf`, which lives until the name is copied out below.
            let entry = unsafe { entry.assume_init_ref() };
            let name = read(entry);
            if name.is_null() {
                return None;
            }
            // SAFETY: a non-null field of a filled entry is a NUL-terminated string inside `buf`.
            let name = unsafe { CStr::from_ptr(name) };
            return Some(name.to_bytes().to_vec());
        }
    }

    pub(super) fn user_entry(
        uid: libc::uid_t,
        read: impl Fn(&libc::passwd) -> *const libc::c_char,
    ) -> Option<Vec<u8>> {
        lookup(
            // SAFETY: the pointers come from `lookup`: an entry and a buffer of `len` bytes, both valid for
            // writes during the call, and a result pointer.
            |entry, buf, len, found| unsafe { libc::getpwuid_r(uid, entry, buf, len, found) },
            read,
        )
    }

    pub(super) fn user_name(uid: u32) -> Option<String> {
        user_entry(uid, |entry| entry.pw_name.cast_const()).map(lossy)
    }

    pub(super) fn group_name(gid: u32) -> Option<String> {
        lookup(
            // SAFETY: as for `user_entry`, with a group entry.
            |entry, buf, len, found| unsafe { libc::getgrgid_r(gid, entry, buf, len, found) },
            |entry: &libc::group| entry.gr_name.cast_const(),
        )
        .map(lossy)
    }

    fn lossy(bytes: Vec<u8>) -> String {
        String::from_utf8_lossy(&bytes).into_owned()
    }

    pub(super) fn account_name(_sid: &str) -> Option<String> {
        None
    }
}

#[cfg(not(unix))]
mod imp {
    pub(super) fn user_name(_uid: u32) -> Option<String> {
        None
    }

    pub(super) fn group_name(_gid: u32) -> Option<String> {
        None
    }

    #[cfg(windows)]
    pub(super) fn account_name(sid: &str) -> Option<String> {
        crate::fs::windows::account_name(sid)
    }

    #[cfg(not(windows))]
    pub(super) fn account_name(_sid: &str) -> Option<String> {
        None
    }
}

#[test]
fn the_machines_none_group_is_no_group_and_a_domains_users_are() {
    let machine = Some("S-1-5-21-1-2-3");
    assert!(!shown_group("S-1-5-21-1-2-3-513", machine), "None");
    assert!(
        shown_group("S-1-5-21-7-8-9-513", machine),
        "a domain's Domain Users"
    );
    assert!(shown_group("S-1-5-21-1-2-3-5130", machine));
    assert!(shown_group("S-1-5-21-1-2-3-1001", machine));
    assert!(shown_group("S-1-5-21-1-2-3", machine));
    assert!(shown_group("S-1-5-32-544", machine), "Administrators");
    assert!(shown_group("S-1-5-21-1-2-3-513", None), "no domain known: shown");
}
