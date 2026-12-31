// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

use std::ptr;

use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use winapi::Interface;
use winapi::shared::dxgi::{
    CreateDXGIFactory1, DXGI_ADAPTER_DESC1, DXGI_ADAPTER_FLAG_SOFTWARE, DXGI_OUTPUT_DESC, IDXGIAdapter1,
    IDXGIFactory1, IDXGIOutput,
};
use winapi::shared::winerror::S_OK;
use windows_sys::Win32::Foundation::{HWND, POINT};
use windows_sys::Win32::Graphics::Gdi::{
    MONITOR_DEFAULTTONEAREST, MONITOR_DEFAULTTOPRIMARY, MonitorFromPoint, MonitorFromWindow,
};
use wio::com::ComPtr;

use crate::gui::display::AdapterId;

/// Each hardware adapter's ids and the monitors its outputs show, in DXGI's order.
fn adapters() -> Vec<(AdapterId, Vec<usize>)> {
    let mut factory = ptr::null_mut();
    // SAFETY: the IID names the interface written to `factory`.
    if unsafe { CreateDXGIFactory1(&IDXGIFactory1::uuidof(), &mut factory) } != S_OK || factory.is_null() {
        return Vec::new();
    }
    // SAFETY: a factory the call created, its reference ours.
    let factory = unsafe { ComPtr::from_raw(factory.cast::<IDXGIFactory1>()) };
    let mut found = Vec::new();
    for i in 0.. {
        let mut adapter = ptr::null_mut();
        // SAFETY: a live factory; DXGI_ERROR_NOT_FOUND ends the list.
        if unsafe { factory.EnumAdapters1(i, &mut adapter) } != S_OK || adapter.is_null() {
            break;
        }
        // SAFETY: an adapter the call returned, its reference ours.
        let adapter: ComPtr<IDXGIAdapter1> = unsafe { ComPtr::from_raw(adapter) };
        // SAFETY: the plain-data description, zeroed then filled by the call.
        let mut desc: DXGI_ADAPTER_DESC1 = unsafe { std::mem::zeroed() };
        // SAFETY: a live adapter writing the description.
        if unsafe { adapter.GetDesc1(&mut desc) } != S_OK || desc.Flags & DXGI_ADAPTER_FLAG_SOFTWARE != 0 {
            continue;
        }
        let mut monitors = Vec::new();
        for j in 0.. {
            let mut output = ptr::null_mut();
            // SAFETY: a live adapter; DXGI_ERROR_NOT_FOUND ends its outputs.
            if unsafe { adapter.EnumOutputs(j, &mut output) } != S_OK || output.is_null() {
                break;
            }
            // SAFETY: an output the call returned, its reference ours.
            let output: ComPtr<IDXGIOutput> = unsafe { ComPtr::from_raw(output) };
            // SAFETY: plain data, zeroed then filled by the call.
            let mut out: DXGI_OUTPUT_DESC = unsafe { std::mem::zeroed() };
            // SAFETY: a live output writing its description.
            if unsafe { output.GetDesc(&mut out) } == S_OK && out.AttachedToDesktop != 0 {
                monitors.push(out.Monitor as usize);
            }
        }
        found.push((
            AdapterId {
                vendor: desc.VendorId,
                device: desc.DeviceId,
            },
            monitors,
        ));
    }
    found
}

pub(crate) fn display_adapters() -> Vec<AdapterId> {
    // SAFETY: no pointer; (0, 0) is on the primary monitor.
    let primary = unsafe { MonitorFromPoint(POINT { x: 0, y: 0 }, MONITOR_DEFAULTTOPRIMARY) } as usize;
    let mut showing: Vec<(AdapterId, Vec<usize>)> =
        adapters().into_iter().filter(|(_, m)| !m.is_empty()).collect();
    showing.sort_by_key(|(_, monitors)| !monitors.contains(&primary));
    let mut ids: Vec<AdapterId> = Vec::new();
    for (id, _) in showing {
        if !ids.contains(&id) {
            ids.push(id);
        }
    }
    ids
}

pub(crate) fn window_adapter(window: &impl HasWindowHandle) -> Option<AdapterId> {
    let RawWindowHandle::Win32(handle) = window.window_handle().ok()?.as_raw() else {
        return None;
    };
    // SAFETY: a window handle (a stale one yields the nearest monitor).
    let monitor = unsafe { MonitorFromWindow(handle.hwnd.get() as HWND, MONITOR_DEFAULTTONEAREST) } as usize;
    adapters()
        .into_iter()
        .find(|(_, monitors)| monitors.contains(&monitor))
        .map(|(id, _)| id)
}
