// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

//! Windows shell verbs, the elevated save helper and the Recycle Bin.

#![allow(
    unsafe_code,
    reason = "shell associations, execution and COM transfers have no safe wrapper"
)]

use std::ffi::{OsStr, OsString};
use std::io;
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::os::windows::io::{FromRawHandle, OwnedHandle};
use std::path::{Path, PathBuf};
use std::ptr;

use windows::Win32::System::Com::{
    COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE, CoInitializeEx, CoTaskMemFree, CoUninitialize,
};
use windows::Win32::UI::Shell::{
    BHID_Transfer, COPYENGINE_E_RECYCLE_BIN_NOT_FOUND, COPYENGINE_E_RECYCLE_FORCE_NUKE,
    COPYENGINE_E_RECYCLE_PATH_TOO_LONG, COPYENGINE_E_RECYCLE_SIZE_TOO_BIG, FOLDERID_RecycleBinFolder,
    IShellItem, ITransferSource, KF_FLAG_DEFAULT, SHCreateItemFromParsingName, SHGetKnownFolderItem,
    SIGDN_FILESYSPATH, TSF_NORMAL,
};
use windows::core::{HRESULT, PCWSTR};
use windows_sys::Win32::Foundation::{S_FALSE, S_OK};
use windows_sys::Win32::UI::Shell::{
    ASSOCF, ASSOCF_INIT_IGNOREUNKNOWN, ASSOCF_IS_PROTOCOL, ASSOCF_NOTRUNCATE, ASSOCSTR, ASSOCSTR_COMMAND,
    ASSOCSTR_DDECOMMAND, ASSOCSTR_DELEGATEEXECUTE, ASSOCSTR_DROPTARGET, AssocQueryStringW,
    SEE_MASK_FLAG_NO_UI, SEE_MASK_NOASYNC, SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW, ShellExecuteExW,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{SHOW_WINDOW_CMD, SW_HIDE, SW_SHOWNORMAL};

use crate::env::shell::ShellKind;
use crate::fs::{EntryId, local};
use crate::ipc::windows::wide;
use crate::proc::inspect_windows::split_command_line;
use crate::proc::windows::quote_arg;

/// The shell's association lookup and verb handlers use COM on the calling thread.
struct Shell(HRESULT);

impl Shell {
    fn enter() -> Self {
        // SAFETY: balance a successful initialization, including S_FALSE, when leaving this thread.
        Self(unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE) })
    }

    /// With `SEE_MASK_NOCLOSEPROCESS` the caller owns any returned process handle.
    fn execute(
        &self,
        verb: Option<&str>,
        file: &OsStr,
        args: &[OsString],
        cwd: Option<&Path>,
        show: SHOW_WINDOW_CMD,
        flags: u32,
    ) -> io::Result<Option<OwnedHandle>> {
        let verb = verb.map(|v| wide(OsStr::new(v)));
        let cwd = cwd.map(|p| wide(p.as_os_str()));
        let file = wide(file);
        let mut line = Vec::new();
        for arg in args {
            if !line.is_empty() {
                line.push(u16::from(b' '));
            }
            quote_arg(&mut line, arg);
        }
        line.push(0);
        let mut info = SHELLEXECUTEINFOW {
            cbSize: size_of::<SHELLEXECUTEINFOW>() as u32,
            fMask: SEE_MASK_NOASYNC | flags,
            lpVerb: verb.as_ref().map_or(ptr::null(), |v| v.as_ptr()),
            lpDirectory: cwd.as_ref().map_or(ptr::null(), |d| d.as_ptr()),
            lpFile: file.as_ptr(),
            lpParameters: if args.is_empty() {
                ptr::null()
            } else {
                line.as_ptr()
            },
            nShow: show,
            ..Default::default()
        };
        // SAFETY: the strings and output structure live through the synchronous shell call.
        let started = unsafe { ShellExecuteExW(&raw mut info) };
        if started == 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: the shell transfers ownership of any non-null process handle it returns.
        Ok((!info.hProcess.is_null()).then(|| unsafe { OwnedHandle::from_raw_handle(info.hProcess) }))
    }
}

impl Drop for Shell {
    fn drop(&mut self) {
        if self.0.is_ok() {
            // SAFETY: pairs the successful CoInitializeEx on this thread.
            unsafe { CoUninitialize() };
        }
    }
}

/// Ask for a move to the Recycle Bin. A shell delete with undo enabled can
/// permanently delete an entry when the volume cannot recycle it.
pub(crate) fn recycle(path: &Path, entry: &EntryId) -> io::Result<()> {
    let path = recycle_path(path)?;
    let name = wide(path.as_os_str());
    let shell = Shell::enter();
    shell.0.ok()?;

    // SAFETY: the path is NUL-terminated. All shell objects stay on this
    // thread and are dropped before the apartment guard.
    let (item, source, bin) = unsafe {
        let item: IShellItem = SHCreateItemFromParsingName(PCWSTR(name.as_ptr()), None)?;
        let source: ITransferSource = item.GetParent()?.BindToHandler(None, &BHID_Transfer)?;
        let bin: IShellItem = SHGetKnownFolderItem(&FOLDERID_RecycleBinFolder, KF_FLAG_DEFAULT, None)?;
        (item, source, bin)
    };

    // The shell can normalize a name. Even two links to the same file are
    // different entries, so check both the spelling and the identity.
    if shell_path(&item)? != path {
        return Err(io::Error::other("Windows resolved the name to a different path"));
    }
    entry.check(&local::entry_id(&path)?)?;

    // SAFETY: the source is the item's parent and the destination is the
    // current user's Recycle Bin. No interface leaves this apartment.
    unsafe { source.RecycleItem(&item, &bin, TSF_NORMAL.0.cast_unsigned()) }
        .map(drop)
        .map_err(|err| match err.code() {
            COPYENGINE_E_RECYCLE_BIN_NOT_FOUND | COPYENGINE_E_RECYCLE_FORCE_NUKE => {
                io::Error::other("the Recycle Bin is unavailable for this entry")
            }
            COPYENGINE_E_RECYCLE_SIZE_TOO_BIG => io::Error::other("too large for the Recycle Bin"),
            COPYENGINE_E_RECYCLE_PATH_TOO_LONG => io::Error::other("path too long for the Recycle Bin"),
            _ => io::Error::other(format!("cannot move to the Recycle Bin: {err}")),
        })
}

fn recycle_path(path: &Path) -> io::Result<PathBuf> {
    let path = crate::path::native(&crate::path::into_shown(path.to_owned()));
    let bytes = path.as_os_str().as_encoded_bytes();
    if !crate::path::has_drive_prefix(bytes) || !path.is_absolute() || path.file_name().is_none() {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "the Recycle Bin needs an entry on a local drive",
        ));
    }

    // Shell parsing must not turn a stream into its containing file or
    // strip trailing dots and spaces from a verbatim name.
    if bytes.contains(&0)
        || bytes[2..].contains(&b':')
        || bytes
            .split(|&b| b == b'\\')
            .any(|part| matches!(part.last(), Some(b'.' | b' ')))
    {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    Ok(path)
}

fn shell_path(item: &IShellItem) -> io::Result<PathBuf> {
    // SAFETY: GetDisplayName returns a NUL-terminated string owned by the
    // caller. Copy it before releasing the shell allocation.
    unsafe {
        let name = item.GetDisplayName(SIGDN_FILESYSPATH)?;
        let path = OsString::from_wide(name.as_wide());
        CoTaskMemFree(Some(name.as_ptr().cast()));
        Ok(PathBuf::from(path))
    }
}

pub(super) fn start_helper(verb: &str, program: &Path, args: &[OsString]) -> io::Result<OwnedHandle> {
    Shell::enter()
        .execute(
            Some(verb),
            program.as_os_str(),
            args,
            Some(&crate::dirs::system_drive_root()?),
            SW_HIDE,
            SEE_MASK_NOCLOSEPROCESS | SEE_MASK_FLAG_NO_UI,
        )?
        .ok_or_else(|| io::Error::other("the elevated helper left no process to wait for"))
}

pub(crate) struct Association {
    pub(crate) target: OsString,
    pub(crate) command: Option<(OsString, Vec<OsString>)>,
}

/// A `None` command leaves the target to the shell.
pub(crate) fn association(target: &OsStr, cwd: &Path) -> io::Result<Association> {
    let local_file = target
        .to_str()
        .filter(|uri| crate::file_uri::path_part(uri).is_some())
        .and_then(crate::file_uri::to_path);
    let target = local_file.as_deref().map_or(target, Path::as_os_str);
    if target.as_encoded_bytes().contains(&0) || cwd.as_os_str().as_encoded_bytes().contains(&0) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "a NUL in the target or directory",
        ));
    }
    let (key, flags, target) = if let Some(scheme) = uri_scheme(target) {
        // A `file:` URL without a local path, such as a network share, goes to the shell.
        let key = (!scheme.eq_ignore_ascii_case("file")).then(|| OsString::from(scheme));
        (key, ASSOCF_IS_PROTOCOL, target.to_owned())
    } else {
        // %1 can be argv[0] (the exefile association). A relative file belongs to cwd, even
        // when another executable with the same name is on the child's PATH.
        let absolute = std::path::absolute(cwd.join(target))?;
        (
            extension_key(&absolute),
            ASSOCF_INIT_IGNOREUNKNOWN,
            absolute.into_os_string(),
        )
    };
    let _shell = Shell::enter();
    let command = key
        .and_then(|key| association_command(&wide(&key), flags, &target))
        .filter(|(program, _)| !(*program == target && from_the_internet(&target)));
    Ok(Association { target, command })
}

/// The shell handler uses the user's environment.
pub(crate) fn shell_open(target: &OsStr, cwd: &Path) -> io::Result<()> {
    Shell::enter()
        .execute(None, target, &[], Some(cwd), SW_SHOWNORMAL, 0)
        .map(drop)
}

/// Use the shell for the download warning that CreateProcess skips.
fn from_the_internet(file: &OsStr) -> bool {
    let mut stream = file.to_owned();
    stream.push(":Zone.Identifier");
    Path::new(&stream).exists()
}

/// A URL scheme, leaving a drive letter to the file association lookup.
fn uri_scheme(target: &OsStr) -> Option<&str> {
    let (prefix, _) = target.to_str()?.split_once(':')?;
    (prefix.len() > 1
        && prefix.as_bytes()[0].is_ascii_alphabetic()
        && prefix
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"+.-".contains(&c)))
    .then_some(prefix)
}

fn extension_key(path: &Path) -> Option<OsString> {
    let ext = path.extension()?;
    if ext.is_empty() || path.is_dir() {
        return None;
    }
    let mut key = OsString::from(".");
    key.push(ext);
    Some(key)
}

fn association_command(key: &[u16], flags: ASSOCF, target: &OsStr) -> Option<(OsString, Vec<OsString>)> {
    let open = wide(OsStr::new("open"));
    for verb in [None, Some(open.as_slice())] {
        let query = |field| association_string(key, flags, field, verb);
        if [ASSOCSTR_DELEGATEEXECUTE, ASSOCSTR_DROPTARGET, ASSOCSTR_DDECOMMAND]
            .into_iter()
            .any(|field| query(field).is_some())
        {
            return None;
        }
        if let Some(template) = query(ASSOCSTR_COMMAND) {
            return expand_command(&template, target);
        }
    }
    None
}

fn association_string(key: &[u16], flags: ASSOCF, field: ASSOCSTR, verb: Option<&[u16]>) -> Option<Vec<u16>> {
    let verb = verb.map_or(ptr::null(), <[u16]>::as_ptr);
    let mut len = 0;
    // SAFETY: key and optional verb are NUL-terminated. A null output requests the required length.
    if unsafe { AssocQueryStringW(flags, field, key.as_ptr(), verb, ptr::null_mut(), &raw mut len) }
        != S_FALSE
        || len == 0
    {
        return None;
    }
    let mut buffer = vec![0; len as usize];
    // SAFETY: buffer has room for len UTF-16 units. NOTRUNCATE rejects a value that grew between calls.
    if unsafe {
        AssocQueryStringW(
            flags | ASSOCF_NOTRUNCATE,
            field,
            key.as_ptr(),
            verb,
            buffer.as_mut_ptr(),
            &raw mut len,
        )
    } != S_OK
    {
        return None;
    }
    buffer.truncate(buffer.iter().position(|&c| c == 0)?);
    Some(buffer)
}

/// Split before substituting so spaces, quotes and percent signs in the target stay in one argument.
/// An external open supplies one file or URL and no trailing parameters for `%*`.
fn expand_command(template: &[u16], target: &OsStr) -> Option<(OsString, Vec<OsString>)> {
    let mut words = Vec::new();
    let mut used_target = false;
    for word in split_command_line(template) {
        if word == "%*" {
            continue;
        }
        let mut expanded = Vec::new();
        let mut units = word.encode_wide();
        while let Some(unit) = units.next() {
            if unit != u16::from(b'%') {
                expanded.push(unit);
                continue;
            }
            match u8::try_from(units.next()?).ok()? {
                b'0' | b'1' | b'l' | b'L' => {
                    expanded.extend(target.encode_wide());
                    used_target = true;
                }
                b'%' => expanded.push(unit),
                _ => return None,
            }
        }
        words.push(OsString::from_wide(&expanded));
    }
    let mut words = words.into_iter();
    let program = words.next()?;
    if !used_target || program.is_empty() {
        return None;
    }
    // Re-quoting the words would break shell commands and rundll32's `dll,entry`.
    let args = words.as_slice();
    if Path::new(&program)
        .file_stem()
        .is_some_and(|stem| stem.eq_ignore_ascii_case("rundll32"))
    {
        return None;
    }
    match ShellKind::of(&program) {
        ShellKind::Cmd if !args.is_empty() => None,
        ShellKind::PowerShell | ShellKind::Pwsh
            if !args.is_empty()
                && !args
                    .iter()
                    .find(|arg| {
                        ![
                            "-NoProfile",
                            "-NoLogo",
                            "-NonInteractive",
                            "-NoExit",
                            "-Sta",
                            "-Mta",
                        ]
                        .iter()
                        .any(|switch| arg.eq_ignore_ascii_case(switch))
                    })
                    .is_some_and(|arg| arg.eq_ignore_ascii_case("-File")) =>
        {
            None
        }
        _ => Some((program, words.collect())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recycle_only_accepts_unambiguous_drive_paths() -> io::Result<()> {
        for path in [r"C:/work/猫 file.txt", r"\\?\C:\work\猫 file.txt"] {
            assert_eq!(recycle_path(Path::new(path))?, Path::new(r"C:\work\猫 file.txt"));
        }

        for path in [
            r"C:\",
            r"C:file",
            r"..\file",
            r"\\host\share\file",
            r"\\?\UNC\host\share\file",
            r"\\.\PhysicalDrive0",
            r"C:\file:stream",
            r"\\?\C:\file.",
            r"C:\work \file",
            "C:/file\0more",
        ] {
            assert!(recycle_path(Path::new(path)).is_err(), "{path:?}");
        }
        Ok(())
    }

    #[test]
    fn association_templates_keep_the_target_in_one_word() {
        let target = OsStr::new(r#"C:\my files\a%20b & c.txt"#);
        let expand = |template: &str| expand_command(&template.encode_utf16().collect::<Vec<_>>(), target);
        let (program, args) = expand(r#""C:\My Apps\reader.exe" "%1" --file=%L "two words" %*"#).unwrap();
        assert_eq!(program, OsStr::new(r"C:\My Apps\reader.exe"));
        assert_eq!(
            args,
            [
                target.to_owned(),
                OsString::from(r"--file=C:\my files\a%20b & c.txt"),
                "two words".into()
            ]
        );
        assert_eq!(expand(r#""%1" %*"#), Some((target.to_owned(), Vec::new())));
        assert!(expand(r#"cmd.exe /c viewer "%1""#).is_none());
        assert!(expand(r#"pwsh.exe -Command viewer -File "%1""#).is_none());
        assert!(expand(r#"pwsh.exe -NoProfile -File viewer.ps1 "%1""#).is_some());
        assert!(expand(r#"powershell.exe -Command "viewer '%L'""#).is_none());
        assert!(expand(r#"C:\Windows\System32\rundll32.exe "C:\Program Files\v.dll", Show %1"#).is_none());
        assert!(expand(r#"app.exe /dde"#).is_none());
        assert!(expand(r#"app.exe "%1" %I"#).is_none());
    }

    #[test]
    fn a_downloaded_program_and_an_unknown_scheme_are_left_to_the_shell() {
        let dir = crate::test_tools::Scratch::new("shell-open").expect("scratch");
        let program = dir.join("tool.exe");
        std::fs::write(&program, b"MZ").expect("scratch");
        assert!(!from_the_internet(program.as_os_str()));
        let mut stream = program.clone().into_os_string();
        stream.push(":Zone.Identifier");
        std::fs::write(&stream, "[ZoneTransfer]\r\nZoneId=3\r\n").expect("scratch");
        assert!(from_the_internet(program.as_os_str()));
        let found = association(program.as_os_str(), &dir).expect("lookup");
        assert_eq!(found.target, program.as_os_str());
        assert_eq!(found.command, None, "the shell warns before running it");
        for url in ["nedtestnoscheme:x", "file://server/share/a.txt"] {
            let found = association(OsStr::new(url), &dir).expect("lookup");
            assert_eq!(found.target, OsStr::new(url));
            assert_eq!(found.command, None, "{url}");
        }
    }
}
