// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Process inspection follows herdr's `platform/windows.rs`.
//! Windows has no foreground process group. Use the newest command under the shell,
//! or the shell itself at a bare prompt.

use std::ffi::OsString;
use std::io;
use std::os::windows::ffi::OsStringExt;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::path::PathBuf;

use windows_sys::Wdk::System::Threading::{
    NtQueryInformationProcess, ProcessBasicInformation, ProcessCommandLineInformation,
    ProcessWow64Information,
};
use windows_sys::Win32::Foundation::{ERROR_NO_MORE_FILES, FILETIME, INVALID_HANDLE_VALUE, UNICODE_STRING};
use windows_sys::Win32::System::Diagnostics::Debug::ReadProcessMemory;
use windows_sys::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW, TH32CS_SNAPPROCESS,
};
use windows_sys::Win32::System::Threading::{
    GetProcessTimes, PEB, PROCESS_BASIC_INFORMATION, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
    PROCESS_VM_READ, QueryFullProcessImageNameW,
};

use super::windows_tree::{self, Entry, Foreground};
use super::{JOB_MEMBERS, Pid, ProcessEntry, ProcessInspector};

#[derive(Clone, Copy, Debug, Default)]
pub struct WindowsInspector;

impl ProcessInspector for WindowsInspector {
    fn visit_processes(&self, visit: &mut dyn FnMut(ProcessEntry) -> bool) -> io::Result<()> {
        // Looking up other accounts can contact a domain controller for each unknown SID.
        let own_account = crate::ipc::windows::current_sid().zip(std::env::var("USERNAME").ok());
        snapshot(|entry| {
            let pid = entry.th32ProcessID;
            let process = open_for_query(pid).ok();
            let user = own_account.as_ref().and_then(|(own_sid, name)| {
                let sid = crate::ipc::windows::process_user_sid(process.as_ref()?).ok()?;
                (&sid == own_sid).then(|| name.clone())
            });
            let (start, cpu_time) = process.as_ref().and_then(times).unzip();
            let name = snapshot_name(entry);
            visit(ProcessEntry {
                pid,
                parent: entry.th32ParentProcessID,
                image: String::from_utf16_lossy(name),
                user,
                start,
                cpu_time,
                command_line: process
                    .as_ref()
                    .and_then(command_line)
                    .map(|line| String::from_utf16_lossy(&line)),
            })
        })
    }

    fn foreground_group(&self, leader: Pid) -> Option<Pid> {
        open_for_query(leader).ok()?;
        Some(newest_descendant(leader).unwrap_or(leader))
    }

    fn foreground_job(&self, leader: Pid) -> Option<(Pid, Vec<Pid>)> {
        let mut branch = foreground(leader)?.branch;
        if branch.is_empty() {
            return Some((leader, vec![leader]));
        }
        branch.truncate(JOB_MEMBERS);
        Some((branch[0], branch))
    }

    fn argv(&self, pid: Pid) -> Option<Vec<OsString>> {
        command_line(&open_for_query(pid).ok()?).map(|line| split_command_line(&line))
    }

    fn cwd(&self, pid: Pid) -> Option<PathBuf> {
        current_directory(&open_readable(pid)?)
    }

    fn environ_var(&self, pid: Pid, name: &str) -> Option<OsString> {
        environment_value(&open_readable(pid)?, name)
    }

    fn exe(&self, pid: Pid) -> Option<PathBuf> {
        let process = open_for_query(pid).ok()?;
        let mut buf = vec![0_u16; 32_768];
        let mut len = u32::try_from(buf.len()).ok()?;
        // SAFETY: `buf` is valid for writes of `len` units, which the call is told and updates.
        let ok = unsafe {
            QueryFullProcessImageNameW(
                process.as_raw_handle(),
                PROCESS_NAME_WIN32,
                buf.as_mut_ptr(),
                &raw mut len,
            )
        };
        let len = usize::try_from(len).ok()?;
        (ok != 0).then(|| PathBuf::from(OsString::from_wide(&buf[..len])))
    }

    fn parent(&self, pid: Pid) -> Option<Pid> {
        processes()
            .ok()?
            .into_iter()
            .find(|entry| entry.pid == pid)
            .map(|entry| entry.parent)
            .filter(|parent| *parent != 0)
    }

    fn start_token(&self, pid: Pid) -> Option<u64> {
        created(&open_for_query(pid).ok()?)
    }

    fn job_members(&self, _root: Pid, pgid: Pid) -> Vec<Pid> {
        let Some(job) = super::windows::job_of(pgid) else {
            return vec![pgid];
        };
        job.members()
            .into_iter()
            .filter(|&pid| {
                pid == pgid
                    || self.exe(pid).is_some_and(|path| {
                        path.file_name()
                            .is_some_and(|name| !windows_tree::console_helper(name))
                    })
            })
            .take(JOB_MEMBERS)
            .collect()
    }
}

pub(crate) fn posix_runtime(pid: Pid) -> Option<bool> {
    use windows_sys::Win32::System::Diagnostics::ToolHelp::{
        MODULEENTRY32W, Module32FirstW, Module32NextW, TH32CS_SNAPMODULE, TH32CS_SNAPMODULE32,
    };
    // SAFETY: the flags and pid are values, and a successful snapshot is owned here.
    let raw = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPMODULE | TH32CS_SNAPMODULE32, pid) };
    if raw == INVALID_HANDLE_VALUE {
        return None;
    }
    // SAFETY: the handle is fresh and the structure contains only integers and raw pointers.
    let snapshot = unsafe { OwnedHandle::from_raw_handle(raw) };
    let mut entry = MODULEENTRY32W {
        dwSize: u32::try_from(size_of::<MODULEENTRY32W>()).ok()?,
        ..Default::default()
    };
    // SAFETY: the buffer has its declared size and the snapshot remains open.
    if unsafe { Module32FirstW(snapshot.as_raw_handle(), &raw mut entry) } == 0 {
        return None;
    }
    loop {
        let end = entry.szModule.iter().position(|&c| c == 0)?;
        let name = OsString::from_wide(&entry.szModule[..end]);
        if name.eq_ignore_ascii_case("msys-2.0.dll") || name.eq_ignore_ascii_case("cygwin1.dll") {
            return Some(true);
        }
        // SAFETY: the same initialized buffer, still under the same snapshot.
        if unsafe { Module32NextW(snapshot.as_raw_handle(), &raw mut entry) } == 0 {
            return (io::Error::last_os_error().raw_os_error() == Some(ERROR_NO_MORE_FILES.cast_signed()))
                .then_some(false);
        }
    }
}

fn snapshot_name(entry: &PROCESSENTRY32W) -> &[u16] {
    let name = &entry.szExeFile;
    let end = name.iter().position(|&c| c == 0).unwrap_or(name.len());
    &name[..end]
}

pub(super) fn processes() -> io::Result<Vec<Entry>> {
    let mut all = Vec::new();
    snapshot(|entry| {
        let name = snapshot_name(entry);
        all.push(Entry {
            pid: entry.th32ProcessID,
            parent: entry.th32ParentProcessID,
            name: OsString::from_wide(name),
        });
        true
    })?;
    Ok(all)
}

/// Include the editor's descendants even outside the fixture, such as system console hosts.
pub(crate) fn fixture_processes(root: &std::path::Path, editor: Pid) -> io::Result<Vec<(Pid, OsString)>> {
    let entries = processes()?;
    let mut descendants = std::collections::HashSet::from([editor]);
    loop {
        let count = descendants.len();
        for entry in &entries {
            if descendants.contains(&entry.parent) {
                descendants.insert(entry.pid);
            }
        }
        if descendants.len() == count {
            break;
        }
    }
    let under = |path: PathBuf| crate::path::below(&path, root).is_some();
    Ok(entries
        .into_iter()
        .filter_map(|entry| {
            (descendants.contains(&entry.pid)
                || WindowsInspector.cwd(entry.pid).is_some_and(under)
                || WindowsInspector.exe(entry.pid).is_some_and(under))
            .then_some((entry.pid, entry.name))
        })
        .collect())
}

fn snapshot(mut visit: impl FnMut(&PROCESSENTRY32W) -> bool) -> io::Result<()> {
    // SAFETY: a snapshot of every process returns a new handle or INVALID_HANDLE_VALUE.
    let snapshot = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) };
    if snapshot == INVALID_HANDLE_VALUE {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: the handle was just created, and nothing else owns it.
    let snapshot = unsafe { OwnedHandle::from_raw_handle(snapshot) };
    let mut entry = PROCESSENTRY32W {
        dwSize: u32::try_from(size_of::<PROCESSENTRY32W>()).unwrap_or(u32::MAX),
        ..PROCESSENTRY32W::default()
    };
    // SAFETY: `entry` is writable and its size is set as Toolhelp requires.
    let mut more = unsafe { Process32FirstW(snapshot.as_raw_handle(), &raw mut entry) } != 0;
    while more {
        if !visit(&entry) {
            return Ok(());
        }
        // SAFETY: as above.
        more = unsafe { Process32NextW(snapshot.as_raw_handle(), &raw mut entry) } != 0;
    }
    let err = io::Error::last_os_error();
    if err.raw_os_error() == Some(ERROR_NO_MORE_FILES as i32) {
        Ok(())
    } else {
        Err(err)
    }
}

/// Excludes console hosts. A bare prompt has no command.
pub(crate) fn newest_descendant(root: Pid) -> Option<Pid> {
    foreground(root)?.branch.last().copied()
}

pub(crate) fn foreground(root: Pid) -> Option<Foreground> {
    windows_tree::foreground(
        root,
        &processes().ok()?,
        |pid| created(&open_for_query(pid).ok()?),
        |pid| WindowsInspector.exe(pid),
    )
}

pub(super) fn open_for_query(pid: Pid) -> io::Result<OwnedHandle> {
    super::windows::open_process(pid, PROCESS_QUERY_LIMITED_INFORMATION)
}

fn open_readable(pid: Pid) -> Option<OwnedHandle> {
    super::windows::open_process(pid, PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_VM_READ).ok()
}

/// When `process` started, in 100 ns since 1601; `None` once it exited (its pid may be reused).
pub(super) fn created(process: &OwnedHandle) -> Option<u64> {
    times(process).map(|(start, _)| start)
}

fn times(process: &OwnedHandle) -> Option<(u64, std::time::Duration)> {
    let mut creation = FILETIME::default();
    let mut exit = FILETIME::default();
    let mut kernel = FILETIME::default();
    let mut user = FILETIME::default();
    // SAFETY: each FILETIME is valid for writes.
    let ok = unsafe {
        GetProcessTimes(
            process.as_raw_handle(),
            &raw mut creation,
            &raw mut exit,
            &raw mut kernel,
            &raw mut user,
        )
    };
    let exited = exit.dwHighDateTime != 0 || exit.dwLowDateTime != 0;
    (ok != 0 && !exited).then(|| {
        let ticks = |t: FILETIME| (u64::from(t.dwHighDateTime) << 32) | u64::from(t.dwLowDateTime);
        let cpu_ticks = ticks(kernel).saturating_add(ticks(user));
        (
            ticks(creation),
            std::time::Duration::from_nanos(cpu_ticks.saturating_mul(100)),
        )
    })
}

/// The start of `RTL_USER_PROCESS_PARAMETERS` up to its current directory (`CURDIR`'s `DosPath`), which
/// windows-sys leaves among its reserved fields.
#[repr(C)]
#[derive(Clone, Copy, Default)]
struct ParametersHead {
    /// `MaximumLength`, `Length`, `Flags`, `DebugFlags`.
    sizes_and_flags: [u32; 4],
    /// `ConsoleHandle`, `ConsoleFlags` (padded), `StandardInput`, `StandardOutput`, `StandardError`.
    console_and_handles: [usize; 5],
    current_directory: UNICODE_STRING,
}

/// 64-bit `RTL_USER_PROCESS_PARAMETERS.Environment` follows `CurrentDirectory`,
/// `DllPath`, `ImagePathName` and `CommandLine`.
const ENVIRONMENT_AT: usize = 0x80;

/// The offset of `EnvironmentSize` (the block's size in bytes) in a 64-bit `RTL_USER_PROCESS_PARAMETERS`.
const ENVIRONMENT_SIZE_AT: usize = 0x3F0;

/// Bound reads even if the remote size field is wrong.
const ENVIRONMENT_MAX: usize = 1 << 20;

fn environment_value(process: &OwnedHandle, name: &str) -> Option<OsString> {
    let parameters = process_parameters(process)?;
    // SAFETY: both fields are pointer-sized unsigned integers.
    let (block, size): (usize, usize) = unsafe {
        (
            read_remote(process, parameters.wrapping_byte_add(ENVIRONMENT_AT))?,
            read_remote(process, parameters.wrapping_byte_add(ENVIRONMENT_SIZE_AT))?,
        )
    };
    let len = size.min(ENVIRONMENT_MAX) & !1;
    if block == 0 || len == 0 {
        return None;
    }
    let mut units = vec![0_u16; len / 2];
    let mut read = 0_usize;
    // SAFETY: `units` is valid for writes of `len` bytes; the call reads the other process's memory.
    let ok = unsafe {
        ReadProcessMemory(
            process.as_raw_handle(),
            std::ptr::without_provenance(block),
            units.as_mut_ptr().cast(),
            len,
            &raw mut read,
        )
    };
    if ok == 0 || read != len {
        return None;
    }
    block_value(&units, name)
}

/// Each `NAME=value` ends in NUL. A second NUL ends the block.
/// cmd's per-drive directory entries start with `=` (`=C:=C:\src`).
fn block_value(block: &[u16], name: &str) -> Option<OsString> {
    let wanted: Vec<u16> = name.encode_utf16().collect();
    let lower = |c: u16| {
        if (u16::from(b'A')..=u16::from(b'Z')).contains(&c) {
            c + 32
        } else {
            c
        }
    };
    block
        .split(|&c| c == 0)
        .take_while(|entry| !entry.is_empty())
        .find_map(|entry| {
            let eq = entry.iter().skip(1).position(|&c| c == u16::from(b'='))? + 1;
            let (key, value) = entry.split_at(eq);
            (key.len() == wanted.len() && key.iter().zip(&wanted).all(|(&a, &b)| lower(a) == lower(b)))
                .then(|| OsString::from_wide(&value[1..]))
        })
}

/// The address of `process`'s `RTL_USER_PROCESS_PARAMETERS` in its memory, from its PEB; `None` for a
/// process of another width (a 32-bit one under WoW64 keeps its own PEB).
fn process_parameters(process: &OwnedHandle) -> Option<*const std::ffi::c_void> {
    let mut wow64 = 0_usize;
    // SAFETY: the output is a writable ULONG_PTR of the size given.
    let status = unsafe {
        NtQueryInformationProcess(
            process.as_raw_handle(),
            ProcessWow64Information,
            (&raw mut wow64).cast(),
            u32::try_from(size_of::<usize>()).ok()?,
            std::ptr::null_mut(),
        )
    };
    if status < 0 || wow64 != 0 {
        return None;
    }
    let mut basic = PROCESS_BASIC_INFORMATION::default();
    // SAFETY: the output is a writable PROCESS_BASIC_INFORMATION of the size given.
    let status = unsafe {
        NtQueryInformationProcess(
            process.as_raw_handle(),
            ProcessBasicInformation,
            (&raw mut basic).cast(),
            u32::try_from(size_of::<PROCESS_BASIC_INFORMATION>()).ok()?,
            std::ptr::null_mut(),
        )
    };
    if status < 0 || basic.PebBaseAddress.is_null() {
        return None;
    }
    // SAFETY: the PEB record contains integers, raw pointers and arrays of them.
    let peb: PEB = unsafe { read_remote(process, basic.PebBaseAddress.cast())? };
    Some(peb.ProcessParameters.cast_const().cast())
}

fn current_directory(process: &OwnedHandle) -> Option<PathBuf> {
    // SAFETY: ParametersHead contains only integers and raw pointers.
    let head: ParametersHead = unsafe { read_remote(process, process_parameters(process)?)? };
    let dir = head.current_directory;
    let len = usize::from(dir.Length);
    if dir.Buffer.is_null() || len == 0 || len % 2 != 0 {
        return None;
    }
    let mut units = vec![0_u16; len / 2];
    let mut read = 0_usize;
    // SAFETY: `units` is valid for writes of `len` bytes; the call reads the other process's memory.
    let ok = unsafe {
        ReadProcessMemory(
            process.as_raw_handle(),
            dir.Buffer.cast(),
            units.as_mut_ptr().cast(),
            len,
            &raw mut read,
        )
    };
    if ok == 0 || read != len {
        return None;
    }
    // The current directory ends with a `\` (`C:\src\`), which a path keeps only at a drive's root.
    if units.len() > 3 && units.last() == Some(&u16::from(b'\\')) {
        units.pop();
    }
    let path = PathBuf::from(OsString::from_wide(&units));
    path.is_absolute().then_some(path)
}

/// # Safety
/// Every bit pattern must be a valid `T`, including data the remote process may change.
unsafe fn read_remote<T: Copy + Default>(
    process: &OwnedHandle,
    address: *const std::ffi::c_void,
) -> Option<T> {
    if address.is_null() {
        return None;
    }
    let mut value = T::default();
    let mut read = 0_usize;
    // SAFETY: `value` is valid for writes of `size_of::<T>()` bytes, any bit pattern of the plain C
    // structures read here is a value; the call reads the other process's memory.
    let ok = unsafe {
        ReadProcessMemory(
            process.as_raw_handle(),
            address,
            (&raw mut value).cast(),
            size_of::<T>(),
            &raw mut read,
        )
    };
    (ok != 0 && read == size_of::<T>()).then_some(value)
}

fn command_line(process: &OwnedHandle) -> Option<Vec<u16>> {
    let mut buf = vec![0_usize; 8192];
    let len = u32::try_from(buf.len() * size_of::<usize>()).ok()?;
    let mut needed = 0_u32;
    // SAFETY: `buf` is valid for writes of `len` bytes and aligned for the UNICODE_STRING the call writes
    // at its start, its text after it.
    let status = unsafe {
        NtQueryInformationProcess(
            process.as_raw_handle(),
            ProcessCommandLineInformation,
            buf.as_mut_ptr().cast(),
            len,
            &raw mut needed,
        )
    };
    if status < 0 {
        return None;
    }
    // SAFETY: on success the buffer starts with a UNICODE_STRING whose text lies within the buffer.
    unsafe {
        let text = buf.as_ptr().cast::<UNICODE_STRING>().read();
        if text.Buffer.is_null() {
            return Some(Vec::new());
        }
        Some(std::slice::from_raw_parts(text.Buffer, usize::from(text.Length) / 2).to_vec())
    }
}

/// The C runtime parses the program name separately. Before a quote, each pair of backslashes
/// yields one backslash. An odd final backslash escapes the quote. Inside quotes `""` yields `"`.
pub(crate) fn split_command_line(line: &[u16]) -> Vec<OsString> {
    let is_space = |c: u16| c == u16::from(b' ') || c == u16::from(b'\t');
    let quote = u16::from(b'"');
    let backslash = u16::from(b'\\');
    let mut args = Vec::new();
    let mut at = 0;
    let mut program = Vec::new();
    if line.first() == Some(&quote) {
        at = 1;
        while at < line.len() && line[at] != quote {
            program.push(line[at]);
            at += 1;
        }
        at += 1;
    } else {
        while at < line.len() && !is_space(line[at]) {
            program.push(line[at]);
            at += 1;
        }
    }
    args.push(OsString::from_wide(&program));
    loop {
        while at < line.len() && is_space(line[at]) {
            at += 1;
        }
        if at >= line.len() {
            return args;
        }
        let mut arg = Vec::new();
        let mut quoted = false;
        while at < line.len() && (quoted || !is_space(line[at])) {
            let mut backslashes = 0;
            while at < line.len() && line[at] == backslash {
                backslashes += 1;
                at += 1;
            }
            if at < line.len() && line[at] == quote {
                arg.extend(std::iter::repeat_n(backslash, backslashes / 2));
                if backslashes % 2 == 1 {
                    arg.push(quote);
                } else if quoted && line.get(at + 1) == Some(&quote) {
                    arg.push(quote);
                    at += 1;
                } else {
                    quoted = !quoted;
                }
                at += 1;
            } else {
                arg.extend(std::iter::repeat_n(backslash, backslashes));
                if at < line.len() && (quoted || !is_space(line[at])) {
                    arg.push(line[at]);
                    at += 1;
                }
            }
        }
        args.push(OsString::from_wide(&arg));
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::process::Command;
    use std::time::{Duration, Instant};

    use super::*;

    fn split(line: &str) -> Vec<String> {
        let units: Vec<u16> = line.encode_utf16().collect();
        split_command_line(&units)
            .into_iter()
            .map(|arg| arg.into_string().expect("Unicode"))
            .collect()
    }

    #[test]
    fn command_lines_split_as_the_c_runtime_splits_them() {
        assert_eq!(
            split(r#""C:\Program Files\node.exe" cli.js --x"#),
            [r"C:\Program Files\node.exe", "cli.js", "--x"]
        );
        assert_eq!(
            split(r#"node "two words" a\\"b c" d"#),
            ["node", "two words", r"a\b c", "d"]
        );
        assert_eq!(split(r#"x a\"b "q""q" """#), ["x", r#"a"b"#, r#"q"q"#, ""]);
        assert_eq!(split(r"x C:\dir\ y"), ["x", r"C:\dir\", "y"]);
    }

    #[test]
    fn a_live_process_is_known_by_its_arguments_executable_parent_and_start() {
        let dir = crate::test_tools::Scratch::new("inspect-cwd").expect("a scratch directory");
        let mut child = Command::new("cmd.exe")
            .args(["/D", "/C", "ping -n 30 127.0.0.1 >NUL"])
            .current_dir(&*dir)
            .env("NED_AGENT", "fake-agent")
            .spawn()
            .expect("cmd starts");
        let pid = child.id();
        let inspector = WindowsInspector;
        let argv = inspector.argv(pid).expect("its arguments");
        assert_eq!(
            argv.last().map(|a| a.to_string_lossy().into_owned()).as_deref(),
            Some("ping -n 30 127.0.0.1 >NUL"),
            "{argv:?}"
        );
        let exe = inspector.exe(pid).expect("its executable");
        assert!(
            exe.to_string_lossy().to_ascii_lowercase().ends_with("cmd.exe"),
            "{exe:?}"
        );
        assert_eq!(inspector.parent(pid), Some(std::process::id()));
        let mut found = None;
        inspector
            .visit_processes(&mut |entry| {
                if entry.pid == pid {
                    found = Some(entry);
                    return false;
                }
                true
            })
            .expect("a snapshot");
        let entry = found.expect("the live child");
        assert_eq!(entry.parent, std::process::id());
        assert!(entry.image.eq_ignore_ascii_case("cmd.exe"));
        assert!(
            entry
                .command_line
                .as_deref()
                .is_some_and(|line| line.contains("ping -n 30"))
        );
        assert!(entry.cpu_time.is_some());
        let start = entry.start.expect("the child's creation time");
        assert_eq!(inspector.start_token(pid), Some(start));
        assert!(
            super::super::WindowsProcessAction::Kill
                .send_to(pid, Some(start + 1))
                .is_err()
        );
        let real = |path: &Path| std::fs::canonicalize(path).ok();
        assert_eq!(
            inspector.cwd(pid).as_deref().and_then(real),
            Some(real(&dir).expect("canonical working directory")),
            "its working directory"
        );
        assert_eq!(
            inspector.environ_var(pid, "ned_agent"),
            Some(OsString::from("fake-agent")),
            "its environment, the name's case ignored"
        );
        assert_eq!(inspector.environ_var(pid, "NED_AGENT_X"), None);
        let deadline = Instant::now() + Duration::from_secs(10);
        let ping = loop {
            if let Some(ping) = newest_descendant(pid) {
                break ping;
            }
            if Instant::now() >= deadline {
                let _ = child.kill();
                let _ = child.wait();
                panic!("ping did not start under cmd");
            }
            std::thread::sleep(Duration::from_millis(20));
        };
        assert_eq!(posix_runtime(pid), Some(false));
        let ping_exe = inspector.exe(ping).expect("ping's executable");
        assert!(
            ping_exe
                .to_string_lossy()
                .to_ascii_lowercase()
                .ends_with("ping.exe"),
            "{ping_exe:?}"
        );
        assert_eq!(inspector.foreground_group(pid), Some(ping));
        let _ = super::super::windows::Process::open(ping).and_then(|ping| ping.terminate());
        child.kill().expect("killed");
        let _ = child.wait();
        assert_eq!(inspector.start_token(pid), None, "gone");
    }
}
