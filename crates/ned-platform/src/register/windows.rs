// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

#![allow(
    unsafe_code,
    reason = "the registry, COM and the shell have no safe wrapper; the calls are confined here"
)]

use std::ffi::{OsStr, OsString, c_void};
use std::fs;
use std::io;
use std::os::windows::ffi::OsStringExt;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::path::{Path, PathBuf};
use std::ptr;

use windows_sys::Win32::Foundation::{ERROR_FILE_NOT_FOUND, ERROR_MORE_DATA, INVALID_HANDLE_VALUE, LPARAM};
use windows_sys::Win32::Storage::FileSystem::{CommitTransaction, CreateTransaction};
use windows_sys::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx, CoTaskMemFree,
    CoUninitialize,
};
use windows_sys::Win32::System::Registry::{
    HKEY, HKEY_CURRENT_USER, KEY_READ, KEY_WRITE, REG_EXPAND_SZ, REG_NONE, REG_OPTION_NON_VOLATILE, REG_SZ,
    RRF_NOEXPAND, RRF_RT_ANY, RegCloseKey, RegCreateKeyExW, RegCreateKeyTransactedW, RegDeleteKeyTransactedW,
    RegDeleteTreeW, RegDeleteValueW, RegGetValueW, RegOpenKeyExW, RegOpenKeyTransactedW, RegQueryInfoKeyW,
    RegSetValueExW,
};
use windows_sys::Win32::UI::Shell::{
    FOLDERID_Programs, KF_FLAG_DEFAULT, SHCNE_ASSOCCHANGED, SHCNF_IDLIST, SHChangeNotify,
    SHGetKnownFolderPath, ShellLink,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    HWND_BROADCAST, SMTO_ABORTIFHUNG, SendMessageTimeoutW, WM_SETTINGCHANGE,
};
use windows_sys::core::{GUID, HRESULT};

use super::{
    APP_USER_MODEL_ID, Data, Hive, Plan, RECORD, Scope, client, erase_registration, missing_record,
    shortcut_name, write,
};
use crate::fs::ops::move_new;
use crate::ipc::windows::wide;

const SHORTCUT_VALUE: &str = "Shortcut";

/// Hash the whole shortcut so edits to its properties also prevent replacement.
fn contents(link: &Path) -> io::Result<Data> {
    Ok(Data::Text(format!(
        "{:032x}",
        xxhash_rust::xxh3::xxh3_128(&fs::read(link)?)
    )))
}

#[derive(Clone)]
struct Shortcut {
    path: PathBuf,
    fingerprint: Data,
}

fn recorded_shortcut(hive: &dyn Hive) -> io::Result<Option<Shortcut>> {
    let Some(Data::Text(path)) = hive.get(RECORD, SHORTCUT_VALUE)? else {
        return Ok(None);
    };
    let path = PathBuf::from(path);
    if !crate::fs::if_present(fs::symlink_metadata(&path))?.is_some_and(|m| m.is_file()) {
        return Ok(None);
    }
    let fingerprint = contents(&path)?;
    Ok(
        (hive.get(RECORD, "ShortcutContents")? == Some(fingerprint.clone()))
            .then_some(Shortcut { path, fingerprint }),
    )
}

fn same_file(a: &Path, b: &Path) -> bool {
    a.as_os_str().eq_ignore_ascii_case(b.as_os_str())
}

pub(super) fn register(plan: &Plan, scope: &Scope) -> io::Result<PathBuf> {
    let _guard = enter_registration(scope)?;
    let mut hive = UserHive::begin(scope)?;
    client(&hive)?;
    let programs = super::start_menu(scope).ok_or_else(|| io::Error::other("no Start menu folder"))?;
    let shortcut = programs.join(shortcut_name());
    let recorded = recorded_shortcut(&hive)?;
    let ours = recorded
        .as_ref()
        .is_some_and(|link| same_file(&link.path, &shortcut));
    if !ours && crate::fs::if_present(fs::symlink_metadata(&shortcut))?.is_some() {
        return Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            format!(
                "{} is not a shortcut this editor made, so nothing was registered; move it away and try again",
                crate::path::shown(&shortcut)
            ),
        ));
    }
    fs::create_dir_all(&programs)?;
    let dir = crate::fs::atomic::temp_path(&programs, &shortcut)?;
    fs::create_dir(&dir)?;
    let staged = dir.join(shortcut_name());
    let installed = (|| -> io::Result<_> {
        shortcut::write(&staged, &plan.gui)?;
        let new = Shortcut {
            path: shortcut.clone(),
            fingerprint: contents(&staged)?,
        };
        let changed = write(&mut hive, plan)?;
        hive.set(RECORD, "ShortcutContents", &new.fingerprint)?;
        hive.set(
            RECORD,
            SHORTCUT_VALUE,
            &Data::Text(shortcut.to_string_lossy().into_owned()),
        )?;
        publish_shortcut(
            scope,
            hive,
            recorded.as_ref(),
            Some((&staged, &new)),
            UserHive::commit,
        )?;
        Ok(changed)
    })();
    let _ = fs::remove_dir_all(dir);
    let changed = installed?;
    if *scope == Scope::User {
        announce(changed.path);
    }
    Ok(shortcut)
}

/// Read only. Entering a registration would repair an interrupted shortcut move.
pub(super) fn preview_unregister(_cli: &Path, scope: &Scope) -> io::Result<Vec<String>> {
    super::guard(scope)?;
    let hive = UserHive::of(scope);
    client(&hive)?.ok_or_else(missing_record)?;
    let shortcut = recorded_shortcut(&hive)?;
    super::describe_removal(&hive, shortcut.as_ref().map(|link| link.path.as_path()))
}

pub(super) fn unregister(_plan: &Plan, scope: &Scope) -> io::Result<()> {
    let _guard = enter_registration(scope)?;
    let mut hive = UserHive::begin(scope)?;
    client(&hive)?.ok_or_else(missing_record)?;
    let recorded = recorded_shortcut(&hive)?;
    let changed = erase_registration(&mut hive, recorded.is_some())?;
    publish_shortcut(scope, hive, recorded.as_ref(), None, UserHive::commit)?;
    if *scope == Scope::User {
        announce(changed.path);
    }
    Ok(())
}

/// Verify after the move in case the shortcut changed since preflight.
fn claim(link: &Shortcut, backup: &Path) -> io::Result<()> {
    move_new(&link.path, backup)?;
    let valid = (|| {
        if fs::symlink_metadata(backup)?.is_file() && contents(backup)? == link.fingerprint {
            Ok(())
        } else {
            Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                "Start menu shortcut changed",
            ))
        }
    })();
    if let Err(err) = valid {
        restore(backup, &link.path)?;
        return Err(err);
    }
    Ok(())
}

fn restore(backup: &Path, link: &Path) -> io::Result<()> {
    move_new(backup, link).map_err(|err| {
        io::Error::new(
            err.kind(),
            format!(
                "The original shortcut is at {} because restoring it failed: {err}",
                backup.display()
            ),
        )
    })
}

/// Registry rollback cannot undo a rename. Journal both paths before moving the shortcut
/// and commit the cleanup decision with registration. Keep this separate from RECORD so
/// a crash on first install leaves no apparent registration.
const PUBLICATION: &str = r"Software\ned.shortcut";
const INTENT: &str = "Publication";

/// Only a later invocation may recover a publication. A named kernel object
/// disappears automatically if the publishing process exits.
fn enter_registration(scope: &Scope) -> io::Result<OwnedHandle> {
    let sid = crate::ipc::windows::current_sid().ok_or(io::ErrorKind::PermissionDenied)?;
    let key = UserHive::of(scope).prefix.to_ascii_lowercase();
    let id = xxhash_rust::xxh3::xxh3_64(key.as_bytes());
    let name = format!(r"Global\ned.register.{sid}.{id:x}");
    let guard = crate::ipc::windows::try_named_lock(OsStr::new(&name))?;
    recover_shortcut(scope)?;
    Ok(guard)
}

struct LinkMove {
    link: Shortcut,
    private: PathBuf,
    id: crate::fs::FileId,
}

impl LinkMove {
    fn prepare(link: &Shortcut, private: PathBuf, current: &Path) -> io::Result<Self> {
        let id = crate::fs::local::path_id(current)?.ok_or(io::ErrorKind::Unsupported)?;
        Ok(Self {
            link: link.clone(),
            private,
            id,
        })
    }

    fn encoded(&self) -> io::Result<String> {
        let Data::Text(hash) = &self.link.fingerprint else {
            return Err(missing_record());
        };
        // These separators cannot occur in Windows filenames.
        let public = self.link.path.to_str().ok_or(io::ErrorKind::InvalidInput)?;
        let private = self.private.to_str().ok_or(io::ErrorKind::InvalidInput)?;
        Ok(format!(
            "{}\t{}\t{hash}\t{public}\t{private}",
            self.id.dev, self.id.ino
        ))
    }

    fn decode(row: &str) -> io::Result<Option<Self>> {
        if row.is_empty() {
            return Ok(None);
        }
        let mut fields = row.split('\t');
        let mut number = || {
            fields
                .next()
                .and_then(|n| n.parse().ok())
                .ok_or_else(missing_record)
        };
        let id = crate::fs::FileId {
            dev: number()?,
            ino: number()?,
        };
        let hash = fields.next().ok_or_else(missing_record)?;
        let path = PathBuf::from(fields.next().ok_or_else(missing_record)?);
        let private = PathBuf::from(fields.next().ok_or_else(missing_record)?);
        if fields.next().is_some() || hash.len() != 32 || !path.is_absolute() || !private.is_absolute() {
            return Err(missing_record());
        }
        Ok(Some(Self {
            link: Shortcut {
                path,
                fingerprint: Data::Text(hash.into()),
            },
            private,
            id,
        }))
    }

    fn matches(&self, path: &Path) -> io::Result<bool> {
        Ok(
            crate::fs::if_present(fs::symlink_metadata(path))?.is_some_and(|m| m.is_file())
                && crate::fs::local::path_id(path)? == Some(self.id)
                && contents(path)? == self.link.fingerprint,
        )
    }
}

fn recover_shortcut(scope: &Scope) -> io::Result<()> {
    let hive = UserHive::of(scope);
    let Some(data) = hive.get(PUBLICATION, INTENT)? else {
        return Ok(());
    };
    let Data::Text(text) = data else {
        return Err(missing_record());
    };
    let mut rows = text.split('\n');
    let committed = match rows.next() {
        Some("committed") => true,
        Some("pending") => false,
        _ => return Err(missing_record()),
    };
    let old = LinkMove::decode(rows.next().ok_or_else(missing_record)?)?;
    let new = LinkMove::decode(rows.next().ok_or_else(missing_record)?)?;
    if rows.next().is_some() {
        return Err(missing_record());
    }
    if let Some(new) = new {
        // If staging still exists, publication never took this name. A changed
        // public shortcut is someone else's and must also stay where it is.
        if !committed
            && crate::fs::if_present(fs::symlink_metadata(&new.private))?.is_none()
            && new.matches(&new.link.path)?
        {
            claim(&new.link, &new.private)?;
        }
        if new.matches(&new.private)? {
            fs::remove_file(&new.private)?;
        }
        if let Some(dir) = new.private.parent() {
            let _ = fs::remove_dir(dir);
        }
    }
    if let Some(old) = old
        && crate::fs::if_present(fs::symlink_metadata(&old.private))?.is_some()
    {
        if !old.matches(&old.private)? {
            return Err(io::Error::other(format!(
                "Shortcut changed at {}",
                old.private.display()
            )));
        }
        if committed {
            fs::remove_file(&old.private)?;
        } else {
            restore(&old.private, &old.link.path)?;
        }
    }
    let mut cleanup = UserHive::begin(scope)?;
    cleanup.delete_value(PUBLICATION, INTENT)?;
    if cleanup.is_empty(PUBLICATION)? == Some(true) {
        cleanup.delete_tree(PUBLICATION)?;
    }
    cleanup.commit()
}

fn publish_shortcut(
    scope: &Scope,
    mut hive: UserHive,
    old: Option<&Shortcut>,
    new: Option<(&Path, &Shortcut)>,
    commit: impl FnOnce(&UserHive) -> io::Result<()>,
) -> io::Result<()> {
    if old.is_none() && new.is_none() {
        return commit(&hive);
    }
    let previous = old
        .map(|link| {
            let parent = crate::fs::atomic::parent_of(&link.path)?;
            let private = crate::fs::atomic::temp_path(&parent, &link.path)?;
            LinkMove::prepare(link, private, &link.path)
        })
        .transpose()?;
    let next = new
        .map(|(staged, link)| LinkMove::prepare(link, staged.to_owned(), staged))
        .transpose()?;
    let row = |item: &Option<LinkMove>| {
        item.as_ref()
            .map(LinkMove::encoded)
            .transpose()
            .map(Option::unwrap_or_default)
    };
    let intent = format!("{}\n{}", row(&previous)?, row(&next)?);
    UserHive::of(scope).set(PUBLICATION, INTENT, &Data::Text(format!("pending\n{intent}")))?;
    let result = (|| {
        hive.set(PUBLICATION, INTENT, &Data::Text(format!("committed\n{intent}")))?;
        if let Some(old) = previous {
            claim(&old.link, &old.private)?;
        }
        if let Some(new) = next {
            move_new(&new.private, &new.link.path)?;
        }
        commit(&hive)
    })();
    drop(hive);
    recover_shortcut(scope)?;
    result
}

pub(super) fn start_menu() -> Option<PathBuf> {
    let mut path: *mut u16 = ptr::null_mut();
    // SAFETY: the out pointer is valid; the string the call returns is freed with CoTaskMemFree once.
    let hr = unsafe {
        SHGetKnownFolderPath(
            &FOLDERID_Programs,
            KF_FLAG_DEFAULT.cast_unsigned(),
            ptr::null_mut(),
            &raw mut path,
        )
    };
    let found = (hr >= 0 && !path.is_null()).then(|| {
        // SAFETY: a NUL-terminated string the call allocated.
        let len = (0..).take_while(|&i| unsafe { *path.add(i) } != 0).count();
        // SAFETY: `len` units precede the NUL.
        PathBuf::from(OsString::from_wide(unsafe {
            std::slice::from_raw_parts(path, len)
        }))
    });
    // SAFETY: allocated by the call (null is allowed).
    unsafe { CoTaskMemFree(path.cast()) };
    found
}

fn announce(path: bool) {
    // SAFETY: no items are passed with SHCNE_ASSOCCHANGED.
    unsafe {
        SHChangeNotify(
            SHCNE_ASSOCCHANGED.cast_signed(),
            SHCNF_IDLIST,
            ptr::null(),
            ptr::null(),
        )
    };
    if path {
        let environment = wide(OsStr::new("Environment"));
        let mut result = 0usize;
        // SAFETY: the string outlives the call, which copies it to each window.
        unsafe {
            SendMessageTimeoutW(
                HWND_BROADCAST,
                WM_SETTINGCHANGE,
                0,
                environment.as_ptr() as LPARAM,
                SMTO_ABORTIFHUNG,
                1000,
                &raw mut result,
            )
        };
    }
}

fn status(code: u32) -> io::Result<()> {
    match code {
        0 => Ok(()),
        code => Err(io::Error::from_raw_os_error(code.cast_signed())),
    }
}

struct UserHive {
    prefix: String,
    transaction: Option<OwnedHandle>,
}

impl UserHive {
    fn of(scope: &Scope) -> UserHive {
        let prefix = match scope {
            Scope::User => String::new(),
            Scope::Scratch { key, .. } => format!("{}\\", key.trim_end_matches('\\')),
        };
        UserHive {
            prefix,
            transaction: None,
        }
    }

    /// Keep ownership checks and writes in one transaction so conflicting writers can't both commit.
    /// Closing the handle without committing rolls back all registry changes.
    fn begin(scope: &Scope) -> io::Result<Self> {
        // SAFETY: all optional parameters are null and the options request the defaults.
        let tx = unsafe { CreateTransaction(ptr::null_mut(), ptr::null_mut(), 0, 0, 0, 0, ptr::null()) };
        if tx == INVALID_HANDLE_VALUE {
            return Err(io::Error::last_os_error());
        }
        let mut hive = Self::of(scope);
        // SAFETY: the new transaction handle is owned here alone.
        hive.transaction = Some(unsafe { OwnedHandle::from_raw_handle(tx) });
        Ok(hive)
    }

    fn commit(&self) -> io::Result<()> {
        let tx = self.transaction.as_ref().ok_or(io::ErrorKind::InvalidInput)?;
        // SAFETY: all transacted key handles have been closed. The transaction is still live.
        if unsafe { CommitTransaction(tx.as_raw_handle()) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    fn open(&self, key: &str, access: u32) -> io::Result<Option<Key>> {
        let path = self.path(key);
        let mut handle = ptr::null_mut();
        // SAFETY: the path is terminated, the transaction if present is live and the output is valid.
        let code = unsafe {
            match &self.transaction {
                Some(tx) => RegOpenKeyTransactedW(
                    HKEY_CURRENT_USER,
                    path.as_ptr(),
                    0,
                    access,
                    &raw mut handle,
                    tx.as_raw_handle(),
                    ptr::null(),
                ),
                None => RegOpenKeyExW(HKEY_CURRENT_USER, path.as_ptr(), 0, access, &raw mut handle),
            }
        };
        if code == ERROR_FILE_NOT_FOUND {
            return Ok(None);
        }
        status(code)?;
        Ok(Some(Key(handle)))
    }

    fn path(&self, key: &str) -> Vec<u16> {
        wide(OsStr::new(&format!("{}{key}", self.prefix)))
    }
}

struct Key(HKEY);

impl Drop for Key {
    fn drop(&mut self) {
        // SAFETY: opened by this module, closed once.
        unsafe { RegCloseKey(self.0) };
    }
}

impl Hive for UserHive {
    fn set(&mut self, key: &str, name: &str, data: &Data) -> io::Result<()> {
        let path = self.path(key);
        let mut handle: HKEY = ptr::null_mut();
        // SAFETY: the path is NUL-terminated; the out pointer is valid.
        status(unsafe {
            match &self.transaction {
                Some(tx) => RegCreateKeyTransactedW(
                    HKEY_CURRENT_USER,
                    path.as_ptr(),
                    0,
                    ptr::null(),
                    REG_OPTION_NON_VOLATILE,
                    KEY_WRITE,
                    ptr::null(),
                    &raw mut handle,
                    ptr::null_mut(),
                    tx.as_raw_handle(),
                    ptr::null(),
                ),
                None => RegCreateKeyExW(
                    HKEY_CURRENT_USER,
                    path.as_ptr(),
                    0,
                    ptr::null(),
                    REG_OPTION_NON_VOLATILE,
                    KEY_WRITE,
                    ptr::null(),
                    &raw mut handle,
                    ptr::null_mut(),
                ),
            }
        })?;
        let handle = Key(handle);
        let name = wide(OsStr::new(name));
        let (kind, bytes) = match data {
            Data::Text(text) => (REG_SZ, wide(OsStr::new(text))),
            Data::Expand(text) => (REG_EXPAND_SZ, wide(OsStr::new(text))),
            Data::Empty => (REG_NONE, Vec::new()),
        };
        let len = u32::try_from(bytes.len() * 2).map_err(|_| io::Error::other("the value is too long"))?;
        // SAFETY: the key is open; the name is NUL-terminated; `bytes` holds `len` bytes.
        status(unsafe {
            RegSetValueExW(
                handle.0,
                name.as_ptr(),
                0,
                kind,
                if bytes.is_empty() {
                    ptr::null()
                } else {
                    bytes.as_ptr().cast()
                },
                len,
            )
        })
    }

    fn get(&self, key: &str, name: &str) -> io::Result<Option<Data>> {
        let Some(handle) = self.open(key, KEY_READ)? else {
            return Ok(None);
        };
        let name = wide(OsStr::new(name));
        let mut buffer = vec![0u16; 512];
        loop {
            let mut kind = 0u32;
            let mut bytes = u32::try_from(buffer.len() * 2).unwrap_or(u32::MAX);
            // SAFETY: the names are NUL-terminated; `buffer` holds `bytes` bytes.
            let code = unsafe {
                RegGetValueW(
                    handle.0,
                    ptr::null(),
                    name.as_ptr(),
                    RRF_RT_ANY | RRF_NOEXPAND,
                    &raw mut kind,
                    buffer.as_mut_ptr().cast(),
                    &raw mut bytes,
                )
            };
            match code {
                0 => {
                    let units = (bytes as usize / 2).min(buffer.len());
                    let text = buffer[..units].strip_suffix(&[0]).unwrap_or(&buffer[..units]);
                    let text = OsString::from_wide(text).to_string_lossy().into_owned();
                    return Ok(Some(match kind {
                        REG_SZ => Data::Text(text),
                        REG_EXPAND_SZ => Data::Expand(text),
                        REG_NONE if bytes == 0 => Data::Empty,
                        _ => {
                            return Err(io::Error::new(
                                io::ErrorKind::InvalidData,
                                "unexpected registry value type",
                            ));
                        }
                    }));
                }
                ERROR_FILE_NOT_FOUND => return Ok(None),
                ERROR_MORE_DATA => buffer.resize(bytes as usize / 2 + 1, 0),
                code => return status(code).map(|()| None),
            }
        }
    }

    fn delete_value(&mut self, key: &str, name: &str) -> io::Result<()> {
        let Some(handle) = self.open(key, KEY_WRITE)? else {
            return Ok(());
        };
        let name = wide(OsStr::new(name));
        // SAFETY: the name is terminated and the key is open for writing.
        match unsafe { RegDeleteValueW(handle.0, name.as_ptr()) } {
            ERROR_FILE_NOT_FOUND => Ok(()),
            code => status(code),
        }
    }

    fn delete_tree(&mut self, key: &str) -> io::Result<()> {
        let path = self.path(key);
        // Production prunes only an empty key. Only scratch teardown removes a whole tree.
        // SAFETY: the subkey is NUL-terminated and any transaction handle is live.
        let code = unsafe {
            match &self.transaction {
                Some(tx) => RegDeleteKeyTransactedW(
                    HKEY_CURRENT_USER,
                    path.as_ptr(),
                    0,
                    0,
                    tx.as_raw_handle(),
                    ptr::null(),
                ),
                None => RegDeleteTreeW(HKEY_CURRENT_USER, path.as_ptr()),
            }
        };
        match code {
            ERROR_FILE_NOT_FOUND => Ok(()),
            code => status(code),
        }
    }

    fn is_empty(&self, key: &str) -> io::Result<Option<bool>> {
        let Some(handle) = self.open(key, KEY_READ)? else {
            return Ok(None);
        };
        let (mut keys, mut values) = (0u32, 0u32);
        // SAFETY: the key is open; only the two counts are asked for.
        status(unsafe {
            RegQueryInfoKeyW(
                handle.0,
                ptr::null_mut(),
                ptr::null_mut(),
                ptr::null(),
                &raw mut keys,
                ptr::null_mut(),
                ptr::null_mut(),
                &raw mut values,
                ptr::null_mut(),
                ptr::null_mut(),
                ptr::null_mut(),
                ptr::null_mut(),
            )
        })?;
        Ok(Some(keys == 0 && values == 0))
    }
}

/// windows-sys lacks COM interfaces. Vtable slots must match `shobjidl.h`, `objidl.h`
/// and `propsys.h`.
mod shortcut {
    use super::*;

    const IID_SHELL_LINK: GUID = GUID::from_u128(0x000214f9_0000_0000_c000_000000000046);
    const IID_PERSIST_FILE: GUID = GUID::from_u128(0x0000010b_0000_0000_c000_000000000046);
    const IID_PROPERTY_STORE: GUID = GUID::from_u128(0x886d8eeb_8cf2_4446_8d02_cdba1dbdcf99);
    /// `PKEY_AppUserModel_ID` uses property ID 5.
    const APP_USER_MODEL: GUID = GUID::from_u128(0x9f4c2855_9f79_4b39_a8d0_e1d42de1d5f3);
    const VT_LPWSTR: u16 = 31;

    const QUERY_INTERFACE: usize = 0;
    const RELEASE: usize = 2;
    const SET_DESCRIPTION: usize = 7;
    const SET_WORKING_DIRECTORY: usize = 9;
    const SET_ICON_LOCATION: usize = 17;
    const SET_PATH: usize = 20;
    const SAVE: usize = 6;
    const SET_VALUE: usize = 6;
    const COMMIT: usize = 7;

    #[repr(C)]
    struct PropertyKey {
        fmtid: GUID,
        pid: u32,
    }

    /// A `PROPVARIANT` holding a wide string (the union's pointer member; 24 bytes on 64-bit Windows).
    #[repr(C)]
    struct PropVariant {
        vt: u16,
        reserved: [u16; 3],
        text: *const u16,
        padding: usize,
    }

    struct Object(*mut c_void);

    impl Object {
        /// SAFETY (callers): `F` is the slot's signature.
        unsafe fn slot<F: Copy>(&self, index: usize) -> F {
            // SAFETY: a COM object starts with its vtable pointer; the index is within the interface.
            unsafe {
                let vtable = *self.0.cast::<*const *const c_void>();
                std::mem::transmute_copy(&*vtable.add(index))
            }
        }

        fn query(&self, iid: &GUID) -> io::Result<Object> {
            let mut out = ptr::null_mut();
            // SAFETY: QueryInterface's signature.
            let query: unsafe extern "system" fn(*mut c_void, *const GUID, *mut *mut c_void) -> HRESULT =
                unsafe { self.slot(QUERY_INTERFACE) };
            // SAFETY: a live object; the out pointer is valid.
            check(unsafe { query(self.0, iid, &raw mut out) })?;
            Ok(Object(out))
        }

        fn call_text(&self, index: usize, text: &OsStr) -> io::Result<()> {
            let text = wide(text);
            // SAFETY: the slots passed take one LPCWSTR.
            let call: unsafe extern "system" fn(*mut c_void, *const u16) -> HRESULT =
                unsafe { self.slot(index) };
            // SAFETY: a live object; the string outlives the call.
            check(unsafe { call(self.0, text.as_ptr()) })
        }
    }

    impl Drop for Object {
        fn drop(&mut self) {
            // SAFETY: Release's signature; the object holds one reference.
            unsafe {
                let release: unsafe extern "system" fn(*mut c_void) -> u32 = self.slot(RELEASE);
                release(self.0);
            }
        }
    }

    fn check(hr: HRESULT) -> io::Result<()> {
        if hr >= 0 {
            Ok(())
        } else {
            Err(io::Error::from_raw_os_error(hr))
        }
    }

    struct Apartment(bool);

    impl Drop for Apartment {
        fn drop(&mut self) {
            if self.0 {
                // SAFETY: balances the successful CoInitializeEx.
                unsafe { CoUninitialize() };
            }
        }
    }

    pub(super) fn write(link: &Path, target: &Path) -> io::Result<()> {
        // SAFETY: plain call; S_FALSE (already initialized) also needs its CoUninitialize.
        let hr = unsafe { CoInitializeEx(ptr::null(), COINIT_APARTMENTTHREADED.cast_unsigned()) };
        let _apartment = Apartment(hr >= 0);
        let mut raw = ptr::null_mut();
        // SAFETY: the class and interface ids are valid; the out pointer is valid.
        check(unsafe {
            CoCreateInstance(
                &ShellLink,
                ptr::null_mut(),
                CLSCTX_INPROC_SERVER,
                &IID_SHELL_LINK,
                &raw mut raw,
            )
        })?;
        let link_object = Object(raw);
        link_object.call_text(SET_PATH, target.as_os_str())?;
        if let Some(dir) = target.parent() {
            link_object.call_text(SET_WORKING_DIRECTORY, dir.as_os_str())?;
        }
        link_object.call_text(SET_DESCRIPTION, OsStr::new(crate::PRODUCT_NAME))?;
        let icon = wide(target.as_os_str());
        // SAFETY: SetIconLocation(LPCWSTR, int).
        let set_icon: unsafe extern "system" fn(*mut c_void, *const u16, i32) -> HRESULT =
            unsafe { link_object.slot(SET_ICON_LOCATION) };
        // SAFETY: a live object; the string outlives the call.
        check(unsafe { set_icon(link_object.0, icon.as_ptr(), 0) })?;
        let store = link_object.query(&IID_PROPERTY_STORE)?;
        let id = wide(OsStr::new(APP_USER_MODEL_ID));
        let key = PropertyKey {
            fmtid: APP_USER_MODEL,
            pid: 5,
        };
        let value = PropVariant {
            vt: VT_LPWSTR,
            reserved: [0; 3],
            text: id.as_ptr(),
            padding: 0,
        };
        // SAFETY: SetValue(REFPROPERTYKEY, REFPROPVARIANT) and Commit(); the store copies the value.
        unsafe {
            let set_value: unsafe extern "system" fn(
                *mut c_void,
                *const PropertyKey,
                *const PropVariant,
            ) -> HRESULT = store.slot(SET_VALUE);
            check(set_value(store.0, &key, &value))?;
            let commit: unsafe extern "system" fn(*mut c_void) -> HRESULT = store.slot(COMMIT);
            check(commit(store.0))?;
        }
        let file = link_object.query(&IID_PERSIST_FILE)?;
        let path = wide(link.as_os_str());
        // SAFETY: Save(LPCOLESTR, BOOL); the path outlives the call.
        unsafe {
            let save: unsafe extern "system" fn(*mut c_void, *const u16, i32) -> HRESULT = file.slot(SAVE);
            check(save(file.0, path.as_ptr(), 1))
        }
    }
}

#[cfg(test)]
mod tests {
    use std::process::Command;

    use super::super::{CLI_EXE, plan};
    use super::*;

    struct Scratch {
        scope: Scope,
        dir: PathBuf,
    }

    impl Scratch {
        fn new(name: &str) -> Scratch {
            let dir = std::env::temp_dir().join(format!("ned-test-{name}-{}", std::process::id()));
            let _ = fs::remove_dir_all(&dir);
            let key = format!(r"Software\ned-test\{name}-{}", std::process::id());
            let scratch = Scratch {
                scope: Scope::Scratch {
                    key,
                    start_menu: dir.join("Programs"),
                },
                dir,
            };
            // Match the existing HKCU\Software parent shared by the registry
            // transaction and its independent shortcut publication record.
            let mut hive = UserHive::of(&scratch.scope);
            hive.set("Software", "", &Data::Empty).unwrap();
            hive.delete_value("Software", "").unwrap();
            scratch
        }

        fn key(&self) -> &str {
            match &self.scope {
                Scope::Scratch { key, .. } => key,
                Scope::User => unreachable!(),
            }
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let mut root = UserHive::of(&Scope::User);
            let _ = root.delete_tree(self.key());
            if root.is_empty(r"Software\ned-test").ok().flatten() == Some(true) {
                let _ = root.delete_tree(r"Software\ned-test");
            }
            let _ = fs::remove_dir_all(&self.dir);
        }
    }

    fn users_side(plan: &Plan) -> Vec<String> {
        let hive = UserHive::of(&Scope::User);
        let mut seen: Vec<String> = plan
            .values
            .iter()
            .map(|value| {
                format!(
                    "{} {} {:?}",
                    value.key,
                    value.name,
                    hive.get(&value.key, &value.name)
                )
            })
            .collect();
        for key in &plan.owned {
            seen.push(format!("{key} {:?}", hive.is_empty(key)));
        }
        seen.push(format!("Path {:?}", hive.get("Environment", "Path")));
        seen.push(format!("record {:?}", hive.get(r"Software\ned\register", "Path")));
        if let Some(programs) = start_menu() {
            seen.push(format!("shortcut {}", programs.join(shortcut_name()).exists()));
        }
        seen
    }

    fn shell_property(link: &Path, property: &str) -> String {
        let script = format!(
            "$f = (New-Object -ComObject Shell.Application).Namespace($env:NED_TEST_FOLDER).ParseName($env:NED_TEST_LINK); $f.ExtendedProperty('{property}'); $f.GetLink.Path; $f.GetLink.Description"
        );
        let out = Command::new("powershell")
            .env("NED_TEST_FOLDER", link.parent().unwrap())
            .env("NED_TEST_LINK", link.file_name().unwrap())
            .args(["-NoProfile", "-NonInteractive", "-Command", &script])
            .output()
            .expect("powershell runs");
        assert!(out.status.success(), "{:?}", out.stderr);
        String::from_utf8_lossy(&out.stdout).trim().to_owned()
    }

    #[test]
    fn registering_then_unregistering_in_a_scratch_key_leaves_both_registries_as_they_were() {
        let scratch = Scratch::new("register");
        let cli = scratch.dir.join("ned 0.1").join(CLI_EXE);
        let plan = plan(&cli);
        let users_before = users_side(&plan);
        let mut hive = UserHive::of(&scratch.scope);
        hive.set(
            "Environment",
            "Path",
            &Data::Expand(r"%USERPROFILE%\bin;C:\tools".to_owned()),
        )
        .unwrap();
        hive.set(
            r"Software\Classes\.txt\OpenWithProgids",
            "Other.txt",
            &Data::Empty,
        )
        .unwrap();
        let app_paths = r"Software\Microsoft\Windows\CurrentVersion\App Paths";
        hive.set(app_paths, "", &Data::Empty).unwrap();
        hive.delete_value(app_paths, "").unwrap();
        let shortcut = register(&plan, &scratch.scope).unwrap();
        assert_eq!(
            hive.get(r"Software\Classes\ned.file\shell\open\command", "")
                .unwrap(),
            Some(Data::Text(format!("\"{}\" \"%1\"", plan.gui.display())))
        );
        assert_eq!(
            hive.get(r"Software\Classes\.rs\OpenWithProgids", "ned.file")
                .unwrap(),
            Some(Data::Empty)
        );
        assert_eq!(
            hive.get("Environment", "Path").unwrap(),
            Some(Data::Expand(format!(
                r"%USERPROFILE%\bin;C:\tools;{}",
                plan.dir().display()
            )))
        );
        assert!(shortcut.is_file(), "{}", shortcut.display());
        let old = shortcut.with_file_name("ned.lnk");
        fs::rename(&shortcut, &old).unwrap();
        hive.set(
            RECORD,
            SHORTCUT_VALUE,
            &Data::Text(old.to_string_lossy().into_owned()),
        )
        .unwrap();
        register(&plan, &scratch.scope).unwrap();
        let programs = fs::read_dir(shortcut.parent().unwrap()).unwrap();
        let expected = std::ffi::OsString::from(super::super::shortcut_name());
        assert!(programs.flatten().any(|entry| entry.file_name() == expected));
        let read = shell_property(&shortcut, "System.AppUserModel.ID");
        let mut lines = read.lines();
        assert_eq!(lines.next(), Some(APP_USER_MODEL_ID), "{read}");
        assert_eq!(lines.next().map(PathBuf::from), Some(plan.gui.clone()), "{read}");
        assert_eq!(lines.next(), Some(crate::PRODUCT_NAME), "{read}");
        unregister(&plan, &scratch.scope).unwrap();
        assert!(!shortcut.exists());
        assert_eq!(
            hive.get("Environment", "Path").unwrap(),
            Some(Data::Expand(r"%USERPROFILE%\bin;C:\tools".to_owned()))
        );
        for key in &plan.owned {
            assert_eq!(hive.is_empty(key).unwrap(), None, "{key} is left");
        }
        assert_eq!(hive.is_empty(r"Software\Classes\.rs").unwrap(), None);
        assert_eq!(
            hive.is_empty(app_paths).unwrap(),
            Some(true),
            "the user's empty key stays"
        );
        assert_eq!(
            hive.is_empty(r"Software\Classes\.txt\OpenWithProgids").unwrap(),
            Some(false)
        );
        assert_eq!(users_side(&plan), users_before, "the user's own registry changed");
    }

    #[test]
    fn an_interrupted_shortcut_publication_is_reconciled_on_the_next_command() {
        const CHILD: &str = "NED_TEST_INTERRUPTED_SHORTCUT";
        if let Some(dir) = std::env::var_os(CHILD) {
            let programs = Path::new(&dir).join("Programs");
            let scope = Scope::Scratch {
                key: std::env::var("NED_TEST_SHORTCUT_KEY").unwrap(),
                start_menu: programs.clone(),
            };
            let _guard = enter_registration(&scope).unwrap();
            let mut hive = UserHive::begin(&scope).unwrap();
            let old = recorded_shortcut(&hive).unwrap();
            let staged = programs.join("stage").join(shortcut_name());
            fs::create_dir_all(staged.parent().unwrap()).unwrap();
            fs::write(&staged, b"new shortcut").unwrap();
            let new = Shortcut {
                path: programs.join(shortcut_name()),
                fingerprint: contents(&staged).unwrap(),
            };
            write(&mut hive, &plan(&Path::new(&dir).join("new").join(CLI_EXE))).unwrap();
            publish_shortcut(&scope, hive, old.as_ref(), Some((&staged, &new)), |_| {
                // Bypass every destructor, including the normal compensating rename.
                std::process::exit(47)
            })
            .unwrap();
            unreachable!();
        }
        for case in ["fresh", "replacement", "unrelated"] {
            let scratch = Scratch::new(&format!("interrupt-{case}"));
            let p = plan(&scratch.dir.join("old").join(CLI_EXE));
            let link = super::super::start_menu(&scratch.scope)
                .unwrap()
                .join(shortcut_name());
            if case == "replacement" {
                register(&p, &scratch.scope).unwrap();
            }
            let status = Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "register::windows::tests::an_interrupted_shortcut_publication_is_reconciled_on_the_next_command"])
                .env(CHILD, &scratch.dir)
                .env("NED_TEST_SHORTCUT_KEY", scratch.key())
                .status().unwrap();
            assert_eq!(status.code(), Some(47));
            assert_eq!(fs::read(&link).unwrap(), b"new shortcut");
            match case {
                "fresh" => {
                    register(&p, &scratch.scope).unwrap();
                    unregister(&p, &scratch.scope).unwrap();
                    assert!(!link.exists());
                }
                "replacement" => {
                    unregister(&p, &scratch.scope).unwrap();
                    assert!(!link.exists());
                }
                _ => {
                    fs::write(&link, "changed by user").unwrap();
                    assert!(register(&p, &scratch.scope).is_err());
                    assert_eq!(fs::read(&link).unwrap(), b"changed by user");
                }
            }
            let hive = UserHive::of(&scratch.scope);
            assert_eq!(hive.get(PUBLICATION, INTENT).unwrap(), None);
        }
    }

    #[test]
    fn shortcut_publication_rechecks_the_file_and_undoes_a_failed_commit() {
        let scratch = Scratch::new("commit-link");
        let p = plan(&scratch.dir.join("ned").join(CLI_EXE));
        let path = register(&p, &scratch.scope).unwrap();
        let hive = UserHive::of(&scratch.scope);
        let old = recorded_shortcut(&hive).unwrap().unwrap();
        let staged = scratch.dir.join("new");
        fs::write(&staged, "new").unwrap();
        let new = Shortcut {
            path: path.clone(),
            fingerprint: contents(&staged).unwrap(),
        };
        let result = publish_shortcut(
            &scratch.scope,
            UserHive::begin(&scratch.scope).unwrap(),
            Some(&old),
            Some((&staged, &new)),
            |_| Err(io::ErrorKind::PermissionDenied.into()),
        );
        assert!(result.is_err());
        assert!(recorded_shortcut(&hive).unwrap().is_some());
        fs::write(&path, "changed").unwrap();
        assert!(
            publish_shortcut(
                &scratch.scope,
                UserHive::begin(&scratch.scope).unwrap(),
                Some(&old),
                None,
                |_| panic!("changed link")
            )
            .is_err()
        );
        assert_eq!(fs::read(&path).unwrap(), b"changed");
        unregister(&p, &scratch.scope).unwrap();
    }

    #[test]
    fn a_start_menu_shortcut_of_the_users_own_is_refused_and_kept() {
        let scratch = Scratch::new("shortcut");
        let plan = plan(&scratch.dir.join("ned").join(CLI_EXE));
        let Scope::Scratch { start_menu, .. } = &scratch.scope else {
            unreachable!()
        };
        fs::create_dir_all(start_menu).unwrap();
        let theirs = start_menu.join(shortcut_name());
        fs::write(&theirs, b"the user's own").unwrap();
        let err = register(&plan, &scratch.scope).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::AlreadyExists, "{err}");
        let hive = UserHive::of(&scratch.scope);
        assert_eq!(
            hive.get(r"Software\Classes\ned.file\shell\open\command", "")
                .unwrap(),
            None,
            "nothing was registered"
        );
        assert!(unregister(&plan, &scratch.scope).is_err());
        assert_eq!(fs::read(&theirs).unwrap(), b"the user's own");
    }
}
