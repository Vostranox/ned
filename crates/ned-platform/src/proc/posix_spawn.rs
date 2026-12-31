// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! `posix_spawn` avoids the memory-dependent cost of `fork`. macOS PTYs still need `fork`
//! because Darwin runs file actions before `SETSID`, too early to acquire a controlling tty.
//! Reset all signals. A shell cannot trap a signal it inherited as ignored.
//! The standard library's `posix_spawn` resets only `SIGPIPE`.

#![allow(
    unsafe_code,
    reason = "posix_spawn(3), its attributes and file actions, and the run-time lookup of one"
)]

use std::ffi::{CStr, CString, OsStr, OsString};
use std::io;
use std::os::unix::ffi::OsStrExt;

use super::Pid;
use super::spawn::{Resolved, Session, SpawnCommand};

pub(crate) struct PosixSpawn {
    path: CString,
    argv: CStrings,
    envp: CStrings,
    attributes: Attributes,
    actions: FileActions,
}

impl PosixSpawn {
    /// Keep the requested `argv[0]` even when the executable resolves to another path.
    pub(crate) fn new(resolved: &Resolved, cmd: &SpawnCommand, session: Session) -> io::Result<PosixSpawn> {
        let entries: Vec<OsString> = cmd
            .env
            .iter()
            .map(|(name, value)| {
                let mut entry = name.clone();
                entry.push("=");
                entry.push(value);
                entry
            })
            .collect();
        let mut actions = FileActions::new()?;
        actions.chdir(&c_string(resolved.cwd.as_os_str())?)?;
        Ok(PosixSpawn {
            path: c_string(resolved.program.as_os_str())?,
            argv: CStrings::new(std::iter::once(&cmd.program).chain(&cmd.args))?,
            envp: CStrings::new(&entries)?,
            attributes: Attributes::new(session)?,
            actions,
        })
    }

    pub(crate) fn open(&mut self, fd: libc::c_int, path: &CStr, flags: libc::c_int) -> io::Result<()> {
        // SAFETY: the actions are initialized and `path` is NUL-terminated; glibc copies the path.
        check(unsafe {
            libc::posix_spawn_file_actions_addopen(&raw mut self.actions.0, fd, path.as_ptr(), flags, 0)
        })
    }

    pub(crate) fn dup2(&mut self, from: libc::c_int, to: libc::c_int) -> io::Result<()> {
        // SAFETY: the actions are initialized; the descriptors are plain integers.
        check(unsafe { libc::posix_spawn_file_actions_adddup2(&raw mut self.actions.0, from, to) })
    }

    pub(crate) fn spawn(mut self) -> io::Result<Pid> {
        self.actions.close_the_rest()?;
        let mut pid: libc::pid_t = 0;
        // SAFETY: every pointer is valid until the call returns: the attributes and file actions are
        // initialized, `path` is NUL-terminated, and `argv` and `envp` are NULL-terminated arrays of
        // NUL-terminated strings they own.
        let failed = unsafe {
            libc::posix_spawn(
                &raw mut pid,
                self.path.as_ptr(),
                &raw const self.actions.0,
                &raw const self.attributes.0,
                self.argv.as_ptr(),
                self.envp.as_ptr(),
            )
        };
        check(failed)?;
        Pid::try_from(pid).map_err(io::Error::other)
    }
}

/// `posix_spawn_file_actions_addclosefrom_np`, if the C library has it (glibc 2.34+).
#[cfg(target_os = "linux")]
type CloseFrom = unsafe extern "C" fn(*mut libc::posix_spawn_file_actions_t, libc::c_int) -> libc::c_int;

#[cfg(target_os = "linux")]
fn closefrom() -> Option<CloseFrom> {
    use std::sync::OnceLock;

    static CLOSEFROM: OnceLock<Option<CloseFrom>> = OnceLock::new();
    *CLOSEFROM.get_or_init(|| {
        // SAFETY: dlsym(3) with RTLD_DEFAULT and a NUL-terminated name only looks the symbol up.
        let symbol = unsafe {
            libc::dlsym(
                libc::RTLD_DEFAULT,
                c"posix_spawn_file_actions_addclosefrom_np".as_ptr(),
            )
        };
        // SAFETY: a non-null result is glibc's function of that name, whose C signature `CloseFrom` spells.
        (!symbol.is_null()).then(|| unsafe { std::mem::transmute::<*mut libc::c_void, CloseFrom>(symbol) })
    })
}

pub(crate) fn c_string(text: &OsStr) -> io::Result<CString> {
    CString::new(text.as_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "a NUL byte in an argument"))
}

struct CStrings {
    _owned: Vec<CString>,
    pointers: Vec<*mut libc::c_char>,
}

impl CStrings {
    fn new<'a>(texts: impl IntoIterator<Item = &'a OsString>) -> io::Result<CStrings> {
        let owned = texts
            .into_iter()
            .map(|text| c_string(text))
            .collect::<io::Result<Vec<_>>>()?;
        let mut pointers: Vec<*mut libc::c_char> = owned.iter().map(|s| s.as_ptr().cast_mut()).collect();
        pointers.push(std::ptr::null_mut());
        Ok(CStrings {
            _owned: owned,
            pointers,
        })
    }

    fn as_ptr(&self) -> *const *mut libc::c_char {
        self.pointers.as_ptr()
    }
}

#[cfg(target_os = "linux")]
const SETSID: libc::c_int = libc::POSIX_SPAWN_SETSID as libc::c_int;
/// `POSIX_SPAWN_SETSID` of macOS's `<spawn.h>` (10.15 and later), which the libc crate leaves out.
#[cfg(target_os = "macos")]
const SETSID: libc::c_int = 0x0400;

#[cfg(target_os = "macos")]
const CLOSE_THE_REST: libc::c_int = libc::POSIX_SPAWN_CLOEXEC_DEFAULT;
#[cfg(target_os = "linux")]
const CLOSE_THE_REST: libc::c_int = 0;

/// Neither POSIX destroy function accepts an object whose initializer failed.
fn initialize<T, G>(
    mut storage: T,
    init: impl FnOnce(&mut T) -> libc::c_int,
    guard: impl FnOnce(T) -> G,
) -> io::Result<G> {
    check(init(&mut storage))?;
    Ok(guard(storage))
}

#[test]
fn a_failed_spawn_initializer_never_arms_its_destructor() {
    let failed: io::Result<()> = initialize((), |_| libc::ENOMEM, |()| panic!("armed the destructor"));
    assert_eq!(failed.unwrap_err().raw_os_error(), Some(libc::ENOMEM));
}

struct Attributes(libc::posix_spawnattr_t);

impl Attributes {
    fn new(session: Session) -> io::Result<Attributes> {
        let group = match session {
            Session::Group => libc::POSIX_SPAWN_SETPGROUP,
            Session::New => SETSID,
        };
        let flags = libc::c_short::try_from(
            group | libc::POSIX_SPAWN_SETSIGMASK | libc::POSIX_SPAWN_SETSIGDEF | CLOSE_THE_REST,
        )
        .map_err(io::Error::other)?;
        // SAFETY: an all-zero `posix_spawnattr_t` is a valid place for posix_spawnattr_init(3); the signal
        // sets are initialized by sigemptyset(3) and sigfillset(3) before use; every call gets pointers valid
        // for the call. A process group of 0 is the child's own pid.
        unsafe {
            let mut attributes = initialize(
                std::mem::zeroed(),
                |raw| libc::posix_spawnattr_init(raw),
                Attributes,
            )?;
            let mut none: libc::sigset_t = std::mem::zeroed();
            let mut all: libc::sigset_t = std::mem::zeroed();
            libc::sigemptyset(&raw mut none);
            libc::sigfillset(&raw mut all);
            check(libc::posix_spawnattr_setsigmask(
                &raw mut attributes.0,
                &raw const none,
            ))?;
            check(libc::posix_spawnattr_setsigdefault(
                &raw mut attributes.0,
                &raw const all,
            ))?;
            check(libc::posix_spawnattr_setpgroup(&raw mut attributes.0, 0))?;
            check(libc::posix_spawnattr_setflags(&raw mut attributes.0, flags))?;
            Ok(attributes)
        }
    }
}

impl Drop for Attributes {
    fn drop(&mut self) {
        // SAFETY: initialized in `new`, destroyed once.
        unsafe { libc::posix_spawnattr_destroy(&raw mut self.0) };
    }
}

struct FileActions(libc::posix_spawn_file_actions_t);

impl FileActions {
    fn new() -> io::Result<FileActions> {
        // SAFETY: an all-zero `posix_spawn_file_actions_t` is a valid place for its init.
        unsafe {
            initialize(
                std::mem::zeroed(),
                |raw| libc::posix_spawn_file_actions_init(raw),
                FileActions,
            )
        }
    }

    /// Without glibc 2.34's `addclosefrom_np`, inherited descriptors lacking CLOEXEC reach the child.
    #[cfg(target_os = "linux")]
    fn close_the_rest(&mut self) -> io::Result<()> {
        let Some(closefrom) = closefrom() else {
            return Ok(());
        };
        // SAFETY: `closefrom` is glibc's posix_spawn_file_actions_addclosefrom_np (looked up by name),
        // called on initialized actions with a plain descriptor number.
        check(unsafe { closefrom(&raw mut self.0, 3) })
    }

    /// Nothing on macOS: the spawn's `POSIX_SPAWN_CLOEXEC_DEFAULT` closes them.
    #[cfg(target_os = "macos")]
    fn close_the_rest(&mut self) -> io::Result<()> {
        Ok(())
    }

    fn chdir(&mut self, dir: &CStr) -> io::Result<()> {
        // SAFETY: the actions are initialized and `dir` is NUL-terminated; glibc copies it.
        check(unsafe { libc::posix_spawn_file_actions_addchdir_np(&raw mut self.0, dir.as_ptr()) })
    }
}

impl Drop for FileActions {
    fn drop(&mut self) {
        // SAFETY: initialized in `new`, destroyed once.
        unsafe { libc::posix_spawn_file_actions_destroy(&raw mut self.0) };
    }
}

/// A posix_spawn function's result: an error number, not `errno`.
fn check(result: libc::c_int) -> io::Result<()> {
    match result {
        0 => Ok(()),
        errno => Err(io::Error::from_raw_os_error(errno)),
    }
}
