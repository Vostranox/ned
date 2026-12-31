// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Local named pipes with a user-only DACL and peer SID checks at both ends.
//! Require the first pipe instance to avoid joining another process's pipe.

#![allow(
    unsafe_code,
    reason = "named-pipe security, tokens and SIDs have no safe wrapper; the calls are confined here"
)]

use std::ffi::{OsStr, OsString, c_void};
use std::fs::{self, File, OpenOptions, TryLockError};
use std::io;
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::os::windows::fs::MetadataExt;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::path::{Component, Path, Prefix};
use std::pin::Pin;
use std::sync::{Arc, OnceLock};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::windows::named_pipe::{ClientOptions, NamedPipeClient, NamedPipeServer, ServerOptions};
use windows_sys::Win32::Foundation::{
    ERROR_ACCESS_DENIED, ERROR_ALREADY_EXISTS, ERROR_INVALID_PARAMETER, ERROR_PIPE_BUSY, ERROR_SEM_TIMEOUT,
    GENERIC_READ, GENERIC_WRITE, HANDLE, HLOCAL, INVALID_HANDLE_VALUE, LocalFree, STATUS_CONTROL_C_EXIT,
    WAIT_OBJECT_0, WAIT_TIMEOUT,
};
use windows_sys::Win32::Security::Authorization::{
    ConvertSecurityDescriptorToStringSecurityDescriptorW, ConvertSidToStringSidW,
    ConvertStringSecurityDescriptorToSecurityDescriptorW, GetNamedSecurityInfoW, SDDL_REVISION_1,
    SE_FILE_OBJECT, SetNamedSecurityInfoW,
};
use windows_sys::Win32::Security::{
    ACL, DACL_SECURITY_INFORMATION, GetSecurityDescriptorDacl, GetSecurityDescriptorOwner,
    GetTokenInformation, OWNER_SECURITY_INFORMATION, PROTECTED_DACL_SECURITY_INFORMATION,
    PSECURITY_DESCRIPTOR, PSID, SECURITY_ATTRIBUTES, TOKEN_INFORMATION_CLASS, TOKEN_OWNER, TOKEN_QUERY,
    TOKEN_USER, TokenUser,
};
use windows_sys::Win32::Storage::FileSystem::{
    CREATE_NEW, CreateDirectoryW, CreateFileW, FILE_ATTRIBUTE_NORMAL, FILE_ATTRIBUTE_REPARSE_POINT,
};
use windows_sys::Win32::System::Console::{
    CTRL_BREAK_EVENT, CTRL_C_EVENT, GetConsoleProcessList, SetConsoleCtrlHandler,
};
use windows_sys::Win32::System::Pipes::{
    GetNamedPipeClientProcessId, GetNamedPipeServerProcessId, WaitNamedPipeW,
};
use windows_sys::Win32::System::Threading::{
    GetCurrentProcess, INFINITE, OpenProcess, OpenProcessToken, PROCESS_QUERY_LIMITED_INFORMATION,
    PROCESS_SYNCHRONIZE, TerminateProcess, WaitForSingleObject,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{GetClassNameW, PostMessageW, WM_APP};

use super::{Endpoint, PeerCred, Probe, UserId};

pub type ReadHalf = tokio::io::ReadHalf<Stream>;

pub type WriteHalf = tokio::io::WriteHalf<Stream>;

/// A busy pipe may just be waiting for the server to accept and create the next instance.
const BUSY_WAIT: Duration = Duration::from_secs(2);

const BUSY_RETRY: Duration = Duration::from_millis(2);

#[derive(Debug)]
pub struct Listener {
    name: OsString,
    security: Descriptor,
    next: tokio::sync::Mutex<NamedPipeServer>,
}

impl Listener {
    /// Requires a tokio runtime. A taken pipe name gives `PermissionDenied`.
    pub fn bind(endpoint: &Endpoint) -> io::Result<Listener> {
        let me = require_current_sid()?;
        let security = Descriptor::from_sddl(&format!("D:P(A;;GA;;;{me})"))?;
        let name = endpoint.as_os_str().to_owned();
        let first = create_instance(&name, &security, true)?;
        Ok(Listener {
            name,
            security,
            next: tokio::sync::Mutex::new(first),
        })
    }

    /// Cancellation leaves the pending instance for the next call.
    pub async fn accept(&self) -> io::Result<(Stream, PeerCred)> {
        let mut next = self.next.lock().await;
        let connected = next.connect().await;
        // Replace even a failed instance before returning. It cannot be connected again.
        let fresh = create_instance(&self.name, &self.security, false)?;
        let server = std::mem::replace(&mut *next, fresh);
        drop(next);
        connected?;
        let pid = pipe_pid(&server, GetNamedPipeClientProcessId)?;
        let user = UserId::Sid(sid_of_process(pid)?);
        Ok((Stream(Pipe::Server(server)), PeerCred { user, pid: Some(pid) }))
    }
}

fn create_instance(name: &OsStr, security: &Descriptor, first: bool) -> io::Result<NamedPipeServer> {
    let mut attributes = SECURITY_ATTRIBUTES {
        nLength: u32::try_from(size_of::<SECURITY_ATTRIBUTES>()).unwrap_or(u32::MAX),
        lpSecurityDescriptor: security.0,
        bInheritHandle: 0,
    };
    let mut options = ServerOptions::new();
    options.first_pipe_instance(first).reject_remote_clients(true);
    // SAFETY: `attributes` is a valid SECURITY_ATTRIBUTES whose descriptor `security` owns and keeps alive
    // for the call; CreateNamedPipeW copies it.
    let created = unsafe {
        options
            .create_with_security_attributes_raw(name, std::ptr::from_mut(&mut attributes).cast::<c_void>())
    };
    created.map_err(|err| match err.raw_os_error() {
        Some(code) if first && code == ERROR_ACCESS_DENIED as i32 => io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("another process holds the pipe {}", Path::new(name).display()),
        ),
        _ => err,
    })
}

#[derive(Debug)]
pub struct Stream(Pipe);

#[derive(Debug)]
enum Pipe {
    Server(NamedPipeServer),
    Client(NamedPipeClient),
}

impl Stream {
    pub fn into_split(self) -> (ReadHalf, WriteHalf) {
        tokio::io::split(self)
    }
}

impl AsyncRead for Stream {
    fn poll_read(self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &mut ReadBuf<'_>) -> Poll<io::Result<()>> {
        match &mut self.get_mut().0 {
            Pipe::Server(pipe) => Pin::new(pipe).poll_read(cx, buf),
            Pipe::Client(pipe) => Pin::new(pipe).poll_read(cx, buf),
        }
    }
}

impl AsyncWrite for Stream {
    fn poll_write(self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &[u8]) -> Poll<io::Result<usize>> {
        match &mut self.get_mut().0 {
            Pipe::Server(pipe) => Pin::new(pipe).poll_write(cx, buf),
            Pipe::Client(pipe) => Pin::new(pipe).poll_write(cx, buf),
        }
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match &mut self.get_mut().0 {
            Pipe::Server(pipe) => Pin::new(pipe).poll_flush(cx),
            Pipe::Client(pipe) => Pin::new(pipe).poll_flush(cx),
        }
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match &mut self.get_mut().0 {
            Pipe::Server(pipe) => Pin::new(pipe).poll_shutdown(cx),
            Pipe::Client(pipe) => Pin::new(pipe).poll_shutdown(cx),
        }
    }
}

/// Requires a tokio runtime. Waits briefly for a busy pipe and rejects a foreign server.
pub async fn connect(endpoint: &Endpoint) -> io::Result<Stream> {
    let started = Instant::now();
    let client = loop {
        match endpoint.try_pipe(|name| ClientOptions::new().open(name)) {
            Err(err)
                if err.raw_os_error() == Some(ERROR_PIPE_BUSY as i32) && started.elapsed() < BUSY_WAIT =>
            {
                tokio::time::sleep(BUSY_RETRY).await;
            }
            opened => break opened?,
        }
    };
    let server = sid_of_process(pipe_pid(&client, GetNamedPipeServerProcessId)?)?;
    if current_sid().as_deref() != Some(&*server) {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("{endpoint} is served by another user ({server})"),
        ));
    }
    Ok(Stream(Pipe::Client(client)))
}

fn pipe_pid(
    pipe: &impl AsRawHandle,
    query: unsafe extern "system" fn(HANDLE, *mut u32) -> windows_sys::core::BOOL,
) -> io::Result<u32> {
    let mut pid = 0;
    // SAFETY: the handle is a live pipe handle `pipe` owns; `pid` is a valid output.
    if unsafe { query(pipe.as_raw_handle(), &raw mut pid) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(pid)
}

/// A timeout means all instances are busy, so the server is alive.
pub fn probe(endpoint: &Endpoint) -> Probe {
    if endpoint.try_pipe(probe_pipe).is_ok() {
        Probe::Answers
    } else {
        Probe::Nobody
    }
}

fn probe_pipe(name: &OsStr) -> io::Result<()> {
    let name = wide(name);
    // SAFETY: `name` is NUL-terminated; the 1 ms timeout keeps the wait brief.
    if unsafe { WaitNamedPipeW(name.as_ptr(), 1) } != 0 {
        return Ok(());
    }
    let err = io::Error::last_os_error();
    if err.raw_os_error() == Some(ERROR_SEM_TIMEOUT as i32) {
        Ok(())
    } else {
        Err(err)
    }
}

/// A pipe disappears with its last handle.
pub fn remove_endpoint(_endpoint: &Endpoint) -> io::Result<()> {
    Ok(())
}

#[derive(Debug)]
pub struct LockFile {
    pub(crate) file: File,
}

/// Returns `None` if another process holds the lock.
pub fn try_lock(path: &Path) -> io::Result<Option<LockFile>> {
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(path)?;
    match file.try_lock() {
        Ok(()) => Ok(Some(LockFile { file })),
        Err(TryLockError::WouldBlock) => Ok(None),
        Err(TryLockError::Error(err)) => Err(err),
    }
}

/// Reserves a name until the handle is dropped. An existing name gives `WouldBlock`.
pub(crate) fn try_named_lock(name: &OsStr) -> io::Result<OwnedHandle> {
    use windows_sys::Win32::Foundation::GetLastError;
    use windows_sys::Win32::System::Threading::CreateMutexW;

    let name = wide(name);
    // SAFETY: the name is NUL-terminated. The returned handle is owned here.
    let handle = unsafe { CreateMutexW(std::ptr::null(), 0, name.as_ptr()) };
    if handle.is_null() {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: read this thread's status before any further Windows call.
    let busy = unsafe { GetLastError() } == ERROR_ALREADY_EXISTS;
    // SAFETY: the non-null handle is closed exactly once on drop.
    let guard = unsafe { OwnedHandle::from_raw_handle(handle) };
    if busy {
        return Err(io::ErrorKind::WouldBlock.into());
    }
    Ok(guard)
}

/// Elevated administrators may create directories owned by Administrators. Also trust SYSTEM.
const TRUSTED_OWNERS: [&str; 2] = ["S-1-5-32-544", "S-1-5-18"];

/// Reject reparse points and untrusted owners. Protect the DACL from inherited grants.
pub fn prepare_private_dir(dir: &Path) -> io::Result<()> {
    let me = require_current_sid()?;
    let wanted = Descriptor::from_sddl(&format!("O:{me}D:P(A;OICI;FA;;;{me})"))?;
    create_dir_with(dir, &wanted)?;
    let meta = fs::symlink_metadata(dir)?;
    let refused = || {
        io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("{} is not a directory of this user", dir.display()),
        )
    };
    if !meta.is_dir() || meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
        return Err(refused());
    }
    let (owner, dacl) = owner_and_dacl(dir)?;
    let mine = *owner == *me;
    if !mine && !TRUSTED_OWNERS.contains(&&*owner) {
        return Err(refused());
    }
    let private = private_dacl(&dacl, &me);
    let dacl_info = DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION;
    // An elevated run's directory stays trusted even if we cannot reclaim ownership.
    if !mine
        && set_security(
            dir,
            &wanted,
            OWNER_SECURITY_INFORMATION | if private { 0 } else { dacl_info },
        )
        .is_ok()
    {
        return Ok(());
    }
    if !private {
        set_security(dir, &wanted, dacl_info)?;
    }
    Ok(())
}

fn create_dir_with(dir: &Path, descriptor: &Descriptor) -> io::Result<()> {
    if let Some(parent) = dir.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)?;
    }
    let attributes = SECURITY_ATTRIBUTES {
        nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: descriptor.0,
        bInheritHandle: 0,
    };
    let path = wide(dir.as_os_str());
    // SAFETY: `path` is NUL-terminated; `attributes` and the descriptor it points to are alive for the
    // call, which only reads them.
    if unsafe { CreateDirectoryW(path.as_ptr(), &raw const attributes) } == 0 {
        let err = io::Error::last_os_error();
        if err.raw_os_error() != Some(ERROR_ALREADY_EXISTS as i32) {
            return Err(err);
        }
    }
    Ok(())
}

/// UAC may run the helper under another account. Grant access to the user and Administrators.
pub(crate) fn create_new_for_administrators(path: &Path, share: u32) -> io::Result<File> {
    let me = require_current_sid()?;
    create_new_with(path, share, &format!("D:P(A;;FA;;;{me})(A;;FA;;;BA)"))
}

/// Exclude inherited grants. Only the user, SYSTEM and Administrators get access.
pub(crate) fn create_new_private(path: &Path) -> io::Result<File> {
    let me = require_current_sid()?;
    create_new_with(path, 0, &format!("D:P(A;;FA;;;{me})(A;;FA;;;SY)(A;;FA;;;BA)"))
}

/// Creates a job that the elevated copy helper can join even when UAC uses another account.
/// Only the editor keeps it open. A late consent after editor exit finds no such job.
pub(crate) fn copy_job(name: &OsStr) -> io::Result<OwnedHandle> {
    use windows_sys::Win32::Foundation::GetLastError;
    use windows_sys::Win32::System::JobObjects::CreateJobObjectW;

    let me = require_current_sid()?;
    let descriptor = Descriptor::from_sddl(&format!("D:P(A;;GA;;;{me})(A;;0x0001;;;BA)"))?;
    let attributes = SECURITY_ATTRIBUTES {
        nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: descriptor.0,
        bInheritHandle: 0,
    };
    let name = wide(name);
    // SAFETY: the name and descriptor outlive the call. Only a fresh job may be used.
    let handle = unsafe { CreateJobObjectW(&raw const attributes, name.as_ptr()) };
    if handle.is_null() {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: read the success status before any other Windows call and own the returned handle.
    let existing = unsafe { GetLastError() } == ERROR_ALREADY_EXISTS;
    let job = unsafe { OwnedHandle::from_raw_handle(handle) };
    if existing {
        return Err(io::ErrorKind::AlreadyExists.into());
    }
    crate::proc::windows::set_job_limits(&job, 0)?;
    Ok(job)
}

fn create_new_with(path: &Path, share: u32, sddl: &str) -> io::Result<File> {
    let descriptor = Descriptor::from_sddl(sddl)?;
    let attributes = SECURITY_ATTRIBUTES {
        nLength: u32::try_from(size_of::<SECURITY_ATTRIBUTES>()).unwrap_or(u32::MAX),
        lpSecurityDescriptor: descriptor.0,
        bInheritHandle: 0,
    };
    let wide_path = wide_path(path)?;
    // SAFETY: `wide_path` is NUL-terminated; `attributes` and its descriptor live through the call, which
    // only reads them; the handle returned is owned by the `File` made from it.
    let handle = unsafe {
        CreateFileW(
            wide_path.as_ptr(),
            GENERIC_READ | GENERIC_WRITE,
            share,
            &raw const attributes,
            CREATE_NEW,
            FILE_ATTRIBUTE_NORMAL,
            std::ptr::null_mut(),
        )
    };
    if handle == INVALID_HANDLE_VALUE {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: a valid handle just opened, owned by nobody else.
    Ok(unsafe { File::from_raw_handle(handle) })
}

fn set_security(path: &Path, descriptor: &Descriptor, info: u32) -> io::Result<()> {
    let owner = if info & OWNER_SECURITY_INFORMATION != 0 {
        descriptor.owner()?
    } else {
        std::ptr::null_mut()
    };
    let dacl = if info & DACL_SECURITY_INFORMATION != 0 {
        descriptor.dacl()?
    } else {
        std::ptr::null_mut()
    };
    let name = wide(path.as_os_str());
    // SAFETY: `name` is NUL-terminated; `owner` and `dacl` point into `descriptor`, alive for the call, or
    // are null for the parts `info` leaves out.
    let status = unsafe {
        SetNamedSecurityInfoW(
            name.as_ptr(),
            SE_FILE_OBJECT,
            info,
            owner,
            std::ptr::null_mut(),
            dacl,
            std::ptr::null(),
        )
    };
    if status != 0 {
        return Err(io::Error::from_raw_os_error(status.cast_signed()));
    }
    Ok(())
}

fn private_dacl(dacl: &str, me: &str) -> bool {
    let Some(flags_and_aces) = dacl.strip_prefix("D:P") else {
        return false;
    };
    let Some(aces) = flags_and_aces
        .trim_start_matches(|c: char| c.is_ascii_uppercase())
        .strip_prefix('(')
    else {
        return false;
    };
    aces.trim_end_matches(')')
        .split(")(")
        .all(|ace| ace.starts_with("A;") && ace.rsplit(';').next() == Some(me))
}

/// The SID of `path`'s owner and its DACL in SDDL.
fn owner_and_dacl(path: &Path) -> io::Result<(Arc<str>, String)> {
    let name = wide(path.as_os_str());
    let mut owner: PSID = std::ptr::null_mut();
    let mut descriptor: PSECURITY_DESCRIPTOR = std::ptr::null_mut();
    // SAFETY: `name` is NUL-terminated; the outputs are valid; `descriptor` is freed by `Local` below and
    // `owner` points into it.
    let status = unsafe {
        GetNamedSecurityInfoW(
            name.as_ptr(),
            SE_FILE_OBJECT,
            OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION,
            &raw mut owner,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            &raw mut descriptor,
        )
    };
    if status != 0 {
        return Err(io::Error::from_raw_os_error(status.cast_signed()));
    }
    let descriptor = Local(descriptor);
    let owner = sid_string(owner)?;
    let mut text: *mut u16 = std::ptr::null_mut();
    // SAFETY: `descriptor` is the valid descriptor read above; `text` is freed by `Local`.
    let converted = unsafe {
        ConvertSecurityDescriptorToStringSecurityDescriptorW(
            descriptor.0,
            SDDL_REVISION_1,
            DACL_SECURITY_INFORMATION,
            &raw mut text,
            std::ptr::null_mut(),
        )
    };
    if converted == 0 {
        return Err(io::Error::last_os_error());
    }
    let text = Local(text.cast());
    // SAFETY: the call wrote a NUL-terminated string at `text`.
    let dacl = unsafe { from_wide_ptr(text.0.cast()) };
    Ok((owner, dacl.to_string_lossy().into_owned()))
}

/// Zero is a placeholder. Use `current_user` for the SID.
pub fn euid() -> u32 {
    0
}

pub fn current_user() -> Option<UserId> {
    current_sid().map(UserId::Sid)
}

pub(crate) fn current_sid() -> Option<Arc<str>> {
    static ME: OnceLock<Option<Arc<str>>> = OnceLock::new();
    ME.get_or_init(|| current_token().and_then(|t| token_sid(&t, TokenUser)).ok())
        .clone()
}

fn require_current_sid() -> io::Result<Arc<str>> {
    current_sid().ok_or_else(|| io::Error::other("this process's user is unknown"))
}

#[cfg(test)]
pub(crate) fn default_owner() -> Option<Arc<str>> {
    use windows_sys::Win32::Security::TokenOwner;
    static OWNER: OnceLock<Option<Arc<str>>> = OnceLock::new();
    OWNER
        .get_or_init(|| current_token().and_then(|t| token_sid(&t, TokenOwner)).ok())
        .clone()
}

fn current_token() -> io::Result<OwnedHandle> {
    // SAFETY: GetCurrentProcess has no preconditions; its pseudo handle needs no closing.
    open_token(unsafe { GetCurrentProcess() })
}

fn open_token(process: HANDLE) -> io::Result<OwnedHandle> {
    let mut token: HANDLE = std::ptr::null_mut();
    // SAFETY: `process` is a valid process handle; `token` is a valid output, owned below.
    if unsafe { OpenProcessToken(process, TOKEN_QUERY, &raw mut token) } == 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: the call succeeded, so `token` is a handle nobody else owns.
    Ok(unsafe { OwnedHandle::from_raw_handle(token) })
}

pub(crate) fn sid_of_process(pid: u32) -> io::Result<Arc<str>> {
    // SAFETY: OpenProcess has no preconditions; a null handle is an error.
    let process = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
    if process.is_null() {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: a non-null handle from OpenProcess is ours to close.
    let process = unsafe { OwnedHandle::from_raw_handle(process) };
    process_user_sid(&process)
}

pub(crate) fn process_user_sid(process: &OwnedHandle) -> io::Result<Arc<str>> {
    let token = open_token(process.as_raw_handle())?;
    token_sid(&token, TokenUser)
}

fn token_sid(token: &OwnedHandle, class: TOKEN_INFORMATION_CLASS) -> io::Result<Arc<str>> {
    let mut needed = 0u32;
    // SAFETY: a null buffer of length 0 only asks for the size.
    unsafe {
        GetTokenInformation(
            token.as_raw_handle(),
            class,
            std::ptr::null_mut(),
            0,
            &raw mut needed,
        )
    };
    // u64 words: the structure's pointers are aligned.
    let mut buffer = vec![0u64; (needed as usize).div_ceil(8).max(1)];
    // SAFETY: `buffer` holds at least `needed` bytes, aligned for the TOKEN_USER or TOKEN_OWNER it gets.
    let read = unsafe {
        GetTokenInformation(
            token.as_raw_handle(),
            class,
            buffer.as_mut_ptr().cast(),
            needed,
            &raw mut needed,
        )
    };
    if read == 0 {
        return Err(io::Error::last_os_error());
    }
    let sid = if class == TokenUser {
        // SAFETY: the call filled the buffer with a TOKEN_USER whose SID points into the buffer.
        unsafe { (*buffer.as_ptr().cast::<TOKEN_USER>()).User.Sid }
    } else {
        // SAFETY: as above, a TOKEN_OWNER.
        unsafe { (*buffer.as_ptr().cast::<TOKEN_OWNER>()).Owner }
    };
    sid_string(sid)
}

pub(crate) fn sid_string(sid: PSID) -> io::Result<Arc<str>> {
    let mut text: *mut u16 = std::ptr::null_mut();
    // SAFETY: `sid` is a valid SID the caller holds; `text` is freed by `Local`.
    if unsafe { ConvertSidToStringSidW(sid, &raw mut text) } == 0 {
        return Err(io::Error::last_os_error());
    }
    let text = Local(text.cast());
    // SAFETY: the call wrote a NUL-terminated string at `text`.
    let string = unsafe { from_wide_ptr(text.0.cast()) };
    Ok(Arc::from(string.to_string_lossy().as_ref()))
}

/// # Safety
///
/// `ptr` points to a NUL-terminated UTF-16 string.
unsafe fn from_wide_ptr(ptr: *const u16) -> OsString {
    let mut len = 0;
    // SAFETY: the string is NUL-terminated (the caller's promise).
    while unsafe { *ptr.add(len) } != 0 {
        len += 1;
    }
    // SAFETY: the `len` units before the NUL are readable.
    OsString::from_wide(unsafe { std::slice::from_raw_parts(ptr, len) })
}

pub(crate) fn wide(s: &OsStr) -> Vec<u16> {
    s.encode_wide().chain(std::iter::once(0)).collect()
}

/// Raw Win32 calls lack std's verbatim prefix for paths of 260 UTF-16 units or more.
pub(crate) fn wide_path(path: &Path) -> io::Result<Vec<u16>> {
    /// Where std adds it: a directory's name must leave room for a file's `8.3` name.
    const LONG: usize = 247;
    let full = std::path::absolute(path)?;
    if full.as_os_str().encode_wide().count() < LONG {
        return Ok(wide(path.as_os_str()));
    }
    let Some(Component::Prefix(prefix)) = full.components().next() else {
        return Ok(wide(full.as_os_str()));
    };
    // A share's name starts `\\server`, whose separators give way to the prefix.
    let (verbatim, skip) = match prefix.kind() {
        Prefix::Disk(_) => (r"\\?\", 0),
        Prefix::UNC(..) => (r"\\?\UNC\", 2),
        _ => ("", 0),
    };
    Ok(verbatim
        .encode_utf16()
        .chain(full.as_os_str().encode_wide().skip(skip))
        .chain(std::iter::once(0))
        .collect())
}

struct Local(HLOCAL);

impl Drop for Local {
    fn drop(&mut self) {
        // SAFETY: the pointer came from a call that allocates with LocalAlloc; freed once.
        unsafe { LocalFree(self.0) };
    }
}

#[derive(Debug)]
struct Descriptor(PSECURITY_DESCRIPTOR);

// SAFETY: the descriptor is never changed once made; the calls it is passed to only read it.
unsafe impl Send for Descriptor {}
// SAFETY: as above.
unsafe impl Sync for Descriptor {}

impl Descriptor {
    fn from_sddl(sddl: &str) -> io::Result<Descriptor> {
        let text = wide(OsStr::new(sddl));
        let mut descriptor: PSECURITY_DESCRIPTOR = std::ptr::null_mut();
        // SAFETY: `text` is NUL-terminated; the descriptor is freed in `Drop`.
        let made = unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                text.as_ptr(),
                SDDL_REVISION_1,
                &raw mut descriptor,
                std::ptr::null_mut(),
            )
        };
        if made == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Descriptor(descriptor))
    }

    /// Its owner, which lives as long as the descriptor.
    fn owner(&self) -> io::Result<PSID> {
        let mut defaulted = 0;
        let mut owner: PSID = std::ptr::null_mut();
        // SAFETY: the descriptor is valid; the outputs are valid.
        let read = unsafe { GetSecurityDescriptorOwner(self.0, &raw mut owner, &raw mut defaulted) };
        if read == 0 || owner.is_null() {
            return Err(io::Error::other("the descriptor has no owner"));
        }
        Ok(owner)
    }

    /// Its DACL, which lives as long as the descriptor.
    fn dacl(&self) -> io::Result<*mut ACL> {
        let (mut present, mut defaulted) = (0, 0);
        let mut acl: *mut ACL = std::ptr::null_mut();
        // SAFETY: the descriptor is valid; the outputs are valid.
        let read =
            unsafe { GetSecurityDescriptorDacl(self.0, &raw mut present, &raw mut acl, &raw mut defaulted) };
        if read == 0 || present == 0 {
            return Err(io::Error::other("the descriptor has no DACL"));
        }
        Ok(acl)
    }
}

impl Drop for Descriptor {
    fn drop(&mut self) {
        // SAFETY: made by ConvertStringSecurityDescriptorToSecurityDescriptorW, which allocates with
        // LocalAlloc; freed once.
        unsafe { LocalFree(self.0) };
    }
}

pub fn process_alive(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    // SAFETY: OpenProcess has no preconditions; a null handle is an error.
    let process = unsafe { OpenProcess(PROCESS_SYNCHRONIZE, 0, pid) };
    if process.is_null() {
        // Another user's (or a protected) process exists; an unknown id is an invalid parameter.
        return io::Error::last_os_error().raw_os_error() != Some(ERROR_INVALID_PARAMETER as i32);
    }
    // SAFETY: a non-null handle from OpenProcess is ours to close.
    let process = unsafe { OwnedHandle::from_raw_handle(process) };
    // SAFETY: a handle with SYNCHRONIZE access. Only a signalled handle proves exit.
    unsafe { WaitForSingleObject(process.as_raw_handle(), 0) != WAIT_OBJECT_0 }
}

/// The thin client distinguishes helpers by `argv[0]`.
/// Symlinks require a privilege few users have. Fall back to a copy across volumes.
pub fn link(target: &Path, link: &Path) -> io::Result<()> {
    use crate::fs::local::path_id;
    if let (Ok(Some(old)), Ok(Some(new))) = (path_id(link), path_id(target))
        && old == new
    {
        return Ok(());
    }
    match fs::remove_file(link) {
        Err(err) if err.kind() != io::ErrorKind::NotFound => return Err(err),
        _ => {}
    }
    match fs::hard_link(target, link) {
        Ok(()) => Ok(()),
        Err(_) => fs::copy(target, link).map(drop),
    }
}

/// Windows has no exec. Tie the child to this process at creation so both die together,
/// then exit with the child's status. Forward interrupts through the hidden window
/// only if the editor could not join the console.
pub fn exec(program: &Path, args: &[OsString]) -> io::Error {
    // The editor must preserve the client's wait across restarts.
    let child = match crate::proc::windows::start_client_editor(program, args) {
        Ok(child) => child,
        Err(err) => return err,
    };
    if let Err(err) = crate::dirs::release_working_directory() {
        return err;
    }
    if let Err(err) = hand_to_console(&child) {
        return err;
    }
    // SAFETY: the handler and the leader's handle stay valid until this process exits.
    unsafe { SetConsoleCtrlHandler(Some(let_console_signals_pass), 1) };
    if unsafe { WaitForSingleObject(child.leader(), INFINITE) } != WAIT_OBJECT_0 {
        return io::Error::last_os_error();
    }
    match child.exit_code() {
        Ok(Some(code)) => std::process::exit(code.cast_signed()),
        Ok(None) => io::Error::other("the editor is still running"),
        Err(err) => err,
    }
}

/// A control callback may still be running if waiting for the editor failed.
static HANDED: OnceLock<Arc<crate::proc::windows::Job>> = OnceLock::new();

fn hand_to_console(child: &Arc<crate::proc::windows::Job>) -> io::Result<()> {
    HANDED
        .set(Arc::clone(child))
        .map_err(|_| io::Error::other("already waiting for an editor"))
}

pub(crate) const HOST_CLASS: &str = "ned-host";
pub(crate) const INTERRUPT: u32 = WM_APP + 2;

/// The console handler of [`exec`]. A shared console already delivered the interrupt to the editor.
unsafe extern "system" fn let_console_signals_pass(kind: u32) -> windows_sys::core::BOOL {
    if kind != CTRL_C_EVENT && kind != CTRL_BREAK_EVENT {
        return 0;
    }
    if let Some(job) = HANDED.get()
        && !on_this_console(job.pid())
    {
        request_interrupt(job.pid());
        // SAFETY: HANDED keeps the handle live. Allow the normal exit sequence to finish first.
        if unsafe { WaitForSingleObject(job.leader(), 5000) } == WAIT_TIMEOUT {
            // SAFETY: the handle still names the same child, even if it just exited.
            unsafe { TerminateProcess(job.leader(), STATUS_CONTROL_C_EXIT.cast_unsigned()) };
        }
    }
    1
}

fn request_interrupt(pid: u32) {
    let _ = crate::desktop_windows::for_process(pid, |window| {
        let mut name = [0; 256];
        // SAFETY: the enumerated window and the buffer of the given length are valid for this call.
        let len = unsafe { GetClassNameW(window, name.as_mut_ptr(), name.len() as i32) };
        if name[..len as usize].iter().copied().eq(HOST_CLASS.encode_utf16()) {
            // SAFETY: the editor's interrupt message carries no data.
            unsafe { PostMessageW(window, INTERRUPT, 0, 0) };
        }
        Ok(())
    });
}

fn on_this_console(pid: u32) -> bool {
    let mut pids = vec![0u32; 16];
    loop {
        // SAFETY: the buffer holds `pids.len()` ids.
        let count = unsafe {
            GetConsoleProcessList(pids.as_mut_ptr(), u32::try_from(pids.len()).unwrap_or(u32::MAX))
        } as usize;
        if count == 0 {
            return false;
        }
        if count <= pids.len() {
            return pids[..count].contains(&pid);
        }
        pids.resize(count, 0);
    }
}

#[cfg(test)]
mod tests {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    use super::*;

    #[test]
    fn a_file_for_administrators_grants_the_user_and_the_administrators() {
        let dir = std::env::temp_dir().join(format!("ned-ipc-admins-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("staged");
        let file = create_new_for_administrators(&path, 0).expect("made");
        drop(file);
        let me = current_sid().unwrap();
        let (_, dacl) = owner_and_dacl(&path).unwrap();
        assert_eq!(dacl, format!("D:P(A;;FA;;;{me})(A;;FA;;;BA)"));
        let again = create_new_for_administrators(&path, 0).expect_err("there");
        assert_eq!(again.kind(), io::ErrorKind::AlreadyExists);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_private_file_is_made_at_a_path_longer_than_260_units() {
        let dir = std::env::temp_dir().join(format!("ned-ipc-long-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let name = "n".repeat(250);
        for path in [
            dir.join(&name),
            crate::path::into_shown(dir.join(format!("{name}2"))),
        ] {
            drop(create_new_private(&path).expect("made"));
            assert!(path.is_file(), "{}", path.display());
            let again = create_new_private(&path).expect_err("there");
            assert_eq!(again.kind(), io::ErrorKind::AlreadyExists);
        }
        let share = wide_path(&Path::new(r"\\server\share").join(&name)).unwrap();
        assert_eq!(share, wide(OsStr::new(&format!(r"\\?\UNC\server\share\{name}"))));
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_private_dacl_allows_this_user_alone() {
        let me = "S-1-5-21-1-2-3-1001";
        assert!(private_dacl(&format!("D:PAI(A;OICI;FA;;;{me})"), me));
        assert!(private_dacl(&format!("D:P(A;OICI;FA;;;{me})"), me));
        assert!(!private_dacl(&format!("D:AI(A;OICI;FA;;;{me})"), me), "inherits");
        assert!(!private_dacl(
            &format!("D:PAI(A;OICI;FA;;;{me})(A;OICI;FA;;;SY)"),
            me
        ));
        assert!(!private_dacl("D:PAI(A;OICI;FA;;;S-1-5-21-1-2-3-1002)", me));
        assert!(!private_dacl("D:P", me), "no entry at all");
    }

    #[test]
    fn a_private_directory_allows_this_user_alone() {
        let dir = std::env::temp_dir().join(format!("ned-ipc-private-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        prepare_private_dir(&dir).unwrap();
        let me = current_sid().unwrap();
        let (owner, dacl) = owner_and_dacl(&dir).unwrap();
        assert_eq!(owner, me, "this user's, elevated or not");
        assert!(private_dacl(&dacl, &me), "{dacl}");
        prepare_private_dir(&dir).expect("a second time leaves it");
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_directory_an_elevated_run_made_becomes_this_users() {
        let dir = std::env::temp_dir().join(format!("ned-ipc-elevated-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        // An elevated test run may create this directory with Administrators as owner.
        fs::create_dir(&dir).unwrap();
        prepare_private_dir(&dir).expect("an administrator's directory is trusted");
        let me = current_sid().unwrap();
        let (owner, dacl) = owner_and_dacl(&dir).unwrap();
        assert_eq!(owner, me);
        assert!(private_dacl(&dacl, &me), "{dacl}");
        fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn a_connection_carries_the_peers_credentials() {
        let endpoint = Endpoint::named(format!(r"\\.\pipe\ned-test-cred-{}", std::process::id()));
        assert_eq!(probe(&endpoint), Probe::Nobody, "nobody listens yet");
        let missing = connect(&endpoint).await.expect_err("no pipe");
        assert_eq!(missing.kind(), io::ErrorKind::NotFound);
        let listener = Listener::bind(&endpoint).unwrap();
        assert_eq!(probe(&endpoint), Probe::Answers);
        let taken = Listener::bind(&endpoint).expect_err("the name is held");
        assert_eq!(taken.kind(), io::ErrorKind::PermissionDenied);
        for _ in 0..2 {
            let (client, accepted) = tokio::join!(connect(&endpoint), listener.accept());
            let client = client.unwrap();
            let (server, cred) = accepted.unwrap();
            assert_eq!(cred.user, current_user().unwrap());
            assert!(cred.is_current_user());
            assert_eq!(cred.pid, Some(std::process::id()));
            let (mut read, _write) = server.into_split();
            let (_read, mut write) = client.into_split();
            write.write_all(b"ping\n").await.unwrap();
            let mut got = [0u8; 5];
            read.read_exact(&mut got).await.unwrap();
            assert_eq!(&got, b"ping\n");
        }
        drop(listener);
        // The pending instance's handle closes once the runtime has seen its connect cancelled.
        let started = Instant::now();
        while probe(&endpoint) == Probe::Answers && started.elapsed() < Duration::from_secs(5) {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert_eq!(probe(&endpoint), Probe::Nobody, "the pipe went with the listener");
    }
}
