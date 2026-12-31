// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

#![allow(
    unsafe_code,
    reason = "Win32 calls; each call's preconditions are named where it is made"
)]

pub(crate) mod backdrop;
pub(crate) mod caption;
pub(crate) mod dxgi;
pub(crate) mod host;
pub(crate) mod ime;
pub(crate) mod presentation;
pub(crate) mod quick;
pub(crate) mod tray;
pub(crate) mod veil;

use std::ptr;

use windows_sys::Win32::Foundation::{GENERIC_READ, GENERIC_WRITE, HANDLE, INVALID_HANDLE_VALUE, POINT};
use windows_sys::Win32::Graphics::Gdi::ScreenToClient;
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, FILE_SHARE_READ, FILE_SHARE_WRITE, FILE_TYPE_CHAR, GetFileType, OPEN_EXISTING,
};
use windows_sys::Win32::System::Console::{
    ATTACH_PARENT_PROCESS, AttachConsole, GetStdHandle, STD_ERROR_HANDLE, STD_HANDLE, STD_INPUT_HANDLE,
    STD_OUTPUT_HANDLE, SetStdHandle,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    GetMessagePos, GetSystemMetrics, MB_ICONERROR, MB_OK, MB_SETFOREGROUND, MB_TASKMODAL, MessageBoxW,
    SM_CXICON, SM_CXSMICON,
};
use winit::dpi::PhysicalSize;
use winit::platform::windows::IconExtWindows;
use winit::window::{Icon, Window};

/// winit forwards the wheel delta alone. Use the position at message time,
/// including negative coordinates on screens left of or above the primary.
pub(super) fn wheel_position(window: &Window) -> Option<(f32, f32)> {
    let hwnd = veil::hwnd(window)?;
    // SAFETY: reads the last message position on the dispatching thread.
    let pos = unsafe { GetMessagePos() };
    let mut point = POINT {
        x: i32::from(pos as i16),
        y: i32::from((pos >> 16) as i16),
    };
    // SAFETY: a live window on this thread and a writable point.
    let ok = unsafe { ScreenToClient(hwnd, &raw mut point) };
    (ok != 0).then_some((point.x as f32, point.y as f32))
}

fn handle(which: STD_HANDLE) -> Option<HANDLE> {
    // SAFETY: GetStdHandle only reads the process's standard handles.
    let handle = unsafe { GetStdHandle(which) };
    (!handle.is_null() && handle != INVALID_HANDLE_VALUE).then_some(handle)
}

/// Preserve redirected streams when attaching. Open `CONOUT$` for missing handles
/// so headless output reaches the parent console.
pub(super) fn attach_console(only_handed: bool) {
    let streams = [STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, STD_ERROR_HANDLE];
    let handed = streams.into_iter().filter_map(handle).any(|h| {
        // SAFETY: GetFileType only reads the type of a handle the process holds.
        unsafe { GetFileType(h) == FILE_TYPE_CHAR }
    });
    if only_handed && !handed && std::env::var_os(crate::proc::CLIENT_WAITS_ENV).is_none() {
        return;
    }
    let wanted: Vec<STD_HANDLE> = [STD_OUTPUT_HANDLE, STD_ERROR_HANDLE]
        .into_iter()
        .filter(|&which| handle(which).is_none())
        .collect();
    // SAFETY: no preconditions; it fails harmlessly when the parent has no console or this process has
    // one already.
    if unsafe { AttachConsole(ATTACH_PARENT_PROCESS) } == 0 {
        return;
    }
    let name = host::wide("CONOUT$");
    for which in wanted {
        // SAFETY: the name is NUL-terminated; the handle, when opened, is handed to the process's standard
        // handles for its lifetime.
        unsafe {
            let handle = CreateFileW(
                name.as_ptr(),
                GENERIC_READ | GENERIC_WRITE,
                FILE_SHARE_READ | FILE_SHARE_WRITE,
                ptr::null(),
                OPEN_EXISTING,
                0,
                ptr::null_mut(),
            );
            if handle != INVALID_HANDLE_VALUE {
                SetStdHandle(which, handle);
            }
        }
    }
}

#[test]
fn a_waiting_client_keeps_its_console_and_its_redirected_streams() {
    use std::fs::File;
    use windows_sys::Win32::System::Console::FreeConsole;

    const CHILD: &str = "NED_TEST_JOIN_CONSOLE";
    if std::env::var_os(CHILD).is_some() {
        let streams = [STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, STD_ERROR_HANDLE];
        let inherited = streams.map(handle);
        // SAFETY: this private child leaves its inherited console to start like a GUI program.
        unsafe { FreeConsole() };
        attach_console(true);
        assert!(crate::proc::windows::has_console());
        assert_eq!(streams.map(handle), inherited);
        return;
    }
    if !crate::proc::windows::has_console() {
        return;
    }
    let dir = crate::test_tools::Scratch::new("redirect-console").unwrap();
    let status = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "gui::windows::a_waiting_client_keeps_its_console_and_its_redirected_streams",
        ])
        .env(CHILD, "1")
        .env(crate::proc::CLIENT_WAITS_ENV, "1")
        .stdin(File::open(std::env::current_exe().unwrap()).unwrap())
        .stdout(File::create(dir.join("out")).unwrap())
        .stderr(File::create(dir.join("err")).unwrap())
        .status()
        .unwrap();
    assert!(status.success());
    assert!(
        std::fs::read_to_string(dir.join("out"))
            .unwrap()
            .contains("1 passed")
    );
}

pub(super) fn stderr_leads_somewhere() -> bool {
    handle(STD_ERROR_HANDLE).is_some()
}

/// The process may have no window to own the message box.
pub(super) fn message_box(caption: &str, text: &str) {
    let wide = |s: &str| -> Vec<u16> { s.encode_utf16().filter(|&c| c != 0).chain([0]).collect() };
    let (caption, text) = (wide(caption), wide(text));
    // SAFETY: both strings are NUL-terminated and outlive the call; a null owner is allowed.
    unsafe {
        MessageBoxW(
            ptr::null_mut(),
            text.as_ptr(),
            caption.as_ptr(),
            MB_OK | MB_ICONERROR | MB_SETFOREGROUND | MB_TASKMODAL,
        );
    }
}

/// Test executables and GNU-linked `ned.exe` may lack the icon resource.
pub(super) fn window_icons() -> (Option<Icon>, Option<Icon>) {
    let load = |metric| {
        // SAFETY: GetSystemMetrics only reads a system value.
        let side = u32::try_from(unsafe { GetSystemMetrics(metric) })
            .ok()
            .filter(|&side| side > 0);
        Icon::from_resource(
            crate::icon::RESOURCE_ID,
            side.map(|side| PhysicalSize::new(side, side)),
        )
        .ok()
    };
    (load(SM_CXSMICON), load(SM_CXICON))
}
