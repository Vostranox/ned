// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Platform helpers for tests and headless fixtures. Use Git for Windows' POSIX tools
//! because searching `PATH` for `bash` can start WSL through `System32\bash.exe`.

use std::ffi::{OsStr, OsString};
use std::fs::{self, File};
use std::io;
use std::ops::Deref;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// Only warnings from the calling thread are captured.
pub fn logged_warnings(f: impl FnOnce()) -> Vec<String> {
    use tracing::level_filters::LevelFilter;

    struct Capture(Option<std::sync::mpsc::Sender<String>>);

    impl tracing::Subscriber for Capture {
        fn enabled(&self, metadata: &tracing::Metadata<'_>) -> bool {
            self.0.is_some() && *metadata.level() == tracing::Level::WARN
        }

        fn max_level_hint(&self) -> Option<LevelFilter> {
            Some(if self.0.is_some() {
                LevelFilter::WARN
            } else {
                LevelFilter::OFF
            })
        }

        fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
            tracing::span::Id::from_u64(1)
        }

        fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}

        fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}

        fn event(&self, event: &tracing::Event<'_>) {
            let Some(tx) = &self.0 else { return };
            event.record(
                &mut |field: &tracing::field::Field, value: &dyn std::fmt::Debug| {
                    if field.name() == "message" {
                        let _ = tx.send(format!("{value:?}"));
                    }
                },
            );
        }

        fn enter(&self, _: &tracing::span::Id) {}

        fn exit(&self, _: &tracing::span::Id) {}
    }

    // With just one dispatcher, tracing caches the first thread's interest for every
    // thread. Register the silent case before enabling warnings so a parallel test
    // cannot disable a new callsite for the thread capturing it.
    static SILENT: std::sync::OnceLock<tracing::Dispatch> = std::sync::OnceLock::new();
    SILENT.get_or_init(|| tracing::Dispatch::new(Capture(None)));
    let (tx, messages) = std::sync::mpsc::channel();
    tracing::subscriber::with_default(Capture(Some(tx)), f);
    messages.try_iter().collect()
}

/// Lists the private Windows editor's surviving descendants and processes with cwd or image in
/// its fixture tree. Inaccessible system processes have no readable cwd or image.
#[cfg(feature = "sys")]
pub fn fixture_processes(root: &Path, editor: u32) -> io::Result<Vec<(u32, OsString)>> {
    #[cfg(windows)]
    return crate::proc::inspect_windows::fixture_processes(root, editor);
    #[cfg(not(windows))]
    {
        let _ = (root, editor);
        Err(io::ErrorKind::Unsupported.into())
    }
}

#[derive(Debug)]
pub struct Scratch(PathBuf);

impl Scratch {
    /// Creates the directory after trying to remove what a killed run with the same process id left.
    pub fn new(name: &str) -> io::Result<Scratch> {
        Self::with_prefix(&format!("ned-{name}"))
    }

    /// Creates a process-specific scratch directory with a short prefix, for Unix socket paths.
    pub fn with_prefix(prefix: &str) -> io::Result<Scratch> {
        if Path::new(prefix).file_name() != Some(OsStr::new(prefix)) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "scratch prefix must be one filename",
            ));
        }
        let dir = std::env::temp_dir().join(format!("{prefix}-{}", std::process::id()));
        if let Err(err) = fs::remove_dir_all(&dir)
            && err.kind() != io::ErrorKind::NotFound
        {
            return Err(err);
        }
        fs::create_dir_all(&dir)?;
        Ok(Scratch(dir))
    }
}

impl Deref for Scratch {
    type Target = PathBuf;

    fn deref(&self) -> &PathBuf {
        &self.0
    }
}

impl AsRef<Path> for Scratch {
    fn as_ref(&self) -> &Path {
        &self.0
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// Isolate tests that change process-wide state, such as [`FakeWsl`].
/// Panics if the child fails or the exact test name matches nothing.
#[cfg(feature = "test-hooks")]
pub fn in_own_process(name: &str, test: impl FnOnce()) {
    const INNER: &str = "NED_TEST_OWN_PROCESS";
    if std::env::var_os(INNER).is_some() {
        return test();
    }
    let exe = std::env::current_exe().unwrap_or_else(|err| panic!("the test program: {err}"));
    let mut cmd = std::process::Command::new(exe);
    cmd.args(["--exact", name, "--nocapture"])
        .env(INNER, "1")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    let out = ned_base::spawn_lock::spawn(&mut cmd)
        .and_then(std::process::Child::wait_with_output)
        .unwrap_or_else(|err| panic!("the process of {name}: {err}"));
    let said = String::from_utf8_lossy(&out.stdout);
    assert!(
        out.status.success() && said.contains("1 passed"),
        "{said}{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// Replaces `wsl.exe` process-wide. Only distribution listings can succeed.
#[cfg(feature = "test-hooks")]
#[derive(Debug)]
pub struct FakeWsl(Scratch);

#[cfg(feature = "test-hooks")]
impl FakeWsl {
    pub fn hanging(name: &str) -> io::Result<FakeWsl> {
        // A test can cancel as soon as it sees the marker. Fork the child first.
        Self::install(
            name,
            "sleep 120 &\nstarted\nwait",
            "ping -n 120 127.0.0.1 >\"%~dp0held\"",
        )
    }

    pub fn failing(name: &str) -> io::Result<FakeWsl> {
        Self::install(
            name,
            "started\necho WSL offline >&2\nexit 1",
            "echo WSL offline 1>&2\r\nexit /b 1",
        )
    }

    /// The first distribution is the default.
    pub fn listing(name: &str, distros: &[&str]) -> io::Result<FakeWsl> {
        let fake = Self::install(name, "started\ncat \"${0%/*}/list$2\"", "type \"%~dp0list%~2\"")?;
        let mut table = String::from("  NAME\n");
        for (i, name) in distros.iter().enumerate() {
            table.push_str(if i == 0 { "* " } else { "  " });
            table.push_str(name);
            table.push('\n');
        }
        fs::write(fake.0.join("list-q"), distros.join("\n"))?;
        fs::write(fake.0.join("list-v"), table)?;
        Ok(fake)
    }

    fn install(name: &str, posix: &str, batch: &str) -> io::Result<FakeWsl> {
        let dir = Scratch::new(name)?;
        #[cfg(unix)]
        let program = {
            let _ = batch;
            let script = format!(
                "#!/bin/sh\n[ \"$1\" = -l ] || exit 1\n\
                 started() {{ echo $$ >> \"${{0%/*}}/runs\"; }}\n{posix}\n"
            );
            write_tool(&dir, "wsl", &script);
            dir.join("wsl")
        };
        #[cfg(not(unix))]
        let program = {
            let _ = posix;
            let program = dir.join("wsl.cmd");
            let script = format!(
                "@echo off\r\nif not \"%~1\"==\"-l\" exit /b 1\r\necho run>>\"%~dp0runs\"\r\n{batch}\r\n"
            );
            fs::write(&program, script)?;
            program
        };
        crate::fs::ssh::register_method(crate::remote::wsl::METHOD);
        crate::remote::wsl::stand_in_for_tests(program.into_os_string());
        Ok(FakeWsl(dir))
    }

    pub fn runs(&self) -> usize {
        fs::read_to_string(self.0.join("runs")).map_or(0, |runs| runs.lines().count())
    }

    pub fn is_running(&self) -> bool {
        #[cfg(unix)]
        return fs::read_to_string(self.0.join("runs")).is_ok_and(|runs| {
            // The leader's process group holds the process it waits for.
            runs.lines()
                .filter_map(|pid| pid.parse().ok())
                .any(|pid| crate::proc::Group::led_by(pid).is_ok_and(|group| group.exists()))
        });
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt as _;
            // The process it waits for writes to `held`: nobody else can open it exclusively meanwhile.
            let held = File::options()
                .write(true)
                .share_mode(0)
                .open(self.0.join("held"));
            held.is_err_and(|err| err.kind() != io::ErrorKind::NotFound)
        }
        #[cfg(not(any(unix, windows)))]
        false
    }
}

pub fn unix_only(reason: &str) -> bool {
    if cfg!(unix) {
        return true;
    }
    eprintln!("skipped: Unix only: {reason}");
    false
}

pub use crate::on_a_desktop;

/// Use System (pid 4) on Windows, where there is no pid 1.
pub const ALWAYS_RUNNING_PID: u32 = if cfg!(windows) { 4 } else { 1 };

pub fn abs(path: &str) -> String {
    if cfg!(windows) {
        format!("C:{path}")
    } else {
        path.to_owned()
    }
}

/// The Windows pseudoconsole adds VT sequences. Stripping them also removes sequences
/// written by the program itself.
pub fn pty_text(output: &str) -> std::borrow::Cow<'_, str> {
    if !cfg!(windows) || !output.contains('\x1b') {
        return std::borrow::Cow::Borrowed(output);
    }
    let mut text = String::with_capacity(output.len());
    let mut chars = output.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '\x1b' {
            text.push(c);
            continue;
        }
        match chars.next() {
            // CSI: parameters and intermediates up to a final byte in `@`..=`~`.
            Some('[') => {
                for c in chars.by_ref() {
                    if ('@'..='~').contains(&c) {
                        break;
                    }
                }
            }
            // OSC: up to BEL or ST (`ESC \\`).
            Some(']') => {
                while let Some(c) = chars.next() {
                    if c == '\x07' || (c == '\x1b' && chars.next_if_eq(&'\\').is_some()) {
                        break;
                    }
                }
            }
            _ => {}
        }
    }
    std::borrow::Cow::Owned(text)
}

/// Git Bash may start with a warning about its own /tmp mount. Only check the first line.
pub fn shell_output(output: &str) -> &str {
    if cfg!(windows)
        && let Some((line, rest)) = output.split_once('\n')
        && line.strip_suffix('\r').unwrap_or(line) == "bash.exe: warning: could not find /tmp, please create!"
    {
        return rest;
    }
    output
}

pub fn mode(path: &Path) -> io::Result<Option<u32>> {
    let metadata = std::fs::metadata(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        Ok(Some(metadata.permissions().mode() & 0o7777))
    }
    #[cfg(not(unix))]
    {
        let _ = metadata;
        Ok(None)
    }
}

pub fn allocated_bytes(path: &Path) -> io::Result<Option<u64>> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        Ok(Some(fs::metadata(path)?.blocks() * 512))
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        Ok(None)
    }
}

/// On Windows only the owner's write bit controls the read-only flag.
pub fn set_mode(path: &Path, mode: u32) -> io::Result<()> {
    #[cfg(unix)]
    let permissions = {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::Permissions::from_mode(mode)
    };
    #[cfg(not(unix))]
    let permissions = {
        let mut permissions = std::fs::metadata(path)?.permissions();
        permissions.set_readonly(mode & 0o200 == 0);
        permissions
    };
    std::fs::set_permissions(path, permissions)
}

/// `oom_score_adj` reads back the number with a line feed. Dropping this ends its process.
pub struct KernelFile {
    process: std::process::Child,
    path: PathBuf,
}

impl KernelFile {
    pub fn new() -> io::Result<Option<Self>> {
        if !Path::new("/proc/self/oom_score_adj").exists() {
            return Ok(None);
        }
        let process = ned_base::spawn_lock::spawn(std::process::Command::new("sleep").arg("60"))?;
        let path = PathBuf::from(format!("/proc/{}/oom_score_adj", process.id()));
        Ok(Some(Self { process, path }))
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for KernelFile {
    fn drop(&mut self) {
        let _ = self.process.kill();
        let _ = self.process.wait();
    }
}

/// Unix needs ownership, so a read handle suffices. Windows needs `FILE_WRITE_ATTRIBUTES`
/// and backup semantics to open directories.
pub fn set_modified(path: &Path, when: std::time::SystemTime) -> io::Result<()> {
    #[cfg(windows)]
    let file = {
        use std::os::windows::fs::OpenOptionsExt as _;
        use windows_sys::Win32::Storage::FileSystem::{FILE_FLAG_BACKUP_SEMANTICS, FILE_WRITE_ATTRIBUTES};
        fs::OpenOptions::new()
            .access_mode(FILE_WRITE_ATTRIBUTES)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
            .open(path)?
    };
    #[cfg(not(windows))]
    let file = File::open(path)?;
    file.set_modified(when)
}

/// Hold a Linux lease to block other opens until drop. `None` means leases are unavailable.
#[allow(unsafe_code, reason = "a lease is set with fcntl(2)")]
pub fn hold_opens(path: &Path) -> io::Result<Option<File>> {
    let file = File::options().read(true).write(true).open(path)?;
    #[cfg(target_os = "linux")]
    {
        use std::os::fd::AsRawFd as _;
        /// `asm-generic/fcntl.h`, not in `libc`.
        const F_SETSIG: libc::c_int = 10;
        let set = |command: libc::c_int, value: libc::c_int| {
            // SAFETY: `file` is open, and both commands take an int.
            if unsafe { libc::fcntl(file.as_raw_fd(), command, value) } < 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        };
        // Whoever opens the file makes the kernel signal the holder. This signal is ignored by default.
        set(F_SETSIG, libc::SIGURG)?;
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        loop {
            match set(libc::F_SETLEASE, libc::F_WRLCK) {
                Err(err) if err.kind() == io::ErrorKind::InvalidInput => return Ok(None),
                // A child another test forks has the file open until it runs its program.
                Err(err)
                    if err.kind() == io::ErrorKind::WouldBlock && std::time::Instant::now() < deadline =>
                {
                    std::thread::sleep(Duration::from_millis(5));
                }
                held => return held.map(|()| Some(file)),
            }
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        drop(file);
        Ok(None)
    }
}

/// Moves a local entry as on a Unix drive without exclusive renames or hard links.
/// Windows has its own move to a free name.
#[cfg(feature = "test-hooks")]
pub fn move_without_links(from: &Path, to: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        crate::fs::ops::checked(&[from, to])?;
        crate::fs::ops::rename_after_link_error(from, to, io::Error::from_raw_os_error(libc::ENOTSUP))
    }
    #[cfg(not(unix))]
    crate::fs::ops::move_new(from, to)
}

/// Windows needs the link type up front. Resolve relative targets from the link's parent.
pub fn symlink(target: impl AsRef<Path>, link: impl AsRef<Path>) -> io::Result<()> {
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(target, link)
    }
    #[cfg(windows)]
    {
        // Windows stores a relative target verbatim and follows only backslashes in it.
        let target = crate::path::native(target.as_ref());
        let link = link.as_ref();
        let resolved = link
            .parent()
            .map_or_else(|| target.clone(), |dir| dir.join(&target));
        if resolved.is_dir() {
            std::os::windows::fs::symlink_dir(target, link)
        } else {
            std::os::windows::fs::symlink_file(target, link)
        }
    }
}

/// Skip only for missing Windows symlink privileges. Other creation failures panic.
pub fn symlink_or_skip(target: impl AsRef<Path>, link: impl AsRef<Path>) -> bool {
    /// Windows' `ERROR_PRIVILEGE_NOT_HELD`.
    const PRIVILEGE_NOT_HELD: i32 = 1314;
    let (target, link) = (target.as_ref(), link.as_ref());
    match symlink(target, link) {
        Ok(()) => true,
        Err(err) if cfg!(windows) && err.raw_os_error() == Some(PRIVILEGE_NOT_HELD) => {
            eprintln!("skipped: no symlink privilege");
            false
        }
        Err(err) => panic!("a symlink {} -> {}: {err}", link.display(), target.display()),
    }
}

/// On Windows allow the owner, current user, SYSTEM and Administrators. Elevated users'
/// files can belong to the Administrators group.
pub fn private_to_owner(path: &Path) -> io::Result<Option<bool>> {
    #[cfg(unix)]
    {
        Ok(mode(path)?.map(|mode| mode & 0o077 == 0))
    }
    #[cfg(windows)]
    {
        windows_acl::private_to_owner(path).map(Some)
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = path;
        Ok(None)
    }
}

#[cfg(windows)]
#[allow(
    unsafe_code,
    reason = "the Win32 security API is C; each call's contract is stated beside it"
)]
mod windows_acl {
    use std::io;
    use std::os::windows::ffi::OsStrExt as _;
    use std::path::Path;

    use windows_sys::Win32::Foundation::{CloseHandle, ERROR_SUCCESS, HANDLE, LocalFree};
    use windows_sys::Win32::Security::Authorization::{GetNamedSecurityInfoW, SE_FILE_OBJECT};
    use windows_sys::Win32::Security::{
        ACCESS_ALLOWED_ACE, ACE_HEADER, ACL, DACL_SECURITY_INFORMATION, EqualSid, GetAce,
        GetTokenInformation, INHERIT_ONLY_ACE, IsWellKnownSid, OWNER_SECURITY_INFORMATION,
        PSECURITY_DESCRIPTOR, PSID, TOKEN_QUERY, TOKEN_USER, TokenUser, WinBuiltinAdministratorsSid,
        WinLocalSystemSid,
    };
    use windows_sys::Win32::System::SystemServices::{ACCESS_ALLOWED_ACE_TYPE, ACCESS_DENIED_ACE_TYPE};
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

    /// The `TOKEN_USER` of this process's token, in a buffer of `u64`s (aligned for its pointer).
    fn token_user() -> io::Result<Vec<u64>> {
        let mut token: HANDLE = std::ptr::null_mut();
        // SAFETY: the pseudo handle of this process; `token` is a valid out pointer.
        if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &raw mut token) } == 0 {
            return Err(io::Error::last_os_error());
        }
        let mut buf = vec![0_u64; 64];
        let mut len = 0_u32;
        let size = u32::try_from(buf.len() * 8).unwrap_or(u32::MAX);
        // SAFETY: `token` is open for query; `buf` holds `size` writable bytes.
        let ok =
            unsafe { GetTokenInformation(token, TokenUser, buf.as_mut_ptr().cast(), size, &raw mut len) };
        let err = io::Error::last_os_error();
        // SAFETY: `token` was opened above and is closed once.
        unsafe { CloseHandle(token) };
        if ok == 0 {
            return Err(err);
        }
        Ok(buf)
    }

    pub(super) fn private_to_owner(path: &Path) -> io::Result<bool> {
        let user = token_user()?;
        // SAFETY: `user` holds the TOKEN_USER GetTokenInformation wrote; its SID points into `user`.
        let me: PSID = unsafe { (*user.as_ptr().cast::<TOKEN_USER>()).User.Sid };
        let wide: Vec<u16> = path.as_os_str().encode_wide().chain([0]).collect();
        let mut owner: PSID = std::ptr::null_mut();
        let mut dacl: *mut ACL = std::ptr::null_mut();
        let mut descriptor: PSECURITY_DESCRIPTOR = std::ptr::null_mut();
        // SAFETY: `wide` is a NUL-terminated path; the out pointers are valid locals. On success
        // `descriptor` owns the memory `owner` and `dacl` point into, freed below with `LocalFree`.
        let status = unsafe {
            GetNamedSecurityInfoW(
                wide.as_ptr(),
                SE_FILE_OBJECT,
                OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION,
                &raw mut owner,
                std::ptr::null_mut(),
                &raw mut dacl,
                std::ptr::null_mut(),
                &raw mut descriptor,
            )
        };
        if status != ERROR_SUCCESS {
            #[allow(
                clippy::cast_possible_wrap,
                reason = "a Win32 error code, as io::Error takes it"
            )]
            return Err(io::Error::from_raw_os_error(status as i32));
        }
        let trusted = |sid: PSID| {
            // SAFETY: `sid`, `owner` (when not null) and `me` are valid SIDs.
            unsafe {
                EqualSid(sid, me) != 0
                    || (!owner.is_null() && EqualSid(sid, owner) != 0)
                    || IsWellKnownSid(sid, WinLocalSystemSid) != 0
                    || IsWellKnownSid(sid, WinBuiltinAdministratorsSid) != 0
            }
        };
        // A missing DACL grants everyone everything.
        let private = !dacl.is_null() && {
            // SAFETY: `dacl` is the descriptor's valid ACL; `AceCount` is its number of entries.
            let count = unsafe { (*dacl).AceCount };
            (0..u32::from(count)).all(|i| {
                let mut ace: *mut core::ffi::c_void = std::ptr::null_mut();
                // SAFETY: `i` is below the ACL's entry count; `ace` receives a pointer into the ACL.
                if unsafe { GetAce(dacl, i, &raw mut ace) } == 0 {
                    return false;
                }
                // SAFETY: every ACE starts with an ACE_HEADER.
                let header = unsafe { &*ace.cast::<ACE_HEADER>() };
                if u32::from(header.AceFlags) & INHERIT_ONLY_ACE != 0 {
                    // This entry applies only to children.
                    return true;
                }
                match u32::from(header.AceType) {
                    ACCESS_ALLOWED_ACE_TYPE => {
                        // SAFETY: an access-allowed ACE is an ACCESS_ALLOWED_ACE, its SID at `SidStart`.
                        trusted(unsafe { (&raw mut (*ace.cast::<ACCESS_ALLOWED_ACE>()).SidStart).cast() })
                    }
                    // A deny entry can only restrict access.
                    ACCESS_DENIED_ACE_TYPE => true,
                    // ned never writes object or callback grants.
                    _ => false,
                }
            })
        };
        // SAFETY: `descriptor` was allocated by GetNamedSecurityInfoW for this caller to free.
        unsafe { LocalFree(descriptor) };
        Ok(private)
    }
}

pub fn invalid_name_encoding(error: &io::Error) -> bool {
    cfg!(unix) && error.raw_os_error() == Some(libc::EILSEQ)
}

pub fn not_unicode(before: &str, after: &str) -> OsString {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStringExt as _;
        let mut bytes = before.as_bytes().to_vec();
        bytes.push(0xe9);
        bytes.extend_from_slice(after.as_bytes());
        OsString::from_vec(bytes)
    }
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStringExt as _;
        let mut wide: Vec<u16> = before.encode_utf16().collect();
        wide.push(0xD800);
        wide.extend(after.encode_utf16());
        OsString::from_wide(&wide)
    }
}

/// Give the job a Unix process group or a separate hidden Windows console for [`interrupt_group`].
pub fn own_interrupt_group(cmd: &mut std::process::Command) {
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt as _;
        cmd.process_group(0);
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt as _;
        cmd.creation_flags(windows_sys::Win32::System::Threading::CREATE_NO_WINDOW);
    }
}

/// On Windows the sender joins the job's console and receives its own `CTRL_BREAK_EVENT`.
#[allow(unsafe_code, reason = "kill takes plain numbers")]
pub fn interrupt_group(pid: u32) -> io::Result<()> {
    #[cfg(unix)]
    {
        let group = i32::try_from(pid).map_err(|_| io::Error::from(io::ErrorKind::InvalidInput))?;
        if group <= 1 {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        // SAFETY: plain call; a negative pid names the process group.
        if unsafe { libc::kill(-group, libc::SIGINT) } != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
    #[cfg(windows)]
    {
        windows_console::interrupt(pid)
    }
}

/// A Windows GUI child may never join the console. Unix children inherit the process group,
/// so this returns `true` there.
pub fn joined_its_terminal(pid: u32) -> bool {
    #[cfg(unix)]
    {
        let _ = pid;
        true
    }
    #[cfg(windows)]
    {
        windows_console::members(pid).is_ok_and(|members| {
            members
                .iter()
                .any(|&member| member != pid && member != std::process::id())
        })
    }
}

/// Joining a console changes it for the whole process. Restore the parent's console afterwards.
#[cfg(windows)]
#[allow(
    unsafe_code,
    reason = "the console calls have no safe wrapper; each call's contract is stated beside it"
)]
pub(crate) mod windows_console {
    use std::io;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::{Duration, Instant};

    use windows_sys::Win32::System::Console::{
        ATTACH_PARENT_PROCESS, AttachConsole, CTRL_BREAK_EVENT, FreeConsole, GenerateConsoleCtrlEvent,
        GetConsoleProcessList, SetConsoleCtrlHandler,
    };

    static VISIT: Mutex<()> = Mutex::new(());

    fn on_console_of<T>(pid: u32, f: impl FnOnce() -> io::Result<T>) -> io::Result<T> {
        let _one = VISIT.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        // SAFETY: plain calls; this process takes back its parent's console whatever happened.
        unsafe {
            FreeConsole();
            let done = if AttachConsole(pid) == 0 {
                Err(io::Error::last_os_error())
            } else {
                let done = f();
                FreeConsole();
                done
            };
            AttachConsole(ATTACH_PARENT_PROCESS);
            done
        }
    }

    static HEARD: AtomicBool = AtomicBool::new(false);

    unsafe extern "system" fn let_break_pass(kind: u32) -> windows_sys::core::BOOL {
        let ours = kind == CTRL_BREAK_EVENT;
        if ours {
            HEARD.store(true, Ordering::SeqCst);
        }
        windows_sys::core::BOOL::from(ours)
    }

    /// The console runs our handler on another thread. Wait for it before detaching.
    pub(super) fn interrupt(pid: u32) -> io::Result<()> {
        on_console_of(pid, || {
            HEARD.store(false, Ordering::SeqCst);
            // SAFETY: a valid handler, removed below once it has run (or never will).
            if unsafe { SetConsoleCtrlHandler(Some(let_break_pass), 1) } == 0 {
                return Err(io::Error::last_os_error());
            }
            // SAFETY: plain call; group 0 is every process of the job's console, this one included.
            let sent = if unsafe { GenerateConsoleCtrlEvent(CTRL_BREAK_EVENT, 0) } == 0 {
                Err(io::Error::last_os_error())
            } else {
                let deadline = Instant::now() + Duration::from_secs(5);
                while !HEARD.load(Ordering::SeqCst) && Instant::now() < deadline {
                    std::thread::sleep(Duration::from_millis(5));
                }
                if HEARD.load(Ordering::SeqCst) {
                    Ok(())
                } else {
                    Err(io::ErrorKind::TimedOut.into())
                }
            };
            // SAFETY: removes the handler added above.
            if unsafe { SetConsoleCtrlHandler(Some(let_break_pass), 0) } == 0 {
                return Err(io::Error::last_os_error());
            }
            sent
        })
    }

    pub(crate) fn members(pid: u32) -> io::Result<Vec<u32>> {
        on_console_of(pid, || {
            let mut pids = vec![0_u32; 64];
            // SAFETY: the buffer holds 64 ids.
            let count = unsafe { GetConsoleProcessList(pids.as_mut_ptr(), 64) } as usize;
            if count == 0 {
                return Err(io::Error::last_os_error());
            }
            pids.truncate(count.min(64));
            Ok(pids)
        })
    }
}

pub fn ended_by_interrupt(status: std::process::ExitStatus) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt as _;
        status.signal() == Some(libc::SIGINT)
    }
    #[cfg(windows)]
    {
        status.code() == Some(windows_sys::Win32::Foundation::STATUS_CONTROL_C_EXIT)
    }
}

#[cfg(unix)]
pub type LocalStream = std::os::unix::net::UnixStream;

/// Without Unix sockets all operations return [`io::ErrorKind::Unsupported`].
#[cfg(not(unix))]
#[derive(Debug)]
pub struct LocalStream(());

#[cfg(not(unix))]
fn no_unix_socket() -> io::Error {
    io::Error::new(io::ErrorKind::Unsupported, "no Unix sockets on this platform")
}

#[cfg(not(unix))]
impl LocalStream {
    pub fn connect(_path: impl AsRef<Path>) -> io::Result<Self> {
        Err(no_unix_socket())
    }

    pub fn set_read_timeout(&self, _timeout: Option<std::time::Duration>) -> io::Result<()> {
        Err(no_unix_socket())
    }

    pub fn try_clone(&self) -> io::Result<Self> {
        Err(no_unix_socket())
    }

    pub fn shutdown(&self, _how: std::net::Shutdown) -> io::Result<()> {
        Err(no_unix_socket())
    }
}

#[cfg(not(unix))]
impl io::Read for LocalStream {
    fn read(&mut self, _buf: &mut [u8]) -> io::Result<usize> {
        Err(no_unix_socket())
    }
}

#[cfg(not(unix))]
impl io::Write for LocalStream {
    fn write(&mut self, _buf: &[u8]) -> io::Result<usize> {
        Err(no_unix_socket())
    }

    fn flush(&mut self) -> io::Result<()> {
        Err(no_unix_socket())
    }
}

#[cfg(unix)]
pub type LocalListener = std::os::unix::net::UnixListener;

#[cfg(not(unix))]
#[derive(Debug)]
pub struct LocalListener(());

#[cfg(not(unix))]
impl LocalListener {
    pub fn bind(_path: impl AsRef<Path>) -> io::Result<Self> {
        Err(no_unix_socket())
    }

    pub fn accept(&self) -> io::Result<(LocalStream, ())> {
        Err(no_unix_socket())
    }
}

/// Leave a bound socket file with no listener.
pub fn socket_file(path: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        std::os::unix::net::UnixListener::bind(path).map(drop)
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        Err(io::Error::from(io::ErrorKind::Unsupported))
    }
}

/// Avoid waiting for a FIFO reader where `O_NONBLOCK` is available.
pub fn open_write_nonblocking(path: &Path) -> io::Result<File> {
    let mut options = std::fs::OpenOptions::new();
    options.write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.custom_flags(libc::O_NONBLOCK);
    }
    options.open(path)
}

/// Panics on Windows if Git for Windows is missing.
pub fn posix_tool(name: &str) -> OsString {
    match posix_tools() {
        Some(bins) => bins.posix.join(format!("{name}.exe")).into_os_string(),
        None => OsString::from(name),
    }
}

pub fn posix_sh() -> OsString {
    posix_tool("sh")
}

/// Windows shell scripts need this directory on `PATH`. Missing Git for Windows causes a panic.
pub fn posix_bin() -> Option<PathBuf> {
    posix_tools().map(|bins| bins.posix.clone())
}

fn posix_tools() -> Option<&'static GitBins> {
    if cfg!(windows) {
        Some(git_bins().unwrap_or_else(|| {
            panic!("this test runs POSIX tools, which Windows has only from Git for Windows: none found")
        }))
    } else {
        None
    }
}

struct GitBins {
    native: PathBuf,
    posix: PathBuf,
}

#[cfg(windows)]
impl GitBins {
    fn discover() -> &'static io::Result<Self> {
        static BIN: std::sync::OnceLock<io::Result<GitBins>> = std::sync::OnceLock::new();
        BIN.get_or_init(|| {
            let out = std::process::Command::new("git").arg("--exec-path").output()?;
            if !out.status.success() {
                return Err(io::Error::other(format!(
                    "git --exec-path exited with {}",
                    out.status
                )));
            }
            // git spells it with `/`. The tools' paths are Windows' own.
            let path = String::from_utf8(out.stdout).map_err(io::Error::other)?;
            let path = path.trim().replace('/', "\\");
            Self::from_exec_path(Path::new(&path))
                .ok_or_else(|| io::Error::other(format!("no Git for Windows tools beside {path:?}")))
        })
    }

    fn from_exec_path(exec_path: &Path) -> Option<Self> {
        // <root>\mingw64\libexec\git-core (or clangarm64, mingw32).
        let prefix = exec_path.parent()?.parent()?;
        let native = prefix.join("bin");
        let posix = prefix.parent()?.join("usr").join("bin");
        (native.join("git.exe").is_file() && posix.join("sh.exe").is_file()).then_some(Self { native, posix })
    }
}

/// A test with optional Git cases can skip a missing Git, but must report a broken installation.
#[cfg(all(test, windows, feature = "sys"))]
pub(crate) fn git_for_windows_installed() -> Result<bool, &'static io::Error> {
    match GitBins::discover() {
        Ok(_) => Ok(true),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(err) => Err(err),
    }
}

/// Git for Windows' native Git and shell directories, for PATH after a fixture's tools.
/// The cmd launcher would put its bundled ssh ahead of the fixture's ssh.
pub fn git_tool_dirs() -> impl Iterator<Item = OsString> {
    git_bins()
        .into_iter()
        .flat_map(|bins| [&bins.native, &bins.posix])
        .map(|dir| dir.as_os_str().to_owned())
}

fn git_bins() -> Option<&'static GitBins> {
    #[cfg(windows)]
    {
        GitBins::discover().as_ref().ok()
    }
    #[cfg(not(windows))]
    None
}

pub fn posix_program(name: &OsStr) -> OsString {
    if let Some(bins) = git_bins() {
        let text = name.to_string_lossy();
        let tool = text
            .strip_prefix("/usr/bin/")
            .or_else(|| text.strip_prefix("/bin/"))
            .unwrap_or(&text);
        if !tool.is_empty() && !tool.contains(['/', '\\']) {
            let exe = bins.posix.join(format!("{tool}.exe"));
            if exe.is_file() {
                return exe.into_os_string();
            }
        }
    }
    name.to_owned()
}

/// Writes an executable script in a child process. A concurrent test's fork could inherit a writer
/// opened in the test harness and keep the script busy (`ETXTBSY`) until exec.
#[cfg(all(any(test, feature = "test-hooks"), unix, feature = "sys"))]
pub(crate) fn write_tool(dir: &Path, name: &str, script: &str) {
    let path = dir.join(name);
    let status = std::process::Command::new("/bin/sh")
        .args(["-c", r#"printf '%s' "$1" > "$2""#, "sh", script])
        .arg(&path)
        .status()
        .unwrap_or_else(|err| panic!("writing {}: {err}", path.display()));
    assert!(status.success(), "writing {} failed: {status}", path.display());
    set_mode(&path, 0o755).unwrap_or_else(|err| panic!("making {} executable: {err}", path.display()));
}

/// Windows cannot run `#!` scripts directly. Use a `.cmd` wrapper with Git's shell and tools.
pub fn posix_script_program(script: &Path, dir: &Path) -> OsString {
    let Some(bins) = posix_tools() else {
        return script.as_os_str().to_owned();
    };
    batch_program(script, dir, &shell_command(bins, script))
}

fn shell_command(bins: &GitBins, script: &Path) -> String {
    let script = script.to_string_lossy().replace('\\', "/");
    format!(r#""{}" "{script}" %*"#, bins.posix.join("sh.exe").display())
}

fn batch_program(script: &Path, dir: &Path, commands: &str) -> OsString {
    let name = script
        .file_name()
        .unwrap_or_else(|| panic!("{} names no file", script.display()));
    let mut batch_name = name.to_owned();
    batch_name.push(".cmd");
    let program = dir.join(batch_name);
    let path = std::env::join_paths(git_tool_dirs()).unwrap_or_else(|err| panic!("Git's PATH: {err}"));
    let batch = format!(
        "@echo off\r\nset \"PATH={};%PATH%\"\r\n{commands}\r\n",
        path.to_string_lossy(),
    );
    std::fs::create_dir_all(dir)
        .and_then(|()| std::fs::write(&program, batch))
        .unwrap_or_else(|err| panic!("the batch file {}: {err}", program.display()));
    program.into_os_string()
}

/// Copies a batch wrapper with a first line that cmd writes itself. Returns the copy's path and
/// the bytes that should precede its child's output.
pub fn marked_batch_copy(program: &OsStr) -> io::Result<(OsString, &'static [u8])> {
    const MARKER: &str = "cmd-marker\r\n";
    let marked = Path::new(program).with_extension("marked.cmd");
    let batch = fs::read_to_string(program)?;
    fs::write(&marked, format!("@echo {MARKER}{batch}"))?;
    Ok((marked.into_os_string(), MARKER.as_bytes()))
}

/// A shell fragment with Git's arguments. Standard input and output belong to Git.
pub enum GitHook<'a> {
    /// A failing hook prevents Git from running.
    Before(&'a str),
    /// Runs after Git succeeds, with its output pipe still open.
    After(&'a str),
}

/// Writes a Git wrapper for a test. On Windows cmd runs native Git directly,
/// so neither its arguments nor its output go through the MSYS shell.
pub fn git_wrapper(script: &Path, hook: GitHook<'_>) -> OsString {
    let install = |body: &str| {
        fs::write(script, format!("#!/bin/sh\n{body}\n"))
            .and_then(|()| set_mode(script, 0o755))
            .unwrap_or_else(|err| panic!("the Git wrapper {}: {err}", script.display()));
    };
    let Some(bins) = posix_tools() else {
        // A successful exit (or exec) in the hook must still let the wrapper run Git.
        let shell = |body: &str| format!("(\n{body}\n) </dev/null >/dev/null");
        match hook {
            GitHook::Before(body) => install(&format!("{} || exit $?\nexec git \"$@\"", shell(body))),
            GitHook::After(body) => install(&format!("git \"$@\" || exit $?\n{}", shell(body))),
        }
        return script.as_os_str().to_owned();
    };
    // cmd keeps the pipes open between commands. Keep MSYS off Git's pipes even for a before hook.
    let shell = format!("{} <nul >nul", shell_command(bins, script));
    let git = format!(r#""{}" %*"#, bins.native.join("git.exe").display());
    let (body, first, last) = match hook {
        GitHook::Before(body) => (body, shell, git),
        GitHook::After(body) => (body, git, shell),
    };
    install(body);
    git_batch_wrapper(script, &first, &last)
}

fn git_batch_wrapper(script: &Path, first: &str, last: &str) -> OsString {
    let commands = format!("{first}\r\nif not \"%errorlevel%\"==\"0\" exit /b %errorlevel%\r\n{last}");
    batch_program(script, script.parent().unwrap_or(Path::new(".")), &commands)
}

pub fn posix_argv<S: AsRef<OsStr>>(argv: &[S]) -> Vec<OsString> {
    argv.iter()
        .enumerate()
        .map(|(i, arg)| {
            if i == 0 {
                posix_program(arg.as_ref())
            } else {
                arg.as_ref().to_owned()
            }
        })
        .collect()
}

pub fn path_with_posix_bin(path: Option<OsString>) -> Option<OsString> {
    let Some(bin) = posix_bin() else {
        return path;
    };
    let rest = path.iter().flat_map(std::env::split_paths);
    std::env::join_paths(std::iter::once(bin).chain(rest)).ok()
}

/// Only tests that need POSIX tools should fail when they are missing.
pub fn harness_posix_env() -> Vec<(OsString, OsString)> {
    if git_bins().is_none() {
        return Vec::new();
    }
    posix_env()
}

/// Use for children outside ned's environment policy. For ned jobs apply [`path_with_posix_bin`]
/// to the policy's `PATH`.
pub fn posix_env() -> Vec<(OsString, OsString)> {
    if posix_tools().is_none() {
        return Vec::new();
    }
    path_with_posix_bin(std::env::var_os("PATH"))
        .map(|path| (OsString::from("PATH"), path))
        .into_iter()
        .collect()
}

/// Windows maps both termination and hangup to `CTRL_CLOSE_EVENT`.
#[cfg(feature = "sys")]
pub fn terminate_self(hang_up: bool) {
    if cfg!(windows) {
        #[cfg(windows)]
        assert!(crate::proc::signal::close_console(), "something listens");
        return;
    }
    let signal = if hang_up { "-HUP" } else { "-TERM" };
    let status = std::process::Command::new("kill")
        .args([signal, &std::process::id().to_string()])
        .status()
        .unwrap_or_else(|err| panic!("kill runs: {err}"));
    assert!(status.success(), "kill {signal}: {status}");
}

/// Launch a test agent like Lua's `t.stand_in`. Each Python script has a PowerShell twin on Windows.
pub fn stand_in(script: &Path) -> Vec<OsString> {
    if cfg!(windows) {
        vec![
            "powershell.exe".into(),
            "-NoProfile".into(),
            "-NonInteractive".into(),
            "-ExecutionPolicy".into(),
            "Bypass".into(),
            "-File".into(),
            script.with_extension("ps1").into_os_string(),
        ]
    } else {
        vec!["python3".into(), "-I".into(), script.into()]
    }
}

/// A native interactive shell with job control and no user startup files.
pub fn interactive_shell() -> Vec<OsString> {
    let words: &[&str] = if cfg!(windows) {
        &["powershell.exe", "-NoLogo", "-NoProfile"]
    } else if cfg!(target_os = "macos") {
        &["/bin/zsh", "-f", "-i"]
    } else {
        &["/bin/sh", "-i"]
    };
    words.iter().map(OsString::from).collect()
}

pub fn posix_shell_vars() -> Vec<(OsString, OsString)> {
    if posix_tools().is_none() {
        return vec![(OsString::from("SHELL"), OsString::from("/bin/sh"))];
    }
    let mut vars = vec![(OsString::from("ComSpec"), posix_sh())];
    vars.extend(posix_env());
    vars
}

pub fn windows_of(pid: u32) -> Vec<isize> {
    #[cfg(windows)]
    {
        windows_gui::windows_of(pid)
    }
    #[cfg(not(windows))]
    {
        let _ = pid;
        Vec::new()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PostedKey {
    Down,
    Up,
    PageDown,
    PageUp,
}

/// The input destination of a single-window bench child. On macOS AppKit routes events posted
/// to that process to its key window. On Windows each message names the window directly.
#[cfg(all(feature = "gui", feature = "test-hooks"))]
#[derive(Clone, Copy, Debug)]
pub struct KeyTarget {
    #[cfg(target_os = "macos")]
    pid: i32,
    #[cfg(not(target_os = "macos"))]
    window: isize,
}

#[cfg(all(feature = "gui", feature = "test-hooks"))]
impl KeyTarget {
    pub const SUPPORTED: bool = cfg!(any(windows, target_os = "macos"));

    /// Finds the target after the child has shown its first frame.
    pub fn of(pid: u32) -> Option<Self> {
        #[cfg(target_os = "macos")]
        {
            let pid = i32::try_from(pid).ok().filter(|pid| *pid > 0)?;
            objc2_app_kit::NSRunningApplication::runningApplicationWithProcessIdentifier(pid)?;
            Some(Self { pid })
        }
        #[cfg(not(target_os = "macos"))]
        windows_of(pid).first().map(|&window| Self { window })
    }

    /// Brings the child forward for presentation feedback and checks access to native input.
    pub fn prepare(self) -> io::Result<()> {
        #[cfg(target_os = "macos")]
        {
            use objc2_app_kit::{NSApplicationActivationOptions, NSRunningApplication};
            if !objc2_core_graphics::CGPreflightPostEventAccess() {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "macOS Accessibility permission is required to post B56's keys",
                ));
            }
            let app = NSRunningApplication::runningApplicationWithProcessIdentifier(self.pid)
                .ok_or_else(|| io::Error::other("ned-editor exited"))?;
            let active = app.activateWithOptions(NSApplicationActivationOptions::empty());
            println!(
                "bench b56: ned-editor pid {}, activation requested: {active}",
                self.pid
            );
        }
        #[cfg(not(target_os = "macos"))]
        {
            let active = bring_to_front(self.window);
            println!(
                "bench b56: window {:#x}, {:?} pixels, foreground: {active}",
                self.window,
                window_size(self.window)
            );
        }
        Ok(())
    }

    pub fn post(self, key: PostedKey) -> bool {
        #[cfg(target_os = "macos")]
        {
            use objc2_core_graphics::{CGEvent, CGEventFlags};
            let code = match key {
                PostedKey::Down => 0x7d,
                PostedKey::Up => 0x7e,
                PostedKey::PageDown => 0x79,
                PostedKey::PageUp => 0x74,
            };
            let (Some(down), Some(up)) = (
                CGEvent::new_keyboard_event(None, code, true),
                CGEvent::new_keyboard_event(None, code, false),
            ) else {
                return false;
            };
            for event in [down, up] {
                CGEvent::set_flags(Some(&event), CGEventFlags::empty());
                CGEvent::post_to_pid(self.pid, Some(&event));
            }
            true
        }
        #[cfg(not(target_os = "macos"))]
        post_key(self.window, key)
    }

    pub fn close(self) {
        #[cfg(target_os = "macos")]
        if let Some(app) =
            objc2_app_kit::NSRunningApplication::runningApplicationWithProcessIdentifier(self.pid)
        {
            app.terminate();
        }
        #[cfg(not(target_os = "macos"))]
        post_close(self.window);
    }
}

/// Target the child window directly. `SendInput` could type into any focused window.
pub fn post_key(window: isize, key: PostedKey) -> bool {
    #[cfg(windows)]
    {
        windows_gui::post_key(window, key)
    }
    #[cfg(not(windows))]
    {
        let _ = (window, key);
        false
    }
}

pub fn post_close(window: isize) -> bool {
    #[cfg(windows)]
    {
        crate::desktop_windows::post_close(window as _).is_ok()
    }
    #[cfg(not(windows))]
    {
        let _ = window;
        false
    }
}

/// Covered windows may lack frame presentation times. Windows can refuse foreground access
/// depending on which process last received input.
pub fn bring_to_front(window: isize) -> bool {
    #[cfg(windows)]
    {
        windows_gui::bring_to_front(window)
    }
    #[cfg(not(windows))]
    {
        let _ = window;
        false
    }
}

/// Display sleep prevents frame presentation timestamps on Windows.
#[must_use = "the display stays on while the guard lives"]
pub fn display_on() -> DisplayOn {
    #[cfg(windows)]
    windows_gui::display_on(true);
    DisplayOn
}

#[derive(Debug)]
pub struct DisplayOn;

impl Drop for DisplayOn {
    fn drop(&mut self) {
        #[cfg(windows)]
        windows_gui::display_on(false);
    }
}

pub fn window_size(window: isize) -> Option<(i32, i32)> {
    #[cfg(windows)]
    {
        windows_gui::window_size(window)
    }
    #[cfg(not(windows))]
    {
        let _ = window;
        None
    }
}

pub fn is_foreground(window: isize) -> bool {
    #[cfg(windows)]
    {
        windows_gui::is_foreground(window)
    }
    #[cfg(not(windows))]
    {
        let _ = window;
        false
    }
}

#[cfg(windows)]
#[allow(
    unsafe_code,
    reason = "the window calls have no safe wrapper; each call's contract is stated beside it"
)]
mod windows_gui {
    use windows_sys::Win32::Foundation::RECT;
    use windows_sys::Win32::Foundation::{HWND, WPARAM};
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        GetForegroundWindow, GetWindowRect, HWND_TOPMOST, IsWindowVisible, PostMessageW, SW_SHOWNOACTIVATE,
        SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SetForegroundWindow, SetWindowPos, ShowWindow, WM_KEYDOWN,
        WM_KEYUP,
    };

    fn hwnd(window: isize) -> HWND {
        window as HWND
    }

    pub(super) fn windows_of(pid: u32) -> Vec<isize> {
        let mut found = Vec::new();
        let _ = crate::desktop_windows::for_process(pid, |window| {
            // SAFETY: the window handle comes from EnumWindows.
            if unsafe { IsWindowVisible(window) } != 0 {
                found.push(window as isize);
            }
            Ok(())
        });
        found
    }

    pub(super) fn post_key(window: isize, key: super::PostedKey) -> bool {
        use super::PostedKey;
        // VK_DOWN / VK_UP / VK_NEXT / VK_PRIOR with their scan codes, extended keys (bit 24); the
        // release has the previous state and transition bits (30, 31) set.
        let (vk, scan): (WPARAM, isize) = match key {
            PostedKey::Down => (0x28, 0x50),
            PostedKey::Up => (0x26, 0x48),
            PostedKey::PageDown => (0x22, 0x51),
            PostedKey::PageUp => (0x21, 0x49),
        };
        let press = 1 | (scan << 16) | (1 << 24);
        let release = press | (1 << 30) | (1 << 31);
        // SAFETY: posting to a window handle; a stale one only fails.
        unsafe {
            PostMessageW(hwnd(window), WM_KEYDOWN, vk, press) != 0
                && PostMessageW(hwnd(window), WM_KEYUP, vk, release) != 0
        }
    }

    pub(super) fn bring_to_front(window: isize) -> bool {
        // SAFETY: plain calls on a window handle; a stale one only fails.
        unsafe {
            ShowWindow(hwnd(window), SW_SHOWNOACTIVATE);
            SetWindowPos(
                hwnd(window),
                HWND_TOPMOST,
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
            );
            SetForegroundWindow(hwnd(window));
        }
        is_foreground(window)
    }

    pub(super) fn display_on(on: bool) {
        use windows_sys::Win32::System::Power::{
            ES_CONTINUOUS, ES_DISPLAY_REQUIRED, SetThreadExecutionState,
        };
        let state = if on {
            ES_CONTINUOUS | ES_DISPLAY_REQUIRED
        } else {
            ES_CONTINUOUS
        };
        // SAFETY: a plain call; it sets this thread's state only.
        unsafe { SetThreadExecutionState(state) };
    }

    pub(super) fn window_size(window: isize) -> Option<(i32, i32)> {
        let mut rect = RECT {
            left: 0,
            top: 0,
            right: 0,
            bottom: 0,
        };
        // SAFETY: `rect` is a valid RECT to write; a stale handle only fails.
        (unsafe { GetWindowRect(hwnd(window), &raw mut rect) } != 0)
            .then_some((rect.right - rect.left, rect.bottom - rect.top))
    }

    pub(super) fn is_foreground(window: isize) -> bool {
        // SAFETY: a plain query.
        unsafe { GetForegroundWindow() as isize == window }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ThreadCounts {
    /// The process's first thread: `ned-editor`'s UI thread.
    pub main: bool,
    pub name: String,
    pub cpu: Duration,
    /// A thread that sleeps and wakes counts as one context switch.
    pub switches: u64,
}

pub fn threads_of(pid: u32) -> io::Result<Vec<ThreadCounts>> {
    counts::threads_of(pid)
}

/// The CPU time of process `pid` so far, user and system, its ended threads included.
pub fn process_cpu(pid: u32) -> io::Result<Duration> {
    counts::process_cpu(pid)
}

/// Linux run queue delay excludes time asleep or blocked on a lock.
pub fn thread_run_queue_time() -> Option<Duration> {
    #[cfg(target_os = "linux")]
    {
        // schedstat reports execution time, run queue delay (both in ns), then timeslices.
        let stat = fs::read_to_string("/proc/thread-self/schedstat").ok()?;
        let nanos = stat.split_whitespace().nth(1)?.parse().ok()?;
        Some(Duration::from_nanos(nanos))
    }
    #[cfg(not(target_os = "linux"))]
    {
        None
    }
}

#[cfg(target_os = "linux")]
#[allow(unsafe_code, reason = "sysconf(3)")]
mod counts {
    use std::fs;
    use std::io;
    use std::path::Path;
    use std::time::Duration;

    use super::ThreadCounts;

    pub fn threads_of(pid: u32) -> io::Result<Vec<ThreadCounts>> {
        let mut threads = Vec::new();
        for entry in fs::read_dir(format!("/proc/{pid}/task"))? {
            let dir = entry?.path();
            let main = dir
                .file_name()
                .is_some_and(|tid| tid.to_string_lossy() == pid.to_string());
            let status = fs::read_to_string(dir.join("status")).unwrap_or_default();
            threads.push(ThreadCounts {
                main,
                name: fs::read_to_string(dir.join("comm"))
                    .unwrap_or_default()
                    .trim_end()
                    .to_owned(),
                cpu: cpu_of(&dir.join("stat")),
                switches: switches(&status),
            });
        }
        Ok(threads)
    }

    pub fn process_cpu(pid: u32) -> io::Result<Duration> {
        let stat = format!("/proc/{pid}/stat");
        fs::metadata(&stat)?;
        Ok(cpu_of(Path::new(&stat)))
    }

    /// The user and system time of a `/proc` `stat` file: its 14th and 15th fields, counted after the
    /// name in parentheses, which may hold spaces.
    fn cpu_of(stat: &Path) -> Duration {
        let text = fs::read_to_string(stat).unwrap_or_default();
        let Some((_, fields)) = text.rsplit_once(')') else {
            return Duration::ZERO;
        };
        let ticks: u64 = fields
            .split_whitespace()
            .skip(11)
            .take(2)
            .filter_map(|ticks| ticks.parse::<u64>().ok())
            .sum();
        // SAFETY: `sysconf` takes no pointer and only reads the system's configuration.
        let per_second = u64::try_from(unsafe { libc::sysconf(libc::_SC_CLK_TCK) })
            .ok()
            .filter(|&hz| hz > 0)
            .unwrap_or(100);
        Duration::from_secs_f64(ticks as f64 / per_second as f64)
    }

    fn switches(status: &str) -> u64 {
        status
            .lines()
            .filter_map(|line| {
                line.strip_prefix("voluntary_ctxt_switches:")
                    .or_else(|| line.strip_prefix("nonvoluntary_ctxt_switches:"))
            })
            .filter_map(|count| count.trim().parse::<u64>().ok())
            .sum()
    }
}

#[cfg(windows)]
#[allow(
    unsafe_code,
    reason = "NtQuerySystemInformation, OpenThread, GetThreadDescription and GetProcessTimes"
)]
mod counts {
    use std::io;
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
    use std::time::Duration;

    use windows_sys::Wdk::System::SystemInformation::{NtQuerySystemInformation, SystemProcessInformation};
    use windows_sys::Win32::Foundation::{FILETIME, LocalFree, STATUS_INFO_LENGTH_MISMATCH};
    use windows_sys::Win32::System::Threading::{
        GetProcessTimes, GetThreadDescription, OpenProcess, OpenThread, PROCESS_QUERY_LIMITED_INFORMATION,
        THREAD_QUERY_LIMITED_INFORMATION,
    };
    use windows_sys::Win32::System::WindowsProgramming::{
        SYSTEM_PROCESS_INFORMATION, SYSTEM_THREAD_INFORMATION,
    };

    use super::ThreadCounts;

    /// 100 ns units, as the system counts CPU time.
    fn duration(units: u64) -> Duration {
        Duration::from_nanos(units.saturating_mul(100))
    }

    pub fn threads_of(pid: u32) -> io::Result<Vec<ThreadCounts>> {
        let list = process_list()?;
        let entry_size = size_of::<SYSTEM_PROCESS_INFORMATION>();
        let mut at = 0_usize;
        while let Some(entry) = list.get(at..at + entry_size) {
            // SAFETY: the bytes hold a whole entry the system wrote; it is read unaligned.
            let process: SYSTEM_PROCESS_INFORMATION = unsafe {
                entry
                    .as_ptr()
                    .cast::<SYSTEM_PROCESS_INFORMATION>()
                    .read_unaligned()
            };
            if process.UniqueProcessId as usize == pid as usize {
                return Ok(threads(&list[at + entry_size..], process.NumberOfThreads));
            }
            if process.NextEntryOffset == 0 {
                break;
            }
            at += process.NextEntryOffset as usize;
        }
        Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!("no process {pid}"),
        ))
    }

    /// Treat the earliest started thread as the main thread.
    fn threads(entries: &[u8], count: u32) -> Vec<ThreadCounts> {
        let mut found: Vec<(i64, ThreadCounts)> = entries
            .as_chunks::<{ size_of::<SYSTEM_THREAD_INFORMATION>() }>()
            .0
            .iter()
            .take(count as usize)
            .map(|bytes| {
                // SAFETY: the chunk holds a whole entry the system wrote; it is read unaligned.
                let thread: SYSTEM_THREAD_INFORMATION = unsafe {
                    bytes
                        .as_ptr()
                        .cast::<SYSTEM_THREAD_INFORMATION>()
                        .read_unaligned()
                };
                // `Reserved1` is the kernel, user and creation times; `Reserved3` the context switches.
                let [kernel, user, created] = thread.Reserved1;
                let cpu = duration(kernel.unsigned_abs() + user.unsigned_abs());
                let counts = ThreadCounts {
                    main: false,
                    name: name_of(thread.ClientId.UniqueThread as usize as u32),
                    cpu,
                    switches: u64::from(thread.Reserved3),
                };
                (created, counts)
            })
            .collect();
        if let Some((_, first)) = found.iter_mut().min_by_key(|(created, _)| *created) {
            first.main = true;
        }
        found.into_iter().map(|(_, counts)| counts).collect()
    }

    fn process_list() -> io::Result<Vec<u8>> {
        let mut size = 1_u32 << 20;
        loop {
            let mut buf = vec![0_u8; size as usize];
            let mut needed = 0_u32;
            // SAFETY: the buffer is valid for writes of `size` bytes, which the call is told.
            let status = unsafe {
                NtQuerySystemInformation(
                    SystemProcessInformation,
                    buf.as_mut_ptr().cast(),
                    size,
                    &raw mut needed,
                )
            };
            if status == STATUS_INFO_LENGTH_MISMATCH {
                size = needed.max(size).saturating_mul(2);
                continue;
            }
            if status < 0 {
                return Err(io::Error::other(format!("NtQuerySystemInformation: {status:#x}")));
            }
            buf.truncate(needed as usize);
            return Ok(buf);
        }
    }

    fn name_of(tid: u32) -> String {
        // SAFETY: OpenThread takes plain values and returns a new handle or null.
        let handle = unsafe { OpenThread(THREAD_QUERY_LIMITED_INFORMATION, 0, tid) };
        if handle.is_null() {
            return String::new();
        }
        // SAFETY: the handle was just opened, and nothing else owns it.
        let thread = unsafe { OwnedHandle::from_raw_handle(handle) };
        let mut text = std::ptr::null_mut();
        // SAFETY: the handle has the query right; `text` receives a string the call allocates.
        if unsafe { GetThreadDescription(thread.as_raw_handle(), &raw mut text) } < 0 || text.is_null() {
            return String::new();
        }
        // SAFETY: the description is a NUL-terminated UTF-16 string the call allocated.
        let len = (0..).take_while(|&i| unsafe { *text.add(i) } != 0).count();
        // SAFETY: `len` units were just read.
        let name = String::from_utf16_lossy(unsafe { std::slice::from_raw_parts(text, len) });
        // SAFETY: the string was allocated with LocalAlloc, as GetThreadDescription documents.
        unsafe { LocalFree(text.cast()) };
        name
    }

    pub fn process_cpu(pid: u32) -> io::Result<Duration> {
        // SAFETY: OpenProcess takes plain values and returns a new handle or null.
        let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
        if handle.is_null() {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: the handle was just opened, and nothing else owns it.
        let process = unsafe { OwnedHandle::from_raw_handle(handle) };
        let zero = FILETIME {
            dwLowDateTime: 0,
            dwHighDateTime: 0,
        };
        let (mut created, mut exited, mut kernel, mut user) = (zero, zero, zero, zero);
        // SAFETY: the handle has the query right; the four pointers are to live FILETIMEs.
        let ok = unsafe {
            GetProcessTimes(
                process.as_raw_handle(),
                &raw mut created,
                &raw mut exited,
                &raw mut kernel,
                &raw mut user,
            )
        };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        let units = |t: FILETIME| u64::from(t.dwHighDateTime) << 32 | u64::from(t.dwLowDateTime);
        Ok(duration(units(kernel) + units(user)))
    }
}

#[cfg(not(any(target_os = "linux", windows)))]
mod counts {
    use std::io;
    use std::time::Duration;

    use super::ThreadCounts;

    fn unsupported() -> io::Error {
        io::Error::new(
            io::ErrorKind::Unsupported,
            "thread counters are read on Linux and Windows",
        )
    }

    pub fn threads_of(_: u32) -> io::Result<Vec<ThreadCounts>> {
        Err(unsupported())
    }

    pub fn process_cpu(_: u32) -> io::Result<Duration> {
        Err(unsupported())
    }
}

/// Runs a supervisor test in both console and GUI processes on Windows, once elsewhere.
#[cfg(feature = "sys")]
pub fn supervisor_test(name: &'static str, test: impl FnOnce()) {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt as _;
        use windows_sys::Win32::System::Threading::{CREATE_NO_WINDOW, DETACHED_PROCESS};
        const INNER: &str = "NED_TEST_SUPERVISOR";
        if let Ok(mode) = std::env::var(INNER) {
            crate::proc::windows::interrupt_sender(&["--exact", name, "--nocapture"]);
            assert_eq!(crate::proc::windows::has_console(), mode == "console");
            test();
            println!("completed {name} in {mode}");
            return;
        }
        for (mode, flags) in [("console", CREATE_NO_WINDOW), ("gui", DETACHED_PROCESS)] {
            let mut cmd = std::process::Command::new(std::env::current_exe().expect("test executable"));
            cmd.args(["--exact", name, "--nocapture"])
                .env(INNER, mode)
                .stdout(std::process::Stdio::piped())
                .creation_flags(flags);
            let out = ned_base::spawn_lock::spawn(&mut cmd)
                .and_then(std::process::Child::wait_with_output)
                .expect("supervisor test");
            let text = String::from_utf8_lossy(&out.stdout);
            assert!(
                out.status.success() && text.contains(&format!("completed {name} in {mode}")),
                "{name} ({mode}): {} {text}",
                out.status
            );
        }
    }
    #[cfg(not(windows))]
    {
        let _ = name;
        test();
    }
}

/// Unix jobs run in a separate session, so this always returns true there.
pub fn without_console(pid: u32) -> bool {
    #[cfg(windows)]
    {
        use windows_sys::Win32::Foundation::ERROR_INVALID_HANDLE;
        windows_console::members(pid)
            .is_err_and(|e| e.raw_os_error() == Some(ERROR_INVALID_HANDLE.cast_signed()))
    }
    #[cfg(not(windows))]
    {
        let _ = pid;
        true
    }
}
