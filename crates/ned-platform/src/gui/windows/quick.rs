// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! The quick terminal uses a tool window to stay off the taskbar and on every desktop.
//! winit rewrites extended styles when its flags change. Restore the tool style before
//! moving or showing, and use `ShowWindow` directly to avoid flashing a taskbar button.

use std::cell::Cell;
use std::rc::Rc;

use windows_sys::Win32::Foundation::{HWND, POINT, RECT};
use windows_sys::Win32::Graphics::Gdi::{
    CreateRectRgn, DeleteObject, GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromPoint,
    SetWindowRgn,
};
use windows_sys::Win32::System::Threading::{AttachThreadInput, GetCurrentProcessId, GetCurrentThreadId};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{MOD_NOREPEAT, RegisterHotKey, UnregisterHotKey};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    GWL_EXSTYLE, GetCursorPos, GetForegroundWindow, GetWindowLongPtrW, GetWindowRect,
    GetWindowThreadProcessId, HWND_TOPMOST, IsWindow, IsWindowVisible, SPI_GETCLIENTAREAANIMATION, SW_HIDE,
    SW_SHOW, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOOWNERZORDER, SWP_NOSIZE, SetForegroundWindow,
    SetWindowLongPtrW, SetWindowPos, ShowWindow, SystemParametersInfoW, WS_EX_APPWINDOW, WS_EX_TOOLWINDOW,
    WS_EX_TOPMOST,
};
use winit::window::Window;

use super::host;
use super::veil::hwnd;
use crate::gui::quick::{PanelState, virtual_key};
use crate::quick::Rect;
use ned_display::keys::Key;

const HOTKEY_ID: i32 = 1;

thread_local! {
    static REGISTERED: Cell<bool> = const { Cell::new(false) };
    /// The foreground window of another process when the quick terminal showed.
    static PREVIOUS: Cell<Option<HWND>> = const { Cell::new(None) };
    static AREA: Cell<Option<RECT>> = const { Cell::new(None) };
    /// The window has a region cutting it at the area's edge.
    static CUT: Cell<bool> = const { Cell::new(false) };
}

pub(in crate::gui) fn set_hotkey(key: Option<Key>, on_press: Box<dyn Fn()>) -> Result<(), String> {
    let window = host::window().ok_or("quick_terminal.key: ned's window for global keys was not made")?;
    if REGISTERED.replace(false) {
        // SAFETY: the key registered on ned's own window with this id.
        unsafe { UnregisterHotKey(window, HOTKEY_ID) };
    }
    host::on_hotkey(None);
    let Some(key) = key else {
        return Ok(());
    };
    let (vk, mods) = virtual_key(&key)
        .ok_or_else(|| format!("quick_terminal.key: `{key}` has no key on a Windows keyboard"))?;
    // A held hotkey must toggle the terminal only once.
    // SAFETY: ned's own window; the id is ned's; the modifiers and key are `RegisterHotKey`'s.
    if unsafe { RegisterHotKey(window, HOTKEY_ID, mods | MOD_NOREPEAT, vk) } == 0 {
        let error = std::io::Error::last_os_error();
        // ERROR_HOTKEY_ALREADY_REGISTERED.
        return Err(if error.raw_os_error() == Some(1409) {
            format!("quick_terminal.key: another application holds `{key}`")
        } else {
            format!("quick_terminal.key: Windows refused `{key}` ({error})")
        });
    }
    REGISTERED.set(true);
    host::on_hotkey(Some(Rc::from(on_press)));
    Ok(())
}

fn ex_style(hwnd: HWND) -> u32 {
    // SAFETY: a live window of this thread; the extended style fits 32 bits.
    unsafe { GetWindowLongPtrW(hwnd, GWL_EXSTYLE) as u32 }
}

fn keep_tool_style(hwnd: HWND) {
    let style = ex_style(hwnd);
    let wanted = (style | WS_EX_TOOLWINDOW) & !WS_EX_APPWINDOW;
    if style != wanted {
        // SAFETY: as above; the new style keeps every other bit.
        unsafe { SetWindowLongPtrW(hwnd, GWL_EXSTYLE, wanted as isize) };
    }
}

pub(in crate::gui) fn adopt(window: &Window) -> bool {
    let Some(hwnd) = hwnd(window) else {
        return false;
    };
    keep_tool_style(hwnd);
    // SAFETY: a live window; only its z-order changes.
    let moved = unsafe {
        SetWindowPos(
            hwnd,
            HWND_TOPMOST,
            0,
            0,
            0,
            0,
            SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
        )
    };
    if !adopted(moved, ex_style(hwnd)) {
        return false;
    }
    tracing::info!(target: "ned_platform", "the quick terminal's window");
    true
}

fn adopted(moved: i32, style: u32) -> bool {
    moved != 0 && style & (WS_EX_TOOLWINDOW | WS_EX_APPWINDOW) == WS_EX_TOOLWINDOW
}

fn rect_of(rect: RECT) -> Rect {
    Rect {
        x: f64::from(rect.left),
        y: f64::from(rect.top),
        w: f64::from(rect.right - rect.left),
        h: f64::from(rect.bottom - rect.top),
    }
}

/// The work area (beside the taskbar) of the monitor under the pointer, in physical pixels.
pub(in crate::gui) fn screen() -> Option<Rect> {
    let mut pointer = POINT { x: 0, y: 0 };
    // SAFETY: the point is written; the monitor's information is filled with its size set.
    unsafe {
        GetCursorPos(&raw mut pointer);
        let monitor = MonitorFromPoint(pointer, MONITOR_DEFAULTTONEAREST);
        let mut info = MONITORINFO {
            cbSize: u32::try_from(size_of::<MONITORINFO>()).unwrap_or_default(),
            ..std::mem::zeroed()
        };
        if GetMonitorInfoW(monitor, &raw mut info) == 0 {
            return None;
        }
        AREA.set(Some(info.rcWork));
        Some(rect_of(info.rcWork))
    }
}

fn px(value: f64) -> i32 {
    value.round() as i32
}

/// Clip the slide to the work area so it stays off adjacent monitors.
pub(in crate::gui) fn place(window: &Window, rect: Rect) {
    let Some(hwnd) = hwnd(window) else {
        return;
    };
    keep_tool_style(hwnd);
    let (x, y, w, h) = (px(rect.x), px(rect.y), px(rect.w), px(rect.h));
    // SAFETY: a live window of this thread, moved and sized without being activated.
    unsafe { SetWindowPos(hwnd, HWND_TOPMOST, x, y, w, h, SWP_NOACTIVATE | SWP_NOOWNERZORDER) };
    let Some(area) = AREA.get() else {
        return;
    };
    let inside = RECT {
        left: x.max(area.left),
        top: y.max(area.top),
        right: (x + w).min(area.right),
        bottom: (y + h).min(area.bottom),
    };
    let whole = inside.left == x && inside.top == y && inside.right == x + w && inside.bottom == y + h;
    if whole {
        if CUT.get() {
            // SAFETY: no region: the whole window shows again.
            update_region(hwnd, std::ptr::null_mut());
        }
        return;
    }
    // In the window's own coordinates; an empty region where nothing of it is inside.
    let (left, top) = (inside.left - x, inside.top - y);
    let (right, bottom) = ((inside.right - x).max(left), (inside.bottom - y).max(top));
    // SAFETY: a new region, which the window owns once it is set.
    unsafe {
        let region = CreateRectRgn(left, top, right, bottom);
        if !region.is_null() {
            update_region(hwnd, region);
        }
    }
}

fn update_region(hwnd: HWND, region: windows_sys::Win32::Graphics::Gdi::HRGN) {
    // SAFETY: a successful call takes the region. On refusal we still own it.
    unsafe {
        if SetWindowRgn(hwnd, region, 1) != 0 {
            CUT.set(!region.is_null())
        } else if !region.is_null() {
            DeleteObject(region);
        }
    }
}

fn ours(hwnd: HWND) -> bool {
    let mut pid = 0;
    // SAFETY: the process id is written for any window handle, 0 for a gone one.
    unsafe { GetWindowThreadProcessId(hwnd, &raw mut pid) };
    // SAFETY: no preconditions.
    pid == unsafe { GetCurrentProcessId() }
}

/// Joining the foreground thread's input can overcome the foreground lock.
fn foreground(hwnd: HWND) {
    // SAFETY: live windows; the input of the two threads is joined only for the call and parted after.
    unsafe {
        if SetForegroundWindow(hwnd) != 0 && GetForegroundWindow() == hwnd {
            return;
        }
        let front = GetForegroundWindow();
        let theirs = GetWindowThreadProcessId(front, std::ptr::null_mut());
        let mine = GetCurrentThreadId();
        if theirs != 0 && theirs != mine && AttachThreadInput(mine, theirs, 1) != 0 {
            SetForegroundWindow(hwnd);
            AttachThreadInput(mine, theirs, 0);
        }
    }
}

pub(in crate::gui) fn show(window: &Window) {
    let Some(hwnd) = hwnd(window) else {
        return;
    };
    // SAFETY: no preconditions.
    let front = unsafe { GetForegroundWindow() };
    if !front.is_null() && !ours(front) {
        PREVIOUS.set(Some(front));
    }
    keep_tool_style(hwnd);
    // SAFETY: a live window of this thread.
    unsafe { ShowWindow(hwnd, SW_SHOW) };
    foreground(hwnd);
}

fn give_back_to(hwnd: HWND) -> Option<HWND> {
    // If release already returned focus, hide must leave it alone.
    let previous = PREVIOUS.take()?;
    // SAFETY: no preconditions; a window handle that may have gone is checked before it is read.
    unsafe {
        let had_key = GetForegroundWindow() == hwnd;
        (had_key && IsWindow(previous) != 0 && IsWindowVisible(previous) != 0).then_some(previous)
    }
}

/// Restore focus as the slide out starts so the uncovered caption doesn't change colour at the end.
pub(in crate::gui) fn release(window: &Window) {
    let Some(hwnd) = hwnd(window) else {
        return;
    };
    if let Some(previous) = give_back_to(hwnd) {
        foreground(previous);
    }
}

pub(in crate::gui) fn hide(window: &Window) {
    let Some(hwnd) = hwnd(window) else {
        return;
    };
    let previous = give_back_to(hwnd);
    // SAFETY: a live window of this thread.
    unsafe { ShowWindow(hwnd, SW_HIDE) };
    if let Some(previous) = previous {
        foreground(previous);
    }
}

pub(in crate::gui) fn holds_foreground(window: &Window) -> bool {
    // SAFETY: no preconditions.
    hwnd(window).is_some_and(|hwnd| unsafe { GetForegroundWindow() } == hwnd)
}

pub(in crate::gui) fn reduce_motion() -> bool {
    let mut on: i32 = 1;
    // SAFETY: the parameter is a BOOL written by the call.
    let read = unsafe { SystemParametersInfoW(SPI_GETCLIENTAREAANIMATION, 0, (&raw mut on).cast(), 0) };
    read != 0 && on == 0
}

pub(in crate::gui) fn inspect(window: &Window) -> Option<PanelState> {
    let hwnd = hwnd(window)?;
    let style = ex_style(hwnd);
    let mut frame = RECT {
        left: 0,
        top: 0,
        right: 0,
        bottom: 0,
    };
    // SAFETY: a live window; the rectangle is written.
    let (visible, front) = unsafe {
        GetWindowRect(hwnd, &raw mut frame);
        (IsWindowVisible(hwnd) != 0, GetForegroundWindow())
    };
    let tool = style & WS_EX_TOOLWINDOW != 0 && style & WS_EX_APPWINDOW == 0;
    Some(PanelState {
        panel: tool,
        nonactivating: false,
        all_spaces: tool,
        full_screen: false,
        level: if style & WS_EX_TOPMOST != 0 { 3 } else { 0 },
        visible,
        key: front == hwnd,
        app_active: !front.is_null() && ours(front),
        frame: rect_of(frame),
    })
}
